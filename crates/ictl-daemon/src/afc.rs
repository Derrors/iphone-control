//! Daemon-side controlled AFC file transfer (`2D-3`) with an unconditional host capability sandbox.
//!
//! Security invariants:
//! - Every host-side read or write performed by the daemon is strictly rooted under `<data_dir>/files/` (`0700` dirs,
//!   `0600` files). There is NO code path in `ictl-daemon` that accepts an arbitrary host path outside this directory.
//! - Relative host paths are validated before touching the filesystem: empty paths, absolute paths, `..`/`.` segments,
//!   backslashes, NUL bytes, drive/colon characters, and reserved `.tmp-afc-*` temp prefixes are hard-rejected.
//! - Every directory component from `<data_dir>/files` down to the file's parent is verified not to be a symlink, is
//!   tightened via `ictl_fs::ensure_private_dir`, and is checked via `canonicalize().starts_with(&canon_root)`.
//! - Reads open with `O_NOFOLLOW` (Unix) + `fstat` regular-file & 256 MiB checks.
//! - Writes stream into a `create_new` (`0600` + `O_NOFOLLOW`) `.tmp-afc-<uuid>` sibling guarded by an RAII cleanup
//!   drop guard, flush + `sync_all`, verify the destination is neither a symlink nor a directory, atomically rename,
//!   and `sync_dir` the parent directory.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use ictl_device::{
    Device, DeviceError,
    afc::{
        AfcRsdTarget, MAX_AFC_FILE_BYTES, afc_pull_stream, afc_push_stream, normalize_remote_path,
        validate_push_remote_path,
    },
};
use ictl_protocol::{AfcDirection, AfcTransferData, Delivery, FailureStage};
use sha2::{Digest, Sha256};

use crate::core::Daemon;
use crate::error::Error;

/// Subdirectory under `data_dir` that unconditionally jails every daemon-side AFC transfer.
pub const FILES_SUBDIR: &str = "files";
/// Default subdirectory under `<data_dir>/files/` when `AfcPull.local_rel_path` is omitted.
const DEFAULT_PULL_SUBDIR: &str = "pull";
/// Reserved temp-file prefix inside sandbox directories for atomic pull writes.
const TMP_PREFIX: &str = ictl_protocol::AFC_PULL_TEMP_PREFIX;

/// Validates and splits a sandbox-relative host path (`a/b/c.bin` -> `["a", "b", "c.bin"]`).
///
/// Rejects empty/whitespace paths, NUL bytes, backslashes, leading `/`, Windows drive/colon prefixes (`:`),
/// empty segments (`//` or trailing `/`), `.`, `..`, and any segment starting with `.tmp-afc-`.
pub(crate) fn normalize_local_rel_path(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ictl_l10n::tr!("宿主相对路径不能为空", "local_path must be non-empty").into());
    }
    if trimmed.contains('\0') {
        return Err(ictl_l10n::tr!("宿主路径不能包含空字节", "local_path cannot contain NUL bytes").into());
    }
    if trimmed.contains('\\') {
        return Err(ictl_l10n::tr!(
            "宿主相对路径请使用 '/' 分隔，不要包含 '\\'",
            "local_path must use '/' separators, not '\\'"
        )
        .into());
    }
    if trimmed.starts_with('/') {
        return Err(ictl_l10n::tr!(
            "宿主路径必须是 <data_dir>/files/ 内的相对路径，不能以 '/' 开头",
            "local_path must be a relative path inside <data_dir>/files/, not an absolute path"
        )
        .into());
    }
    if trimmed.contains(':') {
        return Err(ictl_l10n::tr!("宿主相对路径不能包含 ':'", "local_path cannot contain ':'").into());
    }
    let mut segs = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() {
            return Err(ictl_l10n::tr!(
                "宿主相对路径不能包含空段（'//'）或以 '/' 结尾",
                "local_path cannot contain empty segments ('//') or end with '/'"
            )
            .into());
        }
        if seg == "." || seg == ".." {
            return Err(ictl_l10n::tr!(
                "宿主相对路径禁止包含 '.' 或 '..' 目录穿越",
                "local_path cannot contain '.' or '..' traversal segments"
            )
            .into());
        }
        if seg.starts_with(TMP_PREFIX) {
            return Err(ictl_l10n::tr!(
                "宿主路径不能使用保留临时文件前缀 .tmp-afc-",
                "local_path cannot use the reserved .tmp-afc- prefix"
            )
            .into());
        }
        segs.push(seg.to_owned());
    }
    Ok(segs)
}

/// Resolves the default sandbox-relative destination (`pull/<basename>`) when `AfcPull.local_rel_path` is omitted.
pub(crate) fn default_pull_rel_segments(normalized_remote: &str) -> Result<Vec<String>, String> {
    let basename = normalized_remote
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .ok_or_else(|| ictl_l10n::tr!("无法从设备路径提取文件名", "Cannot determine filename from remote_path"))?;
    let safe_name = if basename.contains(':') || basename.starts_with(TMP_PREFIX) {
        format!("file_{}", basename.replace(':', "_"))
    } else {
        basename.to_owned()
    };
    Ok(vec![DEFAULT_PULL_SUBDIR.to_owned(), safe_name])
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
}

impl<W> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, hasher: Sha256::new() }
    }

    fn into_inner_and_hex(self) -> (W, String) {
        (self.inner, sha256_hex(&self.hasher.finalize()))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R> HashingReader<R> {
    fn new(inner: R) -> Self {
        Self { inner, hasher: Sha256::new() }
    }

    fn finalize_hex(self) -> String {
        sha256_hex(&self.hasher.finalize())
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

fn sha256_hex(digest: &[u8]) -> String {
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// RAII cleanup guard for an in-flight `.tmp-afc-*` file so any error, cancellation, or panic removes partial writes.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Ensures `<data_dir>/files/` exists as a real private `0700` directory and returns `(files_root, canon_root)`.
fn ensure_sandbox_root(data_dir: &Path) -> Result<(PathBuf, PathBuf), Error> {
    let root = data_dir.join(FILES_SUBDIR);
    ictl_fs::ensure_private_dir(&root).map_err(|e| {
        Error::preflight(ictl_l10n::trf!(
            "初始化文件沙箱目录 {} 失败：{e}",
            "Failed to initialize file sandbox {}: {e}",
            root.display()
        ))
    })?;
    let canon = std::fs::canonicalize(&root).map_err(|e| {
        Error::preflight(ictl_l10n::trf!(
            "规范化文件沙箱目录 {} 失败：{e}",
            "Failed to canonicalize file sandbox {}: {e}",
            root.display()
        ))
    })?;
    Ok((root, canon))
}

/// Walks parent directory segments inside `<data_dir>/files/`, creating missing directories (`0700`) when `create`
/// is true, refusing any symlink or non-directory component, and verifying every step stays strictly within
/// `canon_root`.
fn resolve_sandbox_parent(
    root: &Path,
    canon_root: &Path,
    parent_segs: &[String],
    create: bool,
) -> Result<PathBuf, Error> {
    let mut cur = root.to_path_buf();
    for seg in parent_segs {
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(Error::preflight(ictl_l10n::trf!(
                        "拒绝穿透符号链接目录：{}",
                        "Refused to traverse symlink directory: {}",
                        cur.display()
                    )));
                }
                if !meta.is_dir() {
                    return Err(Error::preflight(ictl_l10n::trf!(
                        "沙箱父路径不是目录：{}",
                        "Sandbox parent path is not a directory: {}",
                        cur.display()
                    )));
                }
                ictl_fs::ensure_private_dir(&cur).map_err(|e| {
                    Error::preflight(ictl_l10n::trf!(
                        "校验沙箱目录权限失败（{}）：{e}",
                        "Failed to verify sandbox directory permissions ({}): {e}",
                        cur.display()
                    ))
                })?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                ictl_fs::create_new_private_dir(&cur).map_err(|ce| {
                    Error::preflight(ictl_l10n::trf!(
                        "创建沙箱子目录失败（{}）：{ce}",
                        "Failed to create sandbox subdirectory ({}): {ce}",
                        cur.display()
                    ))
                })?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(Error::preflight(ictl_l10n::trf!(
                    "沙箱内找不到目录：{}",
                    "Sandbox directory not found: {}",
                    cur.display()
                )));
            }
            Err(e) => {
                return Err(Error::preflight(ictl_l10n::trf!(
                    "读取沙箱目录元数据失败（{}）：{e}",
                    "Failed to stat sandbox directory ({}): {e}",
                    cur.display()
                )));
            }
        }
        let canon = std::fs::canonicalize(&cur).map_err(|e| {
            Error::preflight(ictl_l10n::trf!(
                "规范化沙箱目录失败（{}）：{e}",
                "Failed to canonicalize sandbox directory ({}): {e}",
                cur.display()
            ))
        })?;
        if !canon.starts_with(canon_root) {
            return Err(Error::preflight(ictl_l10n::tr!(
                "拒绝访问沙箱目录 <data_dir>/files/ 之外的路径",
                "Refused access to path outside <data_dir>/files/ sandbox"
            )));
        }
    }
    Ok(cur)
}

/// Checks that `target` does not exist as a symlink or directory (non-regular entry) before writing or renaming.
fn ensure_target_not_symlink_or_dir(target: &Path) -> Result<(), Error> {
    match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(Error::preflight(ictl_l10n::trf!(
                    "拒绝覆盖符号链接：{}",
                    "Refused to overwrite symlink: {}",
                    target.display()
                )));
            }
            if !meta.is_file() {
                return Err(Error::preflight(ictl_l10n::trf!(
                    "目标路径不是普通文件：{}",
                    "Destination path is not a regular file: {}",
                    target.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::preflight(ictl_l10n::trf!(
            "检查目标文件失败（{}）：{e}",
            "Failed to stat destination ({}): {e}",
            target.display()
        ))),
    }
}

/// Opens an existing regular file strictly inside `<data_dir>/files/` for reading (`O_NOFOLLOW` on Unix + `fstat`
/// regular-file and `max_bytes` verification).
fn open_sandbox_file_for_read(data_dir: &Path, segs: &[String], max_bytes: u64) -> Result<(PathBuf, File), Error> {
    let (root, canon_root) = ensure_sandbox_root(data_dir)?;
    let (leaf, parent_segs) = segs
        .split_last()
        .ok_or_else(|| Error::preflight(ictl_l10n::tr!("宿主相对路径不能为空", "local_path must be non-empty")))?;
    let parent_dir = resolve_sandbox_parent(&root, &canon_root, parent_segs, false)?;
    let target = parent_dir.join(leaf);

    let lmeta = std::fs::symlink_metadata(&target).map_err(|e| {
        Error::preflight(ictl_l10n::trf!(
            "沙箱内找不到文件 {}：{e}",
            "Sandbox file not found ({}): {e}",
            target.display()
        ))
    })?;
    if lmeta.file_type().is_symlink() {
        return Err(Error::preflight(ictl_l10n::trf!(
            "拒绝读取符号链接：{}",
            "Refused to read symlink: {}",
            target.display()
        )));
    }
    if !lmeta.is_file() {
        return Err(Error::preflight(ictl_l10n::trf!(
            "仅支持上传普通文件：{}",
            "Only regular files can be pushed: {}",
            target.display()
        )));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(&target).map_err(|e| {
        Error::preflight(ictl_l10n::trf!(
            "打开沙箱文件失败（{}）：{e}",
            "Failed to open sandbox file ({}): {e}",
            target.display()
        ))
    })?;

    // Re-check via fstat on the open descriptor to defeat TOCTOU swaps.
    let fmeta = file.metadata().map_err(|e| {
        Error::preflight(ictl_l10n::trf!(
            "读取文件属性失败（{}）：{e}",
            "Failed to inspect open file ({}): {e}",
            target.display()
        ))
    })?;
    if !fmeta.is_file() {
        return Err(Error::preflight(ictl_l10n::trf!(
            "仅支持上传普通文件：{}",
            "Only regular files can be pushed: {}",
            target.display()
        )));
    }
    if fmeta.len() > max_bytes {
        return Err(Error::preflight(ictl_l10n::trf!(
            "文件 {} 大小 {} 字节，超过上传上限 {max_bytes} 字节",
            "File {} is {} bytes, exceeding the {max_bytes} byte push limit",
            target.display(),
            fmeta.len()
        )));
    }
    let canon_target = std::fs::canonicalize(&target).map_err(|e| {
        Error::preflight(ictl_l10n::trf!(
            "规范化沙箱文件失败（{}）：{e}",
            "Failed to canonicalize sandbox file ({}): {e}",
            target.display()
        ))
    })?;
    if !canon_target.starts_with(&canon_root) {
        return Err(Error::preflight(ictl_l10n::tr!(
            "拒绝访问沙箱目录 <data_dir>/files/ 之外的路径",
            "Refused access to path outside <data_dir>/files/ sandbox"
        )));
    }
    Ok((canon_target, file))
}

/// Prepares `<data_dir>/files/<segs>` for atomic pull write: creates parent dirs (`0700`), rejects existing symlink
/// or directory targets, and opens a private `0600` `O_NOFOLLOW` `create_new` sibling `.tmp-afc-<uuid>`.
fn create_sandbox_pull_temp(
    data_dir: &Path,
    segs: &[String],
) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf, File, TempFileGuard), Error> {
    let (root, canon_root) = ensure_sandbox_root(data_dir)?;
    let (leaf, parent_segs) = segs
        .split_last()
        .ok_or_else(|| Error::preflight(ictl_l10n::tr!("宿主相对路径不能为空", "local_path must be non-empty")))?;
    let parent_dir = resolve_sandbox_parent(&root, &canon_root, parent_segs, true)?;
    let target = parent_dir.join(leaf);
    ensure_target_not_symlink_or_dir(&target)?;

    let tmp_name = format!("{TMP_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let tmp_path = parent_dir.join(tmp_name);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(&tmp_path).map_err(|e| {
        Error::preflight(ictl_l10n::trf!(
            "创建沙箱临时文件失败（{}）：{e}",
            "Failed to create sandbox temp file ({}): {e}",
            tmp_path.display()
        ))
    })?;
    let guard = TempFileGuard::new(tmp_path.clone());
    Ok((canon_root, parent_dir, target, tmp_path, file, guard))
}

fn map_afc_error(err: DeviceError, op_zh: &str, op_en: &str, mutating: bool) -> Error {
    match err {
        DeviceError::InvalidInput(msg) => Error::preflight(msg.to_string()),
        other => {
            let delivery = if mutating { Delivery::Unknown } else { Delivery::NotSent };
            Error::action(
                delivery,
                FailureStage::Send,
                ictl_l10n::trf!("{op_zh}失败：{other}", "{op_en} failed: {other}"),
            )
        }
    }
}

/// Test-only injectable AFC transport so unit tests exercise the full production host sandbox, `Lane::Apart`,
/// `scope_check`, SHA-256 hashing, mid-transfer cancellation, atomic temp cleanup, and `Data::AfcTransfer` formatting
/// without a physical device.
#[cfg(test)]
pub(crate) type TestAfcPullFn =
    dyn Fn(&str, &mut dyn Write, u64, &mut dyn FnMut() -> bool) -> ictl_device::Result<u64> + Send + Sync;
#[cfg(test)]
pub(crate) type TestAfcPushFn =
    dyn Fn(&str, &mut dyn Read, u64, &mut dyn FnMut() -> bool) -> ictl_device::Result<u64> + Send + Sync;

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestAfcBackend {
    pub(crate) pull: std::sync::Arc<TestAfcPullFn>,
    pub(crate) push: std::sync::Arc<TestAfcPushFn>,
}

impl Daemon {
    /// Streams a device file into `<data_dir>/files/` (atomic `.tmp-afc-*` + `0600` + SHA-256), checking
    /// `may_continue` before opening, between chunks, and before atomic rename so caller cancellation, task
    /// pause/takeover/stop, or device lease invalidation cleans up any partial host file immediately.
    pub(crate) async fn afc_pull(
        &self,
        device: &Device,
        rsd: Option<AfcRsdTarget>,
        remote_path: &str,
        local_rel_path: Option<&str>,
        mut may_continue: impl FnMut() -> bool,
    ) -> crate::error::Result<(String, AfcTransferData)> {
        let remote = normalize_remote_path(remote_path).map_err(|e| Error::preflight(e.to_string()))?;
        let rel_segs = match local_rel_path {
            Some(rel) => normalize_local_rel_path(rel).map_err(Error::preflight)?,
            None => default_pull_rel_segments(&remote).map_err(Error::preflight)?,
        };
        if !may_continue() {
            return Err(Error::action(
                Delivery::NotSent,
                FailureStage::Preflight,
                ictl_l10n::tr!("传输已取消", "Transfer cancelled"),
            ));
        }
        let max_bytes = MAX_AFC_FILE_BYTES;
        let (canon_root, parent_dir, target, tmp_path, file, mut guard) =
            create_sandbox_pull_temp(&self.cfg.data_dir, &rel_segs)?;

        let mut writer = HashingWriter::new(file);

        #[cfg(test)]
        let test_backend = self.test_afc.lock().unwrap_or_else(|p| p.into_inner()).clone();
        #[cfg(test)]
        let bytes = if let Some(backend) = test_backend {
            (backend.pull)(&remote, &mut writer, max_bytes, &mut may_continue)
                .map_err(|e| map_afc_error(e, "拉取设备文件", "AFC pull", false))?
        } else {
            let mut conn = device.open_afc(rsd).await.map_err(|e| {
                Error::action(
                    Delivery::NotSent,
                    FailureStage::Connect,
                    ictl_l10n::trf!("连接设备 AFC 服务失败：{e}", "Failed to connect to device AFC service: {e}"),
                )
            })?;
            let res = afc_pull_stream(&mut conn.client, &remote, &mut writer, max_bytes, &mut may_continue).await;
            conn.finish().await;
            res.map_err(|e| map_afc_error(e, "拉取设备文件", "AFC pull", false))?.bytes
        };

        #[cfg(not(test))]
        let bytes = {
            let mut conn = device.open_afc(rsd).await.map_err(|e| {
                Error::action(
                    Delivery::NotSent,
                    FailureStage::Connect,
                    ictl_l10n::trf!("连接设备 AFC 服务失败：{e}", "Failed to connect to device AFC service: {e}"),
                )
            })?;
            let res = afc_pull_stream(&mut conn.client, &remote, &mut writer, max_bytes, &mut may_continue).await;
            conn.finish().await;
            res.map_err(|e| map_afc_error(e, "拉取设备文件", "AFC pull", false))?.bytes
        };

        if !may_continue() {
            return Err(Error::action(
                Delivery::NotSent,
                FailureStage::Send,
                ictl_l10n::tr!("传输已取消", "Transfer cancelled"),
            ));
        }

        let (file, sha256) = writer.into_inner_and_hex();
        file.sync_all().map_err(|e| {
            Error::action(
                Delivery::NotSent,
                FailureStage::Reply,
                ictl_l10n::trf!("刷盘失败：{e}", "Failed to fsync pulled file: {e}"),
            )
        })?;
        drop(file);

        // Re-verify parent containment and non-symlink target right before atomic rename.
        let canon_parent = std::fs::canonicalize(&parent_dir).map_err(|e| {
            Error::preflight(ictl_l10n::trf!("校验沙箱目录失败：{e}", "Failed to verify sandbox directory: {e}"))
        })?;
        if !canon_parent.starts_with(&canon_root) {
            return Err(Error::preflight(ictl_l10n::tr!(
                "拒绝写入沙箱目录 <data_dir>/files/ 之外的路径",
                "Refused to write outside <data_dir>/files/ sandbox"
            )));
        }
        ensure_target_not_symlink_or_dir(&target)?;
        std::fs::rename(&tmp_path, &target).map_err(|e| {
            Error::action(
                Delivery::NotSent,
                FailureStage::Reply,
                ictl_l10n::trf!("落盘重命名失败：{e}", "Failed to commit pulled file: {e}"),
            )
        })?;
        guard.disarm();
        let _ = ictl_fs::sync_dir(&parent_dir);

        let host_path = std::fs::canonicalize(&target).unwrap_or(target).display().to_string();
        let local_rel_path = rel_segs.join("/");
        let summary = ictl_l10n::trf!(
            "已从设备拉取 {remote} → {host_path}（{bytes} 字节，sha256: {sha256}）",
            "Pulled {remote} → {host_path} ({bytes} bytes, sha256: {sha256})"
        );
        let data = AfcTransferData {
            direction: AfcDirection::Pull,
            remote_path: remote,
            local_rel_path,
            host_path,
            bytes,
            sha256,
        };
        Ok((summary, data))
    }

    /// Streams a regular host file strictly inside `<data_dir>/files/` up to an allowlisted device Media path,
    /// checking `may_continue` before opening and between chunks so task pause/takeover/stop or lease loss aborts
    /// promptly and removes any partial remote file.
    pub(crate) async fn afc_push(
        &self,
        device: &Device,
        rsd: Option<AfcRsdTarget>,
        local_rel_path: &str,
        remote_path: &str,
        mut may_continue: impl FnMut() -> bool,
    ) -> crate::error::Result<(String, AfcTransferData)> {
        let remote = validate_push_remote_path(remote_path).map_err(|e| Error::preflight(e.to_string()))?;
        let rel_segs = normalize_local_rel_path(local_rel_path).map_err(Error::preflight)?;
        if !may_continue() {
            return Err(Error::action(
                Delivery::NotSent,
                FailureStage::Preflight,
                ictl_l10n::tr!("传输已取消", "Transfer cancelled"),
            ));
        }
        let max_bytes = MAX_AFC_FILE_BYTES;
        let (canon_host, file) = open_sandbox_file_for_read(&self.cfg.data_dir, &rel_segs, max_bytes)?;

        let mut reader = HashingReader::new(file);

        #[cfg(test)]
        let test_backend = self.test_afc.lock().unwrap_or_else(|p| p.into_inner()).clone();
        #[cfg(test)]
        let bytes = if let Some(backend) = test_backend {
            (backend.push)(&remote, &mut reader, max_bytes, &mut may_continue)
                .map_err(|e| map_afc_error(e, "推送文件到设备", "AFC push", true))?
        } else {
            let mut conn = device.open_afc(rsd).await.map_err(|e| {
                Error::action(
                    Delivery::NotSent,
                    FailureStage::Connect,
                    ictl_l10n::trf!("连接设备 AFC 服务失败：{e}", "Failed to connect to device AFC service: {e}"),
                )
            })?;
            let res = afc_push_stream(&mut conn.client, &mut reader, &remote, max_bytes, &mut may_continue).await;
            conn.finish().await;
            res.map_err(|e| map_afc_error(e, "推送文件到设备", "AFC push", true))?.bytes
        };

        #[cfg(not(test))]
        let bytes = {
            let mut conn = device.open_afc(rsd).await.map_err(|e| {
                Error::action(
                    Delivery::NotSent,
                    FailureStage::Connect,
                    ictl_l10n::trf!("连接设备 AFC 服务失败：{e}", "Failed to connect to device AFC service: {e}"),
                )
            })?;
            let res = afc_push_stream(&mut conn.client, &mut reader, &remote, max_bytes, &mut may_continue).await;
            conn.finish().await;
            res.map_err(|e| map_afc_error(e, "推送文件到设备", "AFC push", true))?.bytes
        };

        let sha256 = reader.finalize_hex();
        let host_path = canon_host.display().to_string();
        let local_rel_path = rel_segs.join("/");
        let summary = ictl_l10n::trf!(
            "已推送 {host_path} → {remote}（{bytes} 字节，sha256: {sha256}）",
            "Pushed {host_path} → {remote} ({bytes} bytes, sha256: {sha256})"
        );
        let data = AfcTransferData {
            direction: AfcDirection::Push,
            remote_path: remote,
            local_rel_path,
            host_path,
            bytes,
            sha256,
        };
        Ok((summary, data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_rel_path_rejects_traversal_absolute_colon_backslash_and_tmp_prefix() {
        assert_eq!(normalize_local_rel_path("a/b/c.bin").unwrap(), vec!["a", "b", "c.bin"]);
        assert_eq!(normalize_local_rel_path(".cli-staging/abc123").unwrap(), vec![".cli-staging", "abc123"]);
        for bad in [
            "",
            "   ",
            "/etc/passwd",
            "../etc/passwd",
            "a/../b",
            "./a.bin",
            "a/./b",
            "a//b",
            "a/b/",
            r"a\b",
            "C:/Windows/win.ini",
            "a\0b",
            ".tmp-afc-hijack",
            "sub/.tmp-afc-123",
        ] {
            assert!(normalize_local_rel_path(bad).is_err(), "must reject {bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_rejects_symlink_escape_symlink_target_and_cleans_up_temp_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let outer = tempfile::tempdir().unwrap();
        let data_dir = outer.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let outside_dir = outer.path().join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_secret = outside_dir.join("secret.txt");
        std::fs::write(&outside_secret, b"top-secret").unwrap();

        let (root, _) = ensure_sandbox_root(&data_dir).unwrap();
        assert_eq!(std::fs::metadata(&root).unwrap().permissions().mode() & 0o777, 0o700);

        // 1. Symlink directory inside sandbox pointing outside MUST be rejected on both pull and push.
        symlink(&outside_dir, root.join("escape_dir")).unwrap();
        assert!(create_sandbox_pull_temp(&data_dir, &["escape_dir".into(), "pwn.txt".into()]).is_err());
        assert!(open_sandbox_file_for_read(&data_dir, &["escape_dir".into(), "secret.txt".into()], 1024).is_err());

        // 2. Symlink file inside sandbox pointing outside MUST be rejected on both push (O_NOFOLLOW) and pull (overwrite).
        symlink(&outside_secret, root.join("escape_file")).unwrap();
        assert!(open_sandbox_file_for_read(&data_dir, &["escape_file".into()], 1024).is_err());
        assert!(create_sandbox_pull_temp(&data_dir, &["escape_file".into()]).is_err());
        assert_eq!(std::fs::read(&outside_secret).unwrap(), b"top-secret", "outside file must remain untouched");

        // 3. Dropping TempFileGuard removes `.tmp-afc-*` automatically, and created temp file has mode 0600.
        let (_, _, _, tmp_path, file, guard) =
            create_sandbox_pull_temp(&data_dir, &["sub".into(), "ok.bin".into()]).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(tmp_path.exists());
        drop(file);
        drop(guard);
        assert!(!tmp_path.exists(), "dropping TempFileGuard must delete partial .tmp-afc-* file");

        // 4. Push read enforces max_bytes via fstat.
        std::fs::write(root.join("big.bin"), vec![0u8; 2048]).unwrap();
        assert!(open_sandbox_file_for_read(&data_dir, &["big.bin".into()], 1024).is_err());
        let (_, f) = open_sandbox_file_for_read(&data_dir, &["big.bin".into()], 4096).unwrap();
        assert_eq!(f.metadata().unwrap().len(), 2048);
    }
}
