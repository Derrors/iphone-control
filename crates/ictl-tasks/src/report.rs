//! Self-contained offline HTML audit report renderer (`2A-3`).
//!
//! Security invariants:
//! - **Zero `<script>` tags, zero inline `on*=` handlers, zero `javascript:` URIs, zero external resources** (works
//!   completely offline and is immune to XSS from untrusted device screen text).
//! - Embedded strict `<meta http-equiv="Content-Security-Policy">` (`default-src 'none'; style-src 'unsafe-inline';
//!   img-src data:; base-uri 'none'; form-action 'none'`) for `file://` opens, paired with [`REPORT_CSP_HEADER`] on
//!   HTTP responses.
//! - Secondary redaction (`redacted = true`, forced by Web Viewer and default in CLI) applies
//!   [`TaskReplayReport::redacted`] (`ictl_ui::redact::redact_diagnostics` + JSON AST arg scrubbing) BEFORE strict
//!   HTML entity escaping (`& < > " '`).

use std::collections::HashMap;
use std::fmt::Write as _;

use crate::replay::{LatencySummary, ReplayedStep, TaskReplayReport, TimelineItem, format_duration_ms, truncate_chars};

/// Strict `<meta http-equiv="Content-Security-Policy">` embedded in every exported HTML report.
pub const REPORT_CSP_META: &str =
    "default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'";

/// Strict HTTP `Content-Security-Policy` header for `GET /api/agent/tasks/<id>/export` (includes `frame-ancestors`).
pub const REPORT_CSP_HEADER: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Maximum characters rendered inside a single step's expanded `args` JSON or `result` block to bound HTML size.
const MAX_DETAIL_CHARS: usize = 8_192;

/// Renders `report` as a single-file offline HTML5 audit report.
///
/// When `redacted` is `true`, secondary redaction ([`TaskReplayReport::redacted`]) is always executed prior to HTML
/// escaping. When `redacted` is `false` (CLI `--raw` only), secondary redaction is skipped and a prominent warning
/// banner is displayed, while strict HTML escaping and CSP remain unconditionally active.
pub fn render_html(report: &TaskReplayReport, redacted: bool) -> String {
    let owned;
    let rep = if redacted {
        owned = report.redacted();
        &owned
    } else {
        report
    };

    let html_lang = match ictl_l10n::lang() {
        ictl_l10n::Lang::Zh => "zh-CN",
        ictl_l10n::Lang::En => "en",
    };

    let mut h = String::with_capacity(16 * 1024);
    let _ = writeln!(h, "<!doctype html>");
    let _ = writeln!(h, "<html lang=\"{html_lang}\">");
    let _ = writeln!(h, "<head>");
    let _ = writeln!(h, "<meta charset=\"utf-8\">");
    let _ = writeln!(h, "<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">");
    let _ = writeln!(h, "<meta http-equiv=\"Content-Security-Policy\" content=\"{REPORT_CSP_META}\">");
    let _ = writeln!(
        h,
        "<title>{} · {}</title>",
        esc(ictl_l10n::tr!("AI 任务审计报告", "AI Task Audit Report")),
        esc(&rep.task.id)
    );
    let _ = writeln!(h, "<style>{CSS}</style>");
    let _ = writeln!(h, "</head>");
    let _ = writeln!(h, "<body>");
    let _ = writeln!(h, "<main class=\"wrap\">");

    // Top banner: redaction badge or raw warning
    if redacted {
        let _ = writeln!(
            h,
            "<div class=\"banner banner-safe\"><strong>{}</strong> {}</div>",
            esc(ictl_l10n::tr!("已脱敏报告", "Redacted report")),
            esc(ictl_l10n::tr!(
                "已执行二次脱敏（清除 UDID、IP、邮箱、本机路径、令牌与验证码），仅含静态 HTML/CSS、零脚本、零外链。",
                "Secondary redaction applied (UDIDs, IPs, emails, host paths, tokens, and OTPs scrubbed). Static HTML/CSS only — zero scripts, zero external resources."
            ))
        );
    } else {
        let _ = writeln!(
            h,
            "<div class=\"banner banner-warn\"><strong>{}</strong> {}</div>",
            esc(ictl_l10n::tr!("未脱敏原始报告 (--raw)", "Unredacted raw report (--raw)")),
            esc(ictl_l10n::tr!(
                "本文件跳过二次脱敏，可能包含真实 UDID、网络地址、邮箱、路径或屏幕敏感文本，分享前请仔细核对！",
                "Secondary redaction was skipped. This file may contain raw UDIDs, addresses, emails, host paths, or sensitive screen text — review carefully before sharing!"
            ))
        );
    }

    // Header
    let state_cls = status_class(&rep.task.state);
    let wall_str = rep.wall_ms.map(format_duration_ms).unwrap_or_else(|| "-".into());
    let scope_str = if rep.task.apps.is_empty() {
        ictl_l10n::tr!("无限制", "Unrestricted").to_owned()
    } else {
        rep.task.apps.join(", ")
    };
    let _ = writeln!(h, "<header class=\"hero\">");
    let _ = writeln!(
        h,
        "<div class=\"hero-top\"><h1>{}</h1><span class=\"badge badge-{state_cls}\">{}</span></div>",
        esc(&rep.task.title),
        esc(&rep.task.state)
    );
    let _ = writeln!(h, "<dl class=\"meta-grid\">");
    write_meta(&mut h, ictl_l10n::tr!("任务 ID", "Task ID"), &rep.task.id);
    write_meta(&mut h, ictl_l10n::tr!("发起方", "Owner"), &rep.task.owner);
    write_meta(&mut h, ictl_l10n::tr!("设备 UDID", "Device UDID"), &rep.task.udid);
    write_meta(&mut h, ictl_l10n::tr!("总墙钟耗时", "Wall Time"), &wall_str);
    write_meta(&mut h, ictl_l10n::tr!("允许范围", "App Scope"), &scope_str);
    if !rep.scope_added.is_empty() {
        write_meta(&mut h, ictl_l10n::tr!("任务中批准加入", "Approved During Task"), &rep.scope_added.join(", "));
    }
    write_meta(&mut h, ictl_l10n::tr!("控制模式", "Control Mode"), rep.task.mode.as_str());
    let _ = writeln!(h, "</dl>");
    if rep.truncated {
        let _ = writeln!(
            h,
            "<p class=\"note-trunc\">{}</p>",
            esc(ictl_l10n::tr!(
                "注：原始任务日志不完整（尾部截断、损坏行，或有事件因达到上限未写入），已渲染所有有效事件。",
                "Note: the source task log is incomplete (cut off, malformed, or events skipped past its cap); all valid events are rendered."
            ))
        );
    }
    let _ = writeln!(h, "</header>");

    // KPI cards
    let st = &rep.stats;
    let ok_pct = (st.ok_steps * 100).checked_div(st.total_steps).unwrap_or(0);
    let _ = writeln!(h, "<section class=\"kpis\">");
    write_kpi(
        &mut h,
        ictl_l10n::tr!("总步数", "Total Steps"),
        &st.total_steps.to_string(),
        &ictl_l10n::trf!(
            "成功 {} · 失败 {} · 拒绝 {} · 中止 {}",
            "{} ok · {} err · {} rej · {} stop",
            st.ok_steps,
            st.error_steps,
            st.rejected_steps,
            st.stopped_steps
        ),
    );
    write_kpi(&mut h, ictl_l10n::tr!("成功率", "Success Rate"), &format!("{ok_pct}%"), "");
    write_kpi(
        &mut h,
        ictl_l10n::tr!("步骤累计 / 纯自动", "Step Total / Auto"),
        &format_duration_ms(st.step_total_ms),
        &if rep.has_timings {
            ictl_l10n::trf!(
                "纯自动 {} · 人工等待 {}",
                "Auto {} · Human wait {}",
                format_duration_ms(st.auto_ms),
                format_duration_ms(st.human_wait_ms)
            )
        } else {
            ictl_l10n::tr!("历史日志无阶段明细", "Legacy log without stage timings").to_owned()
        },
    );
    write_kpi(
        &mut h,
        ictl_l10n::tr!("确认与补充", "Confirms & Notes"),
        &st.confirm_count.to_string(),
        &ictl_l10n::trf!("超时 {} 次 · 补充 {} 条", "{} timeout(s) · {} note(s)", st.confirm_timeouts, st.notes_count),
    );
    let _ = writeln!(h, "</section>");

    // 6-stage percentiles table + legend
    let _ = writeln!(h, "<section class=\"card\">");
    let _ = writeln!(
        h,
        "<h2>{}</h2>",
        esc(ictl_l10n::tr!("6 阶段耗时分位（已完成工具步骤）", "6-Stage Latency Percentiles (Completed Tool Steps)"))
    );
    let _ = writeln!(h, "<div class=\"legend\">");
    for (cls, label) in [
        ("st-admit", ictl_l10n::tr!("准入/确认 (admit)", "Admit / Gate")),
        ("st-lock", ictl_l10n::tr!("锁排队 (lock_wait)", "Lock Wait")),
        ("st-obs", ictl_l10n::tr!("观察/读树 (observe)", "Observe")),
        ("st-disp", ictl_l10n::tr!("动作执行 (dispatch)", "Dispatch")),
        ("st-settle", ictl_l10n::tr!("判稳 (settle)", "Settle")),
        ("st-other", ictl_l10n::tr!("其他开销", "Overhead")),
    ] {
        let _ = writeln!(h, "<span class=\"leg-item\"><i class=\"swatch {cls}\"></i>{}</span>", esc(label));
    }
    let _ = writeln!(h, "</div>");
    let _ = writeln!(h, "<div class=\"tbl-wrap\"><table><thead><tr>");
    for col in [
        ictl_l10n::tr!("阶段", "Stage"),
        ictl_l10n::tr!("样本", "Count"),
        ictl_l10n::tr!("累计", "Sum"),
        "P50",
        "P90",
        "Max",
    ] {
        let _ = write!(h, "<th>{}</th>", esc(col));
    }
    let _ = writeln!(h, "</tr></thead><tbody>");
    let p = &st.percentiles;
    for (name, lat) in [
        ("total", p.total),
        ("auto", p.auto),
        ("admit", p.admit),
        ("lock_wait", p.lock_wait),
        ("observe", p.observe),
        ("dispatch", p.dispatch),
        ("settle", p.settle),
    ] {
        write_percentile_row(&mut h, name, lat);
    }
    let _ = writeln!(h, "</tbody></table></div>");
    let _ = writeln!(h, "</section>");

    // Step waterfall + timeline
    let max_step_ms = rep.steps.iter().filter_map(|s| s.timings_ms.map(|t| t.total).or(s.ms)).max().unwrap_or(1).max(1);
    let steps_by_id: HashMap<u64, &ReplayedStep> = rep.steps.iter().map(|s| (s.id, s)).collect();

    let _ = writeln!(h, "<section class=\"card\">");
    let _ = writeln!(h, "<h2>{}</h2>", esc(ictl_l10n::tr!("执行时间线与瀑布图", "Execution Timeline & Waterfall")));
    let _ = writeln!(h, "<ol class=\"timeline\">");

    for item in &rep.timeline {
        match item {
            TimelineItem::Step { id, .. } => {
                if let Some(step) = steps_by_id.get(id) {
                    write_step_item(&mut h, step, max_step_ms);
                }
            }
            TimelineItem::ConfirmTimeout { step, after_secs } => {
                let _ = writeln!(
                    h,
                    "<li class=\"ev ev-warn\"><span class=\"ev-tag\">{}</span> {}</li>",
                    esc(ictl_l10n::tr!("确认超时", "Confirm Timeout")),
                    esc(&ictl_l10n::trf!(
                        "步骤 #{step} 等待 {after_secs} 秒无人回复，已自动拒绝。",
                        "Step #{step} waited {after_secs}s with no reply and was auto-denied."
                    ))
                );
            }
            TimelineItem::Note { id, text, status, how, step, by } => {
                let mut meta = status.clone();
                if let Some(hw) = how {
                    let _ = write!(meta, "/{hw}");
                }
                if let Some(s) = step {
                    let _ = write!(meta, " → #{s}");
                }
                if let Some(who) = by {
                    let _ = write!(meta, " · {who}");
                }
                let _ = writeln!(
                    h,
                    "<li class=\"ev ev-note\"><span class=\"ev-tag\">{} #{}</span> <span class=\"ev-meta\">({})</span> <span class=\"ev-text\">{}</span></li>",
                    esc(ictl_l10n::tr!("用户补充", "User Note")),
                    id,
                    esc(&meta),
                    esc(text)
                );
            }
            TimelineItem::State { state } if state != "running" => {
                let _ = writeln!(
                    h,
                    "<li class=\"ev ev-state\"><span class=\"ev-tag\">{}</span> {}</li>",
                    esc(ictl_l10n::tr!("状态", "State")),
                    esc(state)
                );
            }
            TimelineItem::Mode { mode, from } => {
                let desc = match from {
                    Some(prev) => format!("{prev} → {mode}"),
                    None => mode.to_string(),
                };
                let _ = writeln!(
                    h,
                    "<li class=\"ev ev-mode\"><span class=\"ev-tag\">{}</span> {}</li>",
                    esc(ictl_l10n::tr!("控制模式", "Control Mode")),
                    esc(&desc)
                );
            }
            TimelineItem::Annotate { style, annotation_kind, label, x, y, width, height, x2, y2, .. } => {
                let mut meta = format!("{style}/{annotation_kind}");
                if let (Some(x), Some(y)) = (x, y) {
                    if let (Some(w), Some(ht)) = (width, height) {
                        let _ = write!(meta, " ({x:.0},{y:.0} {w:.0}×{ht:.0})");
                    } else if let (Some(x2), Some(y2)) = (x2, y2) {
                        let _ = write!(meta, " ({x:.0},{y:.0} → {x2:.0},{y2:.0})");
                    } else {
                        let _ = write!(meta, " ({x:.0},{y:.0})");
                    }
                }
                let lbl = label.as_deref().unwrap_or("");
                let _ = writeln!(
                    h,
                    "<li class=\"ev ev-ann\"><span class=\"ev-tag\">{}</span> <span class=\"ev-meta\">[{}]</span> <span class=\"ev-text\">{}</span></li>",
                    esc(ictl_l10n::tr!("屏幕标注", "Annotation")),
                    esc(&meta),
                    esc(lbl)
                );
            }
            TimelineItem::Control { action, by, step, approve, mode } => {
                let who = by.as_deref().unwrap_or("user");
                let mut desc = format!("{who}: {action}");
                if let Some(s) = step {
                    let _ = write!(desc, " #{s}");
                }
                if let Some(ok) = approve {
                    let _ = write!(desc, " (approve={ok})");
                }
                if let Some(m) = mode {
                    let _ = write!(desc, " → {m}");
                }
                let _ = writeln!(
                    h,
                    "<li class=\"ev ev-ctrl\"><span class=\"ev-tag\">{}</span> {}</li>",
                    esc(ictl_l10n::tr!("人工控制", "Control")),
                    esc(&desc)
                );
            }
            TimelineItem::Done { outcome, summary, .. } => {
                let _ = writeln!(
                    h,
                    "<li class=\"ev ev-done\"><span class=\"ev-tag\">{} · {}</span> <div class=\"done-body\">{}</div></li>",
                    esc(ictl_l10n::tr!("任务结束", "Task Finished")),
                    esc(outcome),
                    esc(summary)
                );
            }
            TimelineItem::Confirm { .. } | TimelineItem::State { .. } => {}
        }
    }

    let _ = writeln!(h, "</ol>");
    let _ = writeln!(h, "</section>");
    let _ = writeln!(
        h,
        "<footer class=\"foot\">{}</footer>",
        esc(ictl_l10n::tr!(
            "由 iphone-control 生成 · 自包含离线审计报告（零脚本 · 零外链）",
            "Generated by iphone-control · Self-contained offline audit report (no scripts · no external links)"
        ))
    );
    let _ = writeln!(h, "</main></body></html>");
    h
}

fn write_meta(h: &mut String, label: &str, value: &str) {
    let _ = writeln!(h, "<div><dt>{}</dt><dd>{}</dd></div>", esc(label), esc(value));
}

fn write_kpi(h: &mut String, label: &str, value: &str, sub: &str) {
    let _ = write!(
        h,
        "<div class=\"kpi\"><div class=\"kpi-label\">{}</div><div class=\"kpi-val\">{}</div>",
        esc(label),
        esc(value)
    );
    if !sub.is_empty() {
        let _ = write!(h, "<div class=\"kpi-sub\">{}</div>", esc(sub));
    }
    let _ = writeln!(h, "</div>");
}

fn write_percentile_row(h: &mut String, name: &str, lat: LatencySummary) {
    if lat.count == 0 {
        let _ = writeln!(
            h,
            "<tr><td><code>{}</code></td><td>0</td><td>-</td><td>-</td><td>-</td><td>-</td></tr>",
            esc(name)
        );
    } else {
        let _ = writeln!(
            h,
            "<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}ms</td><td>{}ms</td><td>{}ms</td></tr>",
            esc(name),
            lat.count,
            esc(&format_duration_ms(lat.sum_ms)),
            lat.p50_ms,
            lat.p90_ms,
            lat.max_ms
        );
    }
}

fn write_step_item(h: &mut String, step: &ReplayedStep, max_step_ms: u64) {
    let st_cls = status_class(&step.status);
    let total_opt = step.timings_ms.map(|t| t.total).or(step.ms);
    let total_lbl = total_opt.map(format_duration_ms).unwrap_or_else(|| "-".into());
    let wait_badge = step
        .timings_ms
        .filter(|t| t.human_wait > 0)
        .map(|t| format!("<span class=\"pill pill-wait\">wait {}</span>", esc(&format_duration_ms(t.human_wait))))
        .unwrap_or_default();
    let nested_badge = if step.nested_confirm {
        format!("<span class=\"pill pill-muted\">{}</span>", esc(ictl_l10n::tr!("嵌套确认", "nested confirm")))
    } else {
        String::new()
    };
    let dry_run_badge = if step.dry_run {
        format!("<span class=\"pill pill-dryrun\">{}</span>", esc(ictl_l10n::tr!("预演", "DRY-RUN")))
    } else {
        String::new()
    };

    let bar_html = build_waterfall_bar(step, max_step_ms);
    let preview = step
        .thought
        .as_deref()
        .or_else(|| step.confirm.as_ref().map(|c| c.action.as_str()))
        .or(step.result.as_deref())
        .unwrap_or("");
    let preview_short = truncate_chars(&preview.replace('\n', " "), 96);

    let _ = writeln!(h, "<li class=\"step-item{}\">", if step.nested_confirm { " is-nested" } else { "" });
    let _ = writeln!(h, "<details>");
    let _ = writeln!(
        h,
        "<summary class=\"step-head\"><span class=\"step-id\">#{}</span><code class=\"step-tool\">{}</code><span class=\"badge badge-{st_cls}\">{}</span>{}{}{}<span class=\"step-preview\">{}</span><span class=\"step-dur\">{}</span><span class=\"bar-cell\">{}</span></summary>",
        step.id,
        esc(&step.tool),
        esc(&step.status),
        dry_run_badge,
        wait_badge,
        nested_badge,
        esc(&preview_short),
        esc(&total_lbl),
        bar_html
    );

    let _ = writeln!(h, "<div class=\"step-detail\">");
    if let Some(thought) = &step.thought {
        let _ = writeln!(
            h,
            "<div class=\"det-row\"><span class=\"det-k\">{}</span><p class=\"det-v\">{}</p></div>",
            esc(ictl_l10n::tr!("思路", "Thought")),
            esc(thought)
        );
    }
    if let Some(tm) = step.timings_ms {
        let breakdown = format!(
            "admit={}ms (human_wait={}ms) · lock_wait={}ms · observe={}ms · dispatch={}ms · settle={}ms · total={}ms · auto={}ms",
            tm.admit,
            tm.human_wait,
            tm.lock_wait,
            tm.observe,
            tm.dispatch,
            tm.settle,
            tm.total,
            tm.auto_ms()
        );
        let _ = writeln!(
            h,
            "<div class=\"det-row\"><span class=\"det-k\">{}</span><code class=\"det-code\">{}</code></div>",
            esc(ictl_l10n::tr!("阶段耗时", "Timings")),
            esc(&breakdown)
        );
    }
    if let Some(c) = &step.confirm {
        let mut c_text = format!("{}: {}", c.action, c.detail);
        if let Some(ts) = c.timeout_secs {
            let _ = write!(c_text, " [timeout={ts}s]");
        }
        if c.timed_out {
            let _ = write!(c_text, " [TIMED OUT]");
        }
        let _ = writeln!(
            h,
            "<div class=\"det-row\"><span class=\"det-k\">{}</span><p class=\"det-v\">{}</p></div>",
            esc(ictl_l10n::tr!("确认内容", "Confirm")),
            esc(&c_text)
        );
    }
    if !step.args.is_null() {
        let pretty = serde_json::to_string_pretty(&step.args).unwrap_or_default();
        let trimmed = truncate_chars(&pretty, MAX_DETAIL_CHARS);
        let _ = writeln!(
            h,
            "<div class=\"det-row\"><span class=\"det-k\">{}</span><pre>{}</pre></div>",
            esc(ictl_l10n::tr!("参数", "Args")),
            esc(&trimmed)
        );
    }
    if let Some(res) = &step.result {
        let trimmed = truncate_chars(res, MAX_DETAIL_CHARS);
        let _ = writeln!(
            h,
            "<div class=\"det-row\"><span class=\"det-k\">{}</span><pre>{}</pre></div>",
            esc(ictl_l10n::tr!("结果", "Result")),
            esc(&trimmed)
        );
    }
    let _ = writeln!(h, "</div></details></li>");
}

fn build_waterfall_bar(step: &ReplayedStep, max_step_ms: u64) -> String {
    let pct = |ms: u64| -> f64 { ((ms as f64 / max_step_ms as f64) * 100.0).clamp(0.0, 100.0) };
    if let Some(tm) = step.timings_ms {
        let title = format!(
            "admit {}ms{} · lock {}ms · obs {}ms · disp {}ms · settle {}ms · total {}ms",
            tm.admit,
            if tm.human_wait > 0 { format!(" (wait {}ms)", tm.human_wait) } else { String::new() },
            tm.lock_wait,
            tm.observe,
            tm.dispatch,
            tm.settle,
            tm.total
        );
        let overhead = tm.total.saturating_sub(tm.stage_sum());
        let mut segs = String::new();
        for (cls, ms) in [
            ("st-admit", tm.admit),
            ("st-lock", tm.lock_wait),
            ("st-obs", tm.observe),
            ("st-disp", tm.dispatch),
            ("st-settle", tm.settle),
            ("st-other", overhead),
        ] {
            if ms > 0 {
                let w = pct(ms).max(0.8);
                let _ = write!(segs, "<span class=\"seg {cls}\" style=\"width:{w:.2}%\"></span>");
            }
        }
        format!("<span class=\"bar\" title=\"{}\">{segs}</span>", esc(&title))
    } else if let Some(ms) = step.ms {
        let w = if ms > 0 { pct(ms).max(0.8) } else { 0.0 };
        let title = format!("total {ms}ms");
        format!(
            "<span class=\"bar\" title=\"{}\"><span class=\"seg st-other\" style=\"width:{w:.2}%\"></span></span>",
            esc(&title)
        )
    } else {
        "<span class=\"bar\"></span>".to_owned()
    }
}

fn status_class(status: &str) -> &'static str {
    match status {
        "ok" | "completed" => "ok",
        "error" | "failed" => "err",
        "rejected" | "waiting" | "paused" => "warn",
        _ => "muted",
    }
}

/// Strict HTML5 text & attribute entity escaping (`& < > " '`).
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

const CSS: &str = r#"
:root{--bg:#f6f7f9;--card:#fff;--fg:#181b20;--muted:#5c6573;--border:#e2e6ed;--code:#f0f2f6;--ok:#15803d;--ok-bg:#dcfce7;--err:#b91c1c;--err-bg:#fee2e2;--warn:#b45309;--warn-bg:#fef3c7;--admit:#8b5cf6;--lock:#f59e0b;--obs:#0ea5e9;--disp:#2563eb;--settle:#10b981;--other:#94a3b8}
@media (prefers-color-scheme:dark){:root{--bg:#0f1217;--card:#171c24;--fg:#e8edf5;--muted:#9aa4b2;--border:#27303d;--code:#1f2631;--ok:#4ade80;--ok-bg:#052e16;--err:#f87171;--err-bg:#450a0a;--warn:#fbbf24;--warn-bg:#451a03}}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--fg);font:14px/1.55 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif}
.wrap{max-width:1120px;margin:0 auto;padding:24px 20px 48px}
.banner{padding:10px 14px;border-radius:8px;margin-bottom:16px;font-size:13px;border:1px solid var(--border)}
.banner-safe{background:var(--ok-bg);color:var(--ok);border-color:currentColor}
.banner-warn{background:var(--err-bg);color:var(--err);border-color:currentColor}
.hero,.card{background:var(--card);border:1px solid var(--border);border-radius:12px;padding:18px 20px;margin-bottom:16px}
.hero-top{display:flex;align-items:flex-start;justify-content:space-between;gap:12px;flex-wrap:wrap}
h1{margin:0;font-size:20px;line-height:1.3;word-break:break-word}
h2{margin:0 0 12px;font-size:15px}
.meta-grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(180px,1fr));gap:10px 16px;margin:14px 0 0}
.meta-grid dt{font-size:11px;text-transform:uppercase;letter-spacing:.04em;color:var(--muted)}
.meta-grid dd{margin:2px 0 0;font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:12.5px;word-break:break-all}
.note-trunc{margin:12px 0 0;color:var(--warn);font-size:12.5px}
.kpis{display:grid;grid-template-columns:repeat(auto-fit,minmax(210px,1fr));gap:12px;margin-bottom:16px}
.kpi{background:var(--card);border:1px solid var(--border);border-radius:12px;padding:14px 16px}
.kpi-label{font-size:12px;color:var(--muted)}
.kpi-val{font-size:22px;font-weight:700;margin-top:4px;font-variant-numeric:tabular-nums}
.kpi-sub{font-size:12px;color:var(--muted);margin-top:4px}
.badge{display:inline-block;padding:2px 8px;border-radius:999px;font-size:11.5px;font-weight:600;white-space:nowrap}
.badge-ok{background:var(--ok-bg);color:var(--ok)}
.badge-err{background:var(--err-bg);color:var(--err)}
.badge-warn{background:var(--warn-bg);color:var(--warn)}
.badge-muted{background:var(--code);color:var(--muted)}
.pill{display:inline-block;padding:1px 6px;border-radius:6px;font-size:11px;white-space:nowrap}
.pill-wait{background:var(--warn-bg);color:var(--warn)}
.pill-muted{background:var(--code);color:var(--muted)}
.pill-dryrun{background:rgba(56,189,248,.16);color:#0284c7;border:1px dashed #38bdf8}
.ev-ann{border-color:#f59e0b;background:rgba(245,158,11,.08)}
.ev-mode{border-color:#38bdf8;background:rgba(56,189,248,.08)}
.legend{display:flex;flex-wrap:wrap;gap:12px;margin-bottom:10px;font-size:12px;color:var(--muted)}
.leg-item{display:inline-flex;align-items:center;gap:6px}
.swatch{display:inline-block;width:10px;height:10px;border-radius:3px}
.st-admit{background:var(--admit)}.st-lock{background:var(--lock)}.st-obs{background:var(--obs)}.st-disp{background:var(--disp)}.st-settle{background:var(--settle)}.st-other{background:var(--other)}
.tbl-wrap{overflow-x:auto}
table{width:100%;border-collapse:collapse;font-size:13px;font-variant-numeric:tabular-nums}
th,td{padding:7px 10px;text-align:right;border-bottom:1px solid var(--border)}
th:first-child,td:first-child{text-align:left}
th{color:var(--muted);font-weight:600;font-size:12px}
code{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:12.5px}
.timeline{list-style:none;margin:0;padding:0;display:flex;flex-direction:column;gap:8px}
.step-item{border:1px solid var(--border);border-radius:9px;overflow:hidden}
.step-item.is-nested{margin-left:22px;border-style:dashed}
.step-head{display:flex;align-items:center;gap:8px;padding:9px 12px;cursor:pointer;list-style:none;flex-wrap:wrap}
.step-head::-webkit-details-marker{display:none}
.step-id{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;color:var(--muted);min-width:28px}
.step-tool{font-weight:600;background:var(--code);padding:2px 6px;border-radius:5px}
.step-preview{color:var(--muted);flex:1 1 200px;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.step-dur{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:12.5px;min-width:56px;text-align:right}
.bar-cell{width:150px;flex:0 0 150px}
.bar{display:flex;height:10px;background:var(--code);border-radius:5px;overflow:hidden;width:100%}
.seg{display:block;height:100%}
.step-detail{border-top:1px solid var(--border);padding:10px 14px;background:var(--bg);display:flex;flex-direction:column;gap:8px}
.det-row{display:flex;flex-direction:column;gap:3px}
.det-k{font-size:11.5px;font-weight:600;color:var(--muted);text-transform:uppercase;letter-spacing:.03em}
.det-v{margin:0;white-space:pre-wrap;word-break:break-word}
.det-code{background:var(--code);padding:5px 8px;border-radius:6px;display:block;word-break:break-word}
pre{margin:0;padding:8px 10px;background:var(--code);border-radius:6px;overflow-x:auto;font:12px/1.45 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;white-space:pre-wrap;word-break:break-word}
.ev{padding:8px 12px;border-radius:8px;font-size:13px;border:1px solid var(--border);background:var(--bg)}
.ev-tag{font-weight:600;margin-right:6px}
.ev-meta{color:var(--muted);font-size:12px}
.ev-warn{border-color:var(--warn);color:var(--warn);background:var(--warn-bg)}
.ev-done{border-color:var(--ok);background:var(--ok-bg)}
.done-body{margin-top:4px;white-space:pre-wrap;word-break:break-word}
.foot{text-align:center;color:var(--muted);font-size:12px;margin-top:20px}
@media print{body{background:#fff;color:#000}.hero,.card,.kpi{break-inside:avoid;border-color:#ccc}.bar-cell{width:110px}}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use ictl_protocol::TaskEvent;
    use serde_json::json;

    #[test]
    fn html_report_has_strict_csp_no_script_no_external_links_escapes_xss_and_redacts() {
        let xss_title = r#"Check <script>alert(1)</script> & "onload='x'" for user@example.com"#;
        let events = vec![
            TaskEvent {
                event: "task".into(),
                data: json!({
                    "id": "rep000111222",
                    "title": xss_title,
                    "owner": "claude",
                    "udid": "00008130-001A2B3C4D5E6F78",
                    "started": 10_000,
                    "apps": ["com.apple.Preferences"]
                }),
            },
            TaskEvent {
                event: "step".into(),
                data: json!({
                    "id": 1,
                    "tool": "iphone_type_text",
                    "args": {"text": "my-secret-pw", "secret": true, "url": "https://user:pass@192.168.1.42/pay?token=abc"},
                    "status": "running",
                    "thought": "Type <img src=x onerror=alert(2)>"
                }),
            },
            TaskEvent {
                event: "step".into(),
                data: json!({
                    "id": 1,
                    "status": "ok",
                    "ms": 420,
                    "result": "您的验证码是 482910，5分钟内有效 <script>evil()</script>",
                    "timings_ms": {"admit": 5, "lock_wait": 10, "observe": 150, "dispatch": 55, "settle": 200, "total": 420}
                }),
            },
            TaskEvent {
                event: "done".into(),
                data: json!({
                    "ok": true,
                    "stopped": false,
                    "outcome": "completed",
                    "summary": "Finished with Authorization: Bearer topsecret-token-999",
                    "ended": 11_000
                }),
            },
        ];
        let report = TaskReplayReport::from_events(&events, None).unwrap();

        let html = render_html(&report, true);
        let lower = html.to_ascii_lowercase();
        // Zero script tags, zero external resource references, strict CSP present.
        assert!(!lower.contains("<script"), "HTML must never contain raw <script tag: {html}");
        assert!(!lower.contains("<img"), "HTML must escape raw <img tag: {html}");
        assert!(!lower.contains("<link") && !lower.contains("<iframe") && !lower.contains("@import"), "{html}");
        assert!(
            !lower.contains("href=\"http") && !lower.contains("src=\"http") && !lower.contains("url(http"),
            "HTML must contain zero external resource URLs: {html}"
        );
        assert!(html.contains(REPORT_CSP_META), "CSP meta tag missing");
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "XSS payload must be entity-escaped");
        assert!(html.contains("&quot;onload=&#39;x&#39;&quot;"), "quotes must be entity-escaped");
        // Secondary redaction scrubbed all secrets/PII (including URL credentials/IP/query).
        assert!(!html.contains("00008130-001A2B3C4D5E6F78"), "UDID leaked");
        assert!(!html.contains("user@example.com"), "email leaked");
        assert!(!html.contains("192.168.1.42"), "IP leaked");
        assert!(!html.contains("user:pass"), "URL credentials leaked");
        assert!(!html.contains("token=abc"), "URL query leaked");
        assert!(!html.contains("my-secret-pw"), "secret text leaked");
        assert!(!html.contains("482910"), "OTP leaked");
        assert!(!html.contains("topsecret-token-999"), "Bearer token leaked");
        assert!(html.contains("banner-safe"), "safe redaction banner missing");

        // A report with no URLs in task payloads contains zero `http://` or `https://` anywhere in template/CSS.
        let clean_events = vec![
            TaskEvent {
                event: "task".into(),
                data: json!({"id": "clean0001", "title": "Check Wi-Fi", "owner": "claude", "udid": "U", "started": 1, "apps": []}),
            },
            TaskEvent {
                event: "done".into(),
                data: json!({"ok": true, "stopped": false, "outcome": "completed", "summary": "OK", "ended": 100}),
            },
        ];
        let clean_html = render_html(&TaskReplayReport::from_events(&clean_events, None).unwrap(), true);
        assert!(!clean_html.contains("http://") && !clean_html.contains("https://"));

        // Raw mode keeps raw values, shows warning banner, but STILL escapes HTML and keeps CSP/zero scripts.
        let raw_html = render_html(&report, false);
        assert!(!raw_html.to_ascii_lowercase().contains("<script"), "raw HTML must still escape <script>");
        assert!(raw_html.contains(REPORT_CSP_META), "raw HTML must still carry CSP");
        assert!(raw_html.contains("banner-warn"), "raw HTML must display warning banner");
        assert!(raw_html.contains("00008130-001A2B3C4D5E6F78"), "raw HTML preserves raw UDID");
    }
}
