//! One lock per device instance for the whole PC, so two apps never swap the same device at once.

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::HSTRING;

pub struct DeviceLock(HANDLE);

impl DeviceLock {
    /// Takes the lock for `key`, waiting at most `wait_ms`. `Ok(None)` means another process holds it.
    pub fn acquire(key: &str, wait_ms: u32) -> windows::core::Result<Option<DeviceLock>> {
        let name = HSTRING::from(format!("Global\\winusb-swap-{key}"));
        let h = unsafe { CreateMutexW(None, false, &name)? };
        let r = unsafe { WaitForSingleObject(h, wait_ms) };
        // An abandoned mutex means its owner died mid-swap; we now own it and the journal tells us what to undo.
        if r == WAIT_OBJECT_0 || r == WAIT_ABANDONED {
            Ok(Some(DeviceLock(h)))
        } else {
            unsafe {
                let _ = CloseHandle(h);
            }
            Ok(None)
        }
    }
}

impl Drop for DeviceLock {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}
