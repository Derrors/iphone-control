//! Default socket/data paths and privilege helpers.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// 以 root 运行（系统服务）时的控制接口和数据目录
pub const SYSTEM_SOCKET: &str = "/run/iphone-control/ctl.sock";
pub const SYSTEM_DATA_DIR: &str = "/var/lib/iphone-control";

pub fn running_as_root() -> bool {
    // SAFETY: geteuid 没有前置条件，也不会失败
    unsafe { libc::geteuid() == 0 }
}

fn process_var(key: &str) -> Option<OsString> {
    std::env::var_os(key)
}

/// Injectable view of process privilege and environment variables for path resolution.
///
/// Production entry points use [`PathEnv::process`]; tests construct [`PathEnv::new`] with explicit `root`
/// privilege and lookup closures without mutating process environment variables.
pub struct PathEnv<F> {
    root: bool,
    get: F,
}

impl PathEnv<fn(&str) -> Option<OsString>> {
    /// Reads effective UID ([`running_as_root`]) and environment variables from the current process.
    pub fn process() -> Self {
        Self { root: running_as_root(), get: process_var }
    }
}

impl<F: Fn(&str) -> Option<OsString>> PathEnv<F> {
    /// Creates a path resolver with explicit `root` privilege and environment variable lookup.
    pub fn new(root: bool, get: F) -> Self {
        Self { root, get }
    }

    fn var(&self, name: &str) -> Option<PathBuf> {
        (self.get)(name).filter(|v| !v.is_empty()).map(PathBuf::from)
    }

    fn runtime_dir(&self) -> Option<PathBuf> {
        if self.root {
            Some(PathBuf::from("/run/iphone-control"))
        } else {
            self.var("XDG_RUNTIME_DIR").map(|run| run.join("iphone-control"))
        }
    }

    /// User home directory (`$HOME`), falling back to `/` when unset or empty.
    pub fn home(&self) -> PathBuf {
        self.var("HOME").unwrap_or_else(|| PathBuf::from("/"))
    }

    /// Default data directory: [`SYSTEM_DATA_DIR`] for root, else `$XDG_DATA_HOME/iphone-control` or
    /// `$HOME/.local/share/iphone-control` (falling back to [`SYSTEM_DATA_DIR`] when both are unset or empty).
    pub fn data_dir(&self) -> PathBuf {
        if self.root {
            return SYSTEM_DATA_DIR.into();
        }
        match self.var("XDG_DATA_HOME").or_else(|| self.var("HOME").map(|h| h.join(".local/share"))) {
            Some(base) => base.join("iphone-control"),
            None => SYSTEM_DATA_DIR.into(),
        }
    }

    /// Default control socket: [`SYSTEM_SOCKET`] for root, else `$XDG_RUNTIME_DIR/iphone-control/ctl.sock`
    /// or `data_dir()/ctl.sock`.
    pub fn socket(&self) -> PathBuf {
        self.runtime_dir().unwrap_or_else(|| self.data_dir()).join("ctl.sock")
    }

    /// Socket path for a named instance whose data directory is `data_dir`.
    pub(crate) fn named_socket(&self, data_dir: &Path, name: &str) -> PathBuf {
        self.runtime_dir()
            .map(|dir| dir.join("instances").join(name).join("ctl.sock"))
            .unwrap_or_else(|| data_dir.join("ctl.sock"))
    }

    /// Config directory: `$XDG_CONFIG_HOME/iphone-control` or `$HOME/.config/iphone-control`
    /// (falling back to `/.config/iphone-control` when `HOME` is unset or empty).
    pub fn config_dir(&self) -> PathBuf {
        self.var("XDG_CONFIG_HOME").unwrap_or_else(|| self.home().join(".config")).join("iphone-control")
    }

    /// Cache directory: `$XDG_CACHE_HOME/iphone-control` or `$HOME/.cache/iphone-control`
    /// (falling back to `/.cache/iphone-control` when `HOME` is unset or empty).
    pub fn cache_dir(&self) -> PathBuf {
        self.var("XDG_CACHE_HOME").unwrap_or_else(|| self.home().join(".cache")).join("iphone-control")
    }

    /// Host-wide directory for cross-installation state (maintenance lock, instance registry anchor).
    ///
    /// Intentionally ignores all `XDG_*` variables so every installation of the same user shares one directory:
    /// [`SYSTEM_DATA_DIR`] for root, else `$HOME/.local/share/iphone-control` (returning an error when `HOME` is
    /// unset or empty).
    pub fn host_dir(&self) -> io::Result<PathBuf> {
        if self.root {
            return Ok(SYSTEM_DATA_DIR.into());
        }
        let home = self.var("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?;
        Ok(home.join(".local/share/iphone-control"))
    }
}

/// 默认数据目录：root 用 [`SYSTEM_DATA_DIR`]；普通用户（从源码运行）用 `$XDG_DATA_HOME/iphone-control`，
/// 即 `~/.local/share/iphone-control`
pub fn default_data_dir() -> PathBuf {
    PathEnv::process().data_dir()
}

/// 默认控制接口：root 用 [`SYSTEM_SOCKET`]；普通用户用 `$XDG_RUNTIME_DIR/iphone-control/ctl.sock`，
/// 没有这个变量时放进默认数据目录。守护进程、MCP、CLI 用同一个函数算，不用另外配置就能找到彼此
pub fn default_socket() -> PathBuf {
    PathEnv::process().socket()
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
        let env = PathEnv::new(
            false,
            lookup(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "/srv/data"), ("XDG_RUNTIME_DIR", "/run/user/1000")]),
        );
        assert_eq!(env.data_dir(), PathBuf::from("/srv/data/iphone-control"));
        assert_eq!(env.socket(), PathBuf::from("/run/user/1000/iphone-control/ctl.sock"));

        // Non-root with empty XDG vars falls back to HOME
        let env = PathEnv::new(false, lookup(&[("HOME", "/home/u"), ("XDG_DATA_HOME", ""), ("XDG_RUNTIME_DIR", "")]));
        assert_eq!(env.data_dir(), PathBuf::from("/home/u/.local/share/iphone-control"));
        assert_eq!(env.socket(), PathBuf::from("/home/u/.local/share/iphone-control/ctl.sock"));

        // Non-root with relative XDG paths or relative HOME preserves them as-is
        let env = PathEnv::new(
            false,
            lookup(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "rel/data"), ("XDG_RUNTIME_DIR", "rel/run")]),
        );
        assert_eq!(env.data_dir(), PathBuf::from("rel/data/iphone-control"));
        assert_eq!(env.socket(), PathBuf::from("rel/run/iphone-control/ctl.sock"));
        let env = PathEnv::new(false, lookup(&[("HOME", "rel/home")]));
        assert_eq!(env.data_dir(), PathBuf::from("rel/home/.local/share/iphone-control"));
        assert_eq!(env.socket(), PathBuf::from("rel/home/.local/share/iphone-control/ctl.sock"));

        // Non-root with empty or missing HOME falls back to SYSTEM_DATA_DIR
        let empty_home = PathEnv::new(false, lookup(&[("HOME", "")]));
        assert_eq!(empty_home.data_dir(), PathBuf::from(SYSTEM_DATA_DIR));
        assert_eq!(empty_home.socket(), PathBuf::from(SYSTEM_DATA_DIR).join("ctl.sock"));
        let missing_home = PathEnv::new(false, lookup(&[]));
        assert_eq!(missing_home.data_dir(), PathBuf::from(SYSTEM_DATA_DIR));
        assert_eq!(missing_home.socket(), PathBuf::from(SYSTEM_DATA_DIR).join("ctl.sock"));

        // Root always uses system paths regardless of XDG / HOME
        let env = PathEnv::new(
            true,
            lookup(&[("HOME", "/root"), ("XDG_DATA_HOME", "/custom/data"), ("XDG_RUNTIME_DIR", "/custom/run")]),
        );
        assert_eq!(env.data_dir(), PathBuf::from(SYSTEM_DATA_DIR));
        assert_eq!(env.socket(), PathBuf::from(SYSTEM_SOCKET));
    }
}
