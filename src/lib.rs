//! Put Windows' built-in WinUSB on **one** USB device instance for a moment, then give the device back
//! to its usual driver.
//!
//! ```no_run
//! # #[cfg(windows)] fn main() -> Result<(), winusb_swap::Error> {
//! let swap = winusb_swap::swap("USB\\VID_18D1&PID_4EE1\\0123456789ABCDEF", "MyApp")?;
//! let path = swap.wait_device_path(std::time::Duration::from_secs(10))?;
//! // ... open `path` with WinUSB and talk to the device ...
//! swap.restore()?;
//! # Ok(()) }
//! # #[cfg(not(windows))] fn main() {}
//! ```
//!
//! Needs administrator rights. See `docs/design.md` for what it changes and how it avoids
//! conflicts with other apps using this crate.

pub mod inf;
pub mod journal;
pub mod protocol;

#[cfg(windows)]
pub mod client;
#[cfg(windows)]
pub mod service;

#[cfg(windows)]
mod win;

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// Another process is working on this device right now.
    Busy,
    /// Not a USB device instance, or the app name is not allowed.
    Invalid(String),
    /// The device is not connected.
    NotPresent,
    /// The WinUSB device did not show up in time.
    Timeout,
    /// The app's service refused or failed.
    Service(String),
    Io(std::io::Error),
    #[cfg(windows)]
    Windows(windows::core::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Busy => write!(f, "another app is using this device"),
            Error::Invalid(s) => write!(f, "invalid input: {s}"),
            Error::NotPresent => write!(f, "the device is not connected"),
            Error::Timeout => write!(f, "the WinUSB device did not appear in time"),
            Error::Service(s) => write!(f, "service: {s}"),
            Error::Io(e) => write!(f, "{e}"),
            #[cfg(windows)]
            Error::Windows(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

#[cfg(windows)]
impl From<windows::core::Error> for Error {
    fn from(e: windows::core::Error) -> Self {
        Error::Windows(e)
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::Error;
    use crate::inf;
    use crate::journal::{self, Journal};
    use crate::win::{device, lock::DeviceLock, pki, security};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    /// Instance IDs of Android phones in accessory mode that are connected now, with or
    /// without a driver. Libraries such as nusb list only devices that have a driver, so
    /// use this to find one right after it switched. Needs no administrator rights.
    pub fn android_accessories() -> Vec<String> {
        device::present_usb_instances()
            .into_iter()
            .filter(|id| inf::is_android_accessory(id))
            .collect()
    }

    /// A device instance that is on WinUSB for now. Call [`Swap::restore`]; dropping it restores too.
    pub struct Swap {
        instance_id: String,
        journal_path: Option<PathBuf>,
        journal: Option<Journal>,
        _lock: DeviceLock,
        restored: bool,
    }

    /// Puts WinUSB on `instance_id` (for example `USB\VID_18D1&PID_4EE1\<serial>`).
    ///
    /// If the device already uses WinUSB (perhaps another app installed it), nothing is changed and
    /// [`Swap::restore`] does nothing.
    pub fn swap(instance_id: &str, app: &str) -> Result<Swap, Error> {
        if !instance_id.to_ascii_uppercase().starts_with("USB\\") {
            return Err(Error::Invalid(format!("not a USB device: {instance_id}")));
        }
        if !inf::valid_app_name(app) {
            return Err(Error::Invalid(format!("app name: {app}")));
        }
        let key = inf::device_key(instance_id);
        let lock = DeviceLock::acquire(&key, 0)?.ok_or(Error::Busy)?;
        let base = journal::base_dir();
        security::secure_dir(&base)?;
        // Leftovers from a crash on this device come first.
        let jpath = journal::journal_path(&base, &key);
        if jpath.exists() {
            undo(&jpath)?;
        }
        if !device::is_present(instance_id) {
            return Err(Error::NotPresent);
        }
        if device::service(instance_id).is_some_and(|s| s.eq_ignore_ascii_case("winusb")) {
            return Ok(Swap {
                instance_id: instance_id.into(),
                journal_path: None,
                journal: None,
                _lock: lock,
                restored: true,
            });
        }
        let hardware_id = device::hardware_ids(instance_id)
            .into_iter()
            .next()
            .ok_or_else(|| Error::Invalid("no hardware ID".into()))?;
        if !inf::valid_hardware_id(&hardware_id) {
            return Err(Error::Invalid(format!("hardware ID: {hardware_id}")));
        }

        let work = journal::work_dir(&base, &key);
        let mut j = Journal::new(instance_id, app, &hardware_id, work.clone());
        j.save(&jpath)?;
        let mut s = Swap {
            instance_id: instance_id.into(),
            journal_path: Some(jpath.clone()),
            journal: Some(j.clone()),
            _lock: lock,
            restored: false,
        };

        // INF and catalog, signed with a key that is deleted right after.
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work)?;
        let stem = inf::package_stem(app, &key);
        let inf_path = work.join(format!("{stem}.inf"));
        std::fs::write(
            &inf_path,
            inf::inf_text(&stem, &hardware_id, app, "01/01/2025"),
        )?;
        let cdf = work.join(format!("{stem}.cdf"));
        std::fs::write(&cdf, inf::cdf_text(&work.to_string_lossy(), &stem))?;
        pki::make_catalog(&cdf)?;
        let cert = {
            let k = pki::TempKey::new(&format!("winusb-swap-{key}"))?;
            let cert = k.self_signed(&format!("CN=winusb-swap {app} (temporary)"))?;
            pki::sign_file(&work.join(format!("{stem}.cat")), &cert)?;
            cert
            // The key is deleted here.
        };

        // Trust the certificate only while the package is staged.
        j.cert_thumbprint = Some(cert.thumbprint()?);
        j.save(&jpath)?;
        s.journal = Some(j.clone());
        cert.trust()?;
        let staged = device::stage(&inf_path);
        let untrusted = pki::untrust(j.cert_thumbprint.as_deref().unwrap_or_default());
        let oem = staged?;
        untrusted?;
        j.cert_thumbprint = None;
        j.oem_inf = Some(oem);
        j.installed = true;
        j.save(&jpath)?;
        s.journal = Some(j);
        device::install_best(instance_id)?;
        Ok(s)
    }

    impl Swap {
        pub fn instance_id(&self) -> &str {
            &self.instance_id
        }

        /// Waits until the device can be opened with WinUSB and returns the path to open.
        pub fn wait_device_path(&self, timeout: Duration) -> Result<String, Error> {
            let t = Instant::now();
            loop {
                if device::service(&self.instance_id)
                    .is_some_and(|s| s.eq_ignore_ascii_case("winusb"))
                    && let Some(p) = device::usb_device_path(&self.instance_id)
                {
                    return Ok(p);
                }
                if t.elapsed() > timeout {
                    return Err(Error::Timeout);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        /// Gives the device back to its usual driver and removes everything this swap added.
        pub fn restore(mut self) -> Result<(), Error> {
            self.restore_inner()
        }

        fn restore_inner(&mut self) -> Result<(), Error> {
            if self.restored {
                return Ok(());
            }
            self.restored = true;
            match &self.journal_path {
                Some(p) => undo(p),
                None => Ok(()),
            }
        }
    }

    impl Drop for Swap {
        fn drop(&mut self) {
            let _ = self.restore_inner();
        }
    }

    /// Undoes what a journal records, then deletes it. The caller holds the device lock.
    fn undo(path: &Path) -> Result<(), Error> {
        let j = match Journal::load(path) {
            Ok(j) => j,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        // Never act on a journal that points anywhere a swap does not write, or that someone other
        // than SYSTEM or an administrator wrote.
        let base = journal::base_dir();
        if !security::owned_by_admins(path)
            || !j.is_sane(&base)
            || path
                .file_stem()
                .is_none_or(|s| s != inf::device_key(&j.instance_id).as_str())
        {
            let _ = std::fs::remove_file(path);
            return Err(Error::Invalid(format!(
                "ignored an unexpected journal: {}",
                path.display()
            )));
        }
        if let Some(t) = &j.cert_thumbprint {
            pki::untrust(t)?;
        }
        if let Some(oem) = &j.oem_inf
            && device::is_our_package(oem)
        {
            // Already gone is fine.
            let _ = device::unstage(oem);
        }
        if j.installed {
            let present = device::is_present(&j.instance_id);
            let _ = device::remove_instance(&j.instance_id);
            if present {
                device::rescan();
            }
        }
        let _ = std::fs::remove_dir_all(&j.work_dir);
        std::fs::remove_file(path)?;
        Ok(())
    }

    /// Undoes swaps left behind by processes that ended without restoring (any app using this crate).
    /// Devices another process is working on right now are skipped. Returns the instance IDs cleaned up.
    pub fn recover() -> Result<Vec<String>, Error> {
        let base = journal::base_dir();
        if !base.exists() {
            return Ok(Vec::new());
        }
        security::secure_dir(&base)?;
        let mut done = Vec::new();
        for (path, j) in journal::list(&base) {
            let Ok(j) = j else { continue };
            let key = inf::device_key(&j.instance_id);
            if path.file_stem().is_none_or(|s| s != key.as_str()) {
                continue;
            }
            let Some(_lock) = DeviceLock::acquire(&key, 0)? else {
                continue;
            };
            if undo(&path).is_ok() {
                done.push(j.instance_id);
            }
        }
        Ok(done)
    }
}
