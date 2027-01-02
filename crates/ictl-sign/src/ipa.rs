//! .ipa 解包和打包（就是 zip，里面是 `Payload/X.app`）。保留 Unix 权限位，否则可执行文件会丢掉 x 位。

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

/// The official v16.15.3 release zip reports v16.15.2 inside its framework plist. Compare uncompressed
/// package contents, preserving compatibility with IPAs repacked by older zip libraries.
pub fn official_wda(ipa: &Path) -> io::Result<bool> {
    verified_archive(&mut ZipArchive::new(File::open(ipa)?).map_err(io::Error::other)?)
}

fn verified_archive(zip: &mut ZipArchive<File>) -> io::Result<bool> {
    use sha2::{Digest, Sha256};
    let mut files = std::collections::BTreeMap::new();
    let mut buf = [0u8; 16 * 1024];
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(io::Error::other)?;
        let name = entry.name().map_err(io::Error::other)?;
        if entry.is_dir() || name.ends_with('/') {
            continue;
        }
        let Some(path) = name.strip_prefix("Payload/").map(str::to_owned) else { return Ok(false) };
        let mut content = Sha256::new();
        loop {
            let read = entry.read(&mut buf)?;
            if read == 0 {
                break;
            }
            content.update(&buf[..read]);
        }
        if files.insert(path, content.finalize()).is_some() {
            return Ok(false);
        }
    }
    let mut manifest = Sha256::new();
    for (path, digest) in files {
        manifest.update(path.as_bytes());
        manifest.update([0]);
        manifest.update(digest);
    }
    let digest: String = manifest.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(digest == "05f3f5688476b2e94a8b9652fda546b401dd7888168a3c3edfd6046dc034672c")
}

/// 解包到 `dest`，返回 `Payload/` 下唯一的 .app 目录
pub fn unpack(ipa: &Path, dest: &Path) -> io::Result<PathBuf> {
    let mut zip = ZipArchive::new(File::open(ipa)?).map_err(io::Error::other)?;
    zip.extract(dest).map_err(io::Error::other)?;
    find_app(&dest.join("Payload"))
}

/// `Payload/` 下那个唯一的 .app 目录：签哪个只由一个包决定，两个 App 的包装出来的包说不清是哪个的
pub fn find_app(payload: &Path) -> io::Result<PathBuf> {
    let mut apps = Vec::new();
    for entry in std::fs::read_dir(payload)? {
        let path = entry?.path();
        if !path.extension().is_some_and(|e| e == "app") {
            continue;
        }
        // Ignore macOS AppleDouble resource-fork sidecar files (`._Foo.app`) created by Finder/zip.
        if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("._")) {
            continue;
        }
        if !std::fs::symlink_metadata(&path)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                ictl_l10n::textf!("ipa 里的 {} 不是目录", "{} in the ipa is not a directory", path.display()),
            ));
        }
        apps.push(path);
    }
    match apps.len() {
        1 => Ok(apps.remove(0)),
        0 => Err(io::Error::new(
            io::ErrorKind::NotFound,
            ictl_l10n::text!("ipa 里没有 Payload/*.app", "no Payload/*.app in the ipa"),
        )),
        n => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            ictl_l10n::textf!(
                "ipa 的 Payload 里有 {n} 个 .app，只能签一个",
                "the ipa has {n} .app bundles in Payload; only one can be signed"
            ),
        )),
    }
}

/// 把 `root` 下的 `Payload/` 打成 ipa。写在旁边的临时文件里，写完才换上去：`out` 要么是原来的，要么是完整的新包
pub fn pack(root: &Path, out: &Path) -> io::Result<()> {
    write_atomically(out, |f| {
        let mut zip = ZipWriter::new(f);
        add_dir(&mut zip, root, &root.join("Payload"))?;
        zip.finish().map_err(io::Error::other)?;
        Ok(())
    })
}

/// 在 `out` 同一个目录里写一个临时文件，写完 fsync 后改名成 `out`；出错就删掉临时文件，`out` 不动
fn write_atomically(out: &Path, write: impl FnOnce(File) -> io::Result<()>) -> io::Result<()> {
    let dir = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let name = out
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid ipa path: {}", out.display())))?;
    ictl_fs::write_atomic_with_existing(dir, name, 0o644, write)
}

/// 根目录直接是 `X.app/` 的 zip（Appium 发布的 WDA 真机包）改成 ipa：每项加上 `Payload/` 前缀，
/// 文件原样复制压缩数据和权限位，不解压。目录项重新写：Appium 的包里目录项的类型位记成了普通文件
pub fn from_app_zip(src: &Path, out: &Path) -> io::Result<()> {
    let mut zip = ZipArchive::new(File::open(src)?).map_err(io::Error::other)?;
    // zip 9 起条目名不合法（例如带 `..`）时给的是错误：这种条目不算
    if !zip.file_names().flatten().any(|n| n.split('/').next().is_some_and(|top| top.ends_with(".app"))) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            ictl_l10n::text!("zip 根目录下没有 .app", "no .app at the root of the zip"),
        ));
    }
    write_atomically(out, |f| {
        let mut w = ZipWriter::new(f);
        w.add_directory("Payload/", SimpleFileOptions::default().unix_permissions(0o755)).map_err(io::Error::other)?;
        for i in 0..zip.len() {
            let f = zip.by_index_raw(i).map_err(io::Error::other)?;
            let name = format!("Payload/{}", f.name().map_err(io::Error::other)?);
            if f.is_dir() {
                let mode = f.unix_mode().map_or(0o755, |m| m & 0o7777);
                w.add_directory(name, SimpleFileOptions::default().unix_permissions(mode)).map_err(io::Error::other)?;
            } else {
                w.raw_copy_file_rename(f, name).map_err(io::Error::other)?;
            }
        }
        w.finish().map_err(io::Error::other)?;
        Ok(())
    })
}

fn add_dir(zip: &mut ZipWriter<File>, root: &Path, dir: &Path) -> io::Result<()> {
    use ictl_fs::unixfs::PermissionsExt;
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        let rel = path.strip_prefix(root).map_err(io::Error::other)?.to_string_lossy().replace('\\', "/");
        let meta = std::fs::symlink_metadata(&path)?;
        // Windows has no x bit to tell the executables by, so every file gets it; and an entry marked as made on DOS
        // (zip's default there) has no mode at all
        let mode = if cfg!(windows) { 0o755 } else { meta.permissions().mode() & 0o7777 };
        let opts = SimpleFileOptions::default().unix_permissions(mode).system(zip::System::Unix);
        if meta.is_dir() {
            zip.add_directory(format!("{rel}/"), opts).map_err(io::Error::other)?;
            add_dir(zip, root, &path)?;
        } else if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&path)?;
            zip.add_symlink(rel, target.to_string_lossy(), opts).map_err(io::Error::other)?;
        } else {
            zip.start_file(rel, opts).map_err(io::Error::other)?;
            io::copy(&mut File::open(&path)?, zip)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::io::Write;

    /// A package that fails halfway leaves the old one as it was and nothing beside it
    #[test]
    fn a_failed_pack_leaves_the_old_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let out = root.join("out.ipa");
        std::fs::write(&out, b"old").unwrap();
        assert!(pack(root, &out).is_err(), "no Payload/ to pack");
        assert_eq!(std::fs::read(&out).unwrap(), b"old");
        let left: Vec<_> = std::fs::read_dir(root).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("out.ipa")], "no temporary file left");
        assert!(from_app_zip(&root.join("missing.zip"), &out).is_err());
        assert_eq!(std::fs::read(&out).unwrap(), b"old");
    }

    #[cfg(windows)]
    #[test]
    fn a_package_made_on_windows_has_exec_bits() {
        let tmp = tempfile::tempdir().unwrap();
        crate::bundle::tests::fake_wda(tmp.path());
        let ipa = tmp.path().join("out.ipa");
        pack(tmp.path(), &ipa).unwrap();
        let mut zip = ZipArchive::new(File::open(&ipa).unwrap()).unwrap();
        assert!(!zip.is_empty());
        for i in 0..zip.len() {
            assert_eq!(zip.by_index(i).unwrap().unix_mode().unwrap() & 0o111, 0o111);
        }
    }

    #[cfg(unix)]
    #[test]
    fn pack_then_unpack_keeps_exec_bit() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let app = crate::bundle::tests::fake_wda(root);
        let exe = app.join("WebDriverAgentRunner-Runner");
        std::fs::write(&exe, b"\xcf\xfa\xed\xfe").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ipa = root.join("out.ipa");
        pack(root, &ipa).unwrap();

        let dest = root.join("unpacked");
        let app2 = unpack(&ipa, &dest).unwrap();
        assert_eq!(app2.file_name(), app.file_name());
        let mode = std::fs::metadata(app2.join("WebDriverAgentRunner-Runner")).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);
        assert!(app2.join("PlugIns/WebDriverAgentRunner.xctest/Info.plist").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn app_zip_becomes_ipa() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // 和 Appium 的 WebDriverAgentRunner-Runner.zip 一样：根目录就是 .app
        let src = root.join("wda.zip");
        let mut w = ZipWriter::new(File::create(&src).unwrap());
        let dir = SimpleFileOptions::default().unix_permissions(0o755);
        w.add_directory("WebDriverAgentRunner-Runner.app/", dir).unwrap();
        w.start_file("WebDriverAgentRunner-Runner.app/WebDriverAgentRunner-Runner", dir).unwrap();
        w.write_all(b"\xcf\xfa\xed\xfe").unwrap();
        w.start_file(
            "WebDriverAgentRunner-Runner.app/Info.plist",
            SimpleFileOptions::default().unix_permissions(0o644),
        )
        .unwrap();
        w.write_all(b"<plist/>").unwrap();
        w.finish().unwrap();

        let ipa = root.join("out.ipa");
        from_app_zip(&src, &ipa).unwrap();
        let app = unpack(&ipa, &root.join("unpacked")).unwrap();
        assert_eq!(app.file_name().unwrap(), "WebDriverAgentRunner-Runner.app");
        let mode = std::fs::metadata(app.join("WebDriverAgentRunner-Runner")).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);
        assert_eq!(std::fs::read(app.join("Info.plist")).unwrap(), b"<plist/>");

        // 不是 .app 包的 zip 不收
        let bad = root.join("bad.zip");
        let mut w = ZipWriter::new(File::create(&bad).unwrap());
        w.start_file("README", SimpleFileOptions::default()).unwrap();
        w.finish().unwrap();
        assert!(from_app_zip(&bad, &root.join("bad.ipa")).is_err());
    }

    /// A package with more than one top-level .app, or whose .app entry isn't a real directory, is refused instead of
    /// signing whichever entry the filesystem happens to list first
    #[test]
    fn payload_must_hold_exactly_one_real_app_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let payload = tmp.path().join("Payload");
        std::fs::create_dir_all(payload.join("Runner.app")).unwrap();
        std::fs::write(payload.join("README.txt"), b"x").unwrap();
        std::fs::write(payload.join("._Runner.app"), b"macos appledouble").unwrap();
        assert_eq!(find_app(&payload).unwrap(), payload.join("Runner.app"), "sidecars and ._ files are ignored");

        // a second top-level app: which one to sign is ambiguous
        std::fs::create_dir_all(payload.join("OldRunner.app")).unwrap();
        let e = find_app(&payload).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(e.to_string().contains('2'), "{e}");
        std::fs::remove_dir(payload.join("OldRunner.app")).unwrap();

        // an .app entry that isn't a real directory
        std::fs::remove_dir(payload.join("Runner.app")).unwrap();
        std::fs::write(payload.join("Runner.app"), b"plain file").unwrap();
        let e = find_app(&payload).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(e.to_string().contains("Runner.app"), "{e}");

        // nothing to sign at all
        std::fs::remove_file(payload.join("Runner.app")).unwrap();
        assert_eq!(find_app(&payload).unwrap_err().kind(), io::ErrorKind::NotFound);
    }
}
