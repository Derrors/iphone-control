use super::*;

pub(crate) struct Args<'a>(pub(crate) &'a Map<String, Value>);

/// 数字，或写成字符串的数字（toolkit 的 pydantic 也接受 "3"）
pub(crate) fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok()).filter(|x: &f64| x.is_finite())
}

/// 参数给了但类型不对就报错，不再悄悄用默认值（例如 index: -1 原来会点第 0 个）
impl Args<'_> {
    pub(crate) fn get(&self, k: &str) -> Option<&Value> {
        self.0.get(k).filter(|v| !v.is_null())
    }
    pub(crate) fn f(&self, k: &str) -> Result<f64, String> {
        self.opt_f(k)?.ok_or_else(|| ictl_l10n::trf!("缺少数字参数 {k}", "missing number parameter {k}"))
    }
    pub(crate) fn f_or(&self, k: &str, d: f64) -> Result<f64, String> {
        Ok(self.opt_f(k)?.unwrap_or(d))
    }
    pub(crate) fn opt_f(&self, k: &str) -> Result<Option<f64>, String> {
        self.get(k)
            .map(|v| number(v).ok_or_else(|| ictl_l10n::trf!("参数 {k} 要是数字", "parameter {k} must be a number")))
            .transpose()
    }
    pub(crate) fn s(&self, k: &str) -> Result<String, String> {
        self.get(k)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| ictl_l10n::trf!("缺少文字参数 {k}", "missing text parameter {k}"))
    }
    pub(crate) fn s_or(&self, k: &str, d: &str) -> Result<String, String> {
        match self.get(k) {
            None => Ok(d.to_owned()),
            Some(v) => v
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| ictl_l10n::trf!("参数 {k} 要是文字", "parameter {k} must be text")),
        }
    }
    pub(crate) fn u_or(&self, k: &str, d: usize) -> Result<usize, String> {
        match self.get(k) {
            None => Ok(d),
            Some(v) => number(v).filter(|x| *x >= 0.0 && x.fract() == 0.0).map(|x| x as usize).ok_or_else(|| {
                ictl_l10n::trf!("参数 {k} 要是非负整数", "parameter {k} must be a non-negative integer")
            }),
        }
    }
    pub(crate) fn opt_u64(&self, k: &str) -> Result<Option<u64>, String> {
        let Some(v) = self.get(k) else {
            return Ok(None);
        };
        let parsed = match v {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s.trim().parse::<u64>().ok(),
            _ => None,
        };
        parsed
            .map(Some)
            .ok_or_else(|| ictl_l10n::trf!("参数 {k} 要是非负整数", "parameter {k} must be a non-negative integer"))
    }
    /// 连点次数：不给是 1，给了要是 1 到 [`MAX_TAP_COUNT`] 的整数
    pub(crate) fn count(&self, k: &str) -> Result<u32, String> {
        match self.u_or(k, 1)? {
            n @ 1.. if n <= MAX_TAP_COUNT as usize => Ok(n as u32),
            _ => Err(ictl_l10n::trf!(
                "参数 {k} 要是 1 到 {MAX_TAP_COUNT} 的整数",
                "parameter {k} must be a whole number from 1 to {MAX_TAP_COUNT}"
            )),
        }
    }
    pub(crate) fn b_or(&self, k: &str, d: bool) -> Result<bool, String> {
        match self.get(k) {
            None => Ok(d),
            Some(Value::Bool(b)) => Ok(*b),
            Some(Value::String(s)) if s.eq_ignore_ascii_case("true") => Ok(true),
            Some(Value::String(s)) if s.eq_ignore_ascii_case("false") => Ok(false),
            Some(_) => Err(ictl_l10n::trf!("参数 {k} 要是 true 或 false", "parameter {k} must be true or false")),
        }
    }
}

/// 工具调用 → 守护进程请求
/// `iphone_tap_element` 的 `scroll` / `max_scrolls`：没给 scroll 时不滑
pub(crate) fn scroll_search(a: &Args) -> Result<Option<ictl_protocol::ScrollSearch>, String> {
    let dir = a.s_or("scroll", "")?;
    let max = a.u_or("max_scrolls", 8)?;
    if dir.is_empty() {
        return Ok(None);
    }
    checked_scroll(&dir, max).map(Some)
}

pub(crate) fn checked_scroll(dir: &str, max: usize) -> Result<protocol::ScrollSearch, String> {
    let down = match dir {
        "down" => true,
        "up" => false,
        _ => return Err(ictl_l10n::trf!("参数 scroll 要是 down 或 up", "parameter scroll must be down or up")),
    };
    if max == 0 || max > ictl_protocol::MAX_SEARCH_SCROLLS as usize {
        return Err(ictl_l10n::trf!(
            "参数 max_scrolls 要在 1 到 {} 之间",
            "parameter max_scrolls must be between 1 and {}",
            ictl_protocol::MAX_SEARCH_SCROLLS
        ));
    }
    Ok(protocol::ScrollSearch { down, max: max as u32 })
}

pub(crate) fn element_selector(a: &Args) -> Result<protocol::ElementSelector, String> {
    let kind = a.s_or("kind", "")?.trim().to_owned();
    let id = a.s_or("id", "")?.trim().to_owned();
    let mode = match a.s_or("match", "auto")?.as_str() {
        "auto" => protocol::MatchMode::Auto,
        "exact" => protocol::MatchMode::Exact,
        "contains" => protocol::MatchMode::Contains,
        _ => {
            return Err(ictl_l10n::tr!(
                "参数 match 只能是 auto、exact 或 contains",
                "parameter match must be auto, exact, or contains"
            )
            .into());
        }
    };
    Ok(protocol::ElementSelector {
        kind: (!kind.is_empty()).then_some(kind),
        id: (!id.is_empty()).then_some(id),
        mode,
        within: protocol::ElementSelector::scope_arg("within", a.0.get("within"))?,
        within_kind: protocol::ElementSelector::scope_arg("within_kind", a.0.get("within_kind"))?,
    })
}

pub fn to_request(name: &str, args: &Map<String, Value>) -> Result<Request, String> {
    let a = Args(args);
    Ok(match name {
        "iphone_status" => Request::Status,
        "iphone_screenshot" => {
            let r = [a.opt_f("x")?, a.opt_f("y")?, a.opt_f("width")?, a.opt_f("height")?];
            let region = match r {
                [None, None, None, None] => None,
                [Some(x), Some(y), Some(w), Some(h)] => Some((x, y, w, h)),
                _ => {
                    return Err(ictl_l10n::tr!(
                        "放大区域要同时给出 x、y、width、height",
                        "a zoom region needs all of x, y, width and height"
                    )
                    .into());
                }
            };
            let grid = a.b_or("grid", false)?;
            let mark_last_tap = a.b_or("mark_last_tap", false)?;
            Request::Screenshot { region, max_age_ms: 0, grid, mark_last_tap }
        }
        "iphone_list_elements" => Request::ListElements {
            filter: a.s_or("filter", "")?,
            limit: a.u_or("limit", 150)?,
            max_age_ms: 0,
            keep_locked: false,
        },
        "iphone_scroll_collect" => {
            let limit = a.u_or("limit", protocol::MAX_SCROLL_ROWS)?;
            if !(1..=protocol::MAX_SCROLL_ROWS).contains(&limit) {
                return Err(ictl_l10n::trf!(
                    "limit 要在 1 到 {} 之间",
                    "limit must be between 1 and {}",
                    protocol::MAX_SCROLL_ROWS
                ));
            }
            let scroll = checked_scroll(&a.s_or("scroll", "down")?, a.u_or("max_scrolls", 8)?)?;
            let x = a.opt_f("x")?;
            if x.is_some_and(|x| !x.is_finite() || x < 0.0) {
                return Err(ictl_l10n::tr!("x 不能是负数", "x can't be negative").into());
            }
            Request::ScrollCollect(protocol::ScrollCollect {
                down: scroll.down,
                max_scrolls: scroll.max,
                until: a.s_or("until", "")?,
                filter: a.s_or("filter", "")?,
                limit,
                x,
            })
        }
        "iphone_tap" => Request::Tap { x: a.f("x")?, y: a.f("y")?, count: a.count("count")? },
        "iphone_tap_element" => {
            let method = match a.s_or("method", "auto")?.as_str() {
                "auto" => protocol::TapMethod::Auto,
                "hid" => protocol::TapMethod::Hid,
                "ax" => protocol::TapMethod::Ax,
                other => {
                    return Err(ictl_l10n::trf!(
                        "参数 method 只能是 auto / hid / ax，不支持 {other:?}",
                        "parameter method must be auto / hid / ax, got {other:?}"
                    ));
                }
            };
            Request::TapElement {
                text: a.s("text")?,
                index: a.u_or("index", 0)?,
                max_age_ms: 0,
                scroll: scroll_search(&a)?,
                selector: element_selector(&a)?,
                method,
            }
        }
        "iphone_long_press" => Request::LongPress { x: a.f("x")?, y: a.f("y")?, seconds: a.f_or("seconds", 1.0)? },
        "iphone_swipe" => Request::Swipe {
            from: (a.f("from_x")?, a.f("from_y")?),
            to: (a.f("to_x")?, a.f("to_y")?),
            seconds: a.f_or("seconds", 0.3)?,
            hold: a.f_or("hold", 0.0)?,
        },
        "iphone_pinch" => {
            let x = a.f("x")?;
            let y = a.f("y")?;
            let scale = a.f_or("scale", 1.0)?;
            let rotation_deg = a.f_or("rotation_deg", 0.0)?;
            let secs = a.f_or("seconds", protocol::PINCH_DEFAULT_DURATION_MS as f64 / 1000.0)?;
            if !secs.is_finite() || secs < 0.0 {
                return Err(
                    ictl_l10n::tr!("seconds 要是有效的非负数", "seconds must be a valid non-negative number").into()
                );
            }
            let duration_ms = (secs * 1000.0).round() as u64;
            protocol::validate_pinch_params(x, y, scale, rotation_deg, duration_ms).map_err(|e| e.to_string())?;
            Request::Pinch { x, y, scale, rotation_deg, duration_ms }
        }
        "iphone_type_text" => {
            let text = a.s("text")?;
            let submit = a.b_or("submit", false)?;
            if a.b_or("replace", false)? {
                Request::ReplaceText { text, submit }
            } else {
                Request::TypeText { text, submit }
            }
        }
        "iphone_fill_secret" => {
            let handle = a.s("handle")?;
            protocol::validate_secret_handle(&handle).map_err(|e| e.to_string())?;
            let submit = a.b_or("submit", false)?;
            Request::FillSecret { handle, submit }
        }
        "iphone_press_button" => Request::PressButton { button: a.s("button")? },
        "iphone_list_apps" => Request::ListApps { include_system: a.b_or("include_system", false)? },
        "iphone_launch_app" => Request::LaunchApp { app: a.s("app")? },
        "iphone_terminate_app" => Request::TerminateApp { app: a.s("app")? },
        "iphone_open_url" => Request::OpenUrl { url: a.s("url")? },
        "iphone_annotate" => {
            let raw_kind = a.s("kind")?;
            let Some(kind) = protocol::AnnotationKind::parse(&raw_kind) else {
                return Err(ictl_l10n::trf!(
                    "参数 kind 只能是 box / point / arrow / clear，不支持 {raw_kind:?}",
                    "parameter kind must be box / point / arrow / clear, got {raw_kind:?}"
                ));
            };
            let label = match a.get("label") {
                None => None,
                Some(_) => Some(a.s("label")?),
            };
            let spec = protocol::AnnotationSpec {
                kind,
                x: a.opt_f("x")?,
                y: a.opt_f("y")?,
                width: a.opt_f("width")?,
                height: a.opt_f("height")?,
                x2: a.opt_f("x2")?,
                y2: a.opt_f("y2")?,
                label,
                ttl_ms: a.opt_u64("ttl_ms")?,
            };
            spec.validate().map_err(|e| e.to_string())?;
            Request::Annotate(spec)
        }
        "iphone_list_devices" => Request::ListDevices { links: a.b_or("links", false)? },
        "iphone_select_device" => Request::SelectDevice { device: a.s("device")?, source: Some("mcp".into()) },
        "iphone_app_logs" => {
            let after_seq = a.opt_u64("after_seq")?;
            let default_since = if after_seq.is_some() { 0 } else { 60 };
            let since_secs =
                if a.get("since").is_none() { default_since as u64 } else { a.u_or("since", default_since)? as u64 };
            Request::AppLogs {
                process: a.s_or("process", "")?,
                grep: a.s_or("grep", "")?,
                since_secs,
                limit: a.u_or("limit", 100)?,
                errors_only: a.b_or("errors_only", false)?,
                after_seq,
            }
        }
        "iphone_crash_reports" => Request::CrashReports { filter: a.s_or("filter", "")?, name: a.s_or("name", "")? },
        "iphone_install_app" => Request::InstallApp { path: a.s("path")? },
        "iphone_uninstall_app" => Request::UninstallApp { app: a.s("app")? },
        "iphone_pull" => Request::AfcPull {
            remote_path: a.s("remote_path")?,
            local_rel_path: match a.get("local_path") {
                None => None,
                Some(_) => Some(a.s("local_path")?),
            },
        },
        "iphone_push" => Request::AfcPush { local_rel_path: a.s("local_path")?, remote_path: a.s("remote_path")? },
        "iphone_web_targets" => Request::WebTargets,
        "iphone_web_eval" => {
            let secs = a.f_or("timeout", 10.0)?;
            if !(0.0..=60.0).contains(&secs) {
                return Err(
                    ictl_l10n::tr!("timeout 要在 0 到 60 秒之间", "timeout must be between 0 and 60 seconds").into()
                );
            }
            Request::WebEval {
                target: a.s_or("target", "")?,
                expression: a.s("expression")?,
                timeout_ms: (secs * 1000.0) as u64,
            }
        }
        "iphone_wait_for" => {
            let secs = a.f_or("timeout", 5.0)?;
            if !(0.0..=30.0).contains(&secs) {
                return Err(
                    ictl_l10n::tr!("timeout 要在 0 到 30 秒之间", "timeout must be between 0 and 30 seconds").into()
                );
            }
            let text = a.s("text")?;
            let selector = element_selector(&a)?;
            let timeout_ms = (secs * 1000.0) as u64;
            match a.s_or("state", "appeared")?.as_str() {
                "appeared" => Request::WaitFor { text, timeout_ms, selector },
                "disappeared" => Request::WaitForDisappearance { text, timeout_ms, selector },
                _ => {
                    return Err(ictl_l10n::tr!(
                        "state 只能是 appeared 或 disappeared",
                        "state must be appeared or disappeared"
                    )
                    .into());
                }
            }
        }
        "iphone_wait_auth" => {
            let reason = a.s("reason")?;
            let secs = a.f_or("timeout", (ictl_protocol::DEFAULT_WAIT_AUTH_TIMEOUT_MS / 1000) as f64)?;
            let min_secs = (ictl_protocol::MIN_WAIT_AUTH_TIMEOUT_MS / 1000) as f64;
            let max_secs = (ictl_protocol::MAX_WAIT_AUTH_TIMEOUT_MS / 1000) as f64;
            if !(min_secs..=max_secs).contains(&secs) {
                return Err(ictl_l10n::trf!(
                    "timeout 要在 {} 到 {} 秒之间",
                    "timeout must be between {} and {} seconds",
                    min_secs as u64,
                    max_secs as u64
                ));
            }
            let expect_text = match a.0.get("expect_text") {
                None => None,
                Some(Value::String(s)) => {
                    if s.trim().is_empty() {
                        return Err(ictl_l10n::tr!("expect_text 不能为空", "expect_text can't be empty").into());
                    }
                    Some(s.clone())
                }
                Some(_) => {
                    return Err(
                        ictl_l10n::tr!("参数 expect_text 要是文字", "parameter expect_text must be text").into()
                    );
                }
            };
            let req = Request::WaitAuth { reason, timeout_ms: (secs * 1000.0).round() as u64, expect_text };
            req.check_required_text()?;
            req
        }
        other => return Err(ictl_l10n::trf!("未知工具 {other}", "unknown tool {other}")),
    })
}

/// 操作后顺带返回什么
#[derive(Debug, Clone, PartialEq)]
pub enum Then {
    None,
    Elements(String),
    Screenshot(Option<(f64, f64, f64, f64)>),
}

/// then 带的选项：返回什么 + 最多等多久让界面稳定
#[derive(Debug, Clone, PartialEq)]
pub struct ThenOpts {
    pub then: Then,
    pub settle_ms: u64,
}

pub fn parse_then(args: &Map<String, Value>) -> Result<ThenOpts, String> {
    let a = Args(args);
    let then = match a.s_or("then", "none")?.as_str() {
        "none" | "" => Then::None,
        "elements" => Then::Elements(a.s_or("then_filter", "")?),
        "screenshot" => {
            let region =
                match a.get("then_region") {
                    None => None,
                    Some(v) => {
                        // every slot must be a number: dropping a non-number would shift the rest into valid slots
                        let xs: Option<Vec<f64>> = v.as_array().and_then(|arr| arr.iter().map(number).collect());
                        match xs.as_deref() {
                            Some([x, y, w, h]) if *w > 0.0 && *h > 0.0 => Some((*x, *y, *w, *h)),
                            _ => return Err(ictl_l10n::tr!(
                                "then_region 要是 [x, y, width, height] 四个数,宽高大于 0",
                                "then_region must be four numbers [x, y, width, height], with width and height above 0"
                            )
                            .into()),
                        }
                    }
                };
            Then::Screenshot(region)
        }
        other => {
            return Err(ictl_l10n::trf!(
                "then 只能是 none / elements / screenshot,不是 {other}",
                "then must be none / elements / screenshot, not {other}"
            ));
        }
    };
    let secs = a.f_or("then_settle", THEN_SETTLE_MS as f64 / 1000.0)?;
    if !(0.0..=10.0).contains(&secs) {
        return Err(
            ictl_l10n::tr!("then_settle 要在 0 到 10 秒之间", "then_settle must be between 0 and 10 seconds").into()
        );
    }
    Ok(ThenOpts { then, settle_ms: (secs * 1000.0) as u64 })
}

/// Post-action screen assertions (`expect_text` / `expect_disappeared` + shared `expect_timeout`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectOpts {
    pub expect_text: Option<String>,
    pub expect_disappeared: Option<String>,
    pub timeout_ms: u64,
}

impl Default for ExpectOpts {
    fn default() -> Self {
        Self { expect_text: None, expect_disappeared: None, timeout_ms: EXPECT_TIMEOUT_MS }
    }
}

impl ExpectOpts {
    pub fn is_empty(&self) -> bool {
        self.expect_text.is_none() && self.expect_disappeared.is_none()
    }
}

/// Validates and parses the optional `expect_screen_gen` optimistic concurrency guard (>= 1).
pub fn parse_expect_screen_gen(args: &Map<String, Value>) -> Result<Option<u64>, String> {
    let Some(v) = args.get("expect_screen_gen") else {
        return Ok(None);
    };
    let parsed = match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    match parsed {
        Some(n) if n >= 1 => Ok(Some(n)),
        _ => Err(ictl_l10n::tr!(
            "expect_screen_gen 要是大于等于 1 的正整数",
            "expect_screen_gen must be a positive integer (>= 1)"
        )
        .into()),
    }
}

fn opt_nonblank_str(args: &Map<String, Value>, k: &str) -> Result<Option<String>, String> {
    match args.get(k) {
        None => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.to_owned())),
        Some(Value::String(_)) => Err(ictl_l10n::trf!("{k} 不能为空", "{k} must be non-empty")),
        Some(_) => Err(ictl_l10n::trf!("参数 {k} 要是文字", "parameter {k} must be text")),
    }
}

/// Validates and parses post-action `expect_text`, `expect_disappeared`, and `expect_timeout` arguments.
pub fn parse_expect(args: &Map<String, Value>) -> Result<ExpectOpts, String> {
    let expect_text = opt_nonblank_str(args, "expect_text")?;
    let expect_disappeared = opt_nonblank_str(args, "expect_disappeared")?;
    let secs = match args.get("expect_timeout") {
        None => EXPECT_TIMEOUT_MS as f64 / 1000.0,
        Some(v) => number(v).ok_or_else(|| {
            ictl_l10n::tr!("参数 expect_timeout 要是数字", "parameter expect_timeout must be a number").to_owned()
        })?,
    };
    if !(0.0..=30.0).contains(&secs) {
        return Err(ictl_l10n::tr!(
            "expect_timeout 要在 0 到 30 秒之间",
            "expect_timeout must be between 0 and 30 seconds"
        )
        .into());
    }
    Ok(ExpectOpts { expect_text, expect_disappeared, timeout_ms: (secs * 1000.0).round() as u64 })
}

/// Each tool's argument names: the properties of its input schema, the developer tools' and
/// [`task::CONFIRM_TOOL`]'s included
pub(crate) static ARG_NAMES: std::sync::LazyLock<std::collections::HashMap<String, Vec<String>>> =
    std::sync::LazyLock::new(|| {
        tools_with(true)
            .into_iter()
            .chain([confirm_tool()])
            .map(|t| {
                let names = t
                    .input_schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .map(|p| p.keys().cloned().collect())
                    .unwrap_or_default();
                (t.name.to_string(), names)
            })
            .collect()
    });

/// Refuses an argument `tool` doesn't take, before anything is done. Unknown arguments used to be dropped: a call
/// with a misspelt name, or with one this version doesn't have yet, ran with the default instead and reported success
/// (`iphone_wait_for` with `state: "disappeared"` answered “appeared” at once, #158). `extra`: names taken besides the
/// schema's (a batch step's `tool`); `then` and the like are only taken where the schema lists them, so not in a
/// batch's steps (the batch's own then applies). A tool this server doesn't know is left to the call to refuse
pub fn check_args(tool: &str, args: &Map<String, Value>, extra: &[&str], then: bool) -> Result<(), String> {
    let Some(names) = ARG_NAMES.get(tool) else { return Ok(()) };
    let then_names = [
        "then",
        "then_filter",
        "then_region",
        "then_settle",
        "expect_screen_gen",
        "expect_text",
        "expect_disappeared",
        "expect_timeout",
    ];
    let takes = |k: &str| (names.iter().any(|n| n == k) && (then || !then_names.contains(&k))) || extra.contains(&k);
    let mut unknown: Vec<&str> = args.keys().map(String::as_str).filter(|k| !takes(k)).collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable();
    let mut known: Vec<&str> =
        names.iter().map(String::as_str).filter(|k| takes(k)).chain(extra.iter().copied()).collect();
    known.sort_unstable();
    known.dedup();
    let sep = ictl_l10n::tr!("、", ", ");
    let known = if known.is_empty() { ictl_l10n::tr!("(无)", "(none)").to_owned() } else { known.join(sep) };
    Err(ictl_l10n::trf!(
        "{tool} 没有参数 {},什么都没做;它的参数:{known}",
        "{tool} has no argument {}, nothing was done; its arguments: {known}",
        unknown.join(sep)
    ))
}
