use super::*;

/// tap_element 的结果是不是「没点到」（没找到、index 超出匹配个数、或整个被别的东西盖住）
pub fn tap_missed(outcome: Option<&protocol::Outcome>) -> bool {
    outcome.is_some_and(|o| o.tapped_nothing)
}

/// [`wants_alert_check`], unless the answer already settles it: it reports the alert itself, the daemon looked and found
/// none, or a blind paste told the caller to check (`paste_prompt_unconfirmed`)
pub(crate) fn needs_alert_check(req: &Request, outcome: Option<&protocol::Outcome>) -> bool {
    wants_alert_check(req)
        && !outcome.is_some_and(|o| o.alert_reported || o.alert_checked || o.paste_prompt_unconfirmed)
}

/// 不带 then 的操作做完后要不要查系统弹窗（弹窗挡着时操作都落在弹窗上，WDA 照样报成功）。
/// 按键自己处理（经 WDA 按 Home：前台是 SpringBoard 时按前查弹窗，按了没回到主屏再查；原生的 Home 按前查；锁屏后不用查），
/// 结束 App 后前台是主屏，不会冒出新弹窗
/// Every variant is listed (no `_`), so a new request type has to be decided here
pub fn wants_alert_check(req: &Request) -> bool {
    match req {
        Request::Tap { .. }
        | Request::TapSequence { .. }
        | Request::TapElement { .. }
        | Request::LongPress { .. }
        | Request::Swipe { .. }
        | Request::Pinch { .. }
        | Request::TypeText { .. }
        | Request::ReplaceText { .. }
        | Request::FillSecret { .. }
        | Request::LaunchApp { .. }
        | Request::OpenUrl { .. } => true,
        // 按键见 PressButton 自己的弹窗处理；切换设备后新设备的 WDA 还没起来，查不了弹窗；
        // 安装、卸载、Web Inspector 不碰屏幕（Web Inspector 也不该为它排队等设备锁）
        // the web viewer's finger isn't an MCP tool; the person watching sees any alert
        Request::PressButton { .. }
        | Request::Touch { .. }
        | Request::Keys { .. }
        | Request::TerminateApp { .. }
        | Request::SelectDevice { .. }
        | Request::InstallApp { .. }
        | Request::UninstallApp { .. }
        | Request::AfcPull { .. }
        | Request::AfcPush { .. }
        | Request::WebEval { .. }
        | Request::Status
        | Request::ScreenStream
        | Request::MjpegStream
        | Request::Screenshot { .. }
        | Request::ScrollCollect(_)
        | Request::ListElements { .. }
        | Request::ElementAt { .. }
        | Request::QueryElement { .. }
        | Request::ListApps { .. }
        | Request::Settle { .. }
        | Request::AlertCheck
        | Request::ForegroundApp { .. }
        | Request::WaitFor { .. }
        | Request::WaitForDisappearance { .. }
        | Request::WaitAuth { .. }
        | Request::Daemon
        | Request::Doctor
        | Request::Resign { .. }
        | Request::UnlockReset
        | Request::UnlockResetDevice { .. }
        | Request::SetupStep { .. }
        | Request::WdaForward { .. }
        | Request::PinCurrent { .. }
        | Request::WifiList
        | Request::Wifi { .. }
        | Request::ListDevices { .. }
        | Request::AppLogs { .. }
        | Request::CrashReports { .. }
        | Request::WebTargets
        | Request::Annotate(_)
        | Request::AnnotationEvents
        // tasks: not tools, nothing on the screen
        | Request::TaskOpen { .. }
        | Request::TaskEvents { .. }
        | Request::TaskList
        | Request::TaskControl { .. }
        | Request::TaskAgent
        | Request::TaskCheck
        | Request::TaskStep { .. }
        | Request::TaskStepDone { .. }
        | Request::TaskConfirm { .. }
        | Request::TaskNote { .. }
        | Request::TaskFinish { .. } => false,
    }
}

/// The shape of [`with_element_data`]' structured content, declared as `iphone_list_elements`' output schema (action
/// tools give it with then=elements, but not always: a declared schema would oblige every result to carry it).
/// `matched_count` and `truncated` are left out by a daemon older than them
pub(crate) fn elements_output_schema() -> Map<String, Value> {
    let element = json!({
        "type": "object",
        "properties": {
            "type": {"type": "string"}, "label": {"type": "string"},
            "x": {"type": "number"}, "y": {"type": "number"}, "width": {"type": "number"}, "height": {"type": "number"}
        }
    });
    let v = json!({
        "type": "object",
        "properties": {
            "type": {"const": "elements"},
            "elements": {"type": "array", "items": element,
                "description": "the elements listed, at most limit; x/y the top left corner in points"},
            "matched_count": {"type": "integer", "description": "how many elements matched filter in this read, before limit"},
            "truncated": {"type": "boolean", "description": "matched_count is more than limit: some weren't listed"},
            "incomplete": {"type": "boolean", "description": "the accessibility walk stopped before reading the whole screen"},
            "incomplete_reason": {"type": "string", "description": "why the accessibility walk was incomplete (element_limit, timeout, depth_limit, unreadable, overlays_incomplete)"},
            "sparse_tree": {"type": "boolean", "description": "true when the complete, unfiltered accessibility tree has almost no granular UI controls (games, maps, WebGL/Canvas); use iphone_screenshot (optionally with grid=true) and coordinate taps instead of polling list_elements"},
            "screen_gen": {"type": "integer", "minimum": 1, "description": "daemon screen observation generation at this read; pass as expect_screen_gen on the next action to guard against stale screens"}
        },
        "required": ["elements"]
    });
    v.as_object().cloned().unwrap_or_default()
}

pub(crate) fn with_element_data(mut result: CallToolResult, data: Option<protocol::Data>) -> CallToolResult {
    if let Some(
        data @ (protocol::Data::Devices { .. }
        | protocol::Data::Elements { .. }
        | protocol::Data::Element { .. }
        | protocol::Data::ScrollCollection { .. }
        | protocol::Data::AppLogs(_)
        | protocol::Data::AfcTransfer(_)),
    ) = data
    {
        result.structured_content = serde_json::to_value(data).ok();
    }
    result
}

/// 守护进程响应 → MCP 结果。错误走工具错误（is_error），文字原样给客户端
pub fn to_result(r: Response) -> CallToolResult {
    match r {
        Response::Text { text, outcome, data, .. } => {
            let screen_gen = outcome.as_deref().and_then(|o| o.screen_gen);
            let dry_run = outcome.as_deref().is_some_and(|o| o.dry_run);
            let mut result = with_element_data(CallToolResult::success(vec![ContentBlock::text(text)]), data);
            if let Some(sg) = screen_gen {
                let sc = result.structured_content.get_or_insert_with(|| json!({}));
                sc["screen_gen"] = json!(sg);
            }
            if dry_run {
                let sc = result.structured_content.get_or_insert_with(|| json!({}));
                sc["dry_run"] = json!(true);
                sc["delivery"] = json!(Delivery::NotSent);
            }
            result
        }
        Response::Image { jpeg_base64, caption, geometry, screen_gen, .. } => {
            let mut result = CallToolResult::success(vec![
                ContentBlock::image(jpeg_base64, "image/jpeg"),
                ContentBlock::text(caption),
            ]);
            if let Some(g) = geometry {
                let mut sc = json!({
                    "type": "screenshot",
                    "width": g.width,
                    "height": g.height,
                    "point_width": g.point_width,
                    "point_height": g.point_height,
                    "region": g.region,
                    "coordinate_scale": g.coordinate_scale,
                });
                if let Some(sg) = screen_gen {
                    sc["screen_gen"] = json!(sg);
                }
                result.structured_content = Some(sc);
            } else if let Some(sg) = screen_gen {
                result.structured_content = Some(json!({"type": "screenshot", "screen_gen": sg}));
            }
            result
        }
        Response::Error { message, .. } => CallToolResult::error(vec![ContentBlock::text(message)]),
    }
}

/// Tools that expose delivery of their primary tap, gesture, text, or batch input.
pub fn reports_input(name: &str) -> bool {
    matches!(
        name,
        "iphone_tap"
            | "iphone_tap_element"
            | "iphone_type_text"
            | "iphone_fill_secret"
            | "iphone_swipe"
            | "iphone_pinch"
            | "iphone_long_press"
            | "iphone_batch"
    )
}

pub(crate) fn input_error(
    message: impl Into<String>,
    name: &str,
    delivery: Delivery,
    stage: Option<FailureStage>,
) -> CallToolResult {
    input_error_with(message, name, delivery, stage, false)
}

pub(crate) fn structured_preflight_error(message: impl Into<String>, name: &str) -> CallToolResult {
    input_error_with(message, name, Delivery::NotSent, Some(FailureStage::Preflight), true)
}

fn input_error_with(
    message: impl Into<String>,
    name: &str,
    delivery: Delivery,
    stage: Option<FailureStage>,
    force_structured: bool,
) -> CallToolResult {
    let mut message = message.into();
    if !force_structured && !reports_input(name) {
        return to_result(Response::error(message));
    }
    if delivery == Delivery::Unknown {
        message += ictl_l10n::tr!(
            "。输入可能已送达，请先查看屏幕再决定下一步。",
            ". Input may have reached the phone. Inspect the screen before retrying."
        );
    }
    let mut result = to_result(Response::error(message));
    let mut sc = json!({"delivery": delivery, "readback": {"screen": "not_requested", "settle": "not_requested"}});
    if let Some(stage) = stage {
        sc["stage"] = json!(stage);
    }
    if name == "iphone_batch" {
        sc["batch"] = BatchSummary::empty_preflight().to_json();
    }
    result.structured_content = Some(sc);
    result
}

pub(crate) fn add_delivery_hint(message: &mut String, delivery: Delivery) {
    let lower = message.to_ascii_lowercase();
    let already_guided =
        ["inspect the screen", "take a screenshot", "check with a screenshot", "查看屏幕", "截图确认", "截图看看"]
            .iter()
            .any(|hint| lower.contains(hint));
    message.truncate(message.trim_end().trim_end_matches(['.', '。']).len());
    message.push_str(match delivery {
        Delivery::NotSent => ictl_l10n::tr!("。目标输入未发出。", ". The requested input was not sent."),
        Delivery::Unknown => ictl_l10n::tr!("。输入可能已送达。", ". Input may have reached the phone."),
        Delivery::Sent => ictl_l10n::tr!("。输入已发出。", ". Input was sent."),
    });
    if !already_guided && delivery != Delivery::NotSent {
        message.push_str(ictl_l10n::tr!("请先查看屏幕再决定下一步。", " Inspect the screen before retrying."));
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ExpectationReport {
    pub(crate) passed: bool,
    pub(crate) expect_text: Option<String>,
    pub(crate) expect_disappeared: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) skipped: Option<&'static str>,
}

impl ExpectationReport {
    pub(crate) fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("passed".into(), json!(self.passed));
        if let Some(ref t) = self.expect_text {
            obj.insert("expect_text".into(), json!(t));
        }
        if let Some(ref d) = self.expect_disappeared {
            obj.insert("expect_disappeared".into(), json!(d));
        }
        if let Some(ref r) = self.reason {
            obj.insert("reason".into(), json!(r));
        }
        if let Some(s) = self.skipped {
            obj.insert("skipped".into(), json!(s));
        }
        Value::Object(obj)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BatchStepReport {
    pub(crate) step: usize,
    pub(crate) tool: String,
    pub(crate) status: &'static str,
    pub(crate) delivery: Delivery,
    pub(crate) screen_gen: Option<u64>,
}

impl BatchStepReport {
    pub(crate) fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("step".into(), json!(self.step));
        obj.insert("tool".into(), json!(self.tool));
        obj.insert("status".into(), json!(self.status));
        obj.insert("delivery".into(), json!(self.delivery));
        if let Some(sg) = self.screen_gen {
            obj.insert("screen_gen".into(), json!(sg));
        }
        Value::Object(obj)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BatchSummary {
    pub(crate) total_steps: usize,
    pub(crate) completed_steps: usize,
    pub(crate) skipped_steps: usize,
    pub(crate) failed_step: Option<usize>,
    pub(crate) stopped_reason: Option<&'static str>,
    pub(crate) one_gesture: bool,
    pub(crate) steps: Vec<BatchStepReport>,
    pub(crate) vars: std::collections::BTreeMap<String, String>,
}

impl BatchSummary {
    pub(crate) fn empty_preflight() -> Self {
        Self {
            total_steps: 0,
            completed_steps: 0,
            skipped_steps: 0,
            failed_step: None,
            stopped_reason: None,
            one_gesture: false,
            steps: Vec::new(),
            vars: std::collections::BTreeMap::new(),
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("total_steps".into(), json!(self.total_steps));
        obj.insert("completed_steps".into(), json!(self.completed_steps));
        obj.insert("skipped_steps".into(), json!(self.skipped_steps));
        if let Some(fs) = self.failed_step {
            obj.insert("failed_step".into(), json!(fs));
        }
        if let Some(sr) = self.stopped_reason {
            obj.insert("stopped_reason".into(), json!(sr));
        }
        if self.one_gesture {
            obj.insert("one_gesture".into(), json!(true));
        }
        obj.insert("steps".into(), Value::Array(self.steps.iter().map(BatchStepReport::to_json).collect()));
        if !self.vars.is_empty() {
            obj.insert("vars".into(), json!(self.vars));
        }
        Value::Object(obj)
    }
}

pub(crate) struct InputResult {
    pub(crate) delivery: Delivery,
    pub(crate) stage: Option<FailureStage>,
    pub(crate) field: Option<&'static str>,
    pub(crate) paste_prompt_unconfirmed: bool,
    pub(crate) stale_screen: bool,
    pub(crate) dry_run: bool,
    pub(crate) expected_screen_gen: Option<u64>,
    pub(crate) screen_gen: Option<u64>,
    pub(crate) expectation: Option<ExpectationReport>,
    pub(crate) batch: Option<BatchSummary>,
}

impl InputResult {
    pub(crate) fn stale(current_screen_gen: Option<u64>, expected_screen_gen: Option<u64>) -> Self {
        Self {
            delivery: Delivery::NotSent,
            stage: Some(FailureStage::Preflight),
            field: None,
            paste_prompt_unconfirmed: false,
            stale_screen: true,
            dry_run: false,
            expected_screen_gen,
            screen_gen: current_screen_gen,
            expectation: None,
            batch: None,
        }
    }
}
