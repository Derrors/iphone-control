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

    use sha2::Digest;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
    };
    use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS};

    const ERROR_PIPE_BUSY: i32 = 231;

    /// How long a client waits for a free instance: the daemon has the next one ready within moments, so a pipe that
    /// stays busy belongs to a daemon that hangs, or to somebody else
    const BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

    /// How long a new daemon waits for the name of the one before it: Windows frees it once that one's last handle is
    /// closed, which may come a moment after its lock on the socket is gone (a client's handle doesn't hold the name)
    const NAME_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

    /// `\\.\pipe\ictl-<hash of the path>`: one pipe per socket path, as one socket per path on Unix. A pipe's name is
    /// limited to 256 characters and has no separators; hashed over the normalized path key (expanding existing
    /// ancestors' 8.3 short paths, stripping `\\?\`, unifying separators and casing) so client and server agree even
    /// before the socket file exists.
    pub fn pipe_name(path: &Path) -> String {
        let key = ictl_fs::path_key(path);
        let hash = sha2::Sha256::digest(key.as_bytes());
        let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        format!(r"\\.\pipe\ictl-{hex}")
    }

    #[derive(Debug)]
    pub enum Stream {
        Client(NamedPipeClient),
        Server(NamedPipeServer),
    }

    pub type OwnedReadHalf = tokio::io::ReadHalf<Stream>;
    pub type OwnedWriteHalf = tokio::io::WriteHalf<Stream>;

    impl Stream {
        /// No pipe there is `NotFound`, as no socket file on Unix; all instances busy is waited out,
        /// for [`BUSY_WAIT`]
        pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
            let name = pipe_name(path.as_ref());
            let deadline = tokio::time::Instant::now() + BUSY_WAIT;
            loop {
                // the server may identify this user but not act as them
                match ClientOptions::new().security_qos_flags(SECURITY_IDENTIFICATION).open(&name) {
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
                        if tokio::time::Instant::now() >= deadline {
                            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("{name} stays busy")));
                        }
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
        /// The first instance of the pipe: a second daemon on the same path fails here, as a second bind on Unix,
        /// after [`NAME_WAIT`]
        pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
            let path = path.as_ref();
            let name = pipe_name(path);
            let deadline = std::time::Instant::now() + NAME_WAIT;
            let first = loop {
                match make_pipe(&name, true) {
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied && std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    r => break r?,
                }
            };
            std::fs::write(path, b"")?;
            Ok(Self { name, next: tokio::sync::Mutex::new(first) })
        }

        pub async fn accept(&self) -> io::Result<(Stream, ())> {
            let mut next = self.next.lock().await;
            // the client that came can't be served (it has hung up already, or there is no instance for the one after
            // it): hung up on, or this instance would stay taken and every later `accept` fail
            match next.connect().await.and_then(|()| make_pipe(&self.name, false)) {
                Ok(fresh) => Ok((Stream::Server(std::mem::replace(&mut *next, fresh)), ())),
                Err(e) => {
                    let _ = next.disconnect();
                    Err(e)
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::path::Path;

        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        /// Names of the same length that differ in letters outside ASCII only have pipes of their own; a long path's
        /// name is one Windows takes; upper and lower case are the same path
        #[test]
        fn every_path_has_a_pipe_of_its_own() {
            let name = |p: &str| super::pipe_name(Path::new(p));
            assert_ne!(name(r"C:\Users\张三\ctl.sock"), name(r"C:\Users\李四\ctl.sock"));
            assert_ne!(name(r"C:\a b\ctl.sock"), name(r"C:\a_b\ctl.sock"));
            assert_eq!(name(r"C:\Users\Ánh\ctl.sock"), name(r"c:/users/ánh/CTL.sock"));
            assert_eq!(name(r"\\?\UNC\Server\Share\dir\ctl.sock"), name(r"//server/share/dir/CTL.SOCK"));
            assert!(name(&format!(r"C:\{}\ctl.sock", "x".repeat(400))).len() < 256);
        }

        /// Before and after the socket file exists, 8.3 short paths, full long paths, `\\?\` verbatim prefixes,
        /// forward slashes, and differing drive/directory/file casing all hash to the same named pipe and connect.
        #[tokio::test]
        async fn pipe_name_matches_short_long_verbatim_and_case_before_socket_exists() {
            use std::ffi::OsString;
            use std::os::windows::ffi::{OsStrExt, OsStringExt};
            use std::path::PathBuf;
            use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

            let short_of = |p: &Path| -> PathBuf {
                let wide: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
                // SAFETY: `wide` is NUL-terminated; null/0 queries the required buffer length including NUL.
                let needed = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
                assert!(needed > 0, "GetShortPathNameW failed: {}", std::io::Error::last_os_error());
                let mut buf = vec![0u16; needed as usize];
                // SAFETY: `buf` has space for `needed` UTF-16 code units as queried above.
                let written = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), needed) };
                assert!(
                    written > 0 && written < needed,
                    "GetShortPathNameW failed: {}",
                    std::io::Error::last_os_error()
                );
                OsString::from_wide(&buf[..written as usize]).into()
            };

            let tmp = tempfile::tempdir().unwrap();
            let long_dir = tmp.path().join("long directory for named pipe hash");
            std::fs::create_dir(&long_dir).unwrap();
            let canon_dir = std::fs::canonicalize(&long_dir).unwrap();
            let plain_dir = PathBuf::from(ictl_fs::strip_windows_verbatim(canon_dir.to_str().unwrap()).into_owned());
            let short_dir = short_of(&plain_dir);

            let long_sock = plain_dir.join("pending").join("ctl.sock");
            let short_sock = short_dir.join("pending").join("ctl.sock");
            let verbatim_sock = canon_dir.join("pending").join("ctl.sock");
            let slash_lower = PathBuf::from(long_sock.to_string_lossy().replace('\\', "/").to_lowercase());
            let upper_sock = PathBuf::from(long_sock.to_string_lossy().to_uppercase());

            let expected = super::pipe_name(&long_sock);
            for variant in [&short_sock, &verbatim_sock, &slash_lower, &upper_sock] {
                assert_eq!(super::pipe_name(variant), expected, "before bind: {}", variant.display());
            }

            // Create parent directory, bind via long path, and connect via 8.3 short path & verbatim path.
            std::fs::create_dir_all(long_sock.parent().unwrap()).unwrap();
            let listener = super::Listener::bind(&long_sock).unwrap();
            for variant in [&long_sock, &short_sock, &verbatim_sock, &slash_lower, &upper_sock] {
                assert_eq!(super::pipe_name(variant), expected, "after bind: {}", variant.display());
            }
            let (client, server) = tokio::join!(super::Stream::connect(&short_sock), listener.accept());
            drop((client.unwrap(), server.unwrap()));
            let (client, server) = tokio::join!(super::Stream::connect(&verbatim_sock), listener.accept());
            drop((client.unwrap(), server.unwrap()));
        }

        /// A pipe with no free instance is given up on, not waited for without end
        #[tokio::test(start_paused = true)]
        async fn a_pipe_that_stays_busy_is_an_error() {
            let path = std::env::temp_dir().join(format!("ictl-busy-{}.sock", std::process::id()));
            let name = super::pipe_name(&path);
            // the one instance this pipe may have, taken by the first client
            let _server = super::ServerOptions::new().max_instances(1).create(&name).unwrap();
            let _first = super::Stream::connect(&path).await.unwrap();
            let Err(e) = super::Stream::connect(&path).await else { panic!("connected to a busy pipe") };
            assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        }

        /// The daemon before may still be closing its connections when the new one starts
        #[tokio::test]
        async fn a_new_listener_waits_for_the_old_ones_handles_to_close() {
            let path = std::env::temp_dir().join(format!("ictl-rebind-{}.sock", std::process::id()));
            let old = super::Listener::bind(&path).unwrap();
            let closing = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                drop(old);
            });
            super::Listener::bind(&path).unwrap();
            closing.join().unwrap();
            let _ = std::fs::remove_file(&path);
        }

        /// A failed `accept` takes one client with it, not the listener
        #[tokio::test]
        async fn a_failed_accept_leaves_the_listener_working() {
            let path = std::env::temp_dir().join(format!("ictl-accept-{}.sock", std::process::id()));
            let mut l = super::Listener::bind(&path).unwrap();
            let name = std::mem::replace(&mut l.name, "no pipe's name".into());
            let _c = super::Stream::connect(&path).await.unwrap();
            assert!(l.accept().await.is_err(), "no instance for the next client");
            l.name = name;
            let (c, s) = tokio::join!(super::Stream::connect(&path), l.accept());
            drop((c.unwrap(), s.unwrap()));
            // came and went before it was accepted: an error or a closed stream, either way the next one is served
            drop(super::Stream::connect(&path).await.unwrap());
            let _ = l.accept().await;
            let (c, s) = tokio::join!(super::Stream::connect(&path), l.accept());
            let (mut c, (mut s, ())) = (c.unwrap(), s.unwrap());
            c.write_all(b"hi").await.unwrap();
            let mut b = [0; 2];
            tokio::io::AsyncReadExt::read_exact(&mut s, &mut b).await.unwrap();
            assert_eq!(&b, b"hi");
            let _ = std::fs::remove_file(&path);
        }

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
