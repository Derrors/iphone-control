//! Lets a command clean up when the user stops it (Ctrl-C, a closed terminal, `kill`).
//!
//! By default a signal ends the process on the spot and no destructor runs, so whatever a drop guard was to remove
//! stays behind.

use std::future::Future;

/// Runs `work` to its end. When the process is told to stop first, drops `work` (its guards clean up) and then ends
/// the process the way it would have ended without this, so a shell script stops on Ctrl-C as usual.
pub async fn cleaning_up<F: Future>(work: F) -> F::Output {
    let mut stop = sys::Stop::new();
    let signal = tokio::select! {
        biased;
        signal = stop.recv() => signal,
        out = work => return out,
    };
    // `work` was dropped with the `select!` above
    sys::end(signal)
}

#[cfg(unix)]
mod sys {
    use tokio::signal::unix::{Signal, SignalKind, signal};

    pub struct Stop(Vec<(libc::c_int, Signal)>);

    impl Stop {
        pub fn new() -> Self {
            Self(
                [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
                    .into_iter()
                    .filter(|&n| !ignored(n))
                    .filter_map(|n| Some((n, signal(SignalKind::from_raw(n)).ok()?)))
                    .collect(),
            )
        }

        pub async fn recv(&mut self) -> libc::c_int {
            std::future::poll_fn(|cx| {
                for (n, s) in &mut self.0 {
                    if s.poll_recv(cx).is_ready() {
                        return std::task::Poll::Ready(*n);
                    }
                }
                std::task::Poll::Pending
            })
            .await
        }
    }

    /// `nohup` and a shell's background jobs start a program with signals ignored: a handler would undo that
    fn ignored(signal: libc::c_int) -> bool {
        // SAFETY: with no new action, sigaction only fills in `current`
        unsafe {
            let mut current: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut current) == 0 && current.sa_sigaction == libc::SIG_IGN
        }
    }

    pub fn end(signal: libc::c_int) -> ! {
        // SAFETY: puts the default action back and delivers the signal to this process
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
        // only reached if the signal is blocked
        std::process::exit(128 + signal)
    }
}

#[cfg(windows)]
mod sys {
    /// `STATUS_CONTROL_C_EXIT`, what Windows ends a program with on Ctrl-C
    const CONTROL_C_EXIT: u32 = 0xC000_013A;

    pub struct Stop(Option<ictl_protocol::ConsoleEnd>);

    impl Stop {
        pub fn new() -> Self {
            Self(ictl_protocol::ConsoleEnd::new().ok())
        }

        pub async fn recv(&mut self) -> u32 {
            let closed = async {
                match &mut self.0 {
                    Some(c) => c.recv().await,
                    None => std::future::pending().await,
                }
            };
            let ctrl_c = async {
                if tokio::signal::ctrl_c().await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                () = closed => {}
                () = ctrl_c => {}
            }
            CONTROL_C_EXIT
        }
    }

    pub fn end(code: u32) -> ! {
        std::process::exit(code as i32)
    }
}
