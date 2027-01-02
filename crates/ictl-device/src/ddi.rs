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

/// Offloads synchronous `plist::Value::from_file` parsing of multi-megabyte `BuildManifest.plist` to a blocking worker
/// so cold mount / cache checks do not stall single-threaded async executors.
async fn valid_manifest_async(path: PathBuf) -> bool {
    tokio::task::spawn_blocking(move || valid_manifest(&path)).await.unwrap_or(false)
}

/// Best-effort cleanup of a temporary `.part` download file on drop unless disarmed after a successful atomic rename.
/// On cancellation, an in-flight `tokio::fs::File::create` (or an open file handle on Windows) may still finish after
/// `Drop` runs, so this minimizes rather than strictly guarantees zero leftover `.part` files.
struct PartGuard(Option<PathBuf>);

impl PartGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn path(&self) -> &Path {
        self.0.as_deref().expect("PartGuard still armed")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Unique temporary filename in `dir` so concurrent multi-instance downloads never overwrite each other's `.part`.
fn unique_part_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(".{name}.{}-{}.part", std::process::id(), uuid::Uuid::new_v4().simple()))
}

/// Atomically writes `SOURCE_STAMP` via a unique temp file + sync + rename so concurrent readers never see a truncated stamp.
#[cfg(test)]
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

/// 确保 `dir` 里有完整的 DDI，缺的从 `base_url` 并发下载；返回该目录。
/// 下载先写唯一临时文件（`sync_all`）再改名，多实例并发下载不会互相覆盖，中途失败或取消不会留下半个文件。
pub async fn ensure_cache(dir: &Path, base_url: &str, files: &[&str]) -> Result<PathBuf> {
    let stamp = tokio::fs::read_to_string(dir.join(SOURCE_STAMP)).await.ok();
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
    // A cache left incomplete by an interrupted download has no `.source` stamp yet: its files may come from
    // another mirror, so drop them rather than mix them with this one (a complete cache backfills the stamp below).
    if stamp.is_none() && !cache_complete(dir, files) {
        invalidate(dir, files);
    }
    let mut manifest_valid = false;
    if files.contains(&BUILD_MANIFEST) {
        let manifest_path = dir.join(BUILD_MANIFEST);
        if file_present(&manifest_path) {
            if valid_manifest_async(manifest_path).await {
                manifest_valid = true;
            } else {
                tracing::warn!(
                    "{}",
                    ictl_l10n::log_tr!(
                        "缓存里的 BuildManifest.plist 已损坏，清理并重新下载开发者镜像",
                        "Cached BuildManifest.plist is corrupt; invalidating and re-downloading the developer disk image"
                    )
                );
                invalidate(dir, files);
            }
        }
    }
    if cache_complete(dir, files) {
        if stamp.is_none() {
            // 早期版本下载的缓存没有记录来源：原子补写当前地址
            let _ = write_source_stamp(dir, base_url).await;
        }
        return Ok(dir.to_owned());
    }
    tokio::fs::create_dir_all(dir).await?;
    let missing: Vec<String> = files
        .iter()
        .copied()
        .filter(|&name| if name == BUILD_MANIFEST { !manifest_valid } else { !file_present(&dir.join(name)) })
        .map(str::to_owned)
        .collect();
    if !missing.is_empty() {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(|e| DeviceError::Download(e.to_string()))?;
        let base = base_url.trim_end_matches('/').to_owned();
        let mut set = tokio::task::JoinSet::new();
        for name in missing {
            set.spawn(download_file(client.clone(), base.clone(), dir.to_owned(), name));
        }
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    set.abort_all();
                    while set.join_next().await.is_some() {}
                    return Err(e);
                }
                Err(e) => {
                    set.abort_all();
                    while set.join_next().await.is_some() {}
                    return Err(DeviceError::Download(format!("download task failed: {e}")));
                }
            }
        }
    }
    write_source_stamp(dir, base_url).await?;
    Ok(dir.to_owned())
}

async fn download_file(client: reqwest::Client, base_url: String, dir: PathBuf, name: String) -> Result<()> {
    let dest = dir.join(&name);
    let url = format!("{base_url}/{name}");
    tracing::info!("{}", ictl_l10n::log_trf!("下载开发者镜像 {url}", "Downloading the developer disk image {url}"));
    let resp = client
        .get(&url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| DeviceError::Download(format!("{name}: {e}")))?;
    // written as it comes: the image is well over 100 MB, held whole in memory before
    let mut part = PartGuard::new(unique_part_path(&dir, &name));
    save_body(resp, part.path(), &name).await?;
    if name == BUILD_MANIFEST && !valid_manifest_async(part.path().to_owned()).await {
        return Err(DeviceError::Download(format!("{name}: downloaded manifest is not a valid plist")));
    }
    tokio::fs::rename(part.path(), &dest).await?;
    part.disarm();
    Ok(())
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

    fn valid_manifest_bytes() -> Vec<u8> {
        let mut dict = plist::Dictionary::new();
        dict.insert("ProductBuildVersion".into(), "22A1".into());
        let mut out = Vec::new();
        plist::Value::Dictionary(dict).to_writer_xml(&mut out).unwrap();
        out
    }

    /// Minimal loopback HTTP server for deterministic DDI download tests (concurrency, partial resume, corrupt manifest).
    async fn start_mock_ddi_server(
        routes: std::sync::Arc<std::collections::HashMap<String, Vec<u8>>>,
        barrier: Option<std::sync::Arc<tokio::sync::Barrier>>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_bg = seen.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let routes = routes.clone();
                let seen = seen_bg.clone();
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
                    let name = path.trim_start_matches('/').to_owned();
                    seen.lock().unwrap().push(name.clone());
                    if let Some(b) = barrier {
                        b.wait().await;
                    }
                    match routes.get(&name) {
                        Some(body) => {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(body).await;
                        }
                        None => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), seen, handle)
    }

    #[tokio::test]
    async fn ensure_cache_downloads_missing_files_concurrently_and_skips_valid_cached_ones() {
        let manifest = valid_manifest_bytes();
        let mut map = std::collections::HashMap::new();
        map.insert(BUILD_MANIFEST.to_owned(), manifest.clone());
        for &f in &FILES[1..] {
            map.insert(f.to_owned(), format!("payload-{f}").into_bytes());
        }
        let routes = std::sync::Arc::new(map);

        // 1. Cold cache: a 5-way Barrier proves all 5 DDI files are requested concurrently (sequential downloads would deadlock).
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(FILES.len()));
        let (base_url, seen, server) = start_mock_ddi_server(routes.clone(), Some(barrier)).await;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        tokio::time::timeout(std::time::Duration::from_secs(5), ensure_cache(dir, &base_url, &FILES))
            .await
            .expect("all 5 DDI downloads must run concurrently")
            .unwrap();
        server.abort();
        assert!(cache_complete(dir, &FILES));
        assert_eq!(std::fs::read_to_string(dir.join(SOURCE_STAMP)).unwrap(), base_url);
        assert_eq!(seen.lock().unwrap().len(), FILES.len());

        // 2. Partial cache resume: valid BuildManifest + 2 files already present -> downloads ONLY the 2 missing files.
        let (base_url2, seen2, server2) = start_mock_ddi_server(routes.clone(), None).await;
        let tmp2 = tempfile::tempdir().unwrap();
        let dir2 = tmp2.path();
        std::fs::write(dir2.join(SOURCE_STAMP), &base_url2).unwrap();
        std::fs::write(dir2.join(BUILD_MANIFEST), &manifest).unwrap();
        std::fs::write(dir2.join(FILES[1]), b"cached-1").unwrap();
        std::fs::write(dir2.join(FILES[2]), b"cached-2").unwrap();
        ensure_cache(dir2, &base_url2, &FILES).await.unwrap();
        server2.abort();
        let mut downloaded = seen2.lock().unwrap().clone();
        downloaded.sort();
        let mut expected = vec![FILES[3].to_owned(), FILES[4].to_owned()];
        expected.sort();
        assert_eq!(downloaded, expected, "must skip already-valid manifest and present files");
        assert_eq!(std::fs::read(dir2.join(FILES[1])).unwrap(), b"cached-1");

        // 3. Complete legacy cache without `.source` stamp: 0 downloads, backfills `.source` stamp atomically.
        std::fs::remove_file(dir2.join(SOURCE_STAMP)).unwrap();
        let (base_url3, seen3, server3) = start_mock_ddi_server(routes.clone(), None).await;
        ensure_cache(dir2, &base_url3, &FILES).await.unwrap();
        server3.abort();
        assert!(seen3.lock().unwrap().is_empty(), "complete cache without stamp must not re-download");
        assert_eq!(std::fs::read_to_string(dir2.join(SOURCE_STAMP)).unwrap(), base_url3);

        // 4. Changed source URL invalidates complete cache and re-downloads all files from the new URL.
        let (base_url4, seen4, server4) = start_mock_ddi_server(routes, None).await;
        ensure_cache(dir2, &base_url4, &FILES).await.unwrap();
        server4.abort();
        assert_eq!(seen4.lock().unwrap().len(), FILES.len(), "changed URL must invalidate and re-download all files");
        assert_eq!(std::fs::read_to_string(dir2.join(SOURCE_STAMP)).unwrap(), base_url4);
    }

    #[tokio::test]
    async fn ensure_cache_rejects_corrupt_downloaded_manifest_and_leaves_no_part_files() {
        let mut map = std::collections::HashMap::new();
        map.insert(BUILD_MANIFEST.to_owned(), b"<html>corrupt</html>".to_vec());
        for &f in &FILES[1..] {
            map.insert(f.to_owned(), b"payload".to_vec());
        }
        let (base_url, _, server) = start_mock_ddi_server(std::sync::Arc::new(map), None).await;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        let err = ensure_cache(dir, &base_url, &FILES).await.unwrap_err();
        server.abort();
        assert!(matches!(err, DeviceError::Download(_)), "{err:?}");
        assert!(!dir.join(BUILD_MANIFEST).exists(), "corrupt manifest must never be renamed into place");
        assert!(!dir.join(SOURCE_STAMP).exists(), "failed download must not write source stamp");
        let leftovers: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".part")))
            .collect();
        assert!(leftovers.is_empty(), "aborted/failed concurrent downloads must leave no .part files: {leftovers:?}");
    }

    #[tokio::test]
    async fn ensure_cache_invalidates_corrupt_cached_manifest_and_redownloads() {
        let mut map = std::collections::HashMap::new();
        map.insert(BUILD_MANIFEST.to_owned(), valid_manifest_bytes());
        for &f in &PERSONALIZED_FILES[1..] {
            map.insert(f.to_owned(), b"fresh-payload".to_vec());
        }
        let (base_url, seen, server) = start_mock_ddi_server(std::sync::Arc::new(map), None).await;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join(SOURCE_STAMP), &base_url).unwrap();
        std::fs::write(dir.join(BUILD_MANIFEST), b"not-a-plist").unwrap();
        for &f in &PERSONALIZED_FILES[1..] {
            std::fs::write(dir.join(f), b"stale").unwrap();
        }

        ensure_cache(dir, &base_url, &PERSONALIZED_FILES).await.unwrap();
        server.abort();
        assert_eq!(seen.lock().unwrap().len(), PERSONALIZED_FILES.len());
        assert!(valid_manifest(&dir.join(BUILD_MANIFEST)));
        assert_eq!(std::fs::read(dir.join(PERSONALIZED_FILES[1])).unwrap(), b"fresh-payload");
    }

    /// A download from mirror A that died before its last file leaves A's earlier files behind without a `.source`
    /// stamp; resuming against mirror B must not keep A's files and stamp that mixed set as B's.
    #[tokio::test]
    async fn ensure_cache_does_not_mix_an_interrupted_download_with_another_mirror() {
        let manifest = |version: &str| {
            let mut d = plist::Dictionary::new();
            d.insert("ProductBuildVersion".into(), version.into());
            let mut out = Vec::new();
            plist::Value::Dictionary(d).to_writer_xml(&mut out).unwrap();
            out
        };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // mirror A published these before it failed: the cache is incomplete and has no source stamp yet
        std::fs::write(dir.join(BUILD_MANIFEST), manifest("22A1")).unwrap();
        for &f in &FILES[1..4] {
            std::fs::write(dir.join(f), format!("mirror-a-{f}")).unwrap();
        }

        let mut map_b = std::collections::HashMap::new();
        map_b.insert(BUILD_MANIFEST.to_owned(), manifest("23B2"));
        for &f in &FILES[1..] {
            map_b.insert(f.to_owned(), format!("mirror-b-{f}").into_bytes());
        }
        let (base_url, seen, server) = start_mock_ddi_server(std::sync::Arc::new(map_b), None).await;
        ensure_cache(dir, &base_url, &FILES).await.unwrap();
        server.abort();

        let mut got = seen.lock().unwrap().clone();
        got.sort();
        let mut expected: Vec<String> = FILES.iter().map(|f| (*f).to_owned()).collect();
        expected.sort();
        assert_eq!(got, expected, "files from an unknown source must all be fetched again");
        assert_eq!(
            std::fs::read_to_string(dir.join(BUILD_MANIFEST)).unwrap(),
            String::from_utf8(manifest("23B2")).unwrap()
        );
        for &f in &FILES[1..] {
            assert_eq!(std::fs::read(dir.join(f)).unwrap(), format!("mirror-b-{f}").into_bytes(), "{f}");
        }
        assert_eq!(std::fs::read_to_string(dir.join(SOURCE_STAMP)).unwrap(), base_url);
    }
}
