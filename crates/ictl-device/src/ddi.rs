//! 开发者镜像（iOS 17+ 的 Cryptex DDI）下载与缓存。
//!
//! 苹果的文件，不能随项目分发，运行时下载到数据目录。默认来源与 pymobiledevice3 相同：
//! 社区维护的 `doronz88/DeveloperDiskImage` 仓库；也可以指向自己从 Xcode 提取的目录（`ICTL_DDI_DIR`）。
//! 目录结构就是 `Cryptex1Assets::load` 要的 Restore 目录：BuildManifest.plist + 4 个载荷。

use std::path::{Path, PathBuf};

use crate::{DeviceError, Result};

pub const DEFAULT_BASE_URL: &str =
    "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/main/PersonalizedImages/Xcode_iOS_DDI_Cryptex";

/// 缓存目录里必须有的文件。载荷名由上游仓库重写后的 BuildManifest 声明，固定不变
pub const FILES: [&str; 5] =
    ["BuildManifest.plist", "Image.dmg", "Image.dmg.trustcache", "Image.dmg.cryptex_info", "Image.dmg.root_hash"];

/// iOS 17–26: the classic personalized image (mounted through `mobile_image_mounter`), next to the cryptex one
/// in the same upstream repository
pub const PERSONALIZED_FILES: [&str; 3] = ["BuildManifest.plist", "Image.dmg", "Image.dmg.trustcache"];

/// Whether a phone takes the classic personalized image through mobile_image_mounter: iOS 17–26 (Apple went from
/// 18 to 26). iOS 27 and later install the cryptex image through cryptexd; 0 = version unreadable: cryptexd, as
/// before. The upstream cryptex image is Xcode 27's: an iPhone 13 on iOS 26.2 (23C55) closed the connection when it
/// was sent and mounted the classic image at once (#406), as an iPhone XS on iOS 18.7.12 did (#185), while an iPhone 12
/// mini on 26.4.1 and an iPad on 26.7 took it. So iOS 26 tries the classic image first, then the cryptex one
/// ([`cryptex_fallback`])
pub fn legacy(major: u32) -> bool {
    (1..27).contains(&major)
}

/// Whether a phone whose classic image ([`legacy`]) doesn't mount is given the cryptex image next, and a cryptex image
/// already installed counts as mounted (by an earlier version of this program, which installed it on iOS 26, or by
/// Xcode): iOS 26
pub fn cryptex_fallback(major: u32) -> bool {
    major == 26
}

/// The files of the image the phone takes (see [`legacy`])
pub fn files_for(legacy: bool) -> &'static [&'static str] {
    if legacy { &PERSONALIZED_FILES } else { &FILES }
}

/// Where the classic personalized image is downloaded from: the `Xcode_iOS_DDI_Personalized` directory next to
/// the cryptex one (`ICTL_DDI_URL` points at a mirror of the upstream layout)
pub fn personalized_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    match base.rsplit_once('/') {
        Some((parent, _)) if !parent.ends_with(":/") => format!("{parent}/Xcode_iOS_DDI_Personalized"),
        _ => base.to_owned(),
    }
}

/// 记录缓存来自哪个下载地址：换了地址就整套重新下载，免得新旧文件混在一起
const SOURCE_STAMP: &str = ".source";
const BUILD_MANIFEST: &str = "BuildManifest.plist";

/// A required file exists and is non-empty (rejects zero-byte truncated files).
fn file_present(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Verifies `BuildManifest.plist` parses as a plist dictionary so a corrupt download
/// (e.g. an HTML error page or truncated file) is caught before mount.
fn valid_manifest(path: &Path) -> bool {
    plist::Value::from_file(path).ok().and_then(plist::Value::into_dictionary).is_some()
}

/// Unique temporary filename in `dir` so concurrent multi-instance downloads never overwrite each other's `.part`.
fn unique_part_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(".{name}.{}-{}.part", std::process::id(), uuid::Uuid::new_v4().simple()))
}

/// Atomically writes `SOURCE_STAMP` via a unique temp file + sync + rename so concurrent readers never see a truncated stamp.
fn write_source_stamp_sync(dir: &Path, base_url: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let tmp = unique_part_path(dir, SOURCE_STAMP);
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(base_url.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, dir.join(SOURCE_STAMP))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

async fn write_source_stamp(dir: &Path, base_url: &str) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    let tmp = unique_part_path(dir, SOURCE_STAMP);
    let res = async {
        let mut f = tokio::fs::File::create(&tmp).await?;
        f.write_all(base_url.as_bytes()).await?;
        f.flush().await?;
        f.sync_all().await?;
        tokio::fs::rename(&tmp, dir.join(SOURCE_STAMP)).await?;
        Ok(())
    }
    .await;
    if res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    res
}

/// 缓存是否完整（所有必需文件存在且非空）
pub fn cache_complete(dir: &Path, files: &[&str]) -> bool {
    files.iter().all(|f| file_present(&dir.join(f)))
}

/// 用户自己提供的目录（`ICTL_DDI_DIR`）：不下载、不改动，只检查文件齐不齐
pub fn require_complete(dir: &Path, files: &[&str]) -> Result<PathBuf> {
    let missing: Vec<&str> = files.iter().copied().filter(|f| !file_present(&dir.join(f))).collect();
    if missing.is_empty() {
        return Ok(dir.to_owned());
    }
    Err(DeviceError::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        ictl_l10n::trf!(
            "ICTL_DDI_DIR（{}）里缺少 {}",
            "ICTL_DDI_DIR ({}) is missing {}",
            dir.display(),
            missing.join(ictl_l10n::tr!("、", ", "))
        ),
    )))
}

/// 删掉缓存（挂载反复失败时调用，下次重新下载）。只用于守护进程自己下载的缓存目录
pub fn invalidate(dir: &Path, files: &[&str]) {
    for f in files.iter().chain([&SOURCE_STAMP]) {
        let _ = std::fs::remove_file(dir.join(f));
    }
}

/// 确保 `dir` 里有完整的 DDI，缺的从 `base_url` 下载；返回该目录。
/// 下载先写唯一临时文件（`sync_all`）再改名，多实例并发下载不会互相覆盖，中途失败不会留下半个文件。
pub async fn ensure_cache(dir: &Path, base_url: &str, files: &[&str]) -> Result<PathBuf> {
    let stamp = std::fs::read_to_string(dir.join(SOURCE_STAMP)).ok();
    if stamp.as_deref().is_some_and(|s| s.trim() != base_url) {
        tracing::info!(
            "{}",
            ictl_l10n::log_tr!(
                "开发者镜像下载地址变了，重新下载",
                "The developer disk image download URL changed, downloading again"
            )
        );
        invalidate(dir, files);
    }
    if files.contains(&BUILD_MANIFEST)
        && dir.join(BUILD_MANIFEST).exists()
        && !valid_manifest(&dir.join(BUILD_MANIFEST))
    {
        tracing::warn!(
            "{}",
            ictl_l10n::log_tr!(
                "缓存里的 BuildManifest.plist 已损坏，清理并重新下载开发者镜像",
                "Cached BuildManifest.plist is corrupt; invalidating and re-downloading the developer disk image"
            )
        );
        invalidate(dir, files);
    }
    if cache_complete(dir, files) {
        if stamp.is_none() {
            // 早期版本下载的缓存没有记录来源：原子补写当前地址
            let _ = write_source_stamp_sync(dir, base_url);
        }
        return Ok(dir.to_owned());
    }
    tokio::fs::create_dir_all(dir).await?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| DeviceError::Download(e.to_string()))?;
    for &name in files {
        let dest = dir.join(name);
        if file_present(&dest) && (name != BUILD_MANIFEST || valid_manifest(&dest)) {
            continue;
        }
        let url = format!("{}/{name}", base_url.trim_end_matches('/'));
        tracing::info!("{}", ictl_l10n::log_trf!("下载开发者镜像 {url}", "Downloading the developer disk image {url}"));
        let resp = client
            .get(&url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| DeviceError::Download(format!("{name}: {e}")))?;
        // written as it comes: the image is well over 100 MB, held whole in memory before
        let tmp = unique_part_path(dir, name);
        if let Err(e) = save_body(resp, &tmp, name).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
        if name == BUILD_MANIFEST && !valid_manifest(&tmp) {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(DeviceError::Download(format!("{name}: downloaded manifest is not a valid plist")));
        }
        tokio::fs::rename(&tmp, &dest).await?;
    }
    write_source_stamp(dir, base_url).await?;
    Ok(dir.to_owned())
}

/// Writes the body of `resp` to `to`, piece by piece, rejecting empty bodies and syncing before rename.
async fn save_body(mut resp: reqwest::Response, to: &Path, name: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut f = tokio::fs::File::create(to).await?;
    let mut written: u64 = 0;
    while let Some(piece) = resp.chunk().await.map_err(|e| DeviceError::Download(format!("{name}: {e}")))? {
        f.write_all(&piece).await?;
        written += piece.len() as u64;
    }
    if written == 0 {
        return Err(DeviceError::Download(format!("{name}: empty response body")));
    }
    f.flush().await?;
    f.sync_all().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_complete_needs_all_five_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for f in &FILES[..4] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        assert!(!cache_complete(dir, &FILES));
        std::fs::write(dir.join(FILES[4]), b"x").unwrap();
        assert!(cache_complete(dir, &FILES));
        assert!(require_complete(dir, &FILES).is_ok());
        invalidate(dir, &FILES);
        assert!(!cache_complete(dir, &FILES));
        let e = require_complete(dir, &FILES).unwrap_err().to_string();
        assert!(e.contains("BuildManifest.plist") && e.contains("Image.dmg.root_hash"), "{e}");
    }

    #[test]
    fn ios_17_to_26_take_the_personalized_image_with_its_three_files_next_to_the_cryptex_one() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for f in &PERSONALIZED_FILES[..2] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let e = require_complete(dir, &PERSONALIZED_FILES).unwrap_err().to_string();
        assert!(e.contains("Image.dmg.trustcache") && !e.contains("cryptex_info"), "{e}");
        std::fs::write(dir.join(PERSONALIZED_FILES[2]), b"x").unwrap();
        assert!(cache_complete(dir, &PERSONALIZED_FILES) && !cache_complete(dir, &FILES));
        drop(tmp);
        assert_eq!(
            personalized_url(DEFAULT_BASE_URL),
            "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/main/PersonalizedImages/Xcode_iOS_DDI_Personalized"
        );
        assert_eq!(personalized_url("https://mirror.example"), "https://mirror.example");
        assert!(legacy(17) && legacy(18) && legacy(26));
        assert!(!legacy(27) && !legacy(28) && !legacy(0));
        // only iOS 26 falls back to the cryptex image (or finds it installed)
        assert!(cryptex_fallback(26));
        assert!(!cryptex_fallback(18) && !cryptex_fallback(27) && !cryptex_fallback(0));
        assert_eq!(files_for(true), PERSONALIZED_FILES);
        assert_eq!(files_for(false), FILES);
        assert_eq!(
            personalized_url("https://mirror.example/ddi/Xcode_iOS_DDI_Cryptex/"),
            "https://mirror.example/ddi/Xcode_iOS_DDI_Personalized"
        );
    }

    #[test]
    fn unique_part_paths_and_atomic_source_stamp_prevent_concurrent_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        let p1 = unique_part_path(dir, "Image.dmg");
        let p2 = unique_part_path(dir, "Image.dmg");
        assert_ne!(p1, p2);
        assert!(p1.file_name().unwrap().to_str().unwrap().starts_with(".Image.dmg."));
        assert!(p1.file_name().unwrap().to_str().unwrap().ends_with(".part"));

        write_source_stamp_sync(dir, "https://example.com/a").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(SOURCE_STAMP)).unwrap(), "https://example.com/a");
        write_source_stamp_sync(dir, "https://example.com/b").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(SOURCE_STAMP)).unwrap(), "https://example.com/b");
        // No stale temp .part files left behind after rename
        let leftover: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".part")))
            .collect();
        assert!(leftover.is_empty(), "{leftover:?}");
    }

    #[test]
    fn empty_files_and_corrupt_manifests_are_rejected_as_incomplete_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // Zero-byte files must not pass cache_complete or require_complete
        for f in &FILES {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        assert!(!cache_complete(dir, &FILES));
        assert!(require_complete(dir, &FILES).is_err());

        // Corrupt HTML/text BuildManifest.plist fails valid_manifest; real plist dict passes
        std::fs::write(dir.join(BUILD_MANIFEST), b"<html>502 Bad Gateway</html>").unwrap();
        assert!(!valid_manifest(&dir.join(BUILD_MANIFEST)));

        let mut dict = plist::Dictionary::new();
        dict.insert("ProductBuildVersion".into(), "22A1".into());
        plist::Value::Dictionary(dict).to_file_xml(dir.join(BUILD_MANIFEST)).unwrap();
        assert!(valid_manifest(&dir.join(BUILD_MANIFEST)));
    }
}
