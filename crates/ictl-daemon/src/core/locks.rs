//! Enforced lock-hierarchy primitives for `select_latch -> inner` in [`crate::core::Daemon`].
//!
//! This is a leaf module containing lock primitives only (no domain/business logic).
//!
//! # Lock Ordering Contract
//! - Callers that only need device state may acquire `Daemon::inner` directly.
//! - Any operation that needs `select_latch` acquires it solely through this module's entry points:
//!   - [`Daemon::try_lock_select_inner`], [`Daemon::lock_select_inner_if`], [`Daemon::lock_select_inner_or_gone`]
//!     acquire `select_latch` first and `inner` second, returning [`SelectInnerGuard`];
//!   - [`Daemon::lock_select_latch`] acquires `select_latch` alone (e.g. `TaskOpen` in `lib.rs`, which only
//!     upgrades to `inner` via [`SelectLatchGuard::lock_inner_ref`] when a non-empty app scope is provided);
//!   - [`SelectInnerGuard`] declares `inner` before `latch`, so dropping it always releases `inner` before
//!     `select_latch` (strict LIFO reverse of acquisition);
//!   - [`SelectInnerGuard::release_inner`] downgrades to [`SelectLatchGuard`] when blocking work (e.g. lease
//!     claiming, gate draining, or opening a WDA bridge) must run without `inner` while keeping `select_latch`
//!     held, and upgrades back via [`SelectLatchGuard::lock_inner`] or [`SelectLatchGuard::lock_inner_or_gone`].
//! - Functions such as `tick_connected_locked`, `drain_for_handoff`, `select_from_locked`, `drain_old`, and
//!   `resolve_scope` take [`SelectInnerGuard`] or `&SelectLatchGuard` in their signatures so the type system
//!   proves `select_latch` is already held.
//!
//! # Residual Boundary
//! Because `Daemon::inner` is an interior-mutable async mutex accessed via `&self`, Rust cannot statically forbid
//! a caller that already holds a `MutexGuard<Inner>` from invoking `lock_select_*` or `lock_select_latch`.
//! Avoiding that inverted `inner -> select_latch` direction still relies on caller convention (never call any
//! `lock_select_*` entry while holding an `inner` guard).

use std::ops::{Deref, DerefMut};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::{Mutex, MutexGuard, TryLockError};

use crate::core::{Daemon, Inner};

/// Caller-cancellation signal ([`crate::core::CallCtx::gone`]).
pub(crate) type Gone = Option<tokio::sync::oneshot::Receiver<()>>;

/// Standard error returned when a caller disconnects while waiting to switch devices.
pub(crate) fn cancelled() -> crate::error::Error {
    ictl_l10n::tr!("调用方已取消，没有切换", "The caller cancelled; not switched").into()
}

async fn lock_or_gone<'a, T>(lock: &'a Mutex<T>, gone: &mut Gone) -> crate::error::Result<MutexGuard<'a, T>> {
    match gone {
        Some(g) => tokio::select! {
            biased;
            l = lock.lock() => Ok(l),
            Ok(()) = &mut *g => Err(cancelled()),
        },
        None => Ok(lock.lock().await),
    }
}

/// Thin wrapper around `Mutex<Inner>` that delegates transparently via [`Deref`], adding a zero-overhead
/// (test-only) `try_lock` attempt counter so unit tests can deterministically prove `try_lock_select_inner` /
/// `tick` never touch `inner` when `select_latch` is already held.
pub(crate) struct InnerLock {
    mutex: Mutex<Inner>,
    #[cfg(test)]
    try_lock_attempts: AtomicUsize,
}

impl InnerLock {
    pub(crate) fn new(inner: Inner) -> Self {
        Self {
            mutex: Mutex::new(inner),
            #[cfg(test)]
            try_lock_attempts: AtomicUsize::new(0),
        }
    }

    /// Shadows [`Mutex::try_lock`] so test builds record non-blocking acquisition attempts.
    pub(crate) fn try_lock(&self) -> Result<MutexGuard<'_, Inner>, TryLockError> {
        #[cfg(test)]
        self.try_lock_attempts.fetch_add(1, Ordering::SeqCst);
        self.mutex.try_lock()
    }

    #[cfg(test)]
    pub(crate) fn try_lock_attempts(&self) -> usize {
        self.try_lock_attempts.load(Ordering::SeqCst)
    }
}

impl Deref for InnerLock {
    type Target = Mutex<Inner>;

    fn deref(&self) -> &Self::Target {
        &self.mutex
    }
}

/// Owns `select_latch` privately so no code outside `core::locks` can call `.lock()` / `.try_lock()` directly.
#[derive(Default)]
pub(crate) struct SelectLock {
    select_latch: Mutex<()>,
}

/// Holds `select_latch` without holding `inner`.
///
/// Can be upgraded to [`SelectInnerGuard`] via [`Self::lock_inner`] / [`Self::lock_inner_or_gone`], or used to
/// borrow `inner` temporarily via [`Self::lock_inner_ref`].
pub(crate) struct SelectLatchGuard<'a> {
    _latch: MutexGuard<'a, ()>,
    inner: &'a InnerLock,
}

impl<'a> SelectLatchGuard<'a> {
    /// Upgrades the held `select_latch` into a combined [`SelectInnerGuard`] by acquiring `inner`.
    pub(crate) async fn lock_inner(self) -> SelectInnerGuard<'a> {
        let inner = self.inner.lock().await;
        SelectInnerGuard { inner, latch: self }
    }

    /// Upgrades the held `select_latch` into a combined [`SelectInnerGuard`], aborting if `gone` fires first.
    pub(crate) async fn lock_inner_or_gone(self, gone: &mut Gone) -> crate::error::Result<SelectInnerGuard<'a>> {
        let inner = lock_or_gone(self.inner, gone).await?;
        Ok(SelectInnerGuard { inner, latch: self })
    }

    /// Temporarily locks `inner` while keeping `select_latch` held (e.g. `TaskOpen` resolving a non-empty app scope).
    ///
    /// The returned `MutexGuard<'_, Inner>` borrows `&self` rather than `'a`, so the caller cannot drop
    /// `SelectLatchGuard` while still holding the `inner` guard.
    pub(crate) async fn lock_inner_ref(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().await
    }
}

/// Combined lock guard holding both `select_latch` and `inner`, acquired strictly in `select_latch -> inner` order.
///
/// Field declaration order is load-bearing: Rust drops struct fields in declaration order, so `inner` is always
/// dropped **before** `latch` (reverse of acquisition order).
pub(crate) struct SelectInnerGuard<'a> {
    inner: MutexGuard<'a, Inner>,
    latch: SelectLatchGuard<'a>,
}

impl<'a> SelectInnerGuard<'a> {
    /// Releases `inner` immediately while keeping `select_latch` held, returning the remaining [`SelectLatchGuard`].
    pub(crate) fn release_inner(self) -> SelectLatchGuard<'a> {
        let Self { inner, latch } = self;
        drop(inner);
        latch
    }
}

impl Deref for SelectInnerGuard<'_> {
    type Target = Inner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for SelectInnerGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl Daemon {
    /// Non-blocking combined acquisition in strict `select_latch -> inner` order.
    ///
    /// If `select_latch` is held, returns `None` immediately without touching `inner`.
    /// If `inner` is held, drops `select_latch` and returns `None`.
    pub(crate) fn try_lock_select_inner(&self) -> Option<SelectInnerGuard<'_>> {
        let latch = self.select_lock.select_latch.try_lock().ok()?;
        let inner = self.inner.try_lock().ok()?;
        Some(SelectInnerGuard { inner, latch: SelectLatchGuard { _latch: latch, inner: &self.inner } })
    }

    /// Acquires `select_latch` alone, returning a [`SelectLatchGuard`] that may conditionally upgrade to `inner`.
    pub(crate) async fn lock_select_latch(&self) -> SelectLatchGuard<'_> {
        let latch = self.select_lock.select_latch.lock().await;
        SelectLatchGuard { _latch: latch, inner: &self.inner }
    }

    /// Acquires `select_latch`, runs a synchronous fail-fast `precheck` **before** waiting on `inner`,
    /// and then acquires `inner`. If `precheck` returns `Err`, `select_latch` is released immediately without
    /// waiting on `inner`.
    pub(crate) async fn lock_select_inner_if<E>(
        &self,
        precheck: impl FnOnce() -> Result<(), E>,
    ) -> Result<SelectInnerGuard<'_>, E> {
        let latch = self.lock_select_latch().await;
        precheck()?;
        Ok(latch.lock_inner().await)
    }

    /// Acquires `select_latch` (cancellable via `gone`), runs a synchronous fail-fast `precheck` **before**
    /// waiting on `inner`, and then acquires `inner` (also cancellable via `gone`).
    pub(crate) async fn lock_select_inner_or_gone<F>(
        &self,
        gone: &mut Gone,
        precheck: F,
    ) -> crate::error::Result<SelectInnerGuard<'_>>
    where
        F: FnOnce() -> crate::error::Result<()>,
    {
        let latch = lock_or_gone(&self.select_lock.select_latch, gone).await?;
        let latch = SelectLatchGuard { _latch: latch, inner: &self.inner };
        precheck()?;
        latch.lock_inner_or_gone(gone).await
    }

    /// Acquires `select_latch` first and `inner` second in strict lock order (e.g. re-acquiring both locks after
    /// releasing them during [`crate::core::Daemon::drain_for_handoff`]).
    pub(crate) async fn lock_select_inner(&self) -> SelectInnerGuard<'_> {
        self.lock_select_latch().await.lock_inner().await
    }

    #[cfg(test)]
    pub(crate) fn is_select_latch_held(&self) -> bool {
        self.select_lock.select_latch.try_lock().is_err()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::core::tests::{cleanup_test_daemon, test_daemon};

    /// Verifies `SelectInnerGuard` drop order (kills M9), `lock_select_inner_if` fast-fail precheck (kills M6),
    /// `release_inner` / `lock_inner` transitions, `lock_select_inner` acquisition order, and `lock_select_inner_or_gone`
    /// cancellation cleanly releasing `select_latch`.
    #[tokio::test]
    async fn select_inner_guard_acquires_latch_before_inner_and_drops_inner_before_latch() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (d, dir) = test_daemon("select-lock-order");

                // 1. Drop order (kills M9): dropping SelectInnerGuard must release `inner` BEFORE `select_latch`,
                //    regardless of which waiter was spawned first on the FIFO LocalSet.
                for spawn_inner_first in [true, false] {
                    let guard = d.lock_select_inner().await;
                    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
                    let inner_ready = Arc::new(tokio::sync::Notify::new());
                    let latch_ready = Arc::new(tokio::sync::Notify::new());

                    let spawn_inner = |d: Arc<crate::core::Daemon>,
                                       order: Arc<Mutex<Vec<&'static str>>>,
                                       ready: Arc<tokio::sync::Notify>| {
                        tokio::task::spawn_local(async move {
                            ready.notify_one();
                            let _g = d.inner.lock().await;
                            order.lock().unwrap().push("inner");
                        })
                    };
                    let spawn_latch = |d: Arc<crate::core::Daemon>,
                                       order: Arc<Mutex<Vec<&'static str>>>,
                                       ready: Arc<tokio::sync::Notify>| {
                        tokio::task::spawn_local(async move {
                            ready.notify_one();
                            let _l = d.lock_select_latch().await;
                            order.lock().unwrap().push("latch");
                        })
                    };

                    let (t_inner, t_latch) = if spawn_inner_first {
                        (
                            spawn_inner(d.clone(), order.clone(), inner_ready.clone()),
                            spawn_latch(d.clone(), order.clone(), latch_ready.clone()),
                        )
                    } else {
                        let tl = spawn_latch(d.clone(), order.clone(), latch_ready.clone());
                        let ti = spawn_inner(d.clone(), order.clone(), inner_ready.clone());
                        (ti, tl)
                    };

                    inner_ready.notified().await;
                    latch_ready.notified().await;
                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                    }
                    assert!(!t_inner.is_finished() && !t_latch.is_finished());

                    drop(guard);
                    tokio::time::timeout(Duration::from_secs(1), async {
                        t_inner.await.unwrap();
                        t_latch.await.unwrap();
                    })
                    .await
                    .expect("both waiters complete once guard drops");

                    assert_eq!(
                        *order.lock().unwrap(),
                        vec!["inner", "latch"],
                        "SelectInnerGuard must drop inner before select_latch (spawn_inner_first={spawn_inner_first})"
                    );
                }

                // 2. Fast-fail precheck (kills M6 and Y1): while `inner` is held, both `lock_select_inner_if` and
                //    `lock_select_inner_or_gone` must run `precheck` after acquiring `select_latch` and BEFORE waiting
                //    on `inner`, returning Err immediately and releasing `select_latch`.
                {
                    let _held_inner = d.inner.lock().await;
                    let res = tokio::time::timeout(
                        Duration::from_millis(200),
                        d.lock_select_inner_if(|| Err::<(), _>("fast-fail")),
                    )
                    .await
                    .expect("lock_select_inner_if precheck must fail fast without waiting on held inner");
                    assert_eq!(res.err(), Some("fast-fail"));
                    assert!(!d.is_select_latch_held(), "select_latch must be released when precheck fails");

                    let mut gone = None;
                    let res_gone = tokio::time::timeout(
                        Duration::from_millis(200),
                        d.lock_select_inner_or_gone(&mut gone, || Err("active-task".into())),
                    )
                    .await
                    .expect("lock_select_inner_or_gone precheck must fail fast without waiting on held inner");
                    assert!(
                        res_gone.err().is_some_and(|e| e.to_string().contains("active-task")),
                        "lock_select_inner_or_gone must surface precheck error"
                    );
                    assert!(
                        !d.is_select_latch_held(),
                        "select_latch must be released when lock_select_inner_or_gone precheck fails"
                    );
                }

                // 3. `release_inner` releases `inner` while keeping `select_latch` held, and `lock_inner` upgrades back.
                {
                    let guard = d.lock_select_inner().await;
                    assert!(d.is_select_latch_held());
                    assert!(d.inner.try_lock().is_err());

                    let latch = guard.release_inner();
                    assert!(d.is_select_latch_held(), "release_inner must keep select_latch held");
                    let tmp_inner = d.inner.try_lock().expect("release_inner must release inner");
                    drop(tmp_inner);

                    let guard2 = latch.lock_inner().await;
                    assert!(d.is_select_latch_held());
                    assert!(d.inner.try_lock().is_err());
                    drop(guard2);
                    assert!(!d.is_select_latch_held());
                    assert!(d.inner.try_lock().is_ok());
                }

                // 4. `lock_select_inner_or_gone` cancels cleanly both while waiting on `select_latch` and while
                //    waiting on `inner` (releasing `select_latch` in the latter case).
                {
                    let held_latch = d.lock_select_latch().await;
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let d2 = d.clone();
                    let task = tokio::task::spawn_local(async move {
                        let mut gone = Some(rx);
                        d2.lock_select_inner_or_gone(&mut gone, || Ok(())).await.map(|_| ())
                    });
                    tokio::task::yield_now().await;
                    // While `task` waits on `select_latch`, `inner` must remain unlocked (never inverted!).
                    assert!(d.inner.try_lock().is_ok(), "waiting on select_latch must never hold inner");
                    tx.send(()).unwrap();
                    assert!(tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap().is_err());
                    drop(held_latch);
                }
                {
                    let _held_inner = d.inner.lock().await;
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let d2 = d.clone();
                    let task = tokio::task::spawn_local(async move {
                        let mut gone = Some(rx);
                        d2.lock_select_inner_or_gone(&mut gone, || Ok(())).await.map(|_| ())
                    });
                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                    }
                    assert!(d.is_select_latch_held(), "task should have acquired select_latch and parked on inner");
                    tx.send(()).unwrap();
                    assert!(tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap().is_err());
                    assert!(!d.is_select_latch_held(), "cancelling while waiting on inner must release select_latch");
                }

                // 5. `lock_select_inner` acquires `select_latch` BEFORE `inner` (kills E5): while `select_latch` is
                //    held and `inner` is free, a parked `lock_select_inner()` must never grab `inner`.
                {
                    let held_latch = d.lock_select_latch().await;
                    let d2 = d.clone();
                    let entered = Arc::new(tokio::sync::Notify::new());
                    let entered2 = entered.clone();
                    let task = tokio::task::spawn_local(async move {
                        entered2.notify_one();
                        let _g = d2.lock_select_inner().await;
                    });
                    entered.notified().await;
                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                    }
                    assert!(!task.is_finished(), "lock_select_inner must park while select_latch is held");
                    assert!(
                        d.inner.try_lock().is_ok(),
                        "lock_select_inner parked on select_latch must never hold inner (kills E5)"
                    );
                    drop(held_latch);
                    tokio::time::timeout(Duration::from_secs(1), task)
                        .await
                        .expect("lock_select_inner finishes once latch drops")
                        .unwrap();
                }

                cleanup_test_daemon(&d, dir);
            })
            .await;
    }

    /// Kills M8: when `select_latch` is held (even while `inner` is unlocked), `try_lock_select_inner()` and
    /// `Daemon::tick()` must fail immediately on `select_latch` without ever calling `inner.try_lock()`.
    #[tokio::test]
    async fn try_lock_select_inner_never_touches_inner_when_latch_is_held() {
        let (d, dir) = test_daemon("try-lock-latch-first");
        let _latch = d.lock_select_latch().await;
        let before = d.inner.try_lock_attempts();

        assert!(d.try_lock_select_inner().is_none(), "must return None when select_latch is held");
        assert_eq!(
            d.inner.try_lock_attempts(),
            before,
            "try_lock_select_inner must not call inner.try_lock() before select_latch succeeds"
        );

        let ran = tokio::time::timeout(Duration::from_millis(200), d.clone().tick())
            .await
            .expect("tick must return immediately when select_latch is held");
        assert!(!ran);
        assert_eq!(
            d.inner.try_lock_attempts(),
            before,
            "tick must not touch inner.try_lock() while select_latch is held"
        );

        // When select_latch is free but inner is held, try_lock_select_inner returns None and releases select_latch.
        drop(_latch);
        let _held_inner = d.inner.lock().await;
        assert!(d.try_lock_select_inner().is_none());
        assert!(!d.is_select_latch_held(), "select_latch must be released when inner.try_lock() fails");
        drop(_held_inner);

        cleanup_test_daemon(&d, dir);
    }
}
