use std::collections::{BTreeMap, HashSet};

use super::*;

/// Expected element presence state for `assert` and `when` batch steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElementState {
    Present,
    Absent,
}

impl ElementState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Absent => "absent",
        }
    }
}

/// Element attribute extracted by a `read_field` batch step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFieldKind {
    ValueOrLabel,
    Value,
    Label,
    Id,
    Kind,
    X,
    Y,
    Width,
    Height,
    CenterX,
    CenterY,
}

impl ReadFieldKind {
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "value_or_label" => Self::ValueOrLabel,
            "value" => Self::Value,
            "label" => Self::Label,
            "id" => Self::Id,
            "kind" => Self::Kind,
            "x" => Self::X,
            "y" => Self::Y,
            "width" => Self::Width,
            "height" => Self::Height,
            "center_x" => Self::CenterX,
            "center_y" => Self::CenterY,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ValueOrLabel => "value_or_label",
            Self::Value => "value",
            Self::Label => "label",
            Self::Id => "id",
            Self::Kind => "kind",
            Self::X => "x",
            Self::Y => "y",
            Self::Width => "width",
            Self::Height => "height",
            Self::CenterX => "center_x",
            Self::CenterY => "center_y",
        }
    }
}

/// Parsed element selector shared by `assert`, `when`, and `read_field`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectorSpec {
    pub text: String,
    pub index: usize,
    pub selector: protocol::ElementSelector,
}

impl SelectorSpec {
    pub fn to_query_request(&self, max_age_ms: u64) -> Request {
        Request::QueryElement {
            text: self.text.clone(),
            index: self.index,
            max_age_ms,
            selector: self.selector.clone(),
        }
    }
}

/// Parsed `assert` step: either resolved statically at preflight or deferred for runtime `{{var}}` interpolation.
#[derive(Debug, Clone, PartialEq)]
pub enum AssertStep {
    Static { selector: SelectorSpec, state: ElementState, timeout_ms: u64 },
    Template(Map<String, Value>),
}

/// Parsed `when` condition: either resolved statically at preflight or deferred for runtime `{{var}}` interpolation.
#[derive(Debug, Clone, PartialEq)]
pub enum WhenCondition {
    Static { selector: SelectorSpec, state: ElementState },
    Template(Map<String, Value>),
}

/// Parsed `read_field` step.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadFieldStep {
    pub selector: ReadFieldSelector,
    pub into: String,
    pub field: ReadFieldKind,
    pub required: bool,
    pub default: String,
    pub default_templated: bool,
}

/// Selector part of [`ReadFieldStep`], static or deferred for runtime `{{var}}` interpolation.
#[derive(Debug, Clone, PartialEq)]
pub enum ReadFieldSelector {
    Static(SelectorSpec),
    Template(Map<String, Value>),
}

/// 批量里的一步（有界无环树）
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Request {
        tool: String,
        req: Request,
    },
    /// Standard batch action whose arguments contain `{{var}}` placeholders, interpolated and re-validated at runtime.
    TemplatedRequest {
        tool: String,
        args: Map<String, Value>,
        reuse: bool,
    },
    Wait(std::time::Duration),
    TemplatedWait {
        args: Map<String, Value>,
    },
    Assert(AssertStep),
    When {
        condition: WhenCondition,
        then_steps: Vec<Step>,
        else_steps: Vec<Step>,
    },
    ReadField(ReadFieldStep),
}

impl Step {
    /// Total expanded node count of this step (including `when` itself and all nested branch nodes).
    pub fn node_count(&self) -> usize {
        match self {
            Self::When { then_steps, else_steps, .. } => 1 + count_steps(then_steps) + count_steps(else_steps),
            _ => 1,
        }
    }
}

/// Total expanded node count across a slice of batch steps.
pub fn count_steps(steps: &[Step]) -> usize {
    steps.iter().map(Step::node_count).sum()
}

/// Step paired with its stable 1-based pre-order expanded node ID (`1..=total_steps`).
#[derive(Debug, Clone)]
pub(crate) struct IndexedStep {
    pub(crate) id: usize,
    pub(crate) kind: IndexedStepKind,
}

#[derive(Debug, Clone)]
pub(crate) enum IndexedStepKind {
    Request { tool: String, req: Request },
    TemplatedRequest { tool: String, args: Map<String, Value>, reuse: bool },
    Wait(std::time::Duration),
    TemplatedWait { args: Map<String, Value> },
    Assert(AssertStep),
    When { condition: WhenCondition, then_steps: Vec<IndexedStep>, else_steps: Vec<IndexedStep> },
    ReadField(ReadFieldStep),
}

impl IndexedStep {
    pub(crate) fn node_count(&self) -> usize {
        match &self.kind {
            IndexedStepKind::When { then_steps, else_steps, .. } => {
                1 + then_steps.iter().map(Self::node_count).sum::<usize>()
                    + else_steps.iter().map(Self::node_count).sum::<usize>()
            }
            _ => 1,
        }
    }
}

pub(crate) fn index_steps(steps: Vec<Step>) -> Vec<IndexedStep> {
    fn go(steps: Vec<Step>, next_id: &mut usize) -> Vec<IndexedStep> {
        steps
            .into_iter()
            .map(|step| {
                let id = *next_id;
                *next_id += 1;
                let kind = match step {
                    Step::Request { tool, req } => IndexedStepKind::Request { tool, req },
                    Step::TemplatedRequest { tool, args, reuse } => {
                        IndexedStepKind::TemplatedRequest { tool, args, reuse }
                    }
                    Step::Wait(d) => IndexedStepKind::Wait(d),
                    Step::TemplatedWait { args } => IndexedStepKind::TemplatedWait { args },
                    Step::Assert(a) => IndexedStepKind::Assert(a),
                    Step::When { condition, then_steps, else_steps } => IndexedStepKind::When {
                        condition,
                        then_steps: go(then_steps, next_id),
                        else_steps: go(else_steps, next_id),
                    },
                    Step::ReadField(rf) => IndexedStepKind::ReadField(rf),
                };
                IndexedStep { id, kind }
            })
            .collect()
    }
    let mut next_id = 1;
    go(steps, &mut next_id)
}

/// Validates a `read_field` variable identifier against `^[A-Za-z_][A-Za-z0-9_]{0,31}$`.
pub fn is_valid_var_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..].iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplatePart {
    Literal(String),
    Var(String),
}

/// Parses `{{var}}` placeholders in a template string, rejecting unclosed `{{`, nested `{{`,
/// empty names `{{}}`, and invalid identifiers.
fn parse_template(raw: &str) -> Result<Vec<TemplatePart>, String> {
    let mut parts = Vec::new();
    let mut rest = raw;
    while let Some(open) = rest.find("{{") {
        if open > 0 {
            parts.push(TemplatePart::Literal(rest[..open].to_owned()));
        }
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            return Err(ictl_l10n::tr!("模板占位符缺少闭合的 }}", "unclosed template placeholder '{{'").into());
        };
        let name = &after_open[..close];
        if name.contains("{{") {
            return Err(ictl_l10n::tr!("模板占位符不能嵌套 {{", "nested '{{' inside template placeholder").into());
        }
        if name.is_empty() {
            return Err(ictl_l10n::tr!("模板变量名不能为空 ({{}})", "empty template variable name '{{}}'").into());
        }
        if !is_valid_var_name(name) {
            return Err(ictl_l10n::trf!(
                "模板变量名 \"{name}\" 非法(须匹配 ^[A-Za-z_][A-Za-z0-9_]{{0,31}}$)",
                "invalid template variable name \"{name}\" (must match ^[A-Za-z_][A-Za-z0-9_]{{0,31}}$)"
            ));
        }
        parts.push(TemplatePart::Var(name.to_owned()));
        rest = &after_open[close + 2..];
    }
    if !rest.is_empty() {
        parts.push(TemplatePart::Literal(rest.to_owned()));
    }
    Ok(parts)
}

fn single_var_name(parts: &[TemplatePart]) -> Option<&str> {
    match parts {
        [TemplatePart::Var(name)] => Some(name.as_str()),
        _ => None,
    }
}

fn has_template_vars(parts: &[TemplatePart]) -> bool {
    parts.iter().any(|p| matches!(p, TemplatePart::Var(_)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgSlot {
    Text,
    Float,
    Uint,
    /// Control / enum / boolean / identifier slots where `{{var}}` interpolation is not permitted.
    StaticOnly,
}

fn arg_slot(tool: &str, key: &str) -> ArgSlot {
    match (tool, key) {
        ("iphone_tap", "x" | "y")
        | ("iphone_long_press", "x" | "y" | "seconds")
        | ("iphone_swipe", "from_x" | "from_y" | "to_x" | "to_y" | "seconds" | "hold")
        | ("iphone_pinch", "x" | "y" | "scale" | "rotation_deg" | "seconds")
        | ("iphone_annotate", "x" | "y" | "width" | "height" | "x2" | "y2")
        | ("iphone_wait_for", "timeout")
        | ("wait", "seconds")
        | ("assert", "timeout") => ArgSlot::Float,

        ("iphone_tap", "count")
        | ("iphone_tap_element", "index" | "max_scrolls")
        | ("iphone_annotate", "ttl_ms")
        | ("assert" | "when" | "read_field", "index") => ArgSlot::Uint,

        ("iphone_annotate", "kind")
        | ("iphone_fill_secret", "handle")
        | (
            _,
            "tool" | "into" | "then_steps" | "else_steps" | "state" | "field" | "match" | "scroll" | "method"
            | "submit" | "replace" | "secret" | "required",
        ) => ArgSlot::StaticOnly,

        _ => ArgSlot::Text,
    }
}

fn synthetic_numeric_value(tool: &str, key: &str, obj: &Map<String, Value>) -> Value {
    match (tool, key) {
        ("iphone_tap", "count") | ("iphone_tap_element", "max_scrolls") => json!(1),
        ("iphone_annotate", "ttl_ms") => json!(4000),
        ("iphone_annotate", "width" | "height") => json!(40.0),
        (_, "index") => json!(0),
        ("iphone_swipe", "hold") => json!(0.0),
        ("iphone_pinch", "scale") => json!(2.0),
        ("iphone_pinch", "rotation_deg") => json!(45.0),
        ("iphone_pinch", "seconds") => json!(0.35),
        ("assert", "timeout") => {
            let static_nonzero_index = obj.get("index").and_then(number).is_some_and(|v| v > 0.0);
            if static_nonzero_index { json!(0.0) } else { json!(1.0) }
        }
        (_, "seconds" | "timeout") => json!(1.0),
        _ => json!(100.0),
    }
}

const ASSERT_ALLOWED_KEYS: [&str; 10] =
    ["tool", "text", "kind", "id", "match", "within", "within_kind", "index", "state", "timeout"];
const WHEN_ALLOWED_KEYS: [&str; 11] =
    ["tool", "text", "kind", "id", "match", "within", "within_kind", "index", "state", "then_steps", "else_steps"];
const READ_FIELD_ALLOWED_KEYS: [&str; 12] =
    ["tool", "text", "kind", "id", "match", "within", "within_kind", "index", "into", "field", "required", "default"];

fn check_primitive_keys(tool: &str, obj: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    let mut unknown: Vec<&str> = obj.keys().map(String::as_str).filter(|k| !allowed.contains(k)).collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable();
    let sep = ictl_l10n::tr!("、", ", ");
    Err(ictl_l10n::trf!(
        "{tool} 没有参数 {},它的参数:{}",
        "{tool} has no argument {}; its arguments: {}",
        unknown.join(sep),
        allowed.join(sep)
    ))
}

fn parse_element_state(a: &Args) -> Result<ElementState, String> {
    match a.s_or("state", "present")?.as_str() {
        "present" => Ok(ElementState::Present),
        "absent" => Ok(ElementState::Absent),
        _ => {
            Err(ictl_l10n::tr!("参数 state 只能是 present 或 absent", "parameter state must be present or absent")
                .into())
        }
    }
}

fn parse_selector_spec(obj: &Map<String, Value>) -> Result<SelectorSpec, String> {
    let a = Args(obj);
    let text = a.s_or("text", "")?;
    let index = a.u_or("index", 0)?;
    let selector = element_selector(&a)?;
    if text.trim().is_empty() && !selector.has_structure() {
        return Err(ictl_l10n::tr!(
            "text 不能为空(或指定 kind / id)",
            "text can't be empty (unless kind or id is given)"
        )
        .into());
    }
    Ok(SelectorSpec { text, index, selector })
}

fn parse_assert_static(obj: &Map<String, Value>) -> Result<(SelectorSpec, ElementState, u64), String> {
    let selector = parse_selector_spec(obj)?;
    let a = Args(obj);
    let state = parse_element_state(&a)?;
    let secs = a.f_or("timeout", 0.0)?;
    if !(0.0..=10.0).contains(&secs) {
        return Err(ictl_l10n::tr!(
            "assert 的 timeout 要在 0 到 10 秒之间",
            "assert timeout must be between 0 and 10 seconds"
        )
        .into());
    }
    let timeout_ms = (secs * 1000.0).round() as u64;
    if timeout_ms > 0 && selector.index > 0 {
        return Err(ictl_l10n::tr!(
            "assert 的 index > 0 仅支持即时断言(timeout = 0)",
            "assert with index > 0 only supports instant checks (timeout = 0)"
        )
        .into());
    }
    Ok((selector, state, timeout_ms))
}

fn parse_when_condition_static(obj: &Map<String, Value>) -> Result<(SelectorSpec, ElementState), String> {
    let selector = parse_selector_spec(obj)?;
    let state = parse_element_state(&Args(obj))?;
    Ok((selector, state))
}

fn parse_wait_static(obj: &Map<String, Value>) -> Result<std::time::Duration, String> {
    let secs = Args(obj).f("seconds")?;
    if !(0.0..=5.0).contains(&secs) {
        return Err(ictl_l10n::tr!("wait 的 seconds 要在 0 到 5 之间", "wait's seconds must be between 0 and 5").into());
    }
    Ok(std::time::Duration::from_secs_f64(secs))
}

fn build_request_step(tool: &str, obj: &Map<String, Value>, reuse: bool) -> Result<Request, String> {
    check_args(tool, obj, &["tool"], false)?;
    let req = match to_request(tool, obj)? {
        Request::TapElement { text, index, scroll, selector, method, .. } if reuse && !selector.has_scope() => {
            Request::TapElement { text, index, max_age_ms: BATCH_REUSE_MS, scroll, selector, method }
        }
        other => other,
    };
    req.check_required_text()?;
    Ok(req)
}

/// Scans `obj` (skipping `skip_keys`) for `{{var}}` placeholders, validates template syntax, slot rules, and lexical
/// declarations against `declared`, and returns `(has_templates, synthesized_map)`.
fn scan_and_synthesize(
    tool: &str,
    obj: &Map<String, Value>,
    skip_keys: &[&str],
    declared: &HashSet<String>,
) -> Result<(bool, Map<String, Value>), String> {
    let mut has_any = false;
    let mut synth = Map::with_capacity(obj.len());
    for (k, v) in obj {
        if skip_keys.contains(&k.as_str()) {
            continue;
        }
        let Some(raw) = v.as_str() else {
            synth.insert(k.clone(), v.clone());
            continue;
        };
        if !raw.contains("{{") {
            synth.insert(k.clone(), v.clone());
            continue;
        }
        let parts = parse_template(raw)?;
        if !has_template_vars(&parts) {
            synth.insert(k.clone(), v.clone());
            continue;
        }
        let slot = arg_slot(tool, k);
        match slot {
            ArgSlot::StaticOnly => {
                return Err(ictl_l10n::trf!(
                    "参数 {k} 不支持 {{{{var}}}} 模板插值",
                    "parameter {k} does not support {{{{var}}}} interpolation"
                ));
            }
            ArgSlot::Float | ArgSlot::Uint => {
                let Some(var) = single_var_name(&parts) else {
                    return Err(ictl_l10n::trf!(
                        "数值参数 {k} 只允许精确单占位符 \"{{{{var}}}}\",不能拼接其他字符",
                        "numeric parameter {k} only allows an exact single placeholder \"{{{{var}}}}\" with no prefix or suffix"
                    ));
                };
                if !declared.contains(var) {
                    return Err(ictl_l10n::trf!(
                        "引用了尚未由前面 read_field 声明的变量 \"{}\"",
                        "references variable \"{}\" not declared by an earlier read_field",
                        var
                    ));
                }
                has_any = true;
                synth.insert(k.clone(), synthetic_numeric_value(tool, k, obj));
            }
            ArgSlot::Text => {
                let mut rendered = String::new();
                for part in &parts {
                    match part {
                        TemplatePart::Literal(s) => rendered.push_str(s),
                        TemplatePart::Var(var) => {
                            if !declared.contains(var) {
                                return Err(ictl_l10n::trf!(
                                    "引用了尚未由前面 read_field 声明的变量 \"{}\"",
                                    "references variable \"{}\" not declared by an earlier read_field",
                                    var
                                ));
                            }
                            rendered.push_str("__var__");
                        }
                    }
                }
                has_any = true;
                synth.insert(k.clone(), Value::String(rendered));
            }
        }
    }
    Ok((has_any, synth))
}

struct PreflightCtx {
    reuse: bool,
    total_nodes: usize,
    all_vars: HashSet<String>,
}

fn parse_step_list(
    raw_steps: &[Value],
    depth: usize,
    declared: &mut HashSet<String>,
    ctx: &mut PreflightCtx,
) -> Result<Vec<Step>, String> {
    if depth > BATCH_MAX_DEPTH {
        return Err(ictl_l10n::trf!(
            "when 嵌套深度超过上限({BATCH_MAX_DEPTH} 层)",
            "when nesting depth exceeds limit ({BATCH_MAX_DEPTH})"
        ));
    }
    let mut out = Vec::with_capacity(raw_steps.len());
    for raw in raw_steps {
        ctx.total_nodes += 1;
        let n = ctx.total_nodes;
        if n > BATCH_MAX_STEPS {
            return Err(ictl_l10n::trf!(
                "展开后的总步数超过上限(最多 {BATCH_MAX_STEPS} 步)",
                "expanded step count exceeds limit (max {BATCH_MAX_STEPS} steps)"
            ));
        }
        let obj = raw.as_object().ok_or_else(|| ictl_l10n::trf!("第 {n} 步不是对象", "step {n} is not an object"))?;
        let tool = obj
            .get("tool")
            .and_then(Value::as_str)
            .ok_or_else(|| ictl_l10n::trf!("第 {n} 步缺少 tool", "step {n} has no tool"))?;
        if !BATCH_TOOLS.contains(&tool) {
            return Err(ictl_l10n::trf!(
                "第 {n} 步:批量里不能用 {tool},可用:{}",
                "step {n}: {tool} can't be used in a batch; allowed: {}",
                BATCH_TOOLS.join(ictl_l10n::tr!("、", ", "))
            ));
        }
        let step = match tool {
            "wait" => {
                if let Some(k) = obj.keys().find(|k| !matches!(k.as_str(), "tool" | "seconds")) {
                    return Err(ictl_l10n::trf!(
                        "第 {n} 步:wait 没有参数 {k},它的参数:tool、seconds",
                        "step {n}: wait has no argument {k}; its arguments: tool, seconds"
                    ));
                }
                let (has_tpl, synth) = scan_and_synthesize("wait", obj, &["tool"], declared)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步:{e}", "step {n}: {e}"))?;
                let dur = parse_wait_static(&synth).map_err(|e| ictl_l10n::trf!("第 {n} 步:{e}", "step {n}: {e}"))?;
                if has_tpl { Step::TemplatedWait { args: obj.clone() } } else { Step::Wait(dur) }
            }
            "assert" => {
                check_primitive_keys("assert", obj, &ASSERT_ALLOWED_KEYS)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步:{e}", "step {n}: {e}"))?;
                let (has_tpl, synth) = scan_and_synthesize("assert", obj, &["tool"], declared)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步(assert):{e}", "step {n} (assert): {e}"))?;
                let (selector, state, timeout_ms) = parse_assert_static(&synth)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步(assert):{e}", "step {n} (assert): {e}"))?;
                if has_tpl {
                    Step::Assert(AssertStep::Template(obj.clone()))
                } else {
                    Step::Assert(AssertStep::Static { selector, state, timeout_ms })
                }
            }
            "when" => {
                check_primitive_keys("when", obj, &WHEN_ALLOWED_KEYS)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步:{e}", "step {n}: {e}"))?;
                let (has_tpl, synth) =
                    scan_and_synthesize("when", obj, &["tool", "then_steps", "else_steps"], declared)
                        .map_err(|e| ictl_l10n::trf!("第 {n} 步(when):{e}", "step {n} (when): {e}"))?;
                let (selector, state) = parse_when_condition_static(&synth)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步(when):{e}", "step {n} (when): {e}"))?;
                let then_arr =
                    obj.get("then_steps").and_then(Value::as_array).filter(|a| !a.is_empty()).ok_or_else(|| {
                        ictl_l10n::trf!(
                            "第 {n} 步(when):缺少非空数组参数 then_steps",
                            "step {n} (when): missing non-empty array parameter then_steps"
                        )
                    })?;
                let else_arr = match obj.get("else_steps") {
                    None => None,
                    Some(v) => match v.as_array().filter(|a| !a.is_empty()) {
                        Some(a) => Some(a),
                        None => {
                            return Err(ictl_l10n::trf!(
                                "第 {n} 步(when):else_steps 若提供必须是非空数组",
                                "step {n} (when): else_steps must be a non-empty array when provided"
                            ));
                        }
                    },
                };
                let mut then_declared = declared.clone();
                let then_steps = parse_step_list(then_arr, depth + 1, &mut then_declared, ctx)?;
                let mut else_declared = declared.clone();
                let else_steps = match else_arr {
                    Some(arr) => parse_step_list(arr, depth + 1, &mut else_declared, ctx)?,
                    None => Vec::new(),
                };
                // Variables declared inside either branch are lexically visible to later sibling steps;
                // if the declaring branch isn't taken at runtime, interpolation fails closed with `unbound_var`.
                declared.extend(then_declared);
                declared.extend(else_declared);
                let condition = if has_tpl {
                    let mut cond_map = obj.clone();
                    cond_map.remove("then_steps");
                    cond_map.remove("else_steps");
                    WhenCondition::Template(cond_map)
                } else {
                    WhenCondition::Static { selector, state }
                };
                Step::When { condition, then_steps, else_steps }
            }
            "read_field" => {
                check_primitive_keys("read_field", obj, &READ_FIELD_ALLOWED_KEYS)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步:{e}", "step {n}: {e}"))?;
                let a = Args(obj);
                let into = a
                    .s("into")
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步(read_field):{e}", "step {n} (read_field): {e}"))?;
                if !is_valid_var_name(&into) {
                    return Err(ictl_l10n::trf!(
                        "第 {n} 步(read_field):变量名 \"{into}\" 非法(须匹配 ^[A-Za-z_][A-Za-z0-9_]{{0,31}}$)",
                        "step {n} (read_field): invalid variable name \"{into}\" (must match ^[A-Za-z_][A-Za-z0-9_]{{0,31}}$)"
                    ));
                }
                let field_str = a
                    .s_or("field", "value_or_label")
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步(read_field):{e}", "step {n} (read_field): {e}"))?;
                let field = ReadFieldKind::parse(&field_str).ok_or_else(|| {
                    ictl_l10n::trf!(
                        "第 {n} 步(read_field):未知 field \"{field_str}\"",
                        "step {n} (read_field): unknown field \"{field_str}\""
                    )
                })?;
                let required = a
                    .b_or("required", true)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步(read_field):{e}", "step {n} (read_field): {e}"))?;
                let default = a
                    .s_or("default", "")
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步(read_field):{e}", "step {n} (read_field): {e}"))?;
                let default_templated = if default.contains("{{") {
                    let parts = parse_template(&default)
                        .map_err(|e| ictl_l10n::trf!("第 {n} 步(read_field):{e}", "step {n} (read_field): {e}"))?;
                    for part in &parts {
                        if let TemplatePart::Var(var) = part
                            && !declared.contains(var)
                        {
                            return Err(ictl_l10n::trf!(
                                "第 {n} 步(read_field):default 引用了尚未声明的变量 \"{var}\"",
                                "step {n} (read_field): default references undeclared variable \"{var}\""
                            ));
                        }
                    }
                    has_template_vars(&parts)
                } else {
                    if default.chars().count() > BATCH_MAX_VAR_CHARS {
                        return Err(ictl_l10n::trf!(
                            "第 {n} 步(read_field):default 长度超过上限({BATCH_MAX_VAR_CHARS} 字符)",
                            "step {n} (read_field): default exceeds max length ({BATCH_MAX_VAR_CHARS} chars)"
                        ));
                    }
                    false
                };
                let (sel_tpl, sel_synth) =
                    scan_and_synthesize("read_field", obj, &["tool", "into", "field", "required", "default"], declared)
                        .map_err(|e| ictl_l10n::trf!("第 {n} 步(read_field):{e}", "step {n} (read_field): {e}"))?;
                let sel_spec = parse_selector_spec(&sel_synth)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步(read_field):{e}", "step {n} (read_field): {e}"))?;
                ctx.all_vars.insert(into.clone());
                if ctx.all_vars.len() > BATCH_MAX_VARS {
                    return Err(ictl_l10n::trf!(
                        "第 {n} 步(read_field):声明的变量总数超过上限(最多 {BATCH_MAX_VARS} 个)",
                        "step {n} (read_field): declared variable count exceeds limit (max {BATCH_MAX_VARS})"
                    ));
                }
                declared.insert(into.clone());
                let selector = if sel_tpl {
                    let mut sel_map = obj.clone();
                    for k in ["into", "field", "required", "default"] {
                        sel_map.remove(k);
                    }
                    ReadFieldSelector::Template(sel_map)
                } else {
                    ReadFieldSelector::Static(sel_spec)
                };
                Step::ReadField(ReadFieldStep { selector, into, field, required, default, default_templated })
            }
            _ => {
                // Standard tool step: check unknown args first (`#158`), then scan templates and validate statically.
                check_args(tool, obj, &["tool"], false)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步({tool}):{e}", "step {n} ({tool}): {e}"))?;
                let (has_tpl, synth) = scan_and_synthesize(tool, obj, &["tool"], declared)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步({tool}):{e}", "step {n} ({tool}): {e}"))?;
                let req = build_request_step(tool, &synth, ctx.reuse)
                    .map_err(|e| ictl_l10n::trf!("第 {n} 步({tool}):{e}", "step {n} ({tool}): {e}"))?;
                if has_tpl {
                    Step::TemplatedRequest { tool: tool.to_owned(), args: obj.clone(), reuse: ctx.reuse }
                } else {
                    Step::Request { tool: tool.to_owned(), req }
                }
            }
        };
        out.push(step);
    }
    Ok(out)
}

/// 检查并转换批量步骤（一步都不执行就先把参数、配额、深度与模板错误全挡掉）
pub fn batch_steps(args: &Map<String, Value>) -> Result<Vec<Step>, String> {
    let raw_steps = args
        .get("steps")
        .and_then(Value::as_array)
        .ok_or(ictl_l10n::tr!("缺少 steps(数组)", "missing steps (array)"))?;
    let reuse = Args(args).b_or("reuse_elements", false)?;
    let one_gesture = Args(args).b_or("one_gesture", false)?;
    let stop_on_app_change = Args(args).b_or("stop_on_app_change", false)?;
    if one_gesture && stop_on_app_change {
        return Err(ictl_l10n::tr!(
            "one_gesture 不能与 stop_on_app_change 同时使用(单手势连点中间不检查界面)",
            "one_gesture can't be combined with stop_on_app_change (a single gesture doesn't check the screen between taps)"
        )
        .into());
    }
    if raw_steps.is_empty() {
        return Err(ictl_l10n::trf!(
            "steps 要有 1 到 {BATCH_MAX_STEPS} 步",
            "steps must have 1 to {BATCH_MAX_STEPS} steps"
        ));
    }
    let mut ctx = PreflightCtx { reuse, total_nodes: 0, all_vars: HashSet::new() };
    let mut declared = HashSet::new();
    let steps = parse_step_list(raw_steps, 1, &mut declared, &mut ctx)?;
    if !one_gesture {
        return Ok(steps);
    }
    // 全是顶层静态纯坐标点击才能并成一个手势：不含 assert/when/read_field/wait 或 {{var}} 插值
    let points = steps
        .iter()
        .map(|s| match s {
            Step::Request { req: Request::Tap { x, y, count }, .. } => Some((*x, *y, *count)),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(ictl_l10n::tr!(
            "one_gesture 只能用于步骤全是顶层静态 iphone_tap(按坐标点,不含 assert/when/read_field 或 {{var}} 插值)的批量",
            "one_gesture only works when every step is a top-level static iphone_tap (by coordinates, without assert/when/read_field or {{var}} interpolation)"
        ))?;
    // 一个手势里每个点只点一下；要连点用 iphone_tap 的 count，不悄悄当成点一下
    if points.iter().any(|p| p.2 != 1) {
        return Err(ictl_l10n::tr!(
            "one_gesture 里的 iphone_tap 不能带 count;要在一个点连点,单独调用 iphone_tap 并给 count",
            "iphone_tap steps under one_gesture can't take count; to tap one point several times, call iphone_tap on its own with count"
        )
        .into());
    }
    let points = points.into_iter().map(|(x, y, _)| (x, y)).collect();
    Ok(vec![Step::Request { tool: "iphone_tap".into(), req: Request::TapSequence { points } }])
}

/// Runtime error while interpolating `{{var}}` placeholders or re-validating the resolved step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolveError {
    UnboundVar { var: String },
    InvalidVarValue { message: String },
}

impl ResolveError {
    pub(crate) fn stopped_reason(&self) -> &'static str {
        match self {
            Self::UnboundVar { .. } => "unbound_var",
            Self::InvalidVarValue { .. } => "invalid_var_value",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::UnboundVar { var } => ictl_l10n::trf!(
                "变量 \"{var}\" 未绑定(声明它的 read_field 分支未执行)",
                "variable \"{var}\" is unbound (its declaring read_field branch did not run)"
            ),
            Self::InvalidVarValue { message } => message.clone(),
        }
    }
}

/// Interpolates a single text template in one pass (never re-scanning substituted values for `{{...}}`).
pub(crate) fn interpolate_text(raw: &str, vars: &BTreeMap<String, String>) -> Result<String, ResolveError> {
    if !raw.contains("{{") {
        return Ok(raw.to_owned());
    }
    let parts = parse_template(raw).map_err(|message| ResolveError::InvalidVarValue { message })?;
    let mut out = String::new();
    for part in parts {
        match part {
            TemplatePart::Literal(s) => out.push_str(&s),
            TemplatePart::Var(var) => {
                let val = vars.get(&var).ok_or_else(|| ResolveError::UnboundVar { var: var.clone() })?;
                out.push_str(val);
            }
        }
    }
    Ok(out)
}

fn resolve_map(
    tool: &str,
    raw_args: &Map<String, Value>,
    vars: &BTreeMap<String, String>,
) -> Result<Map<String, Value>, ResolveError> {
    let mut resolved = Map::with_capacity(raw_args.len());
    for (k, v) in raw_args {
        let Some(raw) = v.as_str() else {
            resolved.insert(k.clone(), v.clone());
            continue;
        };
        if !raw.contains("{{") {
            resolved.insert(k.clone(), v.clone());
            continue;
        }
        let parts = parse_template(raw).map_err(|message| ResolveError::InvalidVarValue { message })?;
        if !has_template_vars(&parts) {
            resolved.insert(k.clone(), v.clone());
            continue;
        }
        match arg_slot(tool, k) {
            ArgSlot::StaticOnly => {
                return Err(ResolveError::InvalidVarValue {
                    message: ictl_l10n::trf!(
                        "参数 {k} 不支持模板插值",
                        "parameter {k} does not support template interpolation"
                    ),
                });
            }
            ArgSlot::Float => {
                let var = single_var_name(&parts).ok_or_else(|| ResolveError::InvalidVarValue {
                    message: ictl_l10n::trf!(
                        "数值参数 {k} 必须是单一占位符",
                        "numeric parameter {k} must be a single placeholder"
                    ),
                })?;
                let val = vars.get(var).ok_or_else(|| ResolveError::UnboundVar { var: var.to_owned() })?;
                let parsed = val.trim().parse::<f64>().ok().filter(|x| x.is_finite()).ok_or_else(|| {
                    ResolveError::InvalidVarValue {
                        message: ictl_l10n::trf!(
                            "变量 \"{var}\" 的值 \"{val}\" 不是有效有限数字(参数 {k})",
                            "variable \"{var}\" value \"{val}\" is not a valid finite number for parameter {k}"
                        ),
                    }
                })?;
                let num = serde_json::Number::from_f64(parsed).ok_or_else(|| ResolveError::InvalidVarValue {
                    message: ictl_l10n::trf!(
                        "变量 \"{var}\" 的值 \"{val}\" 不是有效有限数字(参数 {k})",
                        "variable \"{var}\" value \"{val}\" is not a valid finite number for parameter {k}"
                    ),
                })?;
                resolved.insert(k.clone(), Value::Number(num));
            }
            ArgSlot::Uint => {
                let var = single_var_name(&parts).ok_or_else(|| ResolveError::InvalidVarValue {
                    message: ictl_l10n::trf!(
                        "整数参数 {k} 必须是单一占位符",
                        "integer parameter {k} must be a single placeholder"
                    ),
                })?;
                let val = vars.get(var).ok_or_else(|| ResolveError::UnboundVar { var: var.to_owned() })?;
                let parsed = val.trim().parse::<u64>().map_err(|_| ResolveError::InvalidVarValue {
                    message: ictl_l10n::trf!(
                        "变量 \"{var}\" 的值 \"{val}\" 不是有效非负整数(参数 {k})",
                        "variable \"{var}\" value \"{val}\" is not a valid non-negative integer for parameter {k}"
                    ),
                })?;
                resolved.insert(k.clone(), Value::Number(parsed.into()));
            }
            ArgSlot::Text => {
                let mut rendered = String::new();
                for part in parts {
                    match part {
                        TemplatePart::Literal(s) => rendered.push_str(&s),
                        TemplatePart::Var(var) => {
                            let val = vars.get(&var).ok_or_else(|| ResolveError::UnboundVar { var: var.clone() })?;
                            rendered.push_str(val);
                        }
                    }
                }
                resolved.insert(k.clone(), Value::String(rendered));
            }
        }
    }
    Ok(resolved)
}

/// Resolves a templated standard action step at runtime and re-runs `check_args` + `to_request` + `check_required_text`.
pub(crate) fn resolve_request_step(
    tool: &str,
    raw_args: &Map<String, Value>,
    reuse: bool,
    vars: &BTreeMap<String, String>,
) -> Result<Request, ResolveError> {
    let resolved = resolve_map(tool, raw_args, vars)?;
    build_request_step(tool, &resolved, reuse).map_err(|message| ResolveError::InvalidVarValue { message })
}

pub(crate) fn resolve_wait_step(
    raw_args: &Map<String, Value>,
    vars: &BTreeMap<String, String>,
) -> Result<std::time::Duration, ResolveError> {
    let resolved = resolve_map("wait", raw_args, vars)?;
    parse_wait_static(&resolved).map_err(|message| ResolveError::InvalidVarValue { message })
}

pub(crate) fn resolve_assert_step(
    step: &AssertStep,
    vars: &BTreeMap<String, String>,
) -> Result<(SelectorSpec, ElementState, u64), ResolveError> {
    match step {
        AssertStep::Static { selector, state, timeout_ms } => Ok((selector.clone(), *state, *timeout_ms)),
        AssertStep::Template(raw_args) => {
            let resolved = resolve_map("assert", raw_args, vars)?;
            parse_assert_static(&resolved).map_err(|message| ResolveError::InvalidVarValue { message })
        }
    }
}

pub(crate) fn resolve_when_condition(
    cond: &WhenCondition,
    vars: &BTreeMap<String, String>,
) -> Result<(SelectorSpec, ElementState), ResolveError> {
    match cond {
        WhenCondition::Static { selector, state } => Ok((selector.clone(), *state)),
        WhenCondition::Template(raw_args) => {
            let resolved = resolve_map("when", raw_args, vars)?;
            parse_when_condition_static(&resolved).map_err(|message| ResolveError::InvalidVarValue { message })
        }
    }
}

pub(crate) fn resolve_read_field_selector(
    sel: &ReadFieldSelector,
    vars: &BTreeMap<String, String>,
) -> Result<SelectorSpec, ResolveError> {
    match sel {
        ReadFieldSelector::Static(spec) => Ok(spec.clone()),
        ReadFieldSelector::Template(raw_args) => {
            let resolved = resolve_map("read_field", raw_args, vars)?;
            parse_selector_spec(&resolved).map_err(|message| ResolveError::InvalidVarValue { message })
        }
    }
}

/// Failure when extracting an element field into a batch variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExtractError {
    SecretFieldRedacted,
    VarTooLong { len: usize },
    InvalidCoord { field: &'static str },
}

impl ExtractError {
    pub(crate) fn stopped_reason(&self) -> &'static str {
        match self {
            Self::SecretFieldRedacted => "secret_field_redacted",
            Self::VarTooLong { .. } => "var_too_long",
            Self::InvalidCoord { .. } => "invalid_var_value",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::SecretFieldRedacted => ictl_l10n::tr!(
                "拒绝从密码框(SecureTextField)读取 value / value_or_label",
                "refused to read value / value_or_label from a SecureTextField"
            )
            .into(),
            Self::VarTooLong { len } => ictl_l10n::trf!(
                "提取的变量值长度为 {len} 字符,超过上限({BATCH_MAX_VAR_CHARS} 字符),已拒绝",
                "extracted variable length ({len} chars) exceeds limit ({BATCH_MAX_VAR_CHARS} chars); refused"
            ),
            Self::InvalidCoord { field } => ictl_l10n::trf!(
                "元素坐标字段 {field} 不是有效有限数字",
                "element coordinate field {field} is not a valid finite number"
            ),
        }
    }
}

fn fmt_coord(v: f64, field: &'static str) -> Result<String, ExtractError> {
    if !v.is_finite() {
        return Err(ExtractError::InvalidCoord { field });
    }
    let normalized = if v == 0.0 { 0.0 } else { v };
    Ok(format!("{normalized}"))
}

/// Extracts `field` from `hit`, enforcing the `SecureTextField` redaction boundary and `BATCH_MAX_VAR_CHARS` cap.
pub(crate) fn extract_field(hit: &protocol::HitElementData, field: ReadFieldKind) -> Result<String, ExtractError> {
    if hit.element.kind.eq_ignore_ascii_case("SecureTextField")
        && matches!(field, ReadFieldKind::Value | ReadFieldKind::ValueOrLabel)
    {
        return Err(ExtractError::SecretFieldRedacted);
    }
    let val = match field {
        ReadFieldKind::ValueOrLabel => {
            if !hit.value.is_empty() {
                hit.value.clone()
            } else {
                hit.element.label.clone()
            }
        }
        ReadFieldKind::Value => hit.value.clone(),
        ReadFieldKind::Label => hit.element.label.clone(),
        ReadFieldKind::Id => hit.name.clone(),
        ReadFieldKind::Kind => hit.element.kind.clone(),
        ReadFieldKind::X => fmt_coord(hit.element.x, "x")?,
        ReadFieldKind::Y => fmt_coord(hit.element.y, "y")?,
        ReadFieldKind::Width => fmt_coord(hit.element.width, "width")?,
        ReadFieldKind::Height => fmt_coord(hit.element.height, "height")?,
        ReadFieldKind::CenterX => fmt_coord(hit.element.x + hit.element.width / 2.0, "center_x")?,
        ReadFieldKind::CenterY => fmt_coord(hit.element.y + hit.element.height / 2.0, "center_y")?,
    };
    let len = val.chars().count();
    if len > BATCH_MAX_VAR_CHARS {
        return Err(ExtractError::VarTooLong { len });
    }
    Ok(val)
}

/// Whether a batch step explicitly switches the foreground app, so a guarded batch goes on in the app it leads to.
/// Locking is handled separately via [`is_lock_button`] so a guarded batch never unlocks the phone right after locking
/// it.
pub(crate) fn switches_app(req: &Request) -> bool {
    match req {
        Request::LaunchApp { .. } | Request::OpenUrl { .. } | Request::TerminateApp { .. } => true,
        Request::PressButton { button } => button.eq_ignore_ascii_case("home"),
        _ => false,
    }
}

/// Whether a batch step explicitly locks the phone.
pub(crate) fn is_lock_button(req: &Request) -> bool {
    matches!(req, Request::PressButton { button } if button.eq_ignore_ascii_case("lock"))
}

/// `stop_on_app_change`: which app the next step has to find in front.
#[derive(Default)]
pub(crate) struct AppGuard {
    /// `None` once the batch locked the phone: there is nothing to compare with until a step opens an app
    pub app: Option<String>,
    /// `app` was confirmed by the step just done: a wait right after it has nothing new to look at
    pub fresh: bool,
}

impl AppGuard {
    pub fn on(app: String) -> Self {
        Self { app: Some(app), fresh: true }
    }

    /// The batch locked the phone, and this step would unlock it without saying which app it is meant for
    pub fn refuses_after_lock(&self, req: &Request) -> bool {
        self.app.is_none()
            && !is_lock_button(req)
            && !matches!(req, Request::LaunchApp { .. } | Request::OpenUrl { .. })
    }

    /// What the daemon checks before the step. The first step may open another app whatever is in front; ending an app
    /// is checked even then, for the daemon to know whether it is the one in front
    pub fn expect_for(&self, req: &Request, first: bool) -> Option<&str> {
        if first && switches_app(req) && !matches!(req, Request::TerminateApp { .. }) {
            return None;
        }
        self.app.as_deref()
    }

    /// Takes in a step that was done. `false`: it was to switch apps, and what is in front now isn't confirmed
    pub fn after(&mut self, req: &Request, outcome: Option<&protocol::Outcome>) -> bool {
        if is_lock_button(req) {
            *self = Self::default();
        } else if switches_app(req) {
            match outcome.and_then(|o| o.foreground_app.clone()) {
                Some(app) => *self = Self::on(app),
                None => return false,
            }
        } else {
            self.fresh = false;
        }
        true
    }
}
