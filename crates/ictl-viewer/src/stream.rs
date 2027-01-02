//! The answers that go on: the phone's picture, a task's events, a task's lease. Each checks what it needs first
//! (and answers an error as an ordinary answer), then streams from a handler on a [`Pipe`] ([`super::pipe`]), which
//! ends with the connection, and when the token it logged in with goes (the answer is cut off, see
//! [`super::server`]).

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::events::personalize_event;
use super::pipe::{Pipe, streamed};
use super::server::{Reply, in_lang, json_reply, reply, reply_with, stream, stream_with};
use super::{Ctx, FeedGuard, Head, Pass, protocol, sse};

/// `GET /stream` (MJPEG) or `/video` (H.264, or the phone's own HEVC with `src=device`) of the device the page shows
pub(super) async fn picture(ctx: Arc<Ctx>, head: &Head, feed: Option<FeedGuard>) -> Reply {
    // the device the page shows (`?udid=`), so a page that hasn't noticed a switch keeps its own picture instead of
    // silently showing another phone. Looked up again each time: after a replug usbmuxd gives the device a new id
    let udid = head.query("udid").filter(|u| !u.is_empty()).unwrap_or_else(|| ctx.udid());
    if udid.is_empty() {
        return reply(503, "text/plain", "no device yet");
    }
    // the page's low-bandwidth mode (`?low=1`): the phone's own video at a lower bitrate (for every page on that
    // phone, see `ictl_protocol::LOW_BANDWIDTH`), the H.264 picture at a higher quantizer (this page's only)
    let low = head.query("low").as_deref() == Some("1");
    let lang = head.lang;
    if head.path == "/video" && head.query("src").as_deref() == Some("device") {
        if !ctx.device_video_allowed {
            return reply(404, "text/plain", "turned off by IPHONE_CONTROL_VIEWER_CODEC");
        }
        return match ictl_video::device::open(&ctx.socket, &udid, low).await {
            Err(e) => {
                // 404 disables this codec on the page. Only a known older OS on this same phone is permanent.
                let snapshot = ictl_protocol::daemon_snapshot_timeout(&ctx.socket, Duration::from_secs(2)).await;
                let unsupported = matches!(snapshot, Ok(s) if s.device.as_ref().is_some_and(|d|
                    d.udid.eq_ignore_ascii_case(&udid) && (1..27).contains(&d.major_version())));
                reply(if unsupported { 404 } else { 503 }, "text/plain; charset=utf-8", e)
            }
            Ok((src, w)) => {
                let acks = ctx.acks.clone();
                octet_stream(lang, move |pipe| async move {
                    let _feed = feed;
                    ictl_video::device::serve(src, w, acks, pipe.into_bytes_sink()).await;
                })
            }
        };
    }
    let video = if head.path == "/video" {
        match ctx.wait_video(Duration::from_secs(5)).await {
            crate::VideoState::Ready(e) if e.label().is_some() => Some(e),
            crate::VideoState::Probing => {
                return reply_with(503, "text/plain", "probing video encoders", &[("Retry-After", "1")]);
            }
            crate::VideoState::Ready(_) | crate::VideoState::Unavailable => {
                return reply(404, "text/plain", "no H.264 encoder");
            }
        }
    } else {
        None
    };
    // shared with the other pages on this phone: WDA captures a picture for each connection to its MJPEG port. The
    // daemon opens it (the viewer doesn't reach for the phone itself, D2) and passes WDA's answer on as it comes
    let socket = ctx.socket.clone();
    let connect = || async {
        match protocol::open_mjpeg_stream(&socket, Some(&udid)).await? {
            Ok(stream) => anyhow::Ok(stream),
            Err(why) => anyhow::bail!(why),
        }
    };
    let remote = match tokio::time::timeout(ictl_video::STREAM_IDLE, ctx.mjpeg.subscribe(&udid, connect)).await {
        Ok(Ok(r)) => r,
        // no WDA (iOS 27 driven natively, or WDA down): the phone's own HEVC video transcoded to H.264, for a page
        // that can't decode HEVC. Shared via `ctx.hevc` so multiple tabs watching the same phone use one daemon stream
        // and one ffmpeg transcoder instead of multiplying GPU/CPU load and exhausting `Slots`.
        _ if ctx.device_video_allowed && video.is_some() => {
            let Some(enc) = video else { unreachable!("checked") };
            // the screen in points, to cut the video's padding off by
            let points = ictl_protocol::daemon_snapshot_timeout(&ctx.socket, Duration::from_secs(2))
                .await
                .ok()
                .and_then(|s| s.display)
                .map(|d| (d.width, d.height));
            let qp = if low { enc.qp().max(ictl_video::LOW_BANDWIDTH_QP) } else { enc.qp() };
            let socket = ctx.socket.clone();
            let target_udid = udid.clone();
            let sub = match ctx
                .hevc
                .subscribe(&udid, low, enc, points, qp, &ctx.transcoders, || async move {
                    ictl_video::device::open(&socket, &target_udid, low).await
                })
                .await
            {
                Ok(s) => s,
                Err(ictl_video::transcode::SubscribeError::NoEncoder(e)) => {
                    return reply(404, "text/plain; charset=utf-8", e);
                }
                Err(ictl_video::transcode::SubscribeError::Busy) => {
                    return reply_with(
                        503,
                        "text/plain",
                        "too many pages transcoding the phone's video",
                        &[("Retry-After", "10")],
                    );
                }
                Err(ictl_video::transcode::SubscribeError::Stream(e)) => {
                    return reply(502, "text/plain; charset=utf-8", e);
                }
            };
            let acks = ctx.acks.clone();
            return octet_stream(lang, move |pipe| async move {
                let _feed = feed;
                ictl_video::transcode::serve_subscriber(sub, acks, pipe.into_bytes_sink()).await;
            });
        }
        _ => return reply(502, "text/plain", "device feed unavailable"),
    };
    let acks = ctx.acks.clone();
    match video {
        Some(enc) => {
            let qp = if low { enc.qp().max(ictl_video::LOW_BANDWIDTH_QP) } else { enc.qp() };
            octet_stream(lang, move |pipe| async move {
                let _feed = feed;
                ictl_video::serve(enc, qp, acks, remote, pipe.into_bytes_sink()).await;
            })
        }
        None => stream(
            "multipart/x-mixed-replace; boundary=ictl",
            streamed(move |pipe| {
                in_lang(lang, async move {
                    let _feed = feed;
                    ictl_video::serve_mjpeg(remote, pipe, ictl_video::STREAM_IDLE).await;
                })
            }),
        ),
    }
}

/// A binary stream (H.264, or the phone's own video) written by `handler`
fn octet_stream<F, Fut>(lang: Option<ictl_l10n::Lang>, handler: F) -> Reply
where
    F: FnOnce(Pipe) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    stream("application/octet-stream", streamed(move |pipe| in_lang(lang, handler(pipe))))
}

/// `GET /api/events`: on-demand, diff-deduplicated device/daemon/status/tasks SSE stream shared across pages.
/// Accepts either `X-Ictl-Lang` or `?lang=zh|en` (browsers cannot send custom headers on `EventSource`) and renders
/// localized channels (`daemon`, `offline`) per subscriber without duplicating daemon sampling.
pub(super) fn state_events(ctx: Arc<Ctx>, head: &Head, pass: &Pass) -> Reply {
    let lang = head.lang.or_else(|| head.query("lang").as_deref().and_then(ictl_l10n::parse));
    let login = pass.who.as_ref().map(|w| (w.name.clone(), w.role.name().to_owned()));
    stream(
        "text/event-stream",
        streamed(move |mut pipe| {
            in_lang(lang, async move {
                let effective_lang = ictl_l10n::lang();
                let (initial, mut rx) = ctx.events.subscribe(&ctx);
                let login_ref = login.as_ref().map(|(n, r)| (n.as_str(), r.as_str()));
                for ev in initial {
                    let frame = personalize_event(&ev, effective_lang, login_ref);
                    if pipe.write_all(frame.as_bytes()).await.is_err() {
                        return;
                    }
                }
                loop {
                    tokio::select! {
                        msg = rx.recv() => match msg {
                            Ok(ev) => {
                                let frame = personalize_event(&ev, effective_lang, login_ref);
                                if pipe.write_all(frame.as_bytes()).await.is_err() {
                                    return;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                for ev in ctx.events.snapshot() {
                                    let frame = personalize_event(&ev, effective_lang, login_ref);
                                    if pipe.write_all(frame.as_bytes()).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        },
                        _ = tokio::time::sleep(Duration::from_secs(15)) => {
                            if pipe.write_all(b": ping\n\n").await.is_err() {
                                return;
                            }
                        }
                    }
                }
            })
        }),
    )
}

/// The task's events so far, then new ones as they come (from the daemon), as server-sent events, until it is done
pub(super) fn events(head: &Head, mut tasks: protocol::TaskStream) -> Reply {
    let lang = head.lang;
    stream(
        "text/event-stream",
        streamed(move |mut pipe| {
            in_lang(lang, async move {
                loop {
                    tokio::select! {
                        e = tasks.next() => match e {
                            Some(e) => {
                                if pipe.write_all(sse(&e).as_bytes()).await.is_err() || e.event == "done" {
                                    return;
                                }
                            }
                            // the daemon went away (restarting): the page reconnects
                            None => return,
                        },
                        // a comment now and then finds a page that went away
                        _ = tokio::time::sleep(Duration::from_secs(15)) => {
                            if pipe.write_all(b": ping\n\n").await.is_err() {
                                return;
                            }
                        }
                    }
                }
            })
        }),
    )
}

struct CloseTaskMcpOnDrop {
    sessions: Option<ictl_mcp::HttpSessions>,
    id_key: String,
    tok_key: String,
    closed: bool,
}

impl CloseTaskMcpOnDrop {
    async fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        if let Some(sessions) = &self.sessions {
            sessions.close_task(&self.id_key).await;
            sessions.close_task(&self.tok_key).await;
        }
    }
}

impl Drop for CloseTaskMcpOnDrop {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        if let Some(sessions) = self.sessions.take() {
            let id_key = std::mem::take(&mut self.id_key);
            let tok_key = std::mem::take(&mut self.tok_key);
            tokio::spawn(async move {
                sessions.close_task(&id_key).await;
                sessions.close_task(&tok_key).await;
            });
        }
    }
}

/// `POST /api/agent/tasks/open` (docs/task-control.md 7.6): a task opened from another machine, as `task_open` on
/// the socket. The answer is server-sent events: `opened` with `{id, token}` first, then the task's events until it
/// ends. The connection is the task's lease: when the client goes away before the task ended, it is abandoned (the
/// handler, holding the lease, is dropped with the connection). `by`: the login token's name, the task's owner unless
/// the request names one
pub(super) async fn open_task(ctx: &Ctx, head: &Head, b: &Value, by: &str) -> Reply {
    let title = b["title"].as_str().unwrap_or_default();
    let owner = b["owner"].as_str().map(str::trim).filter(|o| !o.is_empty()).unwrap_or(by);
    let apps: Vec<String> = match &b["apps"] {
        Value::Null => Vec::new(),
        Value::Array(a) if a.iter().all(Value::is_string) => {
            a.iter().filter_map(Value::as_str).map(str::to_owned).collect()
        }
        _ => return json_reply(400, &json!({"ok": false, "message": "apps must be a list of strings"})),
    };
    let mode = match &b["mode"] {
        Value::Null => protocol::ControlMode::Drive,
        Value::String(s) => match protocol::ControlMode::parse(s) {
            Some(m) => m,
            None => {
                return json_reply(
                    400,
                    &json!({"ok": false, "message": ictl_l10n::tr!("无效的控制模式：只支持 drive / dry_run / guide / read_only", "Invalid control mode: expected drive, dry_run, guide, or read_only")}),
                );
            }
        },
        _ => return json_reply(400, &json!({"ok": false, "message": "mode must be a string"})),
    };
    let (opened, mut lease) =
        match protocol::open_task_with_mode(&ctx.socket, title, owner, &apps, mode, head.device.as_deref()).await {
            Ok(o) => o,
            Err(m) => return json_reply(409, &json!({"ok": false, "message": m})),
        };
    let first =
        format!("event: opened\ndata: {}\n\n", json!({"id": opened.id, "token": opened.token, "mode": mode.as_str()}));
    let lang = head.lang;
    let mut mcp_guard = CloseTaskMcpOnDrop {
        sessions: ctx.mcp_sessions.clone(),
        id_key: format!("id:{}", opened.id),
        tok_key: crate::auth::task_token_key(&opened.token),
        closed: false,
    };
    stream_with(
        "text/event-stream",
        streamed(move |mut pipe| {
            in_lang(lang, async move {
                if pipe.write_all(first.as_bytes()).await.is_err() {
                    mcp_guard.close().await;
                    return;
                }
                loop {
                    tokio::select! {
                        e = lease.next() => match e {
                            Some(e) => {
                                if pipe.write_all(sse(&e).as_bytes()).await.is_err() || e.event == "done" {
                                    mcp_guard.close().await;
                                    return;
                                }
                            }
                            // the daemon went away (restarting): the task was interrupted, which the client learns
                            // from the end
                            None => {
                                mcp_guard.close().await;
                                return;
                            }
                        },
                        // a comment now and then keeps proxies from closing a quiet connection
                        _ = tokio::time::sleep(Duration::from_secs(15)) => {
                            if pipe.write_all(b": ping\n\n").await.is_err() {
                                mcp_guard.close().await;
                                return;
                            }
                        }
                    }
                }
            })
        }),
        &[(ictl_mcp::MODE_GUARD_HEADER, "1")],
    )
}
