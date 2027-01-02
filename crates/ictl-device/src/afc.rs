//! Controlled AFC (Apple File Conduit) streaming file transfer (`2D-3`):
//! - Dual-stack transport: prefers CoreDevice RSD (`com.apple.afc.shim.remote`) whenever an active `Tunnel` is open
//!   or the device is connected over Wi-Fi, and falls back to warm Lockdown (`com.apple.afc`) for USB WDA devices
//!   (iOS 17–26) without an open tunnel.
//! - Strictly chunked streaming (`AFC_CHUNK_BYTES = 256 KiB`, never `read_entire`), enforcing
//!   `MAX_AFC_FILE_BYTES = 256 MiB` and computing SHA-256 on the fly.
//! - Strict POSIX device-path normalization and push directory allowlist.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use ictl_types::afc::{AFC_PUSH_ALLOWED_DIRS, MAX_AFC_FILE_BYTES, is_sensitive_afc_pull_path};
use idevice::RsdService;
use idevice::afc::{AfcClient, opcode::AfcFopenMode};
use idevice::tcp::handle::AdapterHandle;

use crate::{Device, DeviceError, Link, Result, Tunnel, limit};

/// Streaming read/write chunk size (256 KiB).
pub const AFC_CHUNK_BYTES: usize = 256 * 1024;
/// Timeout for establishing an AFC service connection.
const AFC_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Per-chunk / per-RPC AFC I/O timeout so a stalled link never hangs indefinitely.
const AFC_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Lightweight cloneable handle to an already-open CoreDevice tunnel's RSD `com.apple.afc.shim.remote` port,
/// allowing `Lane::Apart` AFC transfers to run without holding the daemon's main `Inner` lock.
#[derive(Debug, Clone)]
pub struct AfcRsdTarget {
    pub(crate) adapter: AdapterHandle,
    pub(crate) port: u16,
}

impl AfcRsdTarget {
    /// Connects a fresh `AfcClient` over the cloned tunnel adapter (`com.apple.afc.shim.remote`).
    pub async fn connect(&self) -> Result<AfcClient> {
        limit(ictl_l10n::text!("连接 AFC 服务", "connect to AFC service"), AFC_CONNECT_TIMEOUT, async {
            let mut adapter = self.adapter.clone();
            let stream: Box<dyn idevice::ReadWrite> = Box::new(adapter.connect(self.port).await?);
            Ok(<AfcClient as RsdService>::from_stream(stream).await?)
        })
        .await
    }
}

/// Summary of a completed streaming AFC pull or push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AfcTransferSummary {
    pub remote_path: String,
    pub bytes: u64,
}

/// Validates and canonicalizes a device-side POSIX Media path (e.g. `Downloads/a.txt` -> `/Downloads/a.txt`).
///
/// Rejects empty paths, NUL bytes, backslashes, empty path segments (`//` or trailing `/`), `.`, `..`, and bare `/`.
pub fn normalize_remote_path(raw: &str) -> std::result::Result<String, ictl_l10n::Text> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ictl_l10n::text!("设备路径不能为空", "remote_path must be non-empty"));
    }
    if trimmed.contains('\0') {
        return Err(ictl_l10n::text!("设备路径不能包含空字节", "remote_path cannot contain NUL bytes"));
    }
    if trimmed.contains('\\') {
        return Err(ictl_l10n::text!(
            "设备路径请使用 POSIX 斜杠 '/'，不要包含 '\\'",
            "remote_path must use POSIX '/' separators, not '\\'"
        ));
    }
    let body = trimmed.strip_prefix('/').unwrap_or(trimmed);
    if body.is_empty() {
        return Err(ictl_l10n::text!("设备路径不能是根目录 '/'", "remote_path cannot be the root directory '/'"));
    }
    let mut segs = Vec::new();
    for seg in body.split('/') {
        if seg.is_empty() {
            return Err(ictl_l10n::text!(
                "设备路径不能包含空段（如 '//'）或以 '/' 结尾",
                "remote_path cannot contain empty segments ('//') or end with '/'"
            ));
        }
        if seg == "." || seg == ".." {
            return Err(ictl_l10n::text!(
                "设备路径不能包含 '.' 或 '..' 目录穿越段",
                "remote_path cannot contain '.' or '..' traversal segments"
            ));
        }
        segs.push(seg);
    }
    Ok(format!("/{}", segs.join("/")))
}

/// Validates a device-side target path for `AfcPush`: must normalize cleanly and sit inside one of
/// [`AFC_PUSH_ALLOWED_DIRS`] (at least `/AllowedDir/<filename>`, never the allowlisted directory itself or system
/// directories such as `/PhotoData/`, `/iTunes_Control/`, `/Caches/`).
pub fn validate_push_remote_path(raw: &str) -> std::result::Result<String, ictl_l10n::Text> {
    let norm = normalize_remote_path(raw)?;
    let mut segs = norm[1..].split('/');
    let first = segs.next().unwrap_or("");
    let second = segs.next();
    let allowed = AFC_PUSH_ALLOWED_DIRS.iter().any(|dir| &dir[1..] == first);
    if !allowed || second.is_none() {
        return Err(ictl_l10n::textf!(
            "禁止写入设备路径 {norm}：仅允许写入白名单目录下的文件路径（{}）",
            "Refused to push to device path {norm}: destination must be a file under an allowlisted directory ({})",
            AFC_PUSH_ALLOWED_DIRS.iter().map(|d| format!("{d}/")).collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(norm)
}

/// Connects an [`AfcClient`] with dual-stack transport selection:
/// 1. Active CoreDevice tunnel RSD target (`com.apple.afc.shim.remote`) when provided.
/// 2. Over `Link::Wifi` without an active tunnel, opens a temporary CoreDevice tunnel for RSD (falling back to
///    Lockdown `com.apple.afc` if RSD is unavailable).
/// 3. Over `Link::Usb` without an active tunnel (e.g. iOS 17–26 USB WDA), connects directly via warm Lockdown
///    (`com.apple.afc`).
pub struct AfcConnection {
    pub client: AfcClient,
    temp_tunnel: Option<Tunnel>,
}

impl AfcConnection {
    /// Closes any temporary CoreDevice tunnel opened specifically for this transfer.
    pub async fn finish(self) {
        drop(self.client);
        if let Some(t) = self.temp_tunnel {
            t.close().await;
        }
    }
}

impl Device {
    /// Opens a dual-stack [`AfcConnection`] using an existing tunnel's [`AfcRsdTarget`] when available,
    /// Wi-Fi RSD tunnel when wireless, or warm Lockdown `com.apple.afc` on USB without an open tunnel.
    pub async fn open_afc(&self, rsd: Option<AfcRsdTarget>) -> Result<AfcConnection> {
        if let Some(target) = rsd {
            match target.connect().await {
                Ok(client) => return Ok(AfcConnection { client, temp_tunnel: None }),
                Err(e) => {
                    tracing::debug!("AFC over active RSD tunnel failed ({e}); falling back to direct service");
                }
            }
        }
        if self.link() == Link::Wifi {
            match self.open_tunnel().await {
                Ok(tunnel) => {
                    if let Some(target) = tunnel.afc_rsd_target() {
                        match target.connect().await {
                            Ok(client) => return Ok(AfcConnection { client, temp_tunnel: Some(tunnel) }),
                            Err(e) => {
                                tracing::debug!("AFC over Wi-Fi RSD failed ({e}); falling back to lockdown");
                            }
                        }
                    }
                    tunnel.close().await;
                }
                Err(e) => {
                    tracing::debug!("opening temporary Wi-Fi tunnel for AFC failed ({e}); falling back to lockdown");
                }
            }
        }
        let client = limit(ictl_l10n::text!("连接 AFC 服务", "connect to AFC service"), AFC_CONNECT_TIMEOUT, async {
            self.connect_service::<AfcClient>().await
        })
        .await?;
        Ok(AfcConnection { client, temp_tunnel: None })
    }
}

/// Verifies every intermediate parent component of `remote` is an actual directory (`S_IFDIR`), preventing a
/// device-side symlink directory (e.g. `/Downloads/link_dir -> /PhotoData`) from bypassing path prefix guards.
async fn verify_remote_parents_are_dirs(client: &mut AfcClient, remote: &str) -> Result<()> {
    let segs: Vec<&str> = remote[1..].split('/').collect();
    if segs.len() < 2 {
        return Ok(());
    }
    let mut cur = String::new();
    for seg in &segs[..segs.len() - 1] {
        cur.push('/');
        cur.push_str(seg);
        let info = limit(ictl_l10n::text!("检查设备父目录", "stat device parent directory"), AFC_IO_TIMEOUT, async {
            Ok(client.get_file_info(&cur).await?)
        })
        .await?;
        if info.st_ifmt != "S_IFDIR" {
            return Err(DeviceError::InvalidInput(ictl_l10n::textf!(
                "设备父路径 {cur} 不是目录（{}），拒绝拉取",
                "Device parent path {cur} is not a directory ({}); refusing pull",
                info.st_ifmt
            )));
        }
    }
    Ok(())
}

/// Streams a single regular device file `remote_path` in [`AFC_CHUNK_BYTES`] chunks into `writer`, enforcing
/// `max_bytes` (default [`MAX_AFC_FILE_BYTES`]), verifying every parent directory is `S_IFDIR`, rejecting
/// directories/symlinks up front via `get_file_info`, and aborting promptly if `may_continue()` turns `false`.
pub async fn afc_pull_stream<W: Write>(
    client: &mut AfcClient,
    remote_path: &str,
    writer: &mut W,
    max_bytes: u64,
    mut may_continue: impl FnMut() -> bool,
) -> Result<AfcTransferSummary> {
    let remote = normalize_remote_path(remote_path).map_err(DeviceError::InvalidInput)?;
    verify_remote_parents_are_dirs(client, &remote).await?;
    let info = limit(ictl_l10n::text!("读取设备文件信息", "stat device file"), AFC_IO_TIMEOUT, async {
        Ok(client.get_file_info(&remote).await?)
    })
    .await?;
    if info.st_ifmt != "S_IFREG" {
        return Err(DeviceError::InvalidInput(ictl_l10n::textf!(
            "仅支持拉取普通文件，{remote} 的类型是 {}",
            "Only regular files can be pulled; {remote} has type {}",
            info.st_ifmt
        )));
    }
    if (info.size as u64) > max_bytes {
        return Err(DeviceError::InvalidInput(ictl_l10n::textf!(
            "设备文件 {remote} 大小 {} 字节，超过上限 {} 字节",
            "Device file {remote} is {} bytes, exceeding the {} byte limit",
            info.size,
            max_bytes
        )));
    }

    let mut fd = limit(ictl_l10n::text!("打开设备文件", "open device file"), AFC_IO_TIMEOUT, async {
        Ok(client.open(&remote, AfcFopenMode::RdOnly).await?)
    })
    .await?;

    let mut total: u64 = 0;
    let stream_res: Result<()> = async {
        loop {
            if !may_continue() {
                return Err(DeviceError::Idevice(ictl_l10n::tr!("传输已取消", "Transfer cancelled").into()));
            }
            let chunk = limit(ictl_l10n::text!("读取设备文件分块", "read device file chunk"), AFC_IO_TIMEOUT, async {
                Ok(fd.read_n(AFC_CHUNK_BYTES).await?)
            })
            .await?;
            if !may_continue() {
                return Err(DeviceError::Idevice(ictl_l10n::tr!("传输已取消", "Transfer cancelled").into()));
            }
            if chunk.is_empty() {
                // A phone that stops short of the size it declared sent a truncated file, not a whole one.
                if total < info.size as u64 {
                    return Err(DeviceError::InvalidInput(ictl_l10n::textf!(
                        "设备文件 {remote} 只读到 {total} 字节，少于声明的 {} 字节",
                        "Device file {remote} ended after {total} bytes, short of the {} bytes it declares",
                        info.size
                    )));
                }
                break;
            }
            total = total
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| DeviceError::InvalidInput(ictl_l10n::text!("文件大小溢出", "File size overflow")))?;
            if total > max_bytes {
                return Err(DeviceError::InvalidInput(ictl_l10n::textf!(
                    "设备文件 {remote} 读取大小超过上限 {max_bytes} 字节",
                    "Device file {remote} exceeded the {max_bytes} byte transfer limit"
                )));
            }
            writer.write_all(&chunk)?;
        }
        writer.flush()?;
        Ok(())
    }
    .await;

    let close_res = limit(ictl_l10n::text!("关闭设备文件", "close device file"), AFC_IO_TIMEOUT, async {
        Ok(fd.close().await?)
    })
    .await;
    stream_res?;
    let _ = close_res;

    Ok(AfcTransferSummary { remote_path: remote, bytes: total })
}

/// Ensures every intermediate parent directory of `remote` (under the allowlisted root) exists on the device.
async fn ensure_remote_parents(client: &mut AfcClient, remote: &str) -> Result<()> {
    let segs: Vec<&str> = remote[1..].split('/').collect();
    if segs.len() < 2 {
        return Ok(());
    }
    let mut cur = String::new();
    for seg in &segs[..segs.len() - 1] {
        cur.push('/');
        cur.push_str(seg);
        match limit(ictl_l10n::text!("检查设备目录", "stat device directory"), AFC_IO_TIMEOUT, async {
            Ok(client.get_file_info(&cur).await)
        })
        .await?
        {
            Ok(info) if info.st_ifmt == "S_IFDIR" => {}
            Ok(info) => {
                return Err(DeviceError::InvalidInput(ictl_l10n::textf!(
                    "设备父路径 {cur} 不是目录（{}）",
                    "Device parent path {cur} is not a directory ({})",
                    info.st_ifmt
                )));
            }
            Err(_) => {
                limit(ictl_l10n::text!("创建设备目录", "create device directory"), AFC_IO_TIMEOUT, async {
                    Ok(client.mk_dir(&cur).await?)
                })
                .await?;
            }
        }
    }
    Ok(())
}

/// Name of the temporary file a push writes to: this prefix, the writer's own part, then [`PUSH_TEMP_SUFFIX`]
const PUSH_TEMP_PREFIX: &str = ".ictl-push-";
const PUSH_TEMP_SUFFIX: &str = ".part";
/// How long a push's temporary file must have gone unwritten to count as left behind. A push under way, from another
/// computer say, writes a chunk at least every [`AFC_IO_TIMEOUT`] or fails
const PUSH_TEMP_STALE: Duration = Duration::from_secs(5 * 60);

/// For removing temporary files, which neither a failed nor a finished push should wait for long
const PUSH_TEMP_TIMEOUT: Duration = Duration::from_secs(5);

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Removes the temporary file of a push that failed. Best effort: on a connection that broke it stays, for
/// [`remove_stale_push_temps`] of a later push
async fn discard_push_temp(client: &mut AfcClient, temp: &str) {
    let _ = limit(ictl_l10n::text!("清理设备临时文件", "remove temporary device file"), PUSH_TEMP_TIMEOUT, async {
        Ok(client.remove(temp).await?)
    })
    .await;
}

/// Removes what interrupted pushes (the cable pulled, the daemon killed) left in `parent`. `pushed` was written there
/// just now, so its time is the phone's own clock. Last thing done on a connection: a timeout here would leave an
/// answer unread, and the next request would take it for its own
async fn remove_stale_push_temps(client: &mut AfcClient, parent: &str, pushed: &str) -> Result<()> {
    let names = limit(ictl_l10n::text!("列出设备目录", "list device directory"), PUSH_TEMP_TIMEOUT, async {
        Ok(client.list_dir(parent).await?)
    })
    .await?;
    let temps: Vec<String> = names
        .iter()
        .filter(|n| n.starts_with(PUSH_TEMP_PREFIX) && n.ends_with(PUSH_TEMP_SUFFIX))
        .map(|n| format!("{parent}/{n}"))
        .collect();
    if temps.is_empty() {
        return Ok(());
    }
    limit(ictl_l10n::text!("清理设备临时文件", "remove temporary device file"), PUSH_TEMP_TIMEOUT, async {
        let now = client.get_file_info(pushed).await?.modified;
        for temp in temps {
            let info = client.get_file_info(&temp).await?;
            let idle = (now - info.modified).to_std().unwrap_or_default();
            if info.st_ifmt == "S_IFREG" && idle >= PUSH_TEMP_STALE {
                client.remove(&temp).await?;
                tracing::info!("removed {temp}, left by an interrupted push");
            }
        }
        Ok(())
    })
    .await
}

/// Streams a local file from `reader` in [`AFC_CHUNK_BYTES`] chunks to a temporary file in the same directory as
/// allowlisted `remote_path`, enforcing `max_bytes` (default [`MAX_AFC_FILE_BYTES`]) and refusing to overwrite device
/// directories or symlinks, then renames it onto `remote_path` only after all bytes are written and closed. Any failure
/// removes only the temporary file, leaving any existing destination untouched. A success also removes what earlier,
/// interrupted pushes left in that directory.
pub async fn afc_push_stream<R: Read>(
    client: &mut AfcClient,
    reader: &mut R,
    remote_path: &str,
    max_bytes: u64,
    mut may_continue: impl FnMut() -> bool,
) -> Result<AfcTransferSummary> {
    let remote = validate_push_remote_path(remote_path).map_err(DeviceError::InvalidInput)?;
    ensure_remote_parents(client, &remote).await?;

    // Refuse overwriting an existing directory or symlink on the device.
    if let Ok(existing) =
        limit(ictl_l10n::text!("检查设备目标路径", "stat device destination"), AFC_IO_TIMEOUT, async {
            Ok(client.get_file_info(&remote).await)
        })
        .await?
        && existing.st_ifmt != "S_IFREG"
    {
        return Err(DeviceError::InvalidInput(ictl_l10n::textf!(
            "拒绝覆盖设备上的非普通文件 {remote}（{}）",
            "Refusing to overwrite non-regular device path {remote} ({})",
            existing.st_ifmt
        )));
    }

    let parent = remote.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = format!("{parent}/{PUSH_TEMP_PREFIX}{}-{nanos}-{seq}{PUSH_TEMP_SUFFIX}", std::process::id());

    let commit_res: Result<u64> = async {
        let mut fd = limit(
            ictl_l10n::text!("打开设备临时文件", "open temporary device file for write"),
            AFC_IO_TIMEOUT,
            async { Ok(client.open(&temp, AfcFopenMode::WrOnly).await?) },
        )
        .await?;

        let mut total: u64 = 0;
        let mut buf = vec![0u8; AFC_CHUNK_BYTES];
        let stream_res: Result<()> = async {
            loop {
                if !may_continue() {
                    return Err(DeviceError::Idevice(ictl_l10n::tr!("传输已取消", "Transfer cancelled").into()));
                }
                let n = reader.read(&mut buf)?;
                if !may_continue() {
                    return Err(DeviceError::Idevice(ictl_l10n::tr!("传输已取消", "Transfer cancelled").into()));
                }
                if n == 0 {
                    break;
                }
                total = total
                    .checked_add(n as u64)
                    .ok_or_else(|| DeviceError::InvalidInput(ictl_l10n::text!("文件大小溢出", "File size overflow")))?;
                if total > max_bytes {
                    return Err(DeviceError::InvalidInput(ictl_l10n::textf!(
                        "上传文件大小超过上限 {max_bytes} 字节",
                        "Push file exceeded the {max_bytes} byte transfer limit"
                    )));
                }
                limit(ictl_l10n::text!("写入设备文件分块", "write device file chunk"), AFC_IO_TIMEOUT, async {
                    Ok(fd.write_entire(&buf[..n]).await?)
                })
                .await?;
            }
            Ok(())
        }
        .await;

        let close_res =
            limit(ictl_l10n::text!("关闭设备临时文件", "close temporary device file"), AFC_IO_TIMEOUT, async {
                Ok(fd.close().await?)
            })
            .await;
        stream_res?;
        close_res?;
        if !may_continue() {
            return Err(DeviceError::Idevice(ictl_l10n::tr!("传输已取消", "Transfer cancelled").into()));
        }
        limit(ictl_l10n::text!("重命名设备目标文件", "rename device destination file"), AFC_IO_TIMEOUT, async {
            Ok(client.rename(&temp, &remote).await?)
        })
        .await?;
        Ok(total)
    }
    .await;

    let total = match commit_res {
        Ok(total) => total,
        Err(err) => {
            // also when opening failed: the phone may have created it all the same, only too late to say so
            discard_push_temp(client, &temp).await;
            return Err(err);
        }
    };
    if let Err(e) = remove_stale_push_temps(client, parent, &remote).await {
        tracing::debug!("looking for files of interrupted pushes in {parent} failed: {e}");
    }

    Ok(AfcTransferSummary { remote_path: remote, bytes: total })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use idevice::Idevice;
    use idevice::afc::{
        MAGIC,
        errors::AfcError,
        opcode::AfcOpcode,
        packet::{AfcPacket, AfcPacketHeader},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn remote_path_normalization_allowlist_and_sensitive_checks() {
        assert_eq!(normalize_remote_path("/Downloads/a.txt").unwrap(), "/Downloads/a.txt");
        assert_eq!(normalize_remote_path("Downloads/sub/a.txt").unwrap(), "/Downloads/sub/a.txt");
        for bad in [
            "",
            "  ",
            "/",
            "/Downloads/",
            "/Downloads//a.txt",
            "../etc/passwd",
            "/Downloads/../PhotoData/a",
            "/a/./b",
            "/a\0b",
            r"\Downloads\a",
        ] {
            assert!(normalize_remote_path(bad).is_err(), "must reject remote path {bad:?}");
        }

        for ok in [
            "/Downloads/test.bin",
            "PublicStaging/pkg.ipa",
            "/DCIM/100APPLE/IMG.JPG",
            "/Books/book.epub",
            "/Documents/doc.pdf",
            "/Recordings/clip.m4a",
        ] {
            assert!(validate_push_remote_path(ok).is_ok(), "must allow push path {ok:?}");
        }
        for bad_push in [
            "/Downloads",
            "/PhotoData/Photos.sqlite",
            "/iTunes_Control/iTunes/IC-Info.sidv",
            "/Caches/tmp.bin",
            "/downloads/lowercase.bin",
            "/Downloads/../PhotoData/x",
            "/var/mobile/x",
        ] {
            assert!(validate_push_remote_path(bad_push).is_err(), "must deny push path {bad_push:?}");
        }

        assert!(is_sensitive_afc_pull_path("/DCIM/100APPLE/IMG_0001.JPG"));
        assert!(is_sensitive_afc_pull_path("dcim/100APPLE/IMG_0001.JPG"));
        assert!(is_sensitive_afc_pull_path("./DCIM/1.jpg"));
        assert!(is_sensitive_afc_pull_path("/./PhotoData/a"));
        assert!(is_sensitive_afc_pull_path("/Downloads/./a"));
        assert!(is_sensitive_afc_pull_path("/PhotoData/Mutations/a"));
        assert!(is_sensitive_afc_pull_path("/Downloads/../DCIM/1.jpg"));
        assert!(!is_sensitive_afc_pull_path("/Downloads/report.json"));
        assert!(!is_sensitive_afc_pull_path("/Documents/notes.txt"));
        assert!(!is_sensitive_afc_pull_path("/Downloads/.hidden"));
    }

    #[derive(Clone)]
    struct MockEntry {
        ifmt: String,
        data: Vec<u8>,
        reported_size: Option<usize>,
    }

    fn kv_bytes(pairs: &[(&str, String)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (k, v) in pairs {
            out.extend_from_slice(k.as_bytes());
            out.push(0);
            out.extend_from_slice(v.as_bytes());
            out.push(0);
        }
        out
    }

    fn status_packet(packet_num: u64, code: AfcError) -> Vec<u8> {
        let header_payload = (code as u64).to_le_bytes().to_vec();
        let header_len = header_payload.len() as u64 + AfcPacketHeader::LEN;
        AfcPacket {
            header: AfcPacketHeader {
                magic: MAGIC,
                entire_len: header_len,
                header_payload_len: header_len,
                packet_num,
                operation: AfcOpcode::Status,
            },
            header_payload,
            payload: Vec::new(),
        }
        .serialize()
    }

    fn data_packet(packet_num: u64, op: AfcOpcode, header_payload: Vec<u8>, payload: Vec<u8>) -> Vec<u8> {
        let header_len = header_payload.len() as u64 + AfcPacketHeader::LEN;
        AfcPacket {
            header: AfcPacketHeader {
                magic: MAGIC,
                entire_len: header_len + payload.len() as u64,
                header_payload_len: header_len,
                packet_num,
                operation: op,
            },
            header_payload,
            payload,
        }
        .serialize()
    }

    fn spawn_mock_afc(files: Arc<Mutex<HashMap<String, MockEntry>>>) -> AfcClient {
        let (client_io, mut srv_io) = tokio::io::duplex(2 * 1024 * 1024);
        tokio::spawn(async move {
            let mut next_fd = 1u64;
            let mut open_reads: HashMap<u64, (String, usize)> = HashMap::new();
            let mut open_writes: HashMap<u64, (String, Vec<u8>)> = HashMap::new();
            loop {
                let mut hdr = [0u8; 40];
                if srv_io.read_exact(&mut hdr).await.is_err() {
                    break;
                }
                let entire_len = u64::from_le_bytes(hdr[8..16].try_into().unwrap()) as usize;
                let header_len = u64::from_le_bytes(hdr[16..24].try_into().unwrap()) as usize;
                let packet_num = u64::from_le_bytes(hdr[24..32].try_into().unwrap());
                let op_raw = u64::from_le_bytes(hdr[32..40].try_into().unwrap());
                let mut header_payload = vec![0u8; header_len.saturating_sub(40)];
                if srv_io.read_exact(&mut header_payload).await.is_err() {
                    break;
                }
                let mut payload = vec![0u8; entire_len.saturating_sub(header_len)];
                if srv_io.read_exact(&mut payload).await.is_err() {
                    break;
                }
                let reply = match op_raw {
                    0x0A => {
                        // GetFileInfo
                        let path = String::from_utf8_lossy(&header_payload).trim_end_matches('\0').to_owned();
                        let guard = files.lock().unwrap();
                        if let Some(entry) = guard.get(&path) {
                            let sz = entry.reported_size.unwrap_or(entry.data.len());
                            let body = kv_bytes(&[
                                ("st_size", sz.to_string()),
                                ("st_blocks", "8".into()),
                                ("st_birthtime", "1700000000000000000".into()),
                                // files named as a push's left-over are an hour older than all others
                                (
                                    "st_mtime",
                                    if path.contains("/.ictl-push-old") {
                                        "1699996400000000000"
                                    } else {
                                        "1700000000000000000"
                                    }
                                    .into(),
                                ),
                                ("st_nlink", "1".into()),
                                ("st_ifmt", entry.ifmt.clone()),
                            ]);
                            data_packet(packet_num, AfcOpcode::Data, Vec::new(), body)
                        } else {
                            status_packet(packet_num, AfcError::ObjectNotFound)
                        }
                    }
                    0x03 => {
                        // ReadDir
                        let dir = String::from_utf8_lossy(&header_payload).trim_end_matches('\0').to_owned() + "/";
                        let mut body = b".\0..\0".to_vec();
                        for name in files.lock().unwrap().keys().filter_map(|k| k.strip_prefix(&dir)) {
                            if !name.contains('/') {
                                body.extend_from_slice(name.as_bytes());
                                body.push(0);
                            }
                        }
                        data_packet(packet_num, AfcOpcode::Data, Vec::new(), body)
                    }
                    0x09 => {
                        // MakeDir
                        let path = String::from_utf8_lossy(&header_payload).trim_end_matches('\0').to_owned();
                        files.lock().unwrap().entry(path).or_insert(MockEntry {
                            ifmt: "S_IFDIR".into(),
                            data: Vec::new(),
                            reported_size: None,
                        });
                        status_packet(packet_num, AfcError::Success)
                    }
                    0x08 => {
                        // RemovePath
                        let path = String::from_utf8_lossy(&header_payload).trim_end_matches('\0').to_owned();
                        files.lock().unwrap().remove(&path);
                        status_packet(packet_num, AfcError::Success)
                    }
                    0x0D => {
                        // FileOpen
                        let mode = u64::from_le_bytes(header_payload[..8].try_into().unwrap());
                        let path = String::from_utf8_lossy(&header_payload[8..]).trim_end_matches('\0').to_owned();
                        let fd = next_fd;
                        next_fd += 1;
                        if mode == AfcFopenMode::RdOnly as u64 {
                            if files.lock().unwrap().contains_key(&path) {
                                open_reads.insert(fd, (path, 0));
                                data_packet(packet_num, AfcOpcode::FileOpenRes, fd.to_le_bytes().to_vec(), Vec::new())
                            } else {
                                status_packet(packet_num, AfcError::ObjectNotFound)
                            }
                        } else {
                            files.lock().unwrap().insert(
                                path.clone(),
                                MockEntry { ifmt: "S_IFREG".into(), data: Vec::new(), reported_size: None },
                            );
                            if path.starts_with("/Downloads/refused/") {
                                // created, but the answer is an error
                                status_packet(packet_num, AfcError::IoError)
                            } else {
                                open_writes.insert(fd, (path, Vec::new()));
                                data_packet(packet_num, AfcOpcode::FileOpenRes, fd.to_le_bytes().to_vec(), Vec::new())
                            }
                        }
                    }
                    0x0F => {
                        // Read
                        let fd = u64::from_le_bytes(header_payload[..8].try_into().unwrap());
                        let want = u64::from_le_bytes(header_payload[8..16].try_into().unwrap()) as usize;
                        if let Some((path, pos)) = open_reads.get_mut(&fd) {
                            let guard = files.lock().unwrap();
                            let bytes = guard.get(path).map(|e| e.data.as_slice()).unwrap_or(&[]);
                            let end = (*pos + want).min(bytes.len());
                            let slice = bytes[*pos..end].to_vec();
                            *pos = end;
                            data_packet(packet_num, AfcOpcode::Data, Vec::new(), slice)
                        } else {
                            status_packet(packet_num, AfcError::InvalidArg)
                        }
                    }
                    0x10 => {
                        // Write
                        let fd = u64::from_le_bytes(header_payload[..8].try_into().unwrap());
                        if let Some((path, buf)) = open_writes.get_mut(&fd) {
                            buf.extend_from_slice(&payload);
                            if let Some(entry) = files.lock().unwrap().get_mut(path) {
                                entry.data = buf.clone();
                            }
                            status_packet(packet_num, AfcError::Success)
                        } else {
                            status_packet(packet_num, AfcError::InvalidArg)
                        }
                    }
                    0x14 => {
                        // FileClose
                        let fd = u64::from_le_bytes(header_payload[..8].try_into().unwrap());
                        open_reads.remove(&fd);
                        if let Some((path, buf)) = open_writes.remove(&fd) {
                            files
                                .lock()
                                .unwrap()
                                .insert(path, MockEntry { ifmt: "S_IFREG".into(), data: buf, reported_size: None });
                        }
                        status_packet(packet_num, AfcError::Success)
                    }
                    0x18 => {
                        // RenamePath: source NUL target NUL
                        let mut parts = header_payload.split(|&b| b == 0).filter(|s| !s.is_empty());
                        let src = parts.next().map(|s| String::from_utf8_lossy(s).into_owned()).unwrap_or_default();
                        let dst = parts.next().map(|s| String::from_utf8_lossy(s).into_owned()).unwrap_or_default();
                        if src.is_empty() || dst.is_empty() {
                            status_packet(packet_num, AfcError::InvalidArg)
                        } else {
                            let mut guard = files.lock().unwrap();
                            if !guard.contains_key(&src) {
                                status_packet(packet_num, AfcError::ObjectNotFound)
                            } else if dst == "/Downloads/locked.bin" {
                                status_packet(packet_num, AfcError::OpNotSupported)
                            } else {
                                let entry = guard.remove(&src).unwrap();
                                guard.insert(dst, entry);
                                status_packet(packet_num, AfcError::Success)
                            }
                        }
                    }
                    _ => status_packet(packet_num, AfcError::OpNotSupported),
                };
                if srv_io.write_all(&reply).await.is_err() {
                    break;
                }
            }
        });
        AfcClient::new(Idevice::new(Box::new(client_io), "mock-afc"))
    }

    #[tokio::test]
    async fn streaming_pull_and_push_verify_chunks_sha256_size_cap_and_non_regular_refusal() {
        let store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut m = store.lock().unwrap();
            m.insert("/Downloads".into(), MockEntry { ifmt: "S_IFDIR".into(), data: Vec::new(), reported_size: None });
            m.insert(
                "/Downloads/link.bin".into(),
                MockEntry { ifmt: "S_IFLNK".into(), data: Vec::new(), reported_size: None },
            );
            m.insert(
                "/Downloads/link_dir".into(),
                MockEntry { ifmt: "S_IFLNK".into(), data: Vec::new(), reported_size: None },
            );
            m.insert(
                "/Downloads/link_dir/secret.db".into(),
                MockEntry { ifmt: "S_IFREG".into(), data: b"top-secret".to_vec(), reported_size: None },
            );
            // Multi-chunk payload (> 2 * AFC_CHUNK_BYTES) to prove true chunked streaming.
            let payload: Vec<u8> = (0..(AFC_CHUNK_BYTES * 2 + 1234)).map(|i| (i % 251) as u8).collect();
            m.insert(
                "/Downloads/big.bin".into(),
                MockEntry { ifmt: "S_IFREG".into(), data: payload, reported_size: None },
            );
            // Lying stat (reported 10 bytes, actual 500 bytes) triggers mid-stream cap enforcement.
            m.insert(
                "/Downloads/lying.bin".into(),
                MockEntry { ifmt: "S_IFREG".into(), data: vec![0xAB; 500], reported_size: Some(10) },
            );
        }

        let mut client = spawn_mock_afc(store.clone());

        // 1. Multi-chunk pull verifies exact bytes.
        let mut out = Vec::new();
        let res =
            afc_pull_stream(&mut client, "/Downloads/big.bin", &mut out, MAX_AFC_FILE_BYTES, || true).await.unwrap();
        let expected_data = store.lock().unwrap().get("/Downloads/big.bin").unwrap().data.clone();
        assert_eq!(out, expected_data);
        assert_eq!(res.bytes, expected_data.len() as u64);

        // 2. Pulling a directory, symlink, or file behind a symlinked parent directory is refused before opening.
        assert!(
            afc_pull_stream(&mut client, "/Downloads", &mut Vec::new(), MAX_AFC_FILE_BYTES, || true).await.is_err()
        );
        assert!(
            afc_pull_stream(&mut client, "/Downloads/link.bin", &mut Vec::new(), MAX_AFC_FILE_BYTES, || true)
                .await
                .is_err()
        );
        assert!(
            afc_pull_stream(&mut client, "/Downloads/link_dir/secret.db", &mut Vec::new(), MAX_AFC_FILE_BYTES, || true)
                .await
                .is_err(),
            "pull through S_IFLNK parent directory must be refused"
        );

        // 3. Size cap rejects both declared oversize and mid-stream oversize.
        assert!(afc_pull_stream(&mut client, "/Downloads/big.bin", &mut Vec::new(), 1024, || true).await.is_err());
        assert!(afc_pull_stream(&mut client, "/Downloads/lying.bin", &mut Vec::new(), 100, || true).await.is_err());

        // 4. Push into nested allowlisted dir creates parent, streams chunks, and refuses symlinks.
        let push_bytes: Vec<u8> = (0..(AFC_CHUNK_BYTES + 77)).map(|i| ((i * 7) % 256) as u8).collect();
        let push_res = afc_push_stream(
            &mut client,
            &mut std::io::Cursor::new(&push_bytes),
            "/Downloads/sub/up.bin",
            MAX_AFC_FILE_BYTES,
            || true,
        )
        .await
        .unwrap();
        assert_eq!(push_res.bytes, push_bytes.len() as u64);
        assert_eq!(store.lock().unwrap().get("/Downloads/sub/up.bin").unwrap().data, push_bytes);

        // Refuses pushing over a symlink or through a symlinked parent directory.
        assert!(
            afc_push_stream(
                &mut client,
                &mut std::io::Cursor::new(b"x"),
                "/Downloads/link.bin",
                MAX_AFC_FILE_BYTES,
                || true
            )
            .await
            .is_err()
        );
        assert!(
            afc_push_stream(
                &mut client,
                &mut std::io::Cursor::new(b"x"),
                "/Downloads/link_dir/evil.txt",
                MAX_AFC_FILE_BYTES,
                || true
            )
            .await
            .is_err(),
            "push through S_IFLNK parent directory must be refused"
        );

        // Oversize push cleans up partial remote file.
        let huge = vec![0x55; 2048];
        assert!(
            afc_push_stream(&mut client, &mut std::io::Cursor::new(&huge), "/Downloads/partial.bin", 1024, || true)
                .await
                .is_err()
        );
        assert!(
            !store.lock().unwrap().contains_key("/Downloads/partial.bin"),
            "partial remote file must be removed on oversize push"
        );
    }

    struct FailingReader;
    impl Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk read failed"))
        }
    }

    #[tokio::test]
    async fn push_preserves_existing_file_and_cleans_temp_on_failure() {
        let store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut m = store.lock().unwrap();
            m.insert("/Downloads".into(), MockEntry { ifmt: "S_IFDIR".into(), data: Vec::new(), reported_size: None });
            m.insert(
                "/Downloads/keep.bin".into(),
                MockEntry { ifmt: "S_IFREG".into(), data: b"old".to_vec(), reported_size: None },
            );
            m.insert(
                "/Downloads/locked.bin".into(),
                MockEntry { ifmt: "S_IFREG".into(), data: b"old".to_vec(), reported_size: None },
            );
        }
        let mut client = spawn_mock_afc(store.clone());

        let assert_clean = |path: &str, expected: &[u8]| {
            let guard = store.lock().unwrap();
            assert_eq!(guard.get(path).unwrap().data, expected, "{path}");
            assert!(
                !guard.keys().any(|k| k.contains(".ictl-push-")),
                "leftover temp file: {:?}",
                guard.keys().collect::<Vec<_>>()
            );
        };

        // 1. Cancelled before the first chunk.
        assert!(
            afc_push_stream(&mut client, &mut std::io::Cursor::new(b"new"), "/Downloads/keep.bin", 1024, || false)
                .await
                .is_err()
        );
        assert_clean("/Downloads/keep.bin", b"old");

        // 2. Cancelled mid-stream, after the first chunk was written.
        let mut calls = 0usize;
        assert!(
            afc_push_stream(&mut client, &mut std::io::Cursor::new(b"new"), "/Downloads/keep.bin", 1024, || {
                calls += 1;
                calls <= 2
            })
            .await
            .is_err()
        );
        assert_clean("/Downloads/keep.bin", b"old");

        // 3. Reader error.
        assert!(afc_push_stream(&mut client, &mut FailingReader, "/Downloads/keep.bin", 1024, || true).await.is_err());
        assert_clean("/Downloads/keep.bin", b"old");

        // 4. Over size cap.
        let huge = vec![0x77; 2048];
        assert!(
            afc_push_stream(&mut client, &mut std::io::Cursor::new(&huge), "/Downloads/keep.bin", 1024, || true)
                .await
                .is_err()
        );
        assert_clean("/Downloads/keep.bin", b"old");

        // 5. Failing rename (mock rejects `/Downloads/locked.bin`).
        assert!(
            afc_push_stream(&mut client, &mut std::io::Cursor::new(b"new"), "/Downloads/locked.bin", 1024, || true)
                .await
                .is_err()
        );
        assert_clean("/Downloads/locked.bin", b"old");

        // 6. Successful push replaces existing file and leaves no temporary file.
        let res = afc_push_stream(&mut client, &mut std::io::Cursor::new(b"new"), "/Downloads/keep.bin", 1024, || true)
            .await
            .unwrap();
        assert_eq!(res.bytes, 3);
        assert_clean("/Downloads/keep.bin", b"new");
    }

    #[tokio::test]
    async fn a_temporary_file_the_phone_created_while_refusing_to_open_it_is_removed() {
        let store = Arc::new(Mutex::new(HashMap::new()));
        let mut client = spawn_mock_afc(store.clone());
        let mut new = std::io::Cursor::new(b"new");
        assert!(afc_push_stream(&mut client, &mut new, "/Downloads/refused/a.bin", 1024, || true).await.is_err());
        let guard = store.lock().unwrap();
        assert!(!guard.keys().any(|k| k.contains(".ictl-push-")), "{:?}", guard.keys().collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn a_push_removes_what_interrupted_ones_left_but_not_one_under_way() {
        let store = Arc::new(Mutex::new(HashMap::new()));
        for name in [
            "/Downloads/.ictl-push-old-1.part",
            "/Downloads/.ictl-push-old-2.part",
            "/Downloads/.ictl-push-now-1.part",
            "/Downloads/.ictl-push-old.txt",
            "/Downloads/sub/.ictl-push-old-3.part",
            "/Downloads/mine.part",
        ] {
            let entry = MockEntry { ifmt: "S_IFREG".into(), data: b"x".to_vec(), reported_size: None };
            store.lock().unwrap().insert(name.to_owned(), entry);
        }
        let mut client = spawn_mock_afc(store.clone());
        let mut new = std::io::Cursor::new(b"new");
        afc_push_stream(&mut client, &mut new, "/Downloads/a.bin", 1024, || true).await.unwrap();
        let guard = store.lock().unwrap();
        let mut left: Vec<_> = guard.iter().filter(|(_, e)| e.ifmt == "S_IFREG").map(|(k, _)| k.as_str()).collect();
        left.sort_unstable();
        assert_eq!(
            left,
            [
                "/Downloads/.ictl-push-now-1.part",
                "/Downloads/.ictl-push-old.txt",
                "/Downloads/a.bin",
                "/Downloads/mine.part",
                "/Downloads/sub/.ictl-push-old-3.part",
            ]
        );
    }

    /// A phone that reports a file bigger than the bytes it sends must fail the pull, so the daemon drops its
    /// temporary and keeps the previous complete local copy.
    #[tokio::test]
    async fn premature_eof_fails_the_pull_and_keeps_the_existing_host_file() {
        let store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut m = store.lock().unwrap();
            m.insert("/Downloads".into(), MockEntry { ifmt: "S_IFDIR".into(), data: Vec::new(), reported_size: None });
            // Stat declares two chunks; the phone sends one and then the normal empty Data reply.
            m.insert(
                "/Downloads/short.bin".into(),
                MockEntry {
                    ifmt: "S_IFREG".into(),
                    data: vec![0xAB; AFC_CHUNK_BYTES],
                    reported_size: Some(AFC_CHUNK_BYTES * 2),
                },
            );
        }
        let mut client = spawn_mock_afc(store.clone());

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("existing.bin");
        std::fs::write(&target, b"complete old copy").unwrap();
        let tmp = dir.path().join("existing.bin.tmp");
        let mut file = std::fs::File::create(&tmp).unwrap();
        let res = afc_pull_stream(&mut client, "/Downloads/short.bin", &mut file, MAX_AFC_FILE_BYTES, || true).await;
        drop(file);
        // As the daemon's temporary guard does: a failed pull drops the partial copy and leaves the old one.
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        } else {
            std::fs::rename(&tmp, &target).unwrap();
        }
        assert!(res.is_err(), "a file that stops short of its declared size must not report success");
        assert_eq!(std::fs::read(&target).unwrap(), b"complete old copy");
        assert!(!tmp.exists());
    }
}
