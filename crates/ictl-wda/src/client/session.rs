//! [`WdaClient`]: The transport, the XCTest session, stall detection and the idle-wait settings

use super::*;

impl<T: Transport> WdaClient<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            session: None,
            screen: None,
            screen_at: None,
            rotation_unsupported: false,
            lock_state_trusted: false,
            idle_baseline: None,
            idle_current: None,
            idle_mode: IdleMode::Normal,
            fast_stream: false,
            fast_stream_applied: false,
            unanswered: AtomicU32::new(0),
            created_at: Instant::now(),
            last_xctest_ms: AtomicU64::new(0),
            snapshot_level: 0,
            snapshot_applied: None,
            snapshot_read: 0,
            detection_point_set: false,
        }
    }

    /// The viewer connects its picture stream over the same route as this client.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub(super) async fn call(&self, method: &str, path: &str, body: Option<Value>, timeout: Duration) -> Result<Value> {
        self.call_or_abandon(method, path, body, timeout, None).await
    }

    /// [`Self::call`]；`abandon` 是会话号时，请求没有应答就先结束这个会话，再判断 WDA 是不是卡死了（见 [`Self::in_session`]）
    pub(super) async fn call_or_abandon(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
        abandon: Option<&str>,
    ) -> Result<Value> {
        // `/status` 不经 XCTest：WDA 半死时它照样应答，不能拿它算 WDA 还活着
        if path == "/status" {
            return self.send(method, path, body, timeout).await;
        }
        self.gate()?;
        let r = self.send(method, path, body, timeout).await;
        // `/wda/apps/launchUnattached` goes through LSApplicationWorkspace rather than XCTest, so its answer does not
        // prove the XCTest runner is responsive.
        let is_xctest = path != "/wda/apps/launchUnattached";
        let no_answer = r.as_ref().is_err_and(WdaError::no_answer);
        let did_answer = answered(&r);
        self.settle(no_answer, did_answer, timeout, abandon, is_xctest).await;
        r
    }

    /// Rejects XCTest requests immediately once WDA has been marked stalled, so callers do not queue up full-timeout
    /// calls while waiting for the daemon to restart WDA.
    ///
    /// Kept separate from [`Self::settle`] (instead of a generic closure-taking async wrapper) so `WdaClient` futures
    /// stay shallow and do not push `ictl-daemon` over rustc's default recursion limit on Windows targets.
    pub(super) fn gate(&self) -> Result<()> {
        // 已判定卡死：不再发、不再一次次等超时（一个工具调用里接连几个请求，每个都等满时限的话，
        // 设备会被占好几分钟，守护进程没机会重启 WDA）
        if let Some(reason) = self.stall_reason() {
            let why = reason.describe();
            return Err(WdaError::Unavailable(ictl_l10n::textf!(
                "WDA 卡死判定：{why}，等守护进程重启它",
                "WDA is considered stuck: {why}; waiting for the daemon to restart it"
            )));
        }
        Ok(())
    }

    /// Updates `unanswered` stall tracking and (when `is_xctest`) [`Self::last_xctest_ms`] after a non-`/status`
    /// request completes: resets on any answer (`did_answer`), or on `no_answer` optionally abandons the session,
    /// increments `unanswered`, and issues a short `/wda/activeAppInfo` probe after long unanswered requests.
    pub(super) async fn settle(
        &self,
        no_answer: bool,
        did_answer: bool,
        timeout: Duration,
        abandon: Option<&str>,
        is_xctest: bool,
    ) {
        if no_answer {
            if let Some(sid) = abandon {
                self.delete_session(sid).await;
            }
            let n = self.unanswered.fetch_add(1, Ordering::Relaxed) + 1;
            // 长请求未应答，补一次短探测；保留实际计数，不把两个请求写成三次无应答。
            if n < STALL_LIMIT && timeout > XCTEST_PROBE_TIMEOUT {
                match self.send("GET", "/wda/activeAppInfo", None, XCTEST_PROBE_TIMEOUT).await {
                    Err(p) if p.no_answer() => {
                        self.unanswered.store((n + 1) | UNANSWERED_PROBE, Ordering::Relaxed);
                    }
                    reply if answered(&reply) => {
                        self.unanswered.store(0, Ordering::Relaxed);
                        self.record_xctest_answer_at(Instant::now());
                    }
                    _ => {}
                }
            }
        } else if did_answer {
            self.unanswered.store(0, Ordering::Relaxed);
            if is_xctest {
                self.record_xctest_answer_at(Instant::now());
            }
        }
    }

    fn record_xctest_answer_at(&self, now: Instant) {
        let elapsed_ms = now.saturating_duration_since(self.created_at).as_millis().min(u64::MAX as u128 - 1) as u64;
        self.last_xctest_ms.store(elapsed_ms + 1, Ordering::Relaxed);
    }

    /// Whether a real XCTest request (never `/status` or `/wda/apps/launchUnattached`) received an answer within
    /// `window`. Used by the supervisor to skip redundant `GET /wda/activeAppInfo` probes when `unanswered() == 0`.
    pub fn xctest_answered_within(&self, window: Duration) -> bool {
        self.xctest_answered_within_at(window, Instant::now())
    }

    pub(crate) fn xctest_answered_within_at(&self, window: Duration, now: Instant) -> bool {
        let raw = self.last_xctest_ms.load(Ordering::Relaxed);
        if raw == 0 {
            return false;
        }
        let at_ms = raw - 1;
        let now_ms = now.saturating_duration_since(self.created_at).as_millis().min(u64::MAX as u128) as u64;
        Duration::from_millis(now_ms.saturating_sub(at_ms)) < window
    }

    /// 连续三次无应答，或长请求和其短探测均无应答时，后续请求不再发送，等待守护进程恢复。
    pub fn stalled(&self) -> bool {
        self.stall_reason().is_some()
    }

    /// 读取一致的计数与判定原因；`/status` 的响应不参与此状态。
    pub fn stall_reason(&self) -> Option<StallReason> {
        let state = self.unanswered.load(Ordering::Relaxed);
        if state & UNANSWERED_PROBE != 0 {
            Some(StallReason::LongRequestAndProbe)
        } else if state >= STALL_LIMIT {
            Some(StallReason::ConsecutiveRequests(state))
        } else {
            None
        }
    }

    /// 实际连续无应答次数，不含判定标记。
    pub fn unanswered(&self) -> u32 {
        self.unanswered.load(Ordering::Relaxed) & !UNANSWERED_PROBE
    }

    /// Maps transport-level `io::Error` into [`WdaError`] (shared by generic JSON calls and `/screenshot`).
    pub(super) fn transport_error(method: &str, path: &str, e: std::io::Error) -> WdaError {
        match e.kind() {
            std::io::ErrorKind::TimedOut => WdaError::Timeout(e.to_string().into()),
            crate::http::WRITE_FAILED if acts(method, path) => WdaError::Write(e.to_string().into()),
            crate::http::AFTER_SENT => WdaError::Interrupted(e.to_string().into()),
            _ => WdaError::Unavailable(e.to_string().into()),
        }
    }

    pub(super) async fn send(&self, method: &str, path: &str, body: Option<Value>, timeout: Duration) -> Result<Value> {
        let body = body.map(|b| b.to_string().into_bytes());
        let (status, raw) = self
            .transport
            .send_body(method, path, body, timeout)
            .await
            .map_err(|e| Self::transport_error(method, path, e))?;
        let v: Value = match serde_json::from_slice(raw.as_bytes()) {
            Ok(v) => v,
            Err(_) if status >= 400 => {
                return Err(WdaError::Remote { kind: "http".into(), message: status.to_string() });
            }
            Err(e) => {
                return Err(WdaError::Interrupted(ictl_l10n::textf!(
                    "响应不是 JSON：{e}",
                    "response is not JSON: {e}"
                )));
            }
        };
        if let Some(err) = v.get("value").and_then(|x| x.get("error")).and_then(|e| e.as_str()) {
            let msg = v["value"].get("message").and_then(|m| m.as_str()).unwrap_or_default();
            return Err(WdaError::Remote {
                kind: err.to_owned(),
                message: msg.lines().next().unwrap_or_default().to_owned(),
            });
        }
        // Older runners may return a JSON 404 without a W3C value.error.
        if status >= 400 {
            return Err(WdaError::Remote { kind: "http".into(), message: status.to_string() });
        }
        Ok(v)
    }

    pub(super) async fn get(&self, path: &str) -> Result<Value> {
        reply_value(self.call("GET", path, None, DEFAULT_TIMEOUT).await?)
    }

    pub(super) async fn session_id(&mut self) -> Result<String> {
        let id = match &self.session {
            Some(s) => s.clone(),
            None => {
                let r = self
                    .call("POST", "/session", Some(json!({"capabilities": {"alwaysMatch": {}}})), DEFAULT_TIMEOUT)
                    .await?;
                let id = r
                    .get("sessionId")
                    .and_then(|s| s.as_str())
                    .or_else(|| r["value"].get("sessionId").and_then(|s| s.as_str()))
                    .ok_or_else(|| {
                        WdaError::Unavailable(ictl_l10n::text!(
                            "创建会话没有返回 sessionId",
                            "creating a session returned no sessionId"
                        ))
                    })?
                    .to_owned();
                self.session = Some(id.clone());
                self.idle_current = None;
                self.snapshot_applied = Some(0);
                self.fast_stream_applied = false;
                id
            }
        };
        if self.fast_stream && !self.fast_stream_applied {
            // fixOrientation explicitly off: a WDA left running in the background keeps what an
            // older version set. Mark applied only after the request completes so cancelling a
            // background probe mid-flight (or a transient transport error) retries on the next call.
            let settings = json!({
                "mjpegServerFramerate": MJPEG_FPS,
                "mjpegScalingFactor": MJPEG_SCALE,
                "mjpegFixOrientation": false,
            });
            let path = format!("/session/{id}/appium/settings");
            match self.call("POST", &path, Some(json!({"settings": settings})), DEFAULT_TIMEOUT).await {
                Ok(_) => self.fast_stream_applied = true,
                Err(WdaError::Remote { kind, .. }) if kind != "invalid session id" => {
                    tracing::debug!("MJPEG settings: remote error ({kind})");
                    self.fast_stream_applied = true;
                }
                Err(e) => {
                    tracing::debug!("MJPEG settings: {e}");
                }
            }
        }
        Ok(id)
    }

    /// 带会话的请求；会话失效时重建一次再试。
    ///
    /// 改变手机状态的请求（`acts`）没有应答时，马上结束这个会话（`DELETE /session/:id`，WDA 16.15.3 不排队处理它）：
    /// WDA 在主线程上一个一个处理请求，我们不等了它还会接着做。排在慢请求后面的点击、滑动会在报了失败之后很久才落到屏幕上
    /// （Poki 在真机上见过）。结束会话后，这个会话里还在排队的请求 WDA 直接回「会话不存在」，不再执行；正在执行的那个照样做完。
    /// 下一个请求开新会话
    pub async fn in_session(
        &mut self,
        method: &str,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<Value> {
        for attempt in 0..2 {
            let input = acts(method, path);
            let sid = self.session_id().await.map_err(|e| if input { e.before_input() } else { e })?;
            let abandon = input.then_some(sid.as_str());
            let r =
                self.call_or_abandon(method, &format!("/session/{sid}{path}"), body.clone(), timeout, abandon).await;
            match r {
                Err(WdaError::Remote { kind, .. }) if attempt == 0 && kind == "invalid session id" => {
                    self.forget_session();
                }
                Err(e) if abandon.is_some() && e.no_answer() => {
                    self.forget_session();
                    return Err(e);
                }
                other => return other.and_then(reply_value),
            }
        }
        unreachable!()
    }

    /// 结束会话，不管结果：结束不了的会话 WDA 下次开会话时也会结束它
    pub(super) async fn delete_session(&self, sid: &str) {
        // send 而不是 call：WDA 卡死时也要发，也不算进卡死计数
        if let Err(e) = self.send("DELETE", &format!("/session/{sid}"), None, SESSION_DELETE_TIMEOUT).await {
            tracing::debug!("DELETE /session/{sid}: {e}");
        }
    }

    /// 会话已经结束（或要当作结束）：下一个请求开新会话，WDA 那时把设置重置成默认
    pub(super) fn forget_session(&mut self) {
        self.session = None;
        self.idle_current = None;
        self.idle_mode = IdleMode::Normal;
        self.fast_stream_applied = false;
    }

    pub(super) async fn post(&mut self, path: &str, body: Value) -> Result<Value> {
        self.in_session("POST", path, Some(body), DEFAULT_TIMEOUT).await
    }

    pub async fn ready(&self) -> Result<bool> {
        Ok(self.status().await?["value"]["ready"] == true)
    }

    pub(crate) async fn status(&self) -> Result<Value> {
        self.call("GET", "/status", None, Duration::from_secs(5)).await
    }

    /// WDA 还能不能经 XCTest 办事：问一次前台 App，限时 [`XCTEST_PROBE_TIMEOUT`]。
    /// `/status` 不经 XCTest，WDA 半死（iPad 真机：`/status` 照常 200，前台 App、截图、读元素、`/wda/locked` 全部超时）时
    /// 它照样报 ready；这一问才看得出来
    pub async fn xctest_responsive(&self) -> Result<()> {
        self.call("GET", "/wda/activeAppInfo", None, XCTEST_PROBE_TIMEOUT).await.map(drop)
    }

    pub async fn idle_settings(&mut self) -> Result<IdleSettings> {
        let v = self.in_session("GET", "/appium/settings", None, DEFAULT_TIMEOUT).await?;
        Ok(IdleSettings {
            wait_for_idle_timeout: v["waitForIdleTimeout"].as_f64().unwrap_or(10.0),
            animation_cool_off_timeout: v["animationCoolOffTimeout"].as_f64().unwrap_or(2.0),
        })
    }

    pub async fn set_idle_settings(&mut self, s: IdleSettings) -> Result<()> {
        if self.idle_current == Some(s) {
            self.idle_mode = IdleMode::Normal;
            return Ok(());
        }
        // not known if this fails
        self.idle_current = None;
        let body = json!({"settings": {"waitForIdleTimeout": s.wait_for_idle_timeout, "animationCoolOffTimeout": s.animation_cool_off_timeout}});
        self.post("/appium/settings", body).await?;
        self.idle_current = Some(s);
        self.idle_mode = IdleMode::Normal;
        Ok(())
    }
}

/// The `value` member of a WDA reply. A reply that isn't a JSON object carrying one (a transport answering 200 with
/// `[]`) is a protocol error; `Value`'s mutable index would panic on it. `{"value":null}` stays a valid no-result.
fn reply_value(mut reply: Value) -> Result<Value> {
    if let Some(value) = reply.get_mut("value") {
        return Ok(value.take());
    }
    let shown: String = reply.to_string().chars().take(64).collect();
    Err(WdaError::Remote {
        kind: "protocol".into(),
        message: ictl_l10n::trf!(
            "WDA 的应答不是带 value 的 JSON 对象：{shown}",
            "WDA replied with something other than a JSON object with value: {shown}"
        ),
    })
}
