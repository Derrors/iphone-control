//! Default socket/data paths and privilege helpers.

use std::ffi::OsString;
use std::path::PathBuf;

/// 以 root 运行（系统服务）时的控制接口和数据目录
pub const SYSTEM_SOCKET: &str = "/run/iphone-control/ctl.sock";
pub const SYSTEM_DATA_DIR: &str = "/var/lib/iphone-control";

pub fn running_as_root() -> bool {
    // SAFETY: geteuid 没有前置条件，也不会失败
    unsafe { libc::geteuid() == 0 }
}

fn default_data_dir_with(root: bool, get: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    if root {
        return SYSTEM_DATA_DIR.into();
    }
    let xdg = get("XDG_DATA_HOME").filter(|v| !v.is_empty()).map(PathBuf::from);
    match xdg.or_else(|| get("HOME").filter(|v| !v.is_empty()).map(|h| PathBuf::from(h).join(".local/share"))) {
        Some(base) => base.join("iphone-control"),
        None => SYSTEM_DATA_DIR.into(),
    }
}

fn default_socket_with(root: bool, get: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    if root {
        return SYSTEM_SOCKET.into();
    }
    match get("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(run) => PathBuf::from(run).join("iphone-control/ctl.sock"),
        None => default_data_dir_with(root, get).join("ctl.sock"),
    }
}

/// 默认数据目录：root 用 [`SYSTEM_DATA_DIR`]；普通用户（从源码运行）用 `$XDG_DATA_HOME/iphone-control`，
/// 即 `~/.local/share/iphone-control`
pub fn default_data_dir() -> PathBuf {
    default_data_dir_with(running_as_root(), &|k| std::env::var_os(k))
}

/// 默认控制接口：root 用 [`SYSTEM_SOCKET`]；普通用户用 `$XDG_RUNTIME_DIR/iphone-control/ctl.sock`，
/// 没有这个变量时放进默认数据目录。守护进程、MCP、CLI 用同一个函数算，不用另外配置就能找到彼此
pub fn default_socket() -> PathBuf {
    default_socket_with(running_as_root(), &|k| std::env::var_os(k))
}

/// Where to look for `ffmpeg` (viewer H.264 encoding and native HEVC visual settle), in order:
/// `ICTL_FFMPEG`, else `ffmpeg` on `PATH` and, on macOS, Homebrew's places (a launchd service
/// doesn't have them on its `PATH`).
pub fn ffmpeg_paths() -> Vec<PathBuf> {
    if let Some(p) = crate::env::get(crate::env::FFMPEG) {
        return vec![PathBuf::from(p)];
    }
    let mut v = vec![PathBuf::from("ffmpeg")];
    if cfg!(target_os = "macos") {
        v.extend(["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"].map(PathBuf::from));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |k| pairs.iter().rev().find(|(key, _)| *key == k).map(|(_, v)| OsString::from(v))
    }

    #[test]
    fn default_data_dir_and_socket_pin_existing_resolution() {
        // Non-root with explicit absolute XDG vars
        let env = lookup(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "/srv/data"), ("XDG_RUNTIME_DIR", "/run/user/1000")]);
        assert_eq!(default_data_dir_with(false, &env), PathBuf::from("/srv/data/iphone-control"));
        assert_eq!(default_socket_with(false, &env), PathBuf::from("/run/user/1000/iphone-control/ctl.sock"));

        // Non-root with empty XDG vars falls back to HOME
        let env = lookup(&[("HOME", "/home/u"), ("XDG_DATA_HOME", ""), ("XDG_RUNTIME_DIR", "")]);
        assert_eq!(default_data_dir_with(false, &env), PathBuf::from("/home/u/.local/share/iphone-control"));
        assert_eq!(default_socket_with(false, &env), PathBuf::from("/home/u/.local/share/iphone-control/ctl.sock"));

        // Non-root with relative XDG paths or relative HOME preserves them as-is
        let env = lookup(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "rel/data"), ("XDG_RUNTIME_DIR", "rel/run")]);
        assert_eq!(default_data_dir_with(false, &env), PathBuf::from("rel/data/iphone-control"));
        assert_eq!(default_socket_with(false, &env), PathBuf::from("rel/run/iphone-control/ctl.sock"));
        let env = lookup(&[("HOME", "rel/home")]);
        assert_eq!(default_data_dir_with(false, &env), PathBuf::from("rel/home/.local/share/iphone-control"));
        assert_eq!(default_socket_with(false, &env), PathBuf::from("rel/home/.local/share/iphone-control/ctl.sock"));

        // Non-root with empty or missing HOME falls back to SYSTEM_DATA_DIR
        let empty_home = lookup(&[("HOME", "")]);
        assert_eq!(default_data_dir_with(false, &empty_home), PathBuf::from(SYSTEM_DATA_DIR));
        assert_eq!(default_socket_with(false, &empty_home), PathBuf::from(SYSTEM_DATA_DIR).join("ctl.sock"));
        let missing_home = lookup(&[]);
        assert_eq!(default_data_dir_with(false, &missing_home), PathBuf::from(SYSTEM_DATA_DIR));
        assert_eq!(default_socket_with(false, &missing_home), PathBuf::from(SYSTEM_DATA_DIR).join("ctl.sock"));

        // Root always uses system paths regardless of XDG / HOME
        let env = lookup(&[("HOME", "/root"), ("XDG_DATA_HOME", "/custom/data"), ("XDG_RUNTIME_DIR", "/custom/run")]);
        assert_eq!(default_data_dir_with(true, &env), PathBuf::from(SYSTEM_DATA_DIR));
        assert_eq!(default_socket_with(true, &env), PathBuf::from(SYSTEM_SOCKET));
    }
}
