//! What `0700`, `fchmod` and `st_uid` are on Windows: a protected ACL for this user, SYSTEM and the administrators
//! (root's counterparts), and an owner that is one of them.

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GENERIC_ALL, GENERIC_WRITE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_FILE_OBJECT, SE_KERNEL_OBJECT, SE_OBJECT_TYPE, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorDacl,
    GetTokenInformation, INHERIT_ONLY_ACE, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser, WinBuiltinAdministratorsSid, WinCreatorOwnerSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, DELETE, FILE_APPEND_DATA, FILE_DELETE_CHILD,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES,
    FILE_WRITE_DATA, FILE_WRITE_EA, GetFileInformationByHandle, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::SystemServices::ACCESS_DENIED_ACE_TYPE;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Memory a Win32 call allocated for us with `LocalAlloc`
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: allocated by the system for the caller to free, and freed once
        unsafe { LocalFree(self.0) };
    }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// The `TOKEN_USER` of this process, in a buffer aligned for it
fn token_user() -> io::Result<Vec<u64>> {
    // SAFETY: the token handle is owned from here on; the buffer is as long as the call is told
    unsafe {
        let mut token = null_mut();
        check(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token))?;
        let token = OwnedHandle::from_raw_handle(token);
        let mut buf = vec![0u64; 32];
        let mut len = 0;
        check(GetTokenInformation(token.as_raw_handle(), TokenUser, buf.as_mut_ptr().cast(), 256, &mut len))?;
        Ok(buf)
    }
}

fn sid_of(user: &[u64]) -> PSID {
    // SAFETY: `user` holds the TOKEN_USER `token_user` read, aligned to 8
    unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid }
}

/// This user, or SYSTEM and the administrators, who can read every file anyway (and own what an elevated process makes)
fn trusted(sid: PSID, me: PSID) -> bool {
    // SAFETY: both are valid SIDs, checked by whoever read them
    unsafe {
        EqualSid(sid, me) != 0
            || IsWellKnownSid(sid, WinLocalSystemSid) != 0
            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
    }
}

/// This user's SID as text (`S-1-5-21-…`)
pub fn user_sid() -> io::Result<String> {
    let user = token_user()?;
    // SAFETY: the SID is valid; the string is NUL-terminated and freed by `Local`
    unsafe {
        let mut s = null_mut();
        check(ConvertSidToStringSidW(sid_of(&user), &mut s))?;
        let s = Local(s.cast());
        let p = s.0.cast::<u16>();
        Ok(String::from_utf16_lossy(std::slice::from_raw_parts(p, (0..).take_while(|&i| *p.add(i) != 0).count())))
    }
}

/// A security descriptor with an ACL for this user, SYSTEM and the administrators alone, inheriting nothing
pub struct PrivateDescriptor(Local);

impl PrivateDescriptor {
    pub fn new() -> io::Result<Self> {
        let sddl: Vec<u16> =
            format!("D:P(A;OICI;FA;;;{})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0", user_sid()?).encode_utf16().collect();
        // SAFETY: the string is NUL-terminated; what the system allocates is freed by `Local`
        unsafe {
            let mut sd = null_mut();
            check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            ))?;
            Ok(Self(Local(sd)))
        }
    }

    pub fn as_ptr(&self) -> *mut c_void {
        self.0.0
    }
}

/// The rights that change a file or what is in a directory
const WRITE: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_EA
    | FILE_WRITE_ATTRIBUTES
    | FILE_DELETE_CHILD
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER
    | GENERIC_WRITE
    | GENERIC_ALL;

/// Whether the owner of the object is [`trusted`], and whether nobody else is granted any of `rights` in its ACL
fn inspect(h: BorrowedHandle<'_>, kind: SE_OBJECT_TYPE, rights: u32) -> io::Result<(bool, bool)> {
    let user = token_user()?;
    let me = sid_of(&user);
    // SAFETY: the owner and ACL point into `sd`, which outlives their use; the ACEs are read as the ACL counts them
    unsafe {
        let (mut owner, mut dacl, mut sd): (PSID, *mut ACL, PSECURITY_DESCRIPTOR) =
            (null_mut(), null_mut(), null_mut());
        let e = GetSecurityInfo(
            h.as_raw_handle(),
            kind,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        );
        if e != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(e as i32));
        }
        let _sd = Local(sd);
        let mine = !owner.is_null() && trusted(owner, me);
        // no ACL at all: everyone may do anything
        let mut private = !dacl.is_null();
        for i in 0..if private { (*dacl).AceCount.into() } else { 0u32 } {
            let mut ace = null_mut();
            check(GetAce(dacl, i, &mut ace))?;
            let header = *ace.cast::<ACE_HEADER>();
            if u32::from(header.AceType) == ACCESS_DENIED_ACE_TYPE {
                continue;
            }
            // type 0 is a plain grant; the others (conditional, object) may have no SID in this place: not private
            if header.AceType != 0 {
                private = false;
                continue;
            }
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            let sid: PSID = (&raw mut (*ace).SidStart).cast();
            let creator =
                u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 && IsWellKnownSid(sid, WinCreatorOwnerSid) != 0;
            private &= (*ace).Mask & rights == 0 || trusted(sid, me) || creator;
        }
        Ok((mine, private))
    }
}

/// Opens the entry itself, a link not followed
fn open_entry(path: &Path, access: u32) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// Length threshold (in UTF-16 code units, excluding the trailing NUL) at which Win32 `CreateDirectoryW` rejects
/// non-verbatim paths (`MAX_PATH - 12 = 248`) on systems without `LongPathsEnabled`.
const CREATE_DIR_LONG_PATH_THRESHOLD: usize = 248;

fn has_verbatim_or_device_prefix(wide: &[u16]) -> bool {
    const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const DEVICE: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16];
    wide.starts_with(&VERBATIM) || wide.starts_with(&DEVICE)
}

/// Prepends `\\?\` (or `\\?\UNC\` for `\\server\share\...`) to a normalized absolute Windows UTF-16 path when it does
/// not already carry a `\\?\` or `\\.\` prefix, and appends the terminating NUL.
fn to_verbatim_wide_nul(abs_wide: &[u16]) -> Vec<u16> {
    const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const UNC_PREFIX: [u16; 8] =
        [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16, b'U' as u16, b'N' as u16, b'C' as u16, b'\\' as u16];
    const DOUBLE_SLASH: [u16; 2] = [b'\\' as u16, b'\\' as u16];

    if has_verbatim_or_device_prefix(abs_wide) {
        let mut out = Vec::with_capacity(abs_wide.len() + 1);
        out.extend_from_slice(abs_wide);
        out.push(0);
        return out;
    }
    if let Some(rest) = abs_wide.strip_prefix(&DOUBLE_SLASH) {
        let mut out = Vec::with_capacity(UNC_PREFIX.len() + rest.len() + 1);
        out.extend_from_slice(&UNC_PREFIX);
        out.extend_from_slice(rest);
        out.push(0);
        return out;
    }
    let mut out = Vec::with_capacity(VERBATIM.len() + abs_wide.len() + 1);
    out.extend_from_slice(&VERBATIM);
    out.extend_from_slice(abs_wide);
    out.push(0);
    out
}

fn encode_create_dir_path(dir: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"));
    }
    if has_verbatim_or_device_prefix(&wide) {
        wide.push(0);
        return Ok(wide);
    }
    // Resolve via `std::path::absolute` (`GetFullPathNameW`, normalizing `/` and `.`/`..`) whenever either the input
    // itself or a relative path resolved against CWD could hit `CreateDirectoryW`'s 248-code-unit limit.
    if wide.len() >= CREATE_DIR_LONG_PATH_THRESHOLD || dir.is_relative() {
        let abs = std::path::absolute(dir)?;
        let mut abs_wide: Vec<u16> = abs.as_os_str().encode_wide().collect();
        if abs_wide.contains(&0) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"));
        }
        if abs_wide.len() >= CREATE_DIR_LONG_PATH_THRESHOLD {
            return Ok(to_verbatim_wide_nul(&abs_wide));
        }
        abs_wide.push(0);
        return Ok(abs_wide);
    }
    wide.push(0);
    Ok(wide)
}

/// Creates a new directory at `dir` atomically with [`PrivateDescriptor`] (protected DACL for this user, SYSTEM, and
/// Administrators alone), so it never transiently inherits a permissive parent ACL. Fails with
/// [`io::ErrorKind::AlreadyExists`] if any entry (directory, file, symlink, or junction) already exists at `dir`.
pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    let wide = encode_create_dir_path(dir)?;
    let sd = PrivateDescriptor::new()?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.as_ptr(),
        bInheritHandle: 0,
    };
    // SAFETY: `wide` is NUL-terminated UTF-16 and `sd` outlives `sa` for the duration of the call.
    unsafe { check(CreateDirectoryW(wide.as_ptr(), &sa)) }
}

/// Refuses `dir` when another user owns it or it is a link; leaves it to this user, SYSTEM and the administrators
/// alone, with what is inside inheriting that. `true`: it had to be changed
pub fn make_private(dir: &Path) -> io::Result<bool> {
    // checked and changed through one handle: nothing can take its place in between
    let f = open_entry(dir, READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES)?;
    if f.metadata()?.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing symlink private directory: {}", dir.display()),
        ));
    }
    let (mine, private) = inspect(f.as_handle(), SE_FILE_OBJECT, u32::MAX)?;
    if !mine {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unsafe private directory {}: owned by another user", dir.display()),
        ));
    }
    if private {
        return Ok(false);
    }
    let sd = PrivateDescriptor::new()?;
    // SAFETY: `sd` outlives its ACL's use; the handle is `f`'s, alive for the call
    let e = unsafe {
        let (mut present, mut defaulted, mut dacl) = (0, 0, null_mut());
        check(GetSecurityDescriptorDacl(sd.as_ptr(), &mut present, &mut dacl, &mut defaulted))?;
        let what = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        SetSecurityInfo(f.as_raw_handle(), SE_FILE_OBJECT, what, null_mut(), null_mut(), dacl, null())
    };
    if e != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(e as i32));
    }
    Ok(true)
}

/// Whether a kernel object (the daemon's pipe) belongs to this user, SYSTEM or the administrators
pub fn owned_by_me(h: BorrowedHandle<'_>) -> io::Result<bool> {
    Ok(inspect(h, SE_KERNEL_OBJECT, u32::MAX)?.0)
}

/// What an owner and a mode without `022` are on Unix: the open file or directory belongs to this user, SYSTEM or the
/// administrators, and nobody else may change it
pub fn only_mine_to_write(f: &std::fs::File) -> io::Result<bool> {
    let (mine, private) = inspect(f.as_handle(), SE_FILE_OBJECT, WRITE)?;
    Ok(mine && private)
}

/// Volume and file index: `st_dev` and `st_ino`
pub fn file_id(path: &Path) -> io::Result<(u64, u64)> {
    open_file_id(&open_entry(path, 0)?)
}

/// [`file_id`] of an open file
pub fn open_file_id(f: &std::fs::File) -> io::Result<(u64, u64)> {
    // SAFETY: a live handle, and a struct the call fills
    unsafe {
        let mut i: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        check(GetFileInformationByHandle(f.as_raw_handle(), &mut i))?;
        Ok((i.dwVolumeSerialNumber.into(), u64::from(i.nFileIndexHigh) << 32 | u64::from(i.nFileIndexLow)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn icacls(dir: &Path, args: &[&str]) {
        assert!(std::process::Command::new("icacls").arg(dir).args(args).output().unwrap().status.success());
    }

    /// A directory others may read is closed to them, with what is already in it; closed once, it is left alone
    #[test]
    fn a_directory_open_to_others_is_made_private_with_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("secrets");
        std::fs::create_dir(&dir).unwrap();
        // S-1-1-0: Everyone, whatever the system's language calls it
        icacls(&dir, &["/grant", "*S-1-1-0:(OI)(CI)R"]);
        let file = dir.join("passcode");
        std::fs::write(&file, "1").unwrap();
        let private =
            |p: &Path| inspect(open_entry(p, READ_CONTROL).unwrap().as_handle(), SE_FILE_OBJECT, u32::MAX).unwrap();
        assert_eq!(private(&dir), (true, false));
        assert_eq!(private(&file), (true, false));
        assert!(make_private(&dir).unwrap());
        assert_eq!(private(&dir), (true, true));
        assert_eq!(private(&file), (true, true));
        assert!(!make_private(&dir).unwrap());
        assert_eq!(std::fs::read(&file).unwrap(), b"1", "still this user's to read");
    }

    /// A junction (a link any user can make) isn't followed into someone else's directory
    #[test]
    fn a_link_is_refused_as_a_private_directory_and_when_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let (real, link) = (tmp.path().join("real"), tmp.path().join("link"));
        std::fs::create_dir(&real).unwrap();
        let made =
            std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).args([&link, &real]).output().unwrap();
        assert!(made.status.success());
        assert!(crate::ensure_private_dir(&link).is_err());
        let open = |p: &Path| {
            crate::unixfs::open_no_follow(std::fs::OpenOptions::new().read(true), crate::unixfs::O_DIRECTORY, p)
        };
        assert_eq!(open(&link).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        open(&real).unwrap();
    }

    /// Others may read what is installed, not change it; a right that only files made later get counts too
    #[test]
    fn what_others_may_write_is_not_only_mine() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bin");
        for (grant, safe) in [("RX", true), ("W", false), ("D", false), ("(OI)(CI)(IO)M", false), ("(WDAC)", false)] {
            std::fs::create_dir(&dir).unwrap();
            make_private(&dir).unwrap();
            icacls(&dir, &["/grant", &format!("*S-1-1-0:{grant}")]);
            let f = open_entry(&dir, READ_CONTROL).unwrap();
            assert_eq!(only_mine_to_write(&f).unwrap(), safe, "{grant}");
            drop(f);
            std::fs::remove_dir(&dir).unwrap();
        }
        std::fs::write(&dir, "").unwrap();
        icacls(&dir, &["/inheritance:r", "/grant", "*S-1-1-0:M"]);
        assert!(!only_mine_to_write(&std::fs::File::open(&dir).unwrap()).unwrap());
    }

    #[test]
    fn file_ids_tell_files_apart_and_links_together() {
        let tmp = tempfile::tempdir().unwrap();
        let [a, b, c] = ["a", "b", "c"].map(|n| tmp.path().join(n));
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        std::fs::hard_link(&a, &c).unwrap();
        assert_eq!(file_id(&a).unwrap(), file_id(&c).unwrap());
        assert_ne!(file_id(&a).unwrap(), file_id(&b).unwrap());
    }

    /// A junction, which any user can make, is refused; what it leads to keeps its ACL
    #[test]
    fn a_junction_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, link) = (tmp.path().join("target"), tmp.path().join("link"));
        std::fs::create_dir(&dir).unwrap();
        icacls(&dir, &["/grant", "*S-1-1-0:(OI)(CI)R"]);
        let made =
            std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&dir).output().unwrap();
        assert!(made.status.success());
        assert_eq!(make_private(&link).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(make_private(&dir).unwrap(), "still open to others: it wasn't changed through the link");
    }

    #[test]
    fn encode_create_dir_path_handles_short_long_unc_and_verbatim_paths() {
        let decode = |wide: &[u16]| {
            assert_eq!(wide.last(), Some(&0), "must be NUL-terminated");
            assert!(!wide[..wide.len() - 1].contains(&0), "must not contain interior NUL");
            String::from_utf16(&wide[..wide.len() - 1]).unwrap()
        };

        let short = Path::new(r"C:\Users\me\ictl");
        assert_eq!(decode(&encode_create_dir_path(short).unwrap()), r"C:\Users\me\ictl");

        let long_seg = "a".repeat(60);
        let long_drive = format!("C:/base/{long_seg}/{long_seg}/{long_seg}/{long_seg}/sub/../leaf");
        assert!(long_drive.len() >= CREATE_DIR_LONG_PATH_THRESHOLD);
        let enc_drive = decode(&encode_create_dir_path(Path::new(&long_drive)).unwrap());
        assert_eq!(enc_drive, format!(r"\\?\C:\base\{long_seg}\{long_seg}\{long_seg}\{long_seg}\leaf"));

        let long_unc = format!(r"\\fileserver\share\{long_seg}\{long_seg}\{long_seg}\{long_seg}\leaf");
        assert!(long_unc.len() >= CREATE_DIR_LONG_PATH_THRESHOLD);
        let enc_unc = decode(&encode_create_dir_path(Path::new(&long_unc)).unwrap());
        assert_eq!(enc_unc, format!(r"\\?\UNC\fileserver\share\{long_seg}\{long_seg}\{long_seg}\{long_seg}\leaf"));

        let already_verbatim = format!(r"\\?\C:\base\{long_seg}\{long_seg}\{long_seg}\{long_seg}\leaf");
        assert_eq!(decode(&encode_create_dir_path(Path::new(&already_verbatim)).unwrap()), already_verbatim);
        let device = r"\\.\pipe\ictl-test";
        assert_eq!(decode(&encode_create_dir_path(Path::new(device)).unwrap()), device);

        assert_eq!(encode_create_dir_path(Path::new("C:\\bad\0path")).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}
