//! 未签名的 WDA 包：第一次签名前按固定版本下载 Appium 官方构建的真机包、核对 sha256，重新打成 ipa 放进数据目录。

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

pub const WDA_VERSION: &str = "v16.15.3";
pub const WDA_SHA256: &str = "2176793538d902f6b1e61291e9997f68d306541f222ea715d256a7c6ce9d4fc5";

fn url() -> String {
    format!("https://github.com/appium/WebDriverAgent/releases/download/{WDA_VERSION}/WebDriverAgentRunner-Runner.zip")
}

async fn is_official_wda(path: PathBuf) -> bool {
    tokio::task::spawn_blocking(move || ictl_sign::ipa::official_wda(&path).unwrap_or(false)).await.unwrap_or(false)
}

/// Removes leftover `.WDA-*.part` temp files (both legacy fixed names and unique per-attempt names) while holding
/// `.WDA-download.lock`. Never removes the lock file or unrelated files.
fn clean_stale_parts(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with(".WDA-") && s.ends_with(".part") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Converts verified zip `bytes` into an unsigned IPA at `dest` using unique per-call temp files and atomic rename,
/// offloaded to a blocking thread so the daemon's `LocalSet` is never stalled by zip I/O. Takes ownership of `lock`
/// so cancellation of the outer future cannot release the exclusive lock before the blocking conversion completes.
async fn convert_and_install(
    dir: PathBuf,
    dest: PathBuf,
    bytes: Vec<u8>,
    lock: ictl_fs::FileLock,
) -> Result<(), ictl_l10n::Text> {
    tokio::task::spawn_blocking(move || {
        let res = {
            let tag = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4());
            let zip = dir.join(format!(".WDA-download-{tag}.zip.part"));
            let ipa = dir.join(format!(".WDA-unsigned-{tag}.ipa.part"));
            let r = std::fs::write(&zip, &bytes)
                .and_then(|()| ictl_sign::ipa::from_app_zip(&zip, &ipa))
                .and_then(|()| std::fs::rename(&ipa, &dest))
                .and_then(|()| ictl_fs::sync_dir(&dir));
            let _ = std::fs::remove_file(&zip);
            if let Err(e) = r {
                let _ = std::fs::remove_file(&ipa);
                Err(ictl_l10n::textf!("转换 WDA 包失败：{e}", "Converting the WDA package failed: {e}"))
            } else {
                Ok(())
            }
        };
        drop(lock);
        res
    })
    .await
    .map_err(|e| ictl_l10n::textf!("转换 WDA 包失败：{e}", "Converting the WDA package failed: {e}"))?
}

/// Acquires a per-directory lock, sweeps any stale `.WDA-*.part` leftovers from prior crashes, re-checks whether
/// `dest` is already a valid official WDA package, and if not runs `fetch` + checksum verification + atomic conversion.
async fn ensure_with<F, Fut>(dest: &Path, expected_sha256: &str, fetch: F) -> Result<(), ictl_l10n::Text>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, ictl_l10n::Text>>,
{
    if is_official_wda(dest.to_path_buf()).await {
        return Ok(());
    }
    let dir = dest
        .parent()
        .ok_or_else(|| ictl_l10n::text!("WDA 包路径没有上级目录", "the WDA package path has no parent directory"))?
        .to_path_buf();
    let lock_dir = dir.clone();
    let lock = tokio::task::spawn_blocking(move || -> std::io::Result<ictl_fs::FileLock> {
        std::fs::create_dir_all(&lock_dir)?;
        let lock = ictl_fs::FileLock::lock_exclusive(&lock_dir.join(".WDA-download.lock"))?;
        clean_stale_parts(&lock_dir);
        Ok(lock)
    })
    .await
    .map_err(|e| ictl_l10n::Text::from(e.to_string()))?
    .map_err(|e| ictl_l10n::Text::from(e.to_string()))?;

    // Re-check under the lock: a concurrent caller may have finished preparing `dest` while we waited.
    if is_official_wda(dest.to_path_buf()).await {
        return Ok(());
    }
    let bytes = fetch().await?;
    let got: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if got != expected_sha256 {
        return Err(ictl_l10n::textf!(
            "下载的 WDA 校验和不对（{got}，应为 {expected_sha256}）",
            "The downloaded WDA has the wrong checksum ({got}, expected {expected_sha256})"
        ));
    }
    convert_and_install(dir, dest.to_path_buf(), bytes, lock).await
}

/// `dest` 不存在就下载并转换。先写唯一临时文件再改名，中途失败不会留下半个包
pub async fn ensure(dest: &Path) -> Result<(), ictl_l10n::Text> {
    let url = url();
    ensure_with(dest, WDA_SHA256, || async move {
        tracing::info!("{}", ictl_l10n::log_trf!("下载未签名的 WDA {url}", "Downloading the unsigned WDA {url}"));
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(600))
            .build()
            .map_err(|e| ictl_l10n::textf!("下载 WDA 失败：{e}", "Downloading WDA failed: {e}"))?;
        let bytes = client
            .get(&url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| ictl_l10n::textf!("下载 WDA 失败：{e}", "Downloading WDA failed: {e}"))?
            .bytes()
            .await
            .map_err(|e| ictl_l10n::textf!("下载 WDA 失败：{e}", "Downloading WDA failed: {e}"))?;
        Ok(bytes.to_vec())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// B1-8(3): `ensure_with` rejects bad checksums without leaving `.part` files and cleans up unique temp files on
    /// conversion failure while serializing concurrent callers with a directory lock.
    #[tokio::test]
    async fn wda_pkg_ensure_with_serializes_concurrent_callers_and_cleans_unique_temps() {
        let dir = std::env::temp_dir().join(format!("ictl-wda-pkg-{}", uuid::Uuid::new_v4()));
        let dest = dir.join("WDA-unsigned.ipa");

        // 1. Checksum mismatch fails cleanly and leaves no temp artifacts.
        let err = ensure_with(&dest, "0".repeat(64).as_str(), || async { Ok(b"wrong".to_vec()) }).await.unwrap_err();
        assert!(err.to_string().contains("校验和") || err.to_string().contains("checksum"), "{err}");
        assert!(!dest.exists());

        // 2. Conversion failure with matching checksum cleans up unique `.part` temp files.
        let bad_zip = b"not-a-valid-zip".to_vec();
        let bad_sha: String = Sha256::digest(&bad_zip).iter().map(|b| format!("{b:02x}")).collect();
        let err = ensure_with(&dest, &bad_sha, || {
            let payload = bad_zip.clone();
            async move { Ok(payload) }
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("转换") || err.to_string().contains("Converting"), "{err}");
        let leftover_parts: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .collect();
        assert!(leftover_parts.is_empty(), "temp .part files leaked: {leftover_parts:?}");

        // 3. Concurrent callers serialize on `.WDA-download.lock` rather than running `fetch` simultaneously.
        let active = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let run = |active: Arc<AtomicUsize>, max_c: Arc<AtomicUsize>, dest: PathBuf, sha: String| async move {
            let _ = ensure_with(&dest, &sha, || async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                Err(ictl_l10n::Text::from("abort after serialization check"))
            })
            .await;
        };
        tokio::join!(
            run(active.clone(), max_concurrent.clone(), dest.clone(), bad_sha.clone()),
            run(active.clone(), max_concurrent.clone(), dest.clone(), bad_sha.clone()),
        );
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1, "concurrent downloads must serialize under lock");

        std::fs::remove_dir_all(dir).unwrap();
    }

    /// B1-8(3): acquiring `.WDA-download.lock` sweeps leftover `.WDA-*.part` temp files (both legacy fixed names and
    /// unique per-attempt names) without deleting the lock file or unrelated files.
    #[tokio::test]
    async fn wda_pkg_ensure_with_cleans_stale_part_files_under_lock() {
        let dir = std::env::temp_dir().join(format!("ictl-wda-pkg-stale-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("WDA-unsigned.ipa");

        let legacy_part = dir.join(".WDA-download.zip.part");
        let unique_zip_part = dir.join(".WDA-download-99999-deadbeef.zip.part");
        let unique_ipa_part = dir.join(".WDA-unsigned-99999-deadbeef.ipa.part");
        let unrelated = dir.join("keep-other.txt");
        std::fs::write(&legacy_part, b"stale-legacy").unwrap();
        std::fs::write(&unique_zip_part, b"stale-zip").unwrap();
        std::fs::write(&unique_ipa_part, b"stale-ipa").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();

        let _ = ensure_with(&dest, "0".repeat(64).as_str(), || async {
            Err(ictl_l10n::Text::from("stop after lock-side cleanup"))
        })
        .await;

        assert!(!legacy_part.exists(), "legacy .WDA-download.zip.part must be swept");
        assert!(!unique_zip_part.exists(), "stale unique .zip.part must be swept");
        assert!(!unique_ipa_part.exists(), "stale unique .ipa.part must be swept");
        assert!(dir.join(".WDA-download.lock").exists(), "lock file itself must never be removed");
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep", "unrelated files must stay untouched");

        std::fs::remove_dir_all(dir).unwrap();
    }
}
