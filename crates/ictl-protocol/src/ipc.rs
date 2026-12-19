//! The local socket the daemon listens on and its clients connect to: a Unix socket at the path, or on Windows a
//! named pipe named after the path (an empty file is left at the path, so `exists()` and `remove_file` work as on Unix).
//! The socket is `0600`; the pipe has the same in its ACL, and a client checks who owns the pipe it reached: any user
//! may make one of that name first.

#[cfg(unix)]
pub use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(unix)]
pub use tokio::net::{UnixListener as Listener, UnixStream as Stream};

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use std::io;
    use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
    use std::path::Path;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS};

    const ERROR_PIPE_BUSY: i32 = 231;

    /// `\\.\pipe\ictl-<the path, separators flattened>`: one pipe per socket path, as one socket per path on Unix
    pub fn pipe_name(path: &Path) -> String {
        let p = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let flat: String = p
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c.to_ascii_lowercase() } else { '_' })
            .collect();
        format!(r"\\.\pipe\ictl-{flat}")
    }

    #[derive(Debug)]
    pub enum Stream {
        Client(NamedPipeClient),
        Server(NamedPipeServer),
    }

    pub type OwnedReadHalf = tokio::io::ReadHalf<Stream>;
    pub type OwnedWriteHalf = tokio::io::WriteHalf<Stream>;

    impl Stream {
        /// No pipe there is `NotFound`, as no socket file on Unix; all instances busy is waited out
        pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
            let name = pipe_name(path.as_ref());
            loop {
                match ClientOptions::new().open(&name) {
                    Ok(c) => {
                        // SAFETY: the handle is borrowed from `c`, alive for the call
                        let h = unsafe { BorrowedHandle::borrow_raw(c.as_raw_handle()) };
                        if !ictl_fs::win_acl::owned_by_me(h)? {
                            let why = format!("{name} belongs to another user");
                            return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
                        }
                        return Ok(Self::Client(c));
                    }
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        /// The process at the other end (the client for the daemon's side), as `peer_cred().pid()` on Unix
        pub fn peer_pid(&self) -> Option<u32> {
            use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};
            let mut pid = 0u32;
            // SAFETY: a live pipe handle owned by `self`, and a u32 to write the id into
            let ok = unsafe {
                match self {
                    Self::Server(s) => GetNamedPipeClientProcessId(s.as_raw_handle(), &mut pid),
                    Self::Client(c) => GetNamedPipeServerProcessId(c.as_raw_handle(), &mut pid),
                }
            };
            (ok != 0 && pid != 0).then_some(pid)
        }

        /// Two connected ends, as `UnixStream::pair` (tests use it). Tokio takes the server's end only once the client
        /// is there: taken before, it reads nothing until `connect()`, which can't be waited for here
        pub fn pair() -> io::Result<(Self, Self)> {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!(r"\\.\pipe\ictl-pair-{}-{n}", std::process::id());
            let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
            let mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE;
            // SAFETY: `wide` ends with a NUL and outlives the call; the handle is owned by what is made of it
            unsafe {
                let h = CreateNamedPipeW(
                    wide.as_ptr(),
                    mode,
                    PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    65536,
                    65536,
                    0,
                    std::ptr::null(),
                );
                if h == INVALID_HANDLE_VALUE {
                    return Err(io::Error::last_os_error());
                }
                let server = OwnedHandle::from_raw_handle(h);
                let client = ClientOptions::new().open(&name)?;
                Ok((Self::Client(client), Self::Server(NamedPipeServer::from_raw_handle(server.into_raw_handle())?)))
            }
        }

        pub fn into_split(self) -> (OwnedReadHalf, OwnedWriteHalf) {
            tokio::io::split(self)
        }
    }

    macro_rules! both {
        ($s:expr, $p:ident => $e:expr) => {
            match $s.get_mut() {
                Stream::Client($p) => {
                    let $p = Pin::new($p);
                    $e
                }
                Stream::Server($p) => {
                    let $p = Pin::new($p);
                    $e
                }
            }
        };
    }

    impl AsyncRead for Stream {
        fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            both!(self, p => p.poll_read(cx, buf))
        }
    }

    impl AsyncWrite for Stream {
        fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
            both!(self, p => p.poll_write(cx, buf))
        }
        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            both!(self, p => p.poll_flush(cx))
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            both!(self, p => p.poll_shutdown(cx))
        }
    }

    /// An instance of the pipe only this user, SYSTEM and the administrators can open
    fn make_pipe(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        let sd = ictl_fs::win_acl::PrivateDescriptor::new()?;
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.as_ptr(),
            bInheritHandle: 0,
        };
        // SAFETY: `sa` and the descriptor it points to outlive the call, which copies them
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .create_with_security_attributes_raw(name, (&raw mut sa).cast())
        }
    }

    pub struct Listener {
        name: String,
        next: tokio::sync::Mutex<NamedPipeServer>,
    }

    impl Listener {
        /// The first instance of the pipe: a second daemon on the same path fails here, as a second bind on Unix
        pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
            let path = path.as_ref();
            let name = pipe_name(path);
            let first = make_pipe(&name, true)?;
            std::fs::write(path, b"")?;
            Ok(Self { name, next: tokio::sync::Mutex::new(first) })
        }

        pub async fn accept(&self) -> io::Result<(Stream, ())> {
            let mut next = self.next.lock().await;
            next.connect().await?;
            let fresh = make_pipe(&self.name, false)?;
            Ok((Stream::Server(std::mem::replace(&mut *next, fresh)), ()))
        }
    }

    #[cfg(test)]
    mod tests {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        #[tokio::test]
        async fn round_trip_and_second_bind_refused() {
            let dir = std::env::temp_dir().join(format!("ictl-ipc-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let sock = dir.join("d.sock");
            let l = super::Listener::bind(&sock).unwrap();
            assert!(sock.exists());
            assert!(super::Listener::bind(&sock).is_err());
            let server = tokio::spawn(async move {
                for _ in 0..2 {
                    let (s, ()) = l.accept().await.unwrap();
                    let (r, mut w) = s.into_split();
                    let mut line = String::new();
                    BufReader::new(r).read_line(&mut line).await.unwrap();
                    w.write_all(line.to_uppercase().as_bytes()).await.unwrap();
                }
            });
            for msg in ["ping\n", "pong\n"] {
                let (r, mut w) = super::Stream::connect(&sock).await.unwrap().into_split();
                w.write_all(msg.as_bytes()).await.unwrap();
                let mut line = String::new();
                BufReader::new(r).read_line(&mut line).await.unwrap();
                assert_eq!(line, msg.to_uppercase());
            }
            server.await.unwrap();
            let l2 = super::Listener::bind(dir.join("p.sock")).unwrap();
            let accept = tokio::spawn(async move { l2.accept().await.unwrap().0.peer_pid() });
            let c = super::Stream::connect(dir.join("p.sock")).await.unwrap();
            assert_eq!(c.peer_pid(), Some(std::process::id()));
            assert_eq!(accept.await.unwrap(), Some(std::process::id()));
            let Err(missing) = super::Stream::connect(dir.join("none.sock")).await else {
                panic!("connected to no pipe")
            };
            assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
