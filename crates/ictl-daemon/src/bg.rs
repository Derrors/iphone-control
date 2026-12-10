//! Managed background task groups and unified shutdown cancellation for [`crate::core::Daemon`].
//!
//! Daemon background tasks fall into three explicit shutdown policies:
//! 1. **Abort on shutdown** (`abort_group`): fire-and-forget async work that should stop immediately once shutdown
//!    begins (background USB metadata probes, automatic re-sign / cert-heal wrappers, `LINK_RETRY` wake timers, and
//!    `Viewer::drop` cleanup). Once [`BackgroundTasks::cancel`] is called, new spawns into this group are rejected and
//!    their futures are dropped immediately outside the lock.
//! 2. **Bounded drain then abort** (`drain_group`): outbound notification deliveries (`notify::send`). Unlike
//!    `abort_group`, `drain_group` continues accepting notifications emitted during shutdown until
//!    [`BackgroundTasks::shutdown_drain`] begins, then waits up to [`NOTIFY_DRAIN`] before aborting stragglers.
//! 3. **Intentionally detached** (not placed in `BackgroundTasks`): blocking re-signing / Apple session check threads
//!    (which move `Pass` / `ResignGuard` / leader `FileLock` into `spawn_blocking` and rely on process-exit lease
//!    cleanup) and the independent `watchdog` OS thread.
//!
//! To prevent unbounded handle growth during 24×7 operation, every spawn eagerly reaps already-completed tasks via
//! [`JoinSet::try_join_next`], logging any task panic with `tracing::warn!` rather than swallowing it silently.

use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;

/// Bounded shutdown drain budget for outbound notifications (`notify::send`).
///
/// Fits within the 30 s systemd `TimeoutStopSec` / launchd `ExitTimeOut` budget alongside
/// `SHUTDOWN_CONN_DRAIN` (3 s) and `EXIT_DRAIN` (20 s).
pub(crate) const NOTIFY_DRAIN: Duration = Duration::from_secs(2);

/// Logs a warning whenever a joined task exited due to a panic so panics are never silently swallowed.
pub(crate) fn log_join_error(kind: &str, res: Result<(), JoinError>) {
    if let Err(e) = res
        && e.is_panic()
    {
        tracing::warn!("{kind} panicked: {e}");
    }
}

fn reap_completed(kind: &str, tasks: &mut JoinSet<()>) {
    while let Some(res) = tasks.try_join_next() {
        log_join_error(kind, res);
    }
}

#[derive(Default)]
struct TaskGroup {
    closed: bool,
    tasks: JoinSet<()>,
}

/// Coordinates daemon shutdown cancellation and tracks managed background tasks in two explicit groups.
#[derive(Default)]
pub(crate) struct BackgroundTasks {
    cancel: CancellationToken,
    abort_group: Mutex<TaskGroup>,
    drain_group: Mutex<TaskGroup>,
}

impl Drop for BackgroundTasks {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl BackgroundTasks {
    /// Returns a clone of the shared daemon shutdown token (used by control connections and streams).
    pub(crate) fn token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Signals shutdown to all token holders and closes `abort_group` against new spawns.
    ///
    /// Idempotent. Does **not** close `drain_group`, so notifications emitted during shutdown are still accepted
    /// until [`Self::shutdown_drain`] starts.
    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
        self.abort_group.lock().unwrap_or_else(|p| p.into_inner()).closed = true;
    }

    #[cfg(test)]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Spawns a `Send` background task into the abort-on-shutdown group.
    ///
    /// Reaps any already-finished tasks first. Returns `false` (dropping `fut` outside the lock) once
    /// [`Self::cancel`] or [`Self::shutdown_abort`] has run.
    pub(crate) fn spawn_abort<F>(&self, fut: F) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut g = self.abort_group.lock().unwrap_or_else(|p| p.into_inner());
        reap_completed("background task", &mut g.tasks);
        if g.closed || self.cancel.is_cancelled() {
            drop(g);
            drop(fut);
            return false;
        }
        g.tasks.spawn(fut);
        true
    }

    /// Spawns a `!Send` task on the current `LocalSet` into the abort-on-shutdown group.
    ///
    /// Reaps any already-finished tasks first. Returns `false` (dropping `fut` outside the lock) once
    /// [`Self::cancel`] or [`Self::shutdown_abort`] has run.
    pub(crate) fn spawn_local_abort<F>(&self, fut: F) -> bool
    where
        F: Future<Output = ()> + 'static,
    {
        let mut g = self.abort_group.lock().unwrap_or_else(|p| p.into_inner());
        reap_completed("background task", &mut g.tasks);
        if g.closed || self.cancel.is_cancelled() {
            drop(g);
            drop(fut);
            return false;
        }
        g.tasks.spawn_local(fut);
        true
    }

    /// Spawns a `Send` background task into the bounded-drain group (e.g. outbound notifications).
    ///
    /// Reaps any already-finished tasks first. Continues accepting tasks after [`Self::cancel`] so shutdown-time
    /// notifications are not lost; returns `false` only once [`Self::shutdown_drain`] has begun.
    pub(crate) fn spawn_drain<F>(&self, fut: F) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut g = self.drain_group.lock().unwrap_or_else(|p| p.into_inner());
        reap_completed("notification task", &mut g.tasks);
        if g.closed {
            drop(g);
            drop(fut);
            return false;
        }
        g.tasks.spawn(fut);
        true
    }

    /// Cancels and aborts all tasks in `abort_group`, awaiting their termination and logging any panics.
    pub(crate) async fn shutdown_abort(&self) {
        self.cancel();
        let mut tasks = {
            let mut g = self.abort_group.lock().unwrap_or_else(|p| p.into_inner());
            g.closed = true;
            std::mem::take(&mut g.tasks)
        };
        tasks.abort_all();
        while let Some(res) = tasks.join_next().await {
            log_join_error("background task", res);
        }
    }

    /// Closes `drain_group`, waits up to `budget` for in-flight tasks to finish, then aborts any stragglers.
    pub(crate) async fn shutdown_drain(&self, budget: Duration) {
        let mut tasks = {
            let mut g = self.drain_group.lock().unwrap_or_else(|p| p.into_inner());
            g.closed = true;
            std::mem::take(&mut g.tasks)
        };
        let _ = tokio::time::timeout(budget, async {
            while let Some(res) = tasks.join_next().await {
                log_join_error("notification task", res);
            }
        })
        .await;
        tasks.abort_all();
        while let Some(res) = tasks.join_next().await {
            log_join_error("notification task", res);
        }
    }

    #[cfg(test)]
    pub(crate) fn abort_len(&self) -> usize {
        self.abort_group.lock().unwrap_or_else(|p| p.into_inner()).tasks.len()
    }

    #[cfg(test)]
    pub(crate) fn drain_len(&self) -> usize {
        self.drain_group.lock().unwrap_or_else(|p| p.into_inner()).tasks.len()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// Minimal `tracing::Subscriber` that captures `WARN` messages so tests can verify panics are logged.
    struct WarnCapture(Arc<Mutex<Vec<String>>>);

    struct MsgVisitor(String);
    impl tracing::field::Visit for MsgVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "message" {
                self.0 = value.to_owned();
            }
        }
    }

    impl tracing::Subscriber for WarnCapture {
        fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
            *meta.level() <= tracing::Level::WARN
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                let mut v = MsgVisitor(String::new());
                event.record(&mut v);
                self.0.lock().unwrap().push(v.0);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Spawning repeatedly reaps already-completed handles via `try_join_next()` (preventing 24x7 memory growth),
    /// and any panicked task is logged at `WARN` level rather than swallowed silently.
    #[tokio::test]
    async fn bg_tasks_reap_completed_entries_on_spawn_without_unbounded_growth() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let bg = BackgroundTasks::default();
                let done = Arc::new(AtomicUsize::new(0));

                for i in 0..20 {
                    let c = done.clone();
                    let spawned = if i % 2 == 0 {
                        bg.spawn_abort(async move {
                            c.fetch_add(1, Ordering::SeqCst);
                        })
                    } else {
                        bg.spawn_local_abort(async move {
                            c.fetch_add(1, Ordering::SeqCst);
                        })
                    };
                    assert!(spawned);
                    let c2 = done.clone();
                    assert!(bg.spawn_drain(async move {
                        c2.fetch_add(1, Ordering::SeqCst);
                    }));
                    // Let each wave finish before the next spawn reaps it.
                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                    }
                }

                // Trigger one final reap on both groups and verify handles did not accumulate.
                assert!(bg.spawn_abort(async {}));
                assert!(bg.spawn_drain(async {}));
                assert!(bg.abort_len() <= 1, "abort_group leaked completed handles: {}", bg.abort_len());
                assert!(bg.drain_len() <= 1, "drain_group leaked completed handles: {}", bg.drain_len());
                assert_eq!(done.load(Ordering::SeqCst), 40);

                // Panicking tasks must emit a WARN log when reaped, without poisoning either group.
                let warns = Arc::new(Mutex::new(Vec::<String>::new()));
                let _guard = tracing::subscriber::set_default(WarnCapture(warns.clone()));

                let p1 = Arc::new(tokio::sync::Notify::new());
                let p1_tx = p1.clone();
                assert!(bg.spawn_local_abort(async move {
                    p1_tx.notify_one();
                    panic!("simulated bg abort-group panic");
                }));
                p1.notified().await;
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                // Reap via subsequent spawn.
                assert!(bg.spawn_abort(async {}));

                let p2 = Arc::new(tokio::sync::Notify::new());
                let p2_tx = p2.clone();
                assert!(bg.spawn_drain(async move {
                    p2_tx.notify_one();
                    panic!("simulated bg drain-group panic");
                }));
                p2.notified().await;
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                bg.shutdown_abort().await;
                bg.shutdown_drain(Duration::from_secs(1)).await;

                let captured = warns.lock().unwrap().clone();
                assert!(
                    captured.iter().any(|m| m.contains("background task panicked")),
                    "expected WARN for abort-group panic, got: {captured:?}"
                );
                assert!(
                    captured.iter().any(|m| m.contains("notification task panicked")),
                    "expected WARN for drain-group panic, got: {captured:?}"
                );
            })
            .await;
    }

    /// `cancel()` flips the shared token and rejects new `abort_group` spawns (both `Send` and `!Send`), while
    /// `drain_group` still accepts shutdown-time notifications until `shutdown_drain()`; `shutdown_abort()` aborts
    /// all running `abort_group` tasks promptly.
    #[tokio::test]
    async fn bg_tasks_shutdown_aborts_abort_group_and_rejects_post_cancel_spawns() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let bg = BackgroundTasks::default();
                let tok = bg.token();
                assert!(!tok.is_cancelled());

                let send_entered = Arc::new(tokio::sync::Notify::new());
                let send_dropped = Arc::new(AtomicBool::new(false));
                {
                    let e = send_entered.clone();
                    let d = send_dropped.clone();
                    assert!(bg.spawn_abort(async move {
                        let _flag = DropFlag(d);
                        e.notify_one();
                        std::future::pending::<()>().await;
                    }));
                }

                let local_entered = Arc::new(tokio::sync::Notify::new());
                let local_dropped = Arc::new(AtomicBool::new(false));
                {
                    let e = local_entered.clone();
                    let d = local_dropped.clone();
                    assert!(bg.spawn_local_abort(async move {
                        let _flag = DropFlag(d);
                        e.notify_one();
                        std::future::pending::<()>().await;
                    }));
                }

                tokio::time::timeout(Duration::from_secs(1), send_entered.notified()).await.unwrap();
                tokio::time::timeout(Duration::from_secs(1), local_entered.notified()).await.unwrap();

                bg.cancel();
                assert!(tok.is_cancelled(), "shared CancellationToken must be cancelled");

                // Post-cancel abort_group spawns must be rejected without running, dropping captured guards cleanly.
                let ran_send = Arc::new(AtomicBool::new(false));
                let dropped_send = Arc::new(AtomicBool::new(false));
                {
                    let r = ran_send.clone();
                    let d = dropped_send.clone();
                    let guard = DropFlag(d);
                    assert!(!bg.spawn_abort(async move {
                        let _g = guard;
                        r.store(true, Ordering::SeqCst);
                    }));
                }
                let ran_local = Arc::new(AtomicBool::new(false));
                let dropped_local = Arc::new(AtomicBool::new(false));
                {
                    let r = ran_local.clone();
                    let d = dropped_local.clone();
                    let guard = DropFlag(d);
                    assert!(!bg.spawn_local_abort(async move {
                        let _g = guard;
                        r.store(true, Ordering::SeqCst);
                    }));
                }
                assert!(dropped_send.load(Ordering::SeqCst));
                assert!(dropped_local.load(Ordering::SeqCst));

                // Drain-group notifications emitted after cancel() must still be accepted and executed.
                let post_cancel_notify = Arc::new(AtomicBool::new(false));
                {
                    let f = post_cancel_notify.clone();
                    assert!(
                        bg.spawn_drain(async move {
                            f.store(true, Ordering::SeqCst);
                        }),
                        "drain_group must keep accepting shutdown-time notifications after cancel()"
                    );
                }

                tokio::time::timeout(Duration::from_secs(1), bg.shutdown_abort())
                    .await
                    .expect("shutdown_abort must abort parked tasks promptly");
                assert!(send_dropped.load(Ordering::SeqCst), "spawn_abort task must be aborted");
                assert!(local_dropped.load(Ordering::SeqCst), "spawn_local_abort task must be aborted");
                assert_eq!(bg.abort_len(), 0);
                assert!(!ran_send.load(Ordering::SeqCst));
                assert!(!ran_local.load(Ordering::SeqCst));

                bg.shutdown_drain(Duration::from_secs(1)).await;
                assert!(post_cancel_notify.load(Ordering::SeqCst));
            })
            .await;
    }

    /// `shutdown_drain(budget)` waits for fast notifications (including those emitted after `cancel()`), aborts hung
    /// notifications once `budget` elapses, and rejects further `spawn_drain` calls afterwards.
    #[tokio::test]
    async fn bg_tasks_shutdown_drain_waits_bounded_and_aborts_hung_tasks() {
        let bg = BackgroundTasks::default();
        let fast_done = Arc::new(AtomicBool::new(false));
        let hung_entered = Arc::new(tokio::sync::Notify::new());
        let hung_dropped = Arc::new(AtomicBool::new(false));

        {
            let f = fast_done.clone();
            assert!(bg.spawn_drain(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                f.store(true, Ordering::SeqCst);
            }));
        }
        {
            let e = hung_entered.clone();
            let d = hung_dropped.clone();
            assert!(bg.spawn_drain(async move {
                let _flag = DropFlag(d);
                e.notify_one();
                std::future::pending::<()>().await;
            }));
        }
        hung_entered.notified().await;

        // Shutdown begins (`cancel()`): another notification emitted before `shutdown_drain` must also flush.
        bg.cancel();
        let shutdown_notify_done = Arc::new(AtomicBool::new(false));
        {
            let f = shutdown_notify_done.clone();
            assert!(bg.spawn_drain(async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                f.store(true, Ordering::SeqCst);
            }));
        }

        let start = tokio::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(1), bg.shutdown_drain(Duration::from_millis(120)))
            .await
            .expect("shutdown_drain must finish within budget and abort hung tasks");
        let elapsed = start.elapsed();

        assert!(fast_done.load(Ordering::SeqCst), "fast notification must finish within drain budget");
        assert!(
            shutdown_notify_done.load(Ordering::SeqCst),
            "post-cancel notification must finish within drain budget"
        );
        assert!(hung_dropped.load(Ordering::SeqCst), "hung notification must be aborted after budget elapses");
        assert!(elapsed >= Duration::from_millis(100), "must actually wait for drain budget, elapsed={elapsed:?}");
        assert_eq!(bg.drain_len(), 0);

        // Once shutdown_drain has started, new drain_group spawns are rejected.
        let late_ran = Arc::new(AtomicBool::new(false));
        {
            let f = late_ran.clone();
            assert!(!bg.spawn_drain(async move {
                f.store(true, Ordering::SeqCst);
            }));
        }
        tokio::task::yield_now().await;
        assert!(!late_ran.load(Ordering::SeqCst));
    }

    /// `Daemon::shutdown()` enforces the full shutdown contract:
    /// - aborts managed `bg` (`abort_group`), `claimer`, `rotation`, and `g.dev.log_capture`;
    /// - rejects post-cancel `Viewer::drop` spawns;
    /// - drains `drain_group` notifications within budget;
    /// - does NOT block on or release an intentionally detached `spawn_blocking` re-sign thread holding
    ///   `Pass(Long::Resign)` + `ResignGuard` (both stay occupied until the blocking thread finishes).
    #[tokio::test]
    async fn daemon_shutdown_aborts_managed_tasks_clears_log_capture_and_detaches_blocking_resign() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (d, dir) = crate::core::tests::test_daemon("shutdown-lifecycle");

                // 1. Managed bg abort_group tasks (Send + !Send).
                let bg_send_entered = Arc::new(tokio::sync::Notify::new());
                let bg_send_dropped = Arc::new(AtomicBool::new(false));
                {
                    let e = bg_send_entered.clone();
                    let f = bg_send_dropped.clone();
                    assert!(d.bg.spawn_abort(async move {
                        let _g = DropFlag(f);
                        e.notify_one();
                        std::future::pending::<()>().await;
                    }));
                }
                let bg_local_entered = Arc::new(tokio::sync::Notify::new());
                let bg_local_dropped = Arc::new(AtomicBool::new(false));
                {
                    let e = bg_local_entered.clone();
                    let f = bg_local_dropped.clone();
                    assert!(d.bg.spawn_local_abort(async move {
                        let _g = DropFlag(f);
                        e.notify_one();
                        std::future::pending::<()>().await;
                    }));
                }

                // 2. Claimer background retry task.
                let claim_entered = Arc::new(tokio::sync::Notify::new());
                let claim_dropped = Arc::new(AtomicBool::new(false));
                {
                    let e = claim_entered.clone();
                    let f = claim_dropped.clone();
                    d.claimer.start_with(
                        "00008130-00000000000000AA".into(),
                        Duration::from_secs(5),
                        Duration::ZERO,
                        d.wake.clone(),
                        move |_| {
                            let e = e.clone();
                            let f = f.clone();
                            async move {
                                let _g = DropFlag(f);
                                e.notify_one();
                                std::future::pending::<std::io::Result<crate::lease::Claim>>().await
                            }
                        },
                    );
                }

                // 3. RotationWatcher sampler task.
                let rot_entered = Arc::new(tokio::sync::Notify::new());
                let rot_dropped = Arc::new(AtomicBool::new(false));
                let _rot_rx = {
                    let e = rot_entered.clone();
                    let f = rot_dropped.clone();
                    d.rotation.watch(
                        Duration::from_millis(5),
                        Duration::from_millis(5),
                        Duration::from_millis(50),
                        move || {
                            let e = e.clone();
                            let f = f.clone();
                            async move {
                                let _g = DropFlag(f);
                                e.notify_one();
                                std::future::pending::<Option<u32>>().await
                            }
                        },
                        |_| false,
                    )
                };

                // 4. Active `g.dev.log_capture` task (#15 omission fix).
                let cap_entered = Arc::new(tokio::sync::Notify::new());
                let cap_dropped = Arc::new(AtomicBool::new(false));
                {
                    let e = cap_entered.clone();
                    let f = cap_dropped.clone();
                    let cap_task = tokio::spawn(async move {
                        let _g = DropFlag(f);
                        e.notify_one();
                        std::future::pending::<()>().await;
                    });
                    d.inner.lock().await.dev.log_capture =
                        Some(crate::devtools::Capture::for_test("00008130-00000000000000AA", cap_task));
                }

                // 5. Detached `spawn_blocking` re-sign thread inside an abort-group outer wrapper:
                //    once `(pass, resign_guard)` have moved into `spawn_blocking`, aborting the outer wrapper during
                //    `Daemon::shutdown()` must NOT block shutdown AND must keep both `ResignGuard` and `Long::Resign`
                //    held until the blocking thread finishes.
                let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
                let (blocking_done_tx, blocking_done_rx) = tokio::sync::oneshot::channel::<()>();
                let blocking_entered = Arc::new(tokio::sync::Notify::new());
                let wrapper_dropped = Arc::new(AtomicBool::new(false));
                {
                    let d2 = d.clone();
                    let entered = blocking_entered.clone();
                    let w_drop = wrapper_dropped.clone();
                    assert!(d.bg.spawn_local_abort(async move {
                        let _wf = DropFlag(w_drop);
                        let pass = d2.gate.admit(Some(crate::admission::Long::Resign)).unwrap();
                        let resign_guard = crate::supervise::resign::ResignGuard::acquire(&d2.resigning).unwrap();
                        let joined = tokio::task::spawn_blocking(move || {
                            let _held = (pass, resign_guard);
                            entered.notify_one();
                            let _ = release_rx.recv();
                            drop(_held);
                            let _ = blocking_done_tx.send(());
                        });
                        let _ = joined.await;
                    }));
                }

                // 6. Fast notification task in `drain_group`.
                let notify_done = Arc::new(AtomicBool::new(false));
                {
                    let f = notify_done.clone();
                    assert!(d.bg.spawn_drain(async move {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        f.store(true, Ordering::SeqCst);
                    }));
                }

                // Wait until every background task and the detached blocking re-sign thread are active.
                for n in
                    [&bg_send_entered, &bg_local_entered, &claim_entered, &rot_entered, &cap_entered, &blocking_entered]
                {
                    tokio::time::timeout(Duration::from_secs(2), n.notified()).await.unwrap();
                }
                assert!(d.claimer.has_task());
                assert!(d.rotation.is_running());
                assert!(d.is_resigning());
                assert_eq!(d.gate.in_progress(), 1);

                // Seed screen_viewers = 1 so dropping a Viewer after shutdown can prove Viewer::drop did not run.
                d.inner.lock().await.session.screen_viewers = 1;

                // Execute Daemon::shutdown() — must finish promptly without waiting for the blocked re-sign thread.
                tokio::time::timeout(Duration::from_secs(3), d.shutdown())
                    .await
                    .expect("Daemon::shutdown must not block on detached spawn_blocking re-sign thread");

                // Give aborted tokio::spawn tasks a scheduling turn to complete unwind.
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }

                assert!(d.bg.is_cancelled());
                assert!(bg_send_dropped.load(Ordering::SeqCst), "bg spawn_abort task must be aborted");
                assert!(bg_local_dropped.load(Ordering::SeqCst), "bg spawn_local_abort task must be aborted");
                assert!(wrapper_dropped.load(Ordering::SeqCst), "auto-resign outer wrapper must be aborted");
                assert!(claim_dropped.load(Ordering::SeqCst), "Claimer task must be aborted");
                assert!(!d.claimer.has_task(), "Claimer slot must be cleared");
                assert!(rot_dropped.load(Ordering::SeqCst), "RotationWatcher task must be aborted");
                assert!(!d.rotation.is_running(), "RotationWatcher must be stopped");
                assert!(d.inner.lock().await.dev.log_capture.is_none(), "log_capture must be cleared on shutdown");
                assert!(cap_dropped.load(Ordering::SeqCst), "log_capture task must be aborted on shutdown");
                assert!(notify_done.load(Ordering::SeqCst), "drain_group notification must complete within budget");

                // Critical invariant: detached blocking re-sign STILL holds ResignGuard and Long::Resign in Gate!
                assert!(
                    d.is_resigning(),
                    "aborting outer wrapper must not release ResignGuard held by blocking thread"
                );
                assert_eq!(
                    d.gate.in_progress(),
                    1,
                    "aborting outer wrapper must not release Pass(Long::Resign) held by blocking thread"
                );
                assert!(d.gate.check_open().is_err(), "gate must remain permanently closed for shutdown");

                // Dropping a Viewer after shutdown must NOT spawn a cleanup task onto LocalSet.
                crate::screen::drop_test_viewer(d.clone(), false);
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(
                    d.inner.lock().await.session.screen_viewers,
                    1,
                    "post-shutdown Viewer::drop must be skipped instead of spawning"
                );

                // Release the detached blocking thread and confirm it drops both guards cleanly on exit.
                release_tx.send(()).unwrap();
                tokio::time::timeout(Duration::from_secs(2), blocking_done_rx).await.unwrap().unwrap();
                assert!(!d.is_resigning(), "ResignGuard clears once detached blocking thread finishes");
                assert_eq!(d.gate.in_progress(), 0, "Pass(Long::Resign) clears once detached blocking thread finishes");

                std::fs::remove_dir_all(dir).unwrap();
            })
            .await;
    }

    /// `Daemon::notify` routes outbound deliveries through `bg.drain_group` (not detached `tokio::spawn`) so
    /// notifications emitted before and during shutdown are tracked and bounded-drained on exit.
    #[tokio::test]
    async fn daemon_notify_routes_outbound_delivery_through_bg_drain_group() {
        let dir = std::env::temp_dir().join(format!("ictl-bg-notify-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Bind and immediately release an ephemeral loopback port so the target is a closed 127.0.0.1 endpoint.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut cfg = crate::config::Config::for_test(&dir);
        cfg.notify.bark_server = format!("http://127.0.0.1:{port}");
        cfg.notify.bark_key = Some("test-bark-key".into());
        assert!(cfg.notify.any());
        let d = crate::core::Daemon::new(cfg);

        {
            let mut g = d.inner.lock().await;
            d.notify(&mut g, crate::notify::Event::UnlockDisabled);
        }
        assert_eq!(d.bg.drain_len(), 1, "Daemon::notify must enqueue outbound delivery into bg.drain_group");

        // Notifications emitted after shutdown cancellation begins must still enter drain_group until shutdown_drain.
        d.bg.cancel();
        {
            let mut g = d.inner.lock().await;
            d.notify(&mut g, crate::notify::Event::WdaRecovered);
        }
        assert!(d.bg.drain_len() >= 1, "shutdown-time Daemon::notify must still enter bg.drain_group");

        d.bg.shutdown_drain(Duration::from_millis(200)).await;
        assert_eq!(d.bg.drain_len(), 0);
        crate::core::tests::cleanup_test_daemon(&d, dir);
    }
}
