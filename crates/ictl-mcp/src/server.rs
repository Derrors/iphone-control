use std::sync::{Arc, Mutex};

use super::*;

struct Target {
    udid: String,
    endpoint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionDevice {
    udid: String,
    label: String,
}

impl SessionDevice {
    fn from_response(dev: &protocol::ResponseDevice) -> Self {
        let name = dev.name.trim();
        let label = if name.is_empty() { dev.udid.clone() } else { format!("{name} ({})", dev.udid) };
        Self { udid: dev.udid.clone(), label }
    }
}

#[derive(Debug, Clone)]
pub struct McpServer {
    pub socket: PathBuf,
    /// This process works for a task (`IPHONE_CONTROL_TASK_TOKEN`, see [`task`]); over HTTP a request may instead
    /// carry a task's token in [`protocol::TASK_TOKEN_HEADER`] (`request_token`)
    pub task: bool,
    /// Held for the length of each tool call ([`serve_stdio`]); `None` where the process holds one of its own
    pub lease: Option<Lease>,
    /// The last device this MCP session observed or acted on; cleared by an explicit `iphone_select_device`.
    /// Prevents blind taps/swipes/inputs from landing on a different phone after an external device switch.
    session_device: Arc<Mutex<Option<SessionDevice>>>,
}

impl McpServer {
    pub fn new(socket: PathBuf, task: bool, lease: Option<Lease>) -> Self {
        Self { socket, task, lease, session_device: Arc::new(Mutex::new(None)) }
    }
}

/// Takes the host's shared maintenance lease (`ictl_daemon::maintenance::shared`): an update waits while it is held
pub type Lease = fn() -> std::io::Result<std::fs::File>;

/// How long a tool call waits for an update that holds the maintenance lock before it goes on without the lease
/// (the daemon then answers, or `protocol::connect` waits for it to be back)
pub(crate) const LEASE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// The lease for one tool call: taken, waited for while an update runs, or `None` (going on without)
pub(crate) async fn hold(take: Lease) -> Option<std::fs::File> {
    let started = std::time::Instant::now();
    loop {
        match take() {
            Ok(f) => return Some(f),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && started.elapsed() < LEASE_WAIT => {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            Err(_) => return None,
        }
    }
}

/// The task token an HTTP request carries ([`protocol::TASK_TOKEN_HEADER`]); `None` over stdio
pub(crate) fn request_token(context: &RequestContext<RoleServer>) -> Option<String> {
    let parts = context.extensions.get::<http::request::Parts>()?;
    let t = parts.headers.get(protocol::TASK_TOKEN_HEADER)?.to_str().ok()?.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

/// MCP over HTTP (Streamable HTTP, one session per client) for the viewer's `/mcp`
pub type HttpService = rmcp::transport::streamable_http_server::StreamableHttpService<
    McpServer,
    rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
>;

/// Idle lifetime for Streamable HTTP MCP sessions. `rmcp`'s 300 s default evicts idle agent clients and long-wait
/// calls (`iphone_confirm`, paused tasks, slow installs); 6 hours covers extended sessions while still cleaning up
/// abandoned zombies.
pub(crate) const HTTP_SESSION_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(6 * 3600);
/// Periodic SSE comment/ping interval to keep reverse proxies and idle client streams alive.
pub(crate) const HTTP_SSE_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(20);

pub(crate) fn http_session_manager() -> rmcp::transport::streamable_http_server::session::local::LocalSessionManager {
    use rmcp::transport::streamable_http_server::session::local::{LocalSessionManager, SessionConfig};
    let mut session_config = SessionConfig::default();
    session_config.keep_alive = Some(HTTP_SESSION_KEEP_ALIVE);
    let mut manager = LocalSessionManager::default();
    manager.session_config = session_config;
    manager
}

/// The service behind `/mcp`. It doesn't check `Host` or `Origin`: the viewer does, with the names of its page
pub fn http_service(socket: PathBuf) -> HttpService {
    use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
    let mut config = StreamableHttpServerConfig::default().with_allowed_hosts(Vec::<String>::new());
    config.sse_keep_alive = Some(HTTP_SSE_KEEP_ALIVE);
    StreamableHttpService::new(
        move || Ok(McpServer::new(socket.clone(), false, None)),
        std::sync::Arc::new(http_session_manager()),
        config,
    )
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> InitializeResult {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(instructions())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut t = tools();
        if self.task || request_token(&context).is_some() {
            t.push(confirm_tool());
        }
        Ok(ListToolsResult::with_all_items(t))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // an idle server holds nothing (an update can go ahead between calls); a call holds the lease to its end
        let _lease = match self.lease {
            Some(take) => hold(take).await,
            None => None,
        };
        let token = request_token(&context);
        if !self.task && token.is_none() {
            return self.call_tool_cancellable(request, &context).await;
        }
        // every request of this call goes out with the HTTP request's token (over stdio: the process's)
        protocol::as_task(token, None, self.call_tool_in_task(request, context)).await
    }
}

impl McpServer {
    /// [`ServerHandler::call_tool`] for a task's agent
    async fn call_tool_in_task(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // working for a task: the daemon holds or refuses the calls; announce each so the page shows the tool
        let name = request.name.clone();
        let args = request.arguments.clone().unwrap_or_default();
        let work = async {
            if request.name == task::CONFIRM_TOOL {
                if let Err(e) = check_args(&request.name, &args, &[], false) {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(e)]).into());
                }
                let r = match task::confirm(&self.socket, &args).await {
                    Ok(m) => CallToolResult::success(vec![ContentBlock::text(m)]),
                    Err(m) => CallToolResult::error(vec![ContentBlock::text(m)]),
                };
                return Ok(r.into());
            }
            match task::before(&self.socket, &request.name, &args).await {
                task::Before::Go(step, mut said) => {
                    let t0 = std::time::Instant::now();
                    let mut r = protocol::as_task(None, Some(step), self.call_tool_inner(request)).await;
                    if let Ok(CallToolResponse::Complete(c)) = &mut r {
                        let v = serde_json::to_value(&*c).unwrap_or_default();
                        // before the tool, and while it ran
                        said.extend(task::after(&self.socket, step, &v, t0.elapsed().as_millis() as u64).await);
                        // the user's words first: the agent reads them before what the tool found
                        if !said.is_empty() {
                            c.content.insert(0, ContentBlock::text(task::said_text(&said)));
                        }
                    }
                    r
                }
                task::Before::Refuse(m) => {
                    Ok(input_error(m, &name, Delivery::NotSent, Some(FailureStage::Preflight)).into())
                }
            }
        };
        tokio::select! {
            r = work => r,
            _ = context.ct.cancelled() => Ok(input_error(ictl_l10n::tr!("调用已取消", "Call cancelled"), &name, Delivery::Unknown, None).into()),
        }
    }

    async fn call_tool_cancellable(
        &self,
        request: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // rmcp 收到取消通知只是置这个令牌，不会中止处理：自己停下。丢掉进行中的调用会断开到守护进程的连接，
        // 守护进程那边还在排队的请求随之放弃（protocol::call），iphone_batch 剩下的步骤也不再执行
        let name = request.name.clone();
        tokio::select! {
            r = self.call_tool_inner(request) => r,
            _ = context.ct.cancelled() => Ok(input_error(ictl_l10n::tr!("调用已取消", "Call cancelled"), &name, Delivery::Unknown, None).into()),
        }
    }

    pub(crate) async fn call_tool_inner(&self, request: CallToolRequestParams) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        if let Err(e) = check_args(&request.name, &args, &[], true) {
            return Ok(input_error(e, &request.name, Delivery::NotSent, Some(FailureStage::Preflight)).into());
        }
        let then = match parse_then(&args) {
            Ok(t) => t,
            Err(e) => return Ok(input_error(e, &request.name, Delivery::NotSent, Some(FailureStage::Preflight)).into()),
        };
        if request.name == "iphone_batch" {
            return Ok(self.batch(&args, then).await.into());
        }
        if DEV_TOOLS.contains(&&*request.name) && !dev_tools_enabled() {
            let name = &request.name;
            return Ok(to_result(Response::error(ictl_l10n::trf!(
                "{name} 是开发者工具,要先设 IPHONE_CONTROL_DEV_TOOLS=1",
                "{name} is a developer tool; set IPHONE_CONTROL_DEV_TOOLS=1 first"
            )))
            .into());
        }
        let req = match to_request(&request.name, &args) {
            Ok(r) => r,
            Err(e) => return Ok(input_error(e, &request.name, Delivery::NotSent, Some(FailureStage::Preflight)).into()),
        };
        // Pin the whole action, including an implicit alert check or a requested screen.
        // A task's token binds it to a phone, which can still change attachments mid-call.
        let takes_then = ARG_NAMES.get(request.name.as_ref()).is_some_and(|args| args.iter().any(|a| a == "then"));
        let pin_endpoint = takes_then || matches!(req, Request::ScrollCollect(_));
        let pin_device =
            matches!(req, Request::InstallApp { .. } | Request::UninstallApp { .. } | Request::WebEval { .. });
        let target = if pin_endpoint || pin_device {
            match self.controlled_target().await {
                Ok(mut id) => {
                    if !pin_endpoint {
                        id.endpoint = None;
                    }
                    Some(id)
                }
                Err((message, stage)) => {
                    return Ok(input_error(message, &request.name, Delivery::NotSent, Some(stage)).into());
                }
            }
        } else {
            None
        };
        let target = target.as_ref();
        let mut resp = self.call_on(&req, target).await;
        if matches!(req, Request::SelectDevice { .. }) && !matches!(resp, Response::Error { .. }) {
            self.clear_session_device();
        } else if observes_controlled_device(&req) && !matches!(resp, Response::Error { .. }) {
            let cur = match resp.device() {
                Some(d) => Some(SessionDevice::from_response(d)),
                None => self.snapshot_device().await,
            };
            if let Some(cur) = cur
                && let Some(prev) = self.observe_session_device(cur.clone())
            {
                prepend_switch_notice(&mut resp, &prev.label, &cur.label);
            }
        }
        let input = req.reports_delivery().then(|| InputResult {
            delivery: resp.delivery(&req),
            stage: resp.failure_stage(),
            field: resp.field_readback(&req),
        });
        if matches!(req, Request::ScrollCollect(_)) {
            return Ok(to_result(resp).into());
        }
        Ok(match (resp, input) {
            (Response::Error { mut message, .. }, Some(input)) => {
                add_delivery_hint(&mut message, input.delivery);
                self.finish(Err(message), then, false, false, Some(input), target).await
            }
            (Response::Text { text, outcome, .. }, input) if req.is_device_action() => {
                // 结果里已经说了有弹窗（启动 App 被挡）就不再查
                let check = wants_alert_check(&req) && !outcome.is_some_and(|o| o.alert_reported);
                // 按名字没点到东西：界面没动过，不用等它稳定，直接给界面（按名字点击刚读过的树）
                let settle = !tap_missed(outcome);
                self.finish(Ok(text), then, check, settle, input, target).await
            }
            (resp, _) => to_result(resp),
        }
        .into())
    }

    async fn call(&self, req: &Request) -> Response {
        self.call_on(req, None).await
    }

    /// `expect_udid`：守护进程正在控制的不是这台就不执行（见 [`protocol::EXPECT_UDID`]）
    async fn call_on(&self, req: &Request, target: Option<&Target>) -> Response {
        // 守护进程正忙（例如在自动解锁）时会排队；最多等 150 秒，免得 agent 一直挂着。An install uploads the package and
        // can take several minutes on its own
        // in a task the daemon holds calls while the user has paused or taken over, as long as that takes
        let wait = (!protocol::in_task()).then(|| req.client_timeout(Duration::from_secs(150)));
        protocol::exchange_on_endpoint(
            &self.socket,
            req,
            wait,
            target.map(|t| t.udid.as_str()),
            None,
            None,
            target.and_then(|t| t.endpoint.as_deref()),
        )
        .await
        .unwrap_or_else(|e| {
            let reason = e.source;
            let message = if e.failure.stage == FailureStage::Connect {
                ictl_l10n::trf!(
                    "连不上守护进程({}):{reason};确认守护进程在运行(iphone-control status)",
                    "Can't reach the daemon ({}): {reason}; make sure the daemon is running (iphone-control status)",
                    self.socket.display()
                )
            } else {
                ictl_l10n::trf!("守护进程请求失败: {reason}", "Daemon request failed: {reason}")
            };
            Response::error(message).with_failure(e.failure.delivery, e.failure.stage)
        })
    }

    /// 操作完成后：按 then 等界面稳定，再附上元素列表或截图（等稳定时顺带提醒弹窗）。
    /// 不带 then 时，`alert_check` 为真就查一下有没有系统弹窗挡着。`settle` 为假（什么都没点）时不等稳定
    async fn finish(
        &self,
        result: Result<String, String>,
        opts: ThenOpts,
        alert_check: bool,
        settle: bool,
        input: Option<InputResult>,
        target: Option<&Target>,
    ) -> CallToolResult {
        let (mut text, failed) = match result {
            Ok(text) => (text, false),
            Err(text) => (text, true),
        };
        let mut elements = None;
        let mut readback = json!({"settle": "not_requested", "screen": "not_requested"});
        let mut image = None;
        if opts.then == Then::None {
            if alert_check {
                match self.call_on(&Request::AlertCheck, target).await {
                    Response::Text { text: t, .. } => {
                        text += &t;
                        readback["alert"] = "ok".into();
                    }
                    Response::Error { message, .. } if input.is_some() => {
                        text += &ictl_l10n::trf!("\n(检查弹窗失败:{message})", "\n(alert check failed: {message})");
                        readback["alert"] = "failed".into();
                    }
                    _ => readback["alert"] = "failed".into(),
                }
            }
        } else {
            let mut settled_ok = false;
            if settle {
                match self.call_on(&Request::Settle { max_ms: opts.settle_ms }, target).await {
                    Response::Text { text: t, .. } => {
                        text += &format!("\n{t}");
                        readback["settle"] = "ok".into();
                        settled_ok = true;
                    }
                    Response::Error { message, .. } => {
                        text += &ictl_l10n::trf!(
                            "\n(等界面稳定失败:{message})",
                            "\n(waiting for the screen to settle failed: {message})"
                        );
                        readback["settle"] = "failed".into();
                    }
                    _ => readback["settle"] = "failed".into(),
                }
            }
            let read = match opts.then {
                Then::Elements(filter) => {
                    Request::ListElements { filter, limit: THEN_LIMIT, max_age_ms: THEN_SETTLE_MS, keep_locked: false }
                }
                Then::Screenshot(region) => {
                    Request::Screenshot { region, max_age_ms: if settled_ok { THEN_SETTLE_MS } else { 0 } }
                }
                Then::None => unreachable!(),
            };
            let screen = match self.call_on(&read, target).await {
                Response::Text { text: t, data, .. } if matches!(read, Request::ListElements { .. }) => {
                    elements = data;
                    text += &ictl_l10n::trf!("\n--- 操作后的界面 ---\n{t}", "\n--- Screen after the action ---\n{t}");
                    "ok"
                }
                Response::Image { jpeg_base64, caption, geometry, .. }
                    if matches!(read, Request::Screenshot { .. }) =>
                {
                    image = Some((jpeg_base64, caption, geometry));
                    "ok"
                }
                Response::Error { message, .. } => {
                    text += &ictl_l10n::trf!("\n(读界面失败:{message})", "\n(reading the screen failed: {message})");
                    "failed"
                }
                _ => {
                    text += ictl_l10n::tr!("\n(未收到请求的界面)", "\n(The requested screen was not returned.)");
                    "failed"
                }
            };
            readback["screen"] = screen.into();
        }
        let read_failed = readback.as_object().unwrap().values().any(|v| v == "failed");
        if input.is_some() && read_failed && !failed {
            text += ictl_l10n::tr!(
                "\n请单独读取屏幕确认结果，避免重复之前的输入。",
                "\nRead the screen separately before repeating any input."
            );
        }
        let mut blocks = vec![ContentBlock::text(text)];
        let mut image_geometry = None;
        if let Some((jpeg, caption, geometry)) = image {
            blocks.push(ContentBlock::image(jpeg, "image/jpeg"));
            blocks.push(ContentBlock::text(caption));
            image_geometry = geometry;
        }
        let mut result = if failed { CallToolResult::error(blocks) } else { CallToolResult::success(blocks) };
        result = with_element_data(result, elements);
        if let Some(g) = image_geometry {
            let data = result.structured_content.get_or_insert_with(|| json!({}));
            data["screenshot"] = json!(g);
        }
        if let Some(input) = input {
            let data = result.structured_content.get_or_insert_with(|| json!({}));
            data["delivery"] = json!(input.delivery);
            data["readback"] = readback;
            if let Some(field) = input.field {
                data["readback"]["field"] = field.into();
            }
            if let Some(stage) = input.stage.or_else(|| (read_failed && !failed).then_some(FailureStage::Readback)) {
                data["stage"] = json!(stage);
            }
        }
        result
    }

    /// A pre-handoff daemon only reports the UDID. A daemon that supports handoff must
    /// supply a live endpoint even when its snapshot still names the same phone.
    async fn controlled_target(&self) -> Result<Target, (String, FailureStage)> {
        match self.call(&Request::Daemon).await {
            Response::Text { text, .. } => {
                if let Ok(snapshot) = serde_json::from_str::<ictl_protocol::DaemonSnapshot>(&text)
                    && let Some(cur) = snapshot_session_device(&snapshot)
                {
                    self.check_session_device(&cur)?;
                    let endpoint = match snapshot.attachment_endpoint() {
                        ictl_protocol::AttachmentEndpoint::Live(ep) => Some(ep.to_owned()),
                        ictl_protocol::AttachmentEndpoint::Legacy => None,
                        ictl_protocol::AttachmentEndpoint::Unavailable => {
                            return Err((
                                ictl_l10n::tr!(
                                    "设备连接不可用，操作未执行。请等设备就绪后重新查看屏幕",
                                    "The attachment is unavailable. Wait for the device and observe the screen before acting"
                                )
                                .into(),
                                FailureStage::Preflight,
                            ));
                        }
                    };
                    self.bind_session_device(cur.clone());
                    return Ok(Target { udid: cur.udid, endpoint });
                }
            }
            Response::Error { message, failure, .. } => {
                return Err((message, failure.map_or(FailureStage::Preflight, |f| f.stage)));
            }
            Response::Image { .. } => {}
        }
        Err((
            ictl_l10n::tr!(
                "无法确定当前控制的设备，操作未执行",
                "Cannot identify the controlled device; action not sent"
            )
            .into(),
            FailureStage::Preflight,
        ))
    }

    async fn snapshot_device(&self) -> Option<SessionDevice> {
        let Response::Text { text, .. } = self.call(&Request::Daemon).await else { return None };
        let snapshot = serde_json::from_str::<ictl_protocol::DaemonSnapshot>(&text).ok()?;
        snapshot_session_device(&snapshot)
    }

    fn check_session_device(&self, current: &SessionDevice) -> Result<(), (String, FailureStage)> {
        let guard = self.session_device.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(prev) = guard.as_ref()
            && !prev.udid.eq_ignore_ascii_case(&current.udid)
        {
            return Err((device_switched_error(&prev.label, &current.label), FailureStage::Preflight));
        }
        Ok(())
    }

    fn bind_session_device(&self, current: SessionDevice) {
        *self.session_device.lock().unwrap_or_else(|p| p.into_inner()) = Some(current);
    }

    fn observe_session_device(&self, current: SessionDevice) -> Option<SessionDevice> {
        let mut guard = self.session_device.lock().unwrap_or_else(|p| p.into_inner());
        let prev = guard.as_ref().filter(|p| !p.udid.eq_ignore_ascii_case(&current.udid)).cloned();
        *guard = Some(current);
        prev
    }

    fn clear_session_device(&self) {
        *self.session_device.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// 按顺序执行；某一步出错就停，说明是第几步、后面几步没执行。出错时也按 then 附上当前界面，方便看停在哪
    async fn batch(&self, args: &Map<String, Value>, then: ThenOpts) -> CallToolResult {
        let steps = match batch_steps(args) {
            Ok(s) => s,
            Err(e) => return to_result(Response::error(e)),
        };
        let total = steps.len();
        // 每一步都要求还是开始时控制的那台：自动选设备时拔掉它会改控另一台，剩下的步骤不能落到那台上
        let target = match self.controlled_target().await {
            Ok(t) if t.endpoint.is_some() => t,
            Ok(_) => {
                return to_result(Response::error(ictl_l10n::tr!(
                    "无法确定当前设备连接，请等设备就绪并确认守护进程支持连接代次后重试",
                    "Cannot identify the current attachment. Wait for the device and use a daemon with endpoint-aware batches"
                )));
            }
            Err((message, _)) => return to_result(Response::error(message)),
        };
        let mut lines = Vec::new();
        // 最后一步是不是需要查弹窗的操作
        let mut check = false;
        for (i, step) in steps.into_iter().enumerate() {
            let n = i + 1;
            match step {
                Step::Wait(d) => {
                    tokio::time::sleep(d).await;
                    lines.push(ictl_l10n::trf!("{n}. wait → 等了 {} 秒", "{n}. wait → waited {} s", d.as_secs_f64()));
                }
                Step::Request { tool, req } => match self.call_on(&req, Some(&target)).await {
                    // 按名字没点到（toolkit 兼容：单独调用时是普通结果）在批量里要停下：后面的步骤都建立在它点中的前提上
                    Response::Text { text, outcome, .. } if tool == "iphone_tap_element" && tap_missed(outcome) => {
                        lines.push(format!("{n}. {tool} → {text}"));
                        if n < total {
                            lines.push(ictl_l10n::trf!(
                                "第 {n} 步没点到,后面 {} 步没有执行",
                                "Step {n} tapped nothing, the remaining {} step(s) didn't run",
                                total - n
                            ));
                        }
                        return self.finish(Err(lines.join("\n")), then, false, true, None, Some(&target)).await;
                    }
                    Response::Text { text, outcome, .. } => {
                        check = wants_alert_check(&req) && !outcome.is_some_and(|o| o.alert_reported);
                        lines.push(format!("{n}. {tool} → {text}"));
                    }
                    Response::Image { caption, .. } => lines.push(format!("{n}. {tool} → {caption}")),
                    Response::Error { message, .. } => {
                        lines.push(ictl_l10n::trf!("{n}. {tool} → 出错:{message}", "{n}. {tool} → error: {message}"));
                        if n < total {
                            lines.push(ictl_l10n::trf!(
                                "第 {n} 步出错,后面 {} 步没有执行",
                                "Step {n} failed, the remaining {} step(s) didn't run",
                                total - n
                            ));
                        }
                        return self.finish(Err(lines.join("\n")), then, true, true, None, Some(&target)).await;
                    }
                },
            }
        }
        self.finish(Ok(lines.join("\n")), then, check, true, None, Some(&target)).await
    }
}

/// 在 stdin/stdout 上运行 MCP 服务直到客户端断开
/// The MCP server on stdin/stdout. `lease` is taken for each tool call, not for the life of the process: agents keep
/// this process running for hours, and an update has to wait only for calls under way
/// `task_token`: the task to work for, given by the caller; without it the environment's
/// ([`crate::task::join_from_env`])
pub async fn serve_stdio(socket: PathBuf, lease: Option<Lease>, task_token: Option<String>) -> anyhow::Result<()> {
    let task = match task_token {
        Some(t) => {
            protocol::join_task(t.trim());
            true
        }
        None => task::join_from_env(),
    };
    let running = McpServer::new(socket, task, lease).serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}

fn snapshot_session_device(snapshot: &ictl_protocol::DaemonSnapshot) -> Option<SessionDevice> {
    let dev = snapshot.device.as_ref()?;
    if dev.udid.is_empty() {
        return None;
    }
    let name = dev.name.trim();
    let label = if name.is_empty() { dev.udid.clone() } else { format!("{name} ({})", dev.udid) };
    Some(SessionDevice { udid: dev.udid.clone(), label })
}

fn observes_controlled_device(req: &Request) -> bool {
    matches!(
        req,
        Request::Status
            | Request::ListDevices { .. }
            | Request::Screenshot { .. }
            | Request::ListElements { .. }
            | Request::WaitFor { .. }
            | Request::WaitForDisappearance { .. }
            | Request::ListApps { .. }
            | Request::AppLogs { .. }
            | Request::CrashReports { .. }
            | Request::WebTargets
    )
}

fn device_switched_error(previous: &str, current: &str) -> String {
    ictl_l10n::trf!(
        "当前控制的设备已从 {previous} 变为 {current}，操作未执行。请先用 iphone_status、iphone_screenshot 或 iphone_list_elements 查看新设备，或用 iphone_select_device 切回原设备",
        "The controlled device changed from {previous} to {current}; action not sent. Inspect the new device with iphone_status, iphone_screenshot or iphone_list_elements first, or switch back with iphone_select_device"
    )
}

fn device_switched_notice(previous: &str, current: &str) -> String {
    ictl_l10n::trf!(
        "注意：当前控制的设备已从 {previous} 变为 {current}。",
        "Note: the controlled device changed from {previous} to {current}."
    )
}

fn prepend_switch_notice(resp: &mut Response, previous: &str, current: &str) {
    let notice = device_switched_notice(previous, current);
    match resp {
        Response::Text { text, .. } => {
            if text.is_empty() {
                *text = notice;
            } else {
                *text = format!("{notice}\n{text}");
            }
        }
        Response::Image { caption, .. } => {
            if caption.is_empty() {
                *caption = notice;
            } else {
                *caption = format!("{notice}\n{caption}");
            }
        }
        Response::Error { .. } => {}
    }
}
