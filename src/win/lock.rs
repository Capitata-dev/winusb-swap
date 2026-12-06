//! One lock per device instance for the whole PC, so two apps never swap the same device at once.
//!
//! The lock is a file in the protected working folder, opened with no sharing.
//! A named mutex could be created first by a standard user to block a device
//! forever; the protected folder cannot. The file lock also excludes the same
//! process twice (a mutex would let its owning thread back in), and it is
//! released by the operating system when the holder ends, however it ends.

use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, ERROR_SHARING_VIOLATION, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_MODE, OPEN_ALWAYS,
};
use windows::core::HSTRING;

pub struct DeviceLock(HANDLE);

impl DeviceLock {
    /// Takes the lock for `key`, waiting at most `wait_ms`. `Ok(None)` means another process holds it.
    ///
    /// The caller must have run `security::secure_dir` on the base folder
    /// first, so the lock file cannot be planted by a standard user.
    pub fn acquire(key: &str, wait_ms: u32) -> windows::core::Result<Option<DeviceLock>> {
        let dir = crate::journal::base_dir().join("locks");
        std::fs::create_dir_all(&dir).map_err(windows::core::Error::from)?;
        if !crate::win::security::writable_only_by_admins(&dir) {
            return Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::ERROR_ACCESS_DENIED.to_hresult(),
            ));
        }
        let path = dir.join(format!("{key}.lock"));
        let name = HSTRING::from(path.as_os_str());
        let deadline = Instant::now() + Duration::from_millis(u64::from(wait_ms));
        loop {
            match unsafe {
                CreateFileW(
                    &name,
                    (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                    FILE_SHARE_MODE(0),
                    None,
                    OPEN_ALWAYS,
                    windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            } {
                Ok(h) => return Ok(Some(DeviceLock(h))),
                Err(e) if e.code() == ERROR_SHARING_VIOLATION.to_hresult() => {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for DeviceLock {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
