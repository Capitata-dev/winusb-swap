//! Protecting what the service trusts: its working folder, its pipe, and who may call it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION,
    GetAclInformation, GetSecurityDescriptorDacl, GetSidSubAuthority, GetSidSubAuthorityCount,
    GetTokenInformation, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, GetFinalPathNameByHandleW, OPEN_EXISTING, VOLUME_NAME_DOS,
};
use windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::core::{HSTRING, PWSTR};

/// SYSTEM and Administrators full control, nobody else; not inherited from
/// `ProgramData` (where any user may create folders). The journals hold
/// device serial numbers, so standard users get no access at all.
pub const DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
/// The pipe: SYSTEM and Administrators full, interactive users read and write. No network users.
pub const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";
/// The service: the defaults, plus "start" for interactive users so apps can start it on demand.
pub const SERVICE_SDDL: &str = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWRPLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)";

// Rights that let a principal change or replace a file or folder.
const WRITE_RIGHTS: u32 = 0x0000_0002 // FILE_WRITE_DATA / FILE_ADD_FILE
    | 0x0000_0004 // FILE_APPEND_DATA / FILE_ADD_SUBDIRECTORY
    | 0x0000_0010 // FILE_WRITE_EA
    | 0x0000_0100 // FILE_WRITE_ATTRIBUTES
    | 0x0000_0040 // FILE_DELETE_CHILD
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x4000_0000 // GENERIC_WRITE
    | 0x1000_0000; // GENERIC_ALL

// Rights on a folder further up that let a principal move or replace what is below it.
// Creating new files or folders there (as standard users may in C:\) does not.
const REPLACE_RIGHTS: u32 = 0x0000_0040 // FILE_DELETE_CHILD
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x1000_0000; // GENERIC_ALL

const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// A security descriptor made from SDDL (freed on drop).
pub struct Sd(PSECURITY_DESCRIPTOR);

impl Sd {
    pub fn from_sddl(sddl: &str) -> windows::core::Result<Sd> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )?;
        }
        Ok(Sd(sd))
    }

    pub fn raw(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }

    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for Sd {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

fn sid_is_admin(sid: PSID) -> bool {
    unsafe {
        if IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
        {
            return true;
        }
        // The built-in Administrator account (RID 500): with UAC off it owns
        // what elevated processes create.
        let count = GetSidSubAuthorityCount(sid);
        if count.is_null() || *count == 0 {
            return false;
        }
        let last = GetSidSubAuthority(sid, u32::from(*count) - 1);
        if !last.is_null() && *last == 500 {
            return true;
        }
        // TrustedInstaller owns Windows and Program Files; only administrators can act as it.
        sid_string(sid).as_deref() == Some(TRUSTED_INSTALLER)
    }
}

fn sid_equal(a: PSID, b: PSID) -> bool {
    unsafe {
        let ca = GetSidSubAuthorityCount(a);
        let cb = GetSidSubAuthorityCount(b);
        if ca.is_null() || cb.is_null() || *ca != *cb {
            return false;
        }
        // Compare authority + subauthorities through the string form, which
        // avoids hand-rolling SID layout details.
        sid_string(a) == sid_string(b)
    }
}

fn sid_string(sid: PSID) -> Option<String> {
    let mut out = PWSTR::null();
    unsafe {
        ConvertSidToStringSidW(sid, &mut out).ok()?;
        let s = out.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(out.0.cast())));
        s
    }
}

/// True if nobody but SYSTEM, Administrators or the built-in Administrator
/// can write to `path`: the owner is one of those, or the DACL grants write
/// rights to nobody else. A missing DACL (everyone full control) is false.
pub fn writable_only_by_admins(path: &Path) -> bool {
    writable_only_by_admins_with(path, WRITE_RIGHTS)
}

fn writable_only_by_admins_with(path: &Path, rights: u32) -> bool {
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let r = unsafe {
        GetNamedSecurityInfoW(
            &HSTRING::from(path.as_os_str()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            &mut sd,
        )
    };
    if r.is_err() {
        return false;
    }
    let ok = unsafe { dacl_writable_only_by_admins(owner, dacl, rights) };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    ok
}

unsafe fn dacl_writable_only_by_admins(owner: PSID, dacl: *mut ACL, rights: u32) -> bool {
    if dacl.is_null() {
        return false; // No DACL means everyone has full control.
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    if unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    }
    .is_err()
    {
        return false;
    }
    for i in 0..info.AceCount {
        let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
        if unsafe { windows::Win32::Security::GetAce(dacl, i, &mut ace) }.is_err() {
            return false;
        }
        // as_ref turns a null pointer into None instead of dereferencing it.
        let Some(header) =
            (unsafe { (ace as *const windows::Win32::Security::ACE_HEADER).as_ref() })
        else {
            return false;
        };
        // Only allow ACEs grant rights; deny ACEs only take them away.
        if header.AceType != 0 {
            continue; // ACCESS_ALLOWED_ACE_TYPE
        }
        // Inherit-only ACEs apply to children, not to this file or folder.
        if header.AceFlags & 0x08 != 0 {
            continue; // INHERIT_ONLY_ACE
        }
        let Some(allowed) = (unsafe { (ace as *const ACCESS_ALLOWED_ACE).as_ref() }) else {
            return false;
        };
        if allowed.Mask & rights == 0 {
            continue;
        }
        let sid = PSID((&allowed.SidStart as *const u32).cast_mut().cast());
        if sid_is_admin(sid) {
            continue;
        }
        if sid_is_admin(owner) && sid_equal(sid, owner) {
            continue;
        }
        return false;
    }
    true
}

/// True if `path` itself or any folder above it can be written by standard
/// users, so the file could be replaced without administrator rights.
pub fn replaceable_by_standard_users(path: &Path) -> bool {
    // The file and its own folder: no writes at all (a planted DLL next to the
    // program is loaded by it). Folders further up: nothing that moves or
    // replaces what is below.
    for (i, p) in path.ancestors().enumerate() {
        let rights = if i < 2 { WRITE_RIGHTS } else { REPLACE_RIGHTS };
        if !writable_only_by_admins_with(p, rights) {
            return true;
        }
    }
    false
}

static ASIDE_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Makes sure `dir` exists and only administrators can write to it.
/// A folder someone else created in its place is moved aside first (its contents are never trusted).
pub fn secure_dir(dir: &Path) -> std::io::Result<()> {
    if dir.exists() && !writable_only_by_admins(dir) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let n = ASIDE_COUNTER.fetch_add(1, Ordering::SeqCst);
        let aside = PathBuf::from(format!(
            "{}.untrusted-{stamp}-{}-{n}",
            dir.display(),
            std::process::id()
        ));
        std::fs::rename(dir, aside)?;
    }
    if !dir.exists() {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let sd = Sd::from_sddl(DIR_SDDL).map_err(std::io::Error::other)?;
        let sa = sd.attributes();
        unsafe { CreateDirectoryW(&HSTRING::from(dir.as_os_str()), Some(&sa)) }
            .map_err(std::io::Error::other)?;
    } else {
        // An older folder may still inherit "users may create files" from ProgramData: replace that.
        let sd = Sd::from_sddl(DIR_SDDL).map_err(std::io::Error::other)?;
        let mut present = windows::core::BOOL(0);
        let mut defaulted = windows::core::BOOL(0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        unsafe {
            GetSecurityDescriptorDacl(sd.raw(), &mut present, &mut dacl, &mut defaulted)
                .map_err(std::io::Error::other)?;
            SetNamedSecurityInfoW(
                &HSTRING::from(dir.as_os_str()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl),
                None,
            )
            .ok()
            .map_err(std::io::Error::other)?;
        }
    }
    Ok(())
}

/// A process handle kept open on purpose: while it is open, the process ID
/// cannot be reused by another process, so the image and user read from it
/// are the ones of the process that connected.
pub struct ProcessHandle(HANDLE);

impl ProcessHandle {
    pub fn open(pid: u32) -> Option<ProcessHandle> {
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .ok()
            .map(ProcessHandle)
    }

    /// Full path of this process's program.
    pub fn image_path(&self) -> Option<PathBuf> {
        let mut buf = vec![0u16; 1024];
        loop {
            let mut len = buf.len() as u32;
            match unsafe {
                QueryFullProcessImageNameW(
                    self.0,
                    PROCESS_NAME_WIN32,
                    PWSTR(buf.as_mut_ptr()),
                    &mut len,
                )
            } {
                Ok(()) => {
                    return Some(PathBuf::from(String::from_utf16_lossy(
                        &buf[..len as usize],
                    )));
                }
                Err(e)
                    if e.code()
                        == windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER.to_hresult()
                        && buf.len() < 32 * 1024 =>
                {
                    buf.resize(buf.len() * 2, 0);
                }
                Err(_) => return None,
            }
        }
    }

    /// The user SID of this process, in string form (`S-1-5-21-...`).
    pub fn user_sid(&self) -> Option<String> {
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(self.0, TOKEN_QUERY, &mut token).ok()?;
            let mut len = 0u32;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
            if len == 0 {
                let _ = CloseHandle(token);
                return None;
            }
            let mut buf = vec![0u8; len as usize];
            let r = GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                len,
                &mut len,
            );
            let _ = CloseHandle(token);
            r.ok()?;
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            sid_string(user.User.Sid)
        }
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// The user SID of the current process, in string form.
pub fn current_user_sid() -> Option<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(
            windows::Win32::System::Threading::GetCurrentProcess(),
            TOKEN_QUERY,
            &mut token,
        )
        .ok()?;
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
        if len == 0 {
            let _ = CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        let r = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            len,
            &mut len,
        );
        let _ = CloseHandle(token);
        r.ok()?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        sid_string(user.User.Sid)
    }
}

/// Writes a line to stderr and the debugger output. The service also
/// reports its important events to the Windows event log.
pub fn log(msg: &str) {
    eprintln!("winusb-swap: {msg}");
    unsafe {
        windows::Win32::System::Diagnostics::Debug::OutputDebugStringW(&HSTRING::from(msg));
    }
}
pub fn final_path(path: &Path) -> Option<PathBuf> {
    unsafe {
        let h = CreateFileW(
            &HSTRING::from(path.as_os_str()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = GetFinalPathNameByHandleW(h, &mut buf, VOLUME_NAME_DOS);
        if len as usize > buf.len() {
            buf.resize(len as usize, 0);
            len = GetFinalPathNameByHandleW(h, &mut buf, VOLUME_NAME_DOS);
        }
        let _ = CloseHandle(h);
        if len == 0 || len as usize > buf.len() {
            return None;
        }
        let s = String::from_utf16_lossy(&buf[..len as usize]);
        Some(PathBuf::from(
            s.strip_prefix("\\\\?\\").unwrap_or(&s).to_string(),
        ))
    }
}

/// Compares program paths the way Windows does: final paths, case-insensitive.
pub fn same_path(a: &Path, b: &Path) -> bool {
    let na = final_path(a).unwrap_or_else(|| a.to_path_buf());
    let nb = final_path(b).unwrap_or_else(|| b.to_path_buf());
    na.to_string_lossy()
        .to_lowercase()
        .eq(&nb.to_string_lossy().to_lowercase())
}
