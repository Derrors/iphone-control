//! CLI `iphone-control pull` / `iphone-control push` (`2D-3`).
//!
//! Keeps `ictl-daemon` 100% jailed inside `<data_dir>/files/` while letting CLI users pull to or push from any
//! local path their own shell user has access to: the CLI stages transfers through `<data_dir>/files/.cli-staging/<uuid>`
//! (`0700` dir, `0600` file, `O_NOFOLLOW`) and removes the temporary staged copy via an RAII guard, also when the user
//! stops the command ([`crate::interrupt`]). What a killed or crashed command leaves is removed by a later one
//! ([`claim_staging`]).

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use ictl_protocol::{AFC_PULL_TEMP_PREFIX, Data, MAX_AFC_FILE_BYTES, Request, Response};

use crate::client;

const STAGING_SUBDIR: &str = ".cli-staging";
/// In `data_dir`, not in `files/`, where a transfer could replace it
const STAGING_LOCK: &str = "cli-staging.lock";
const COPY_CHUNK_BYTES: usize = 256 * 1024;

/// RAII drop guard that deletes a staged or temporary file on exit unless disarmed.
struct FileCleanupGuard {
    path: Option<PathBuf>,
}

impl FileCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for FileCleanupGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn ensure_staging_dir(data_dir: &Path) -> anyhow::Result<PathBuf> {
    let files_root = data_dir.join("files");
    ictl_fs::ensure_private_dir(&files_root).with_context(|| {
        ictl_l10n::trf!("初始化暂存根目录 {} 失败", "failed to initialize sandbox root {}", files_root.display())
    })?;
    let staging = files_root.join(STAGING_SUBDIR);
    ictl_fs::ensure_private_dir(&staging).with_context(|| {
        ictl_l10n::trf!(
            "初始化 CLI 暂存目录 {} 失败",
            "failed to initialize CLI staging directory {}",
            staging.display()
        )
    })?;
    Ok(staging)
}

/// Marks the staging directory as in use until the returned lock is dropped, after removing what killed commands left.
///
/// Every transfer holds the lock shared, so whoever gets it exclusively knows that nothing in there is in use. The
/// lock covers the directory, not each file, because on a pull the daemon is the one that writes the file.
/// `None` when the file can't be locked (some network file systems): nothing is removed then.
async fn claim_staging(data_dir: &Path, staging: &Path) -> Option<ictl_fs::FileLock> {
    let path = data_dir.join(STAGING_LOCK);
    match ictl_fs::FileLock::try_lock_exclusive(&path) {
        Ok(_alone) => remove_leftovers(staging),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(_) => return None,
    }
    // someone else may be removing leftovers, which takes an instant
    for _ in 0..100 {
        match ictl_fs::FileLock::try_lock_shared(&path) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => tokio::time::sleep(Duration::from_millis(50)).await,
            r => return r.ok(),
        }
    }
    None
}

/// Removes the files transfers create in the staging directory: staged copies, and the daemon's partial pulls.
fn remove_leftovers(staging: &Path) {
    let Ok(entries) = std::fs::read_dir(staging) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let ours = name.to_str().is_some_and(|n| {
            n.starts_with(AFC_PULL_TEMP_PREFIX) || (n.len() == 32 && uuid::Uuid::try_parse(n).is_ok())
        });
        if ours && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn create_private_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

fn open_regular_source(path: &Path) -> anyhow::Result<File> {
    let lmeta = std::fs::symlink_metadata(path)
        .with_context(|| ictl_l10n::trf!("找不到本地文件：{}", "local source file not found: {}", path.display()))?;
    if lmeta.file_type().is_symlink() {
        bail!("{}", ictl_l10n::trf!("拒绝推送符号链接：{}", "refusing to push symlink: {}", path.display()));
    }
    if !lmeta.is_file() {
        bail!("{}", ictl_l10n::trf!("仅支持推送普通文件：{}", "only regular files can be pushed: {}", path.display()));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts
        .open(path)
        .with_context(|| ictl_l10n::trf!("打开本地文件失败：{}", "failed to open local file: {}", path.display()))?;
    let fmeta = file.metadata()?;
    if !fmeta.is_file() {
        bail!("{}", ictl_l10n::trf!("仅支持推送普通文件：{}", "only regular files can be pushed: {}", path.display()));
    }
    if fmeta.len() > MAX_AFC_FILE_BYTES {
        bail!(
            "{}",
            ictl_l10n::trf!(
                "本地文件大小 {} 字节，超过上限 {} 字节",
                "local file is {} bytes, exceeding the {} byte limit",
                fmeta.len(),
                MAX_AFC_FILE_BYTES
            )
        );
    }
    Ok(file)
}

fn check_dest_safe(dest: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(dest) {
        Ok(m) if m.file_type().is_symlink() => {
            bail!("{}", ictl_l10n::trf!("拒绝覆盖符号链接：{}", "refusing to overwrite symlink: {}", dest.display()))
        }
        Ok(m) if !m.is_file() => bail!(
            "{}",
            ictl_l10n::trf!("目标路径不是普通文件：{}", "destination is not a regular file: {}", dest.display())
        ),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Resolves the final host destination file path for `iphone-control pull <remote_path> [local_dest]`.
fn resolve_pull_dest(normalized_remote: &str, local_dest: Option<&Path>) -> anyhow::Result<PathBuf> {
    let basename =
        normalized_remote.rsplit('/').next().filter(|s| !s.is_empty() && *s != "." && *s != "..").ok_or_else(|| {
            anyhow::anyhow!(
                "{}",
                ictl_l10n::tr!("无法从设备路径提取文件名", "cannot determine filename from remote_path")
            )
        })?;
    let dest = match local_dest {
        None => PathBuf::from(basename),
        Some(p) => {
            if p.as_os_str().is_empty() {
                bail!("{}", ictl_l10n::tr!("目标路径不能为空", "destination path cannot be empty"));
            }
            match std::fs::symlink_metadata(p) {
                Ok(m) if m.file_type().is_symlink() => bail!(
                    "{}",
                    ictl_l10n::trf!("拒绝写入符号链接目标：{}", "refusing symlink destination: {}", p.display())
                ),
                Ok(m) if m.is_dir() => p.join(basename),
                Ok(_) => p.to_path_buf(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if let Some(parent) = p.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                        let pm = std::fs::symlink_metadata(parent).with_context(|| {
                            ictl_l10n::trf!(
                                "目标父目录不存在：{}",
                                "destination parent directory does not exist: {}",
                                parent.display()
                            )
                        })?;
                        if !pm.is_dir() {
                            bail!(
                                "{}",
                                ictl_l10n::trf!(
                                    "目标父路径不是目录：{}",
                                    "destination parent is not a directory: {}",
                                    parent.display()
                                )
                            );
                        }
                    }
                    p.to_path_buf()
                }
                Err(e) => return Err(e.into()),
            }
        }
    };
    check_dest_safe(&dest)?;
    Ok(dest)
}

/// Lets other futures run between chunks, so that Ctrl-C stops a long copy.
async fn stream_copy_bounded(src: &mut File, dst: &mut File, max_bytes: u64) -> anyhow::Result<u64> {
    let mut buf = vec![0u8; COPY_CHUNK_BYTES];
    let mut total: u64 = 0;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.checked_add(n as u64).ok_or_else(|| anyhow::anyhow!("file size overflow"))?;
        if total > max_bytes {
            bail!(
                "{}",
                ictl_l10n::trf!(
                    "文件大小超过上限 {max_bytes} 字节",
                    "file exceeded the {max_bytes} byte transfer limit"
                )
            );
        }
        dst.write_all(&buf[..n])?;
        tokio::task::yield_now().await;
    }
    dst.flush()?;
    dst.sync_all()?;
    Ok(total)
}

/// Moves a staged file to `dest` (fast atomic rename on same mount; `0600` temp-copy + atomic rename across mounts),
/// refusing to overwrite symlinks or directories.
async fn commit_staged_to_dest(staged: &Path, staged_guard: &mut FileCleanupGuard, dest: &Path) -> anyhow::Result<()> {
    check_dest_safe(dest)?;
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    match std::fs::rename(staged, dest) {
        Ok(()) => {
            staged_guard.disarm();
            let _ = ictl_fs::sync_dir(parent);
            Ok(())
        }
        Err(_) => {
            // Cross-device link (EXDEV) or mount boundary: stream-copy into a sibling private temp file and rename.
            let tmp_name = format!(".tmp-ictl-pull-{}", uuid::Uuid::new_v4().simple());
            let tmp_path = parent.join(tmp_name);
            let mut dst = create_private_file(&tmp_path).with_context(|| {
                ictl_l10n::trf!(
                    "创建目标临时文件失败：{}",
                    "failed to create destination temp file: {}",
                    tmp_path.display()
                )
            })?;
            let mut tmp_guard = FileCleanupGuard::new(tmp_path.clone());
            let mut src = open_regular_source(staged)?;
            stream_copy_bounded(&mut src, &mut dst, MAX_AFC_FILE_BYTES).await?;
            drop(dst);
            drop(src);
            check_dest_safe(dest)?;
            std::fs::rename(&tmp_path, dest).with_context(|| {
                ictl_l10n::trf!("写入目标文件失败：{}", "failed to commit destination file: {}", dest.display())
            })?;
            tmp_guard.disarm();
            let _ = ictl_fs::sync_dir(parent);
            Ok(())
        }
    }
}

/// `iphone-control pull <remote_path> [local_dest]`
pub async fn pull(socket: &Path, data_dir: &Path, remote_path: &str, local_dest: Option<&Path>) -> anyhow::Result<()> {
    let remote = ictl_device::afc::normalize_remote_path(remote_path).map_err(|e| anyhow::anyhow!("{e}"))?;
    let dest = resolve_pull_dest(&remote, local_dest)?;
    let staging_dir = ensure_staging_dir(data_dir)?;
    let _in_use = claim_staging(data_dir, &staging_dir).await;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let staged_rel = format!("{STAGING_SUBDIR}/{id}");
    let staged_abs = staging_dir.join(&id);
    let mut staged_guard = FileCleanupGuard::new(staged_abs.clone());

    let resp =
        client::ask(socket, Request::AfcPull { remote_path: remote.clone(), local_rel_path: Some(staged_rel) }).await?;
    match resp {
        Response::Text { text, data, .. } => {
            commit_staged_to_dest(&staged_abs, &mut staged_guard, &dest).await?;
            drop(staged_guard);
            if let Some(Data::AfcTransfer(info)) = data {
                println!(
                    "{}",
                    ictl_l10n::trf!(
                        "已拉取 {} → {}（{} 字节，sha256: {}）",
                        "Pulled {} → {} ({} bytes, sha256: {})",
                        info.remote_path,
                        dest.display(),
                        info.bytes,
                        info.sha256
                    )
                );
            } else {
                println!("{text}");
            }
            Ok(())
        }
        Response::Error { message, .. } => bail!("{message}"),
        Response::Image { caption, .. } => {
            println!("{caption}");
            Ok(())
        }
    }
}

/// `iphone-control push <local_src> <remote_path>`
pub async fn push(socket: &Path, data_dir: &Path, local_src: &Path, remote_path: &str) -> anyhow::Result<()> {
    let remote = ictl_device::afc::validate_push_remote_path(remote_path).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut src = open_regular_source(local_src)?;
    let staging_dir = ensure_staging_dir(data_dir)?;
    let _in_use = claim_staging(data_dir, &staging_dir).await;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let staged_rel = format!("{STAGING_SUBDIR}/{id}");
    let staged_abs = staging_dir.join(&id);
    let staged_guard = FileCleanupGuard::new(staged_abs.clone());
    let mut dst = create_private_file(&staged_abs).with_context(|| {
        ictl_l10n::trf!("创建暂存文件失败：{}", "failed to create staging file: {}", staged_abs.display())
    })?;
    stream_copy_bounded(&mut src, &mut dst, MAX_AFC_FILE_BYTES).await?;
    drop(dst);
    drop(src);

    let resp = client::ask(socket, Request::AfcPush { local_rel_path: staged_rel, remote_path: remote }).await?;
    drop(staged_guard);
    match resp {
        Response::Text { text, data, .. } => {
            if let Some(Data::AfcTransfer(info)) = data {
                println!(
                    "{}",
                    ictl_l10n::trf!(
                        "已推送 {} → {}（{} 字节，sha256: {}）",
                        "Pushed {} → {} ({} bytes, sha256: {})",
                        local_src.display(),
                        info.remote_path,
                        info.bytes,
                        info.sha256
                    )
                );
            } else {
                println!("{text}");
            }
            Ok(())
        }
        Response::Error { message, .. } => bail!("{message}"),
        Response::Image { caption, .. } => {
            println!("{caption}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[cfg(unix)]
    #[test]
    fn pull_dest_and_source_refuse_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.txt");
        std::fs::write(&target, b"hello").unwrap();
        let link = dir.path().join("link.txt");
        symlink(&target, &link).unwrap();

        assert!(open_regular_source(&link).is_err(), "must refuse symlink source");
        assert!(open_regular_source(dir.path()).is_err(), "must refuse directory source");
        assert!(resolve_pull_dest("/Downloads/a.txt", Some(&link)).is_err(), "must refuse symlink destination");

        // Directory destination appends remote basename and still rejects symlink inside that directory.
        let sub = dir.path().join("out");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(resolve_pull_dest("/Downloads/a.txt", Some(&sub)).unwrap(), sub.join("a.txt"));
        symlink(&target, sub.join("trap.txt")).unwrap();
        assert!(resolve_pull_dest("/Downloads/trap.txt", Some(&sub)).is_err());
    }

    #[tokio::test]
    async fn leftovers_are_removed_only_when_no_transfer_is_under_way() {
        let work = tempfile::tempdir().unwrap();
        let data = work.path();
        let staging = ensure_staging_dir(data).unwrap();
        let staged = uuid::Uuid::new_v4().simple().to_string();
        let partial = format!("{AFC_PULL_TEMP_PREFIX}{}", uuid::Uuid::new_v4().simple());
        let names = || {
            let mut v: Vec<_> =
                std::fs::read_dir(&staging).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            v.sort();
            v
        };
        std::fs::write(staging.join("notes.txt"), "not a transfer's").unwrap();
        std::fs::create_dir(staging.join(uuid::Uuid::new_v4().simple().to_string())).unwrap();

        let first = claim_staging(data, &staging).await;
        assert!(first.is_some());
        for n in [&staged, &partial] {
            std::fs::write(staging.join(n), "x").unwrap();
        }
        let second = claim_staging(data, &staging).await;
        assert!(second.is_some(), "transfers can run side by side");
        assert_eq!(names().len(), 4, "the first transfer's files were taken from it");

        drop(first);
        drop(claim_staging(data, &staging).await);
        assert_eq!(names().len(), 4, "the second transfer is still under way");

        drop(second);
        drop(claim_staging(data, &staging).await);
        let left = names();
        assert!(!left.contains(&staged) && !left.contains(&partial), "{left:?}");
        assert_eq!(left.len(), 2, "what no transfer made is left alone: {left:?}");
    }

    #[tokio::test]
    async fn cli_push_and_pull_stage_through_sandbox_and_always_cleanup() {
        let sock_dir = ictl_fs::short_temp_dir("afccli");
        let socket = sock_dir.path().join("ctl.sock");
        let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
        let work = tempfile::tempdir().unwrap();
        let data_dir = work.path().join("data");
        let user_dir = work.path().join("user");
        std::fs::create_dir_all(&user_dir).unwrap();
        let src_file = user_dir.join("upload.bin");
        let payload = b"cli-afc-staging-payload-987654321";
        std::fs::write(&src_file, payload).unwrap();

        let data_dir_srv = data_dir.clone();
        let server = async {
            let stored;
            // 1. Push request: reads staged file from `<data_dir>/files/.cli-staging/<uuid>`.
            {
                let (mut peer, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
                let req: Request = serde_json::from_str(&line).unwrap();
                let Request::AfcPush { local_rel_path, remote_path } = req else { panic!("expected AfcPush") };
                assert!(local_rel_path.starts_with(".cli-staging/"));
                assert_eq!(remote_path, "/Downloads/upload.bin");
                stored = std::fs::read(data_dir_srv.join("files").join(&local_rel_path)).unwrap();
                let reply = Response::text_data(
                    "ok",
                    ictl_protocol::Outcome::default(),
                    Some(Data::AfcTransfer(Box::new(ictl_protocol::AfcTransferData {
                        direction: ictl_protocol::AfcDirection::Push,
                        remote_path,
                        local_rel_path,
                        host_path: "/staged".into(),
                        bytes: stored.len() as u64,
                        sha256: "deadbeef".into(),
                    }))),
                );
                peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await.unwrap();
            }
            // 2. Pull request: writes payload to `<data_dir>/files/.cli-staging/<uuid>`.
            {
                let (mut peer, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
                let req: Request = serde_json::from_str(&line).unwrap();
                let Request::AfcPull { remote_path, local_rel_path } = req else { panic!("expected AfcPull") };
                let rel = local_rel_path.expect("cli pull must pass staging rel path");
                assert!(rel.starts_with(".cli-staging/"));
                std::fs::write(data_dir_srv.join("files").join(&rel), &stored).unwrap();
                let reply = Response::text_data(
                    "ok",
                    ictl_protocol::Outcome::default(),
                    Some(Data::AfcTransfer(Box::new(ictl_protocol::AfcTransferData {
                        direction: ictl_protocol::AfcDirection::Pull,
                        remote_path,
                        local_rel_path: rel,
                        host_path: "/staged".into(),
                        bytes: stored.len() as u64,
                        sha256: "deadbeef".into(),
                    }))),
                );
                peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await.unwrap();
            }
            // 3. Failing push request: daemon returns Error; CLI MUST still delete staged file!
            {
                let (mut peer, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
                let reply = Response::error("simulated device full");
                peer.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await.unwrap();
            }
        };

        let dst_file = user_dir.join("pulled.bin");
        let client_fut = async {
            push(&socket, &data_dir, &src_file, "/Downloads/upload.bin").await.unwrap();
            pull(&socket, &data_dir, "/Downloads/upload.bin", Some(&dst_file)).await.unwrap();
            assert_eq!(std::fs::read(&dst_file).unwrap(), payload);
            assert!(push(&socket, &data_dir, &src_file, "/Downloads/fail.bin").await.is_err());
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async { tokio::join!(server, client_fut) })
            .await
            .unwrap();

        // Staging directory must be completely empty after both success and error.
        let leftovers: Vec<_> = std::fs::read_dir(data_dir.join("files").join(STAGING_SUBDIR)).unwrap().collect();
        assert!(leftovers.is_empty(), "CLI staging directory must have 0 leftover files: {leftovers:?}");
    }
}
