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
        swap_inner(instance_id, app, None, security::current_user_sid())
    }

    /// Like [`swap`], but the caller states which device it checked: the swap
    /// only proceeds while the instance still has `expected_hardware_id` and
    /// `expected_service` (the empty string for a driverless device). This
    /// closes the gap between checking a device and switching it, during
    /// which a different device could take over a position-based instance ID.
    /// `user_sid` is the user the device interface is opened for.
    pub fn swap_expecting(
        instance_id: &str,
        app: &str,
        expected_hardware_id: &str,
        expected_service: &str,
        user_sid: Option<String>,
    ) -> Result<Swap, Error> {
        swap_inner(
            instance_id,
            app,
            Some((expected_hardware_id, expected_service)),
            user_sid,
        )
    }

    fn swap_inner(
        instance_id: &str,
        app: &str,
        expect: Option<(&str, &str)>,
        user_sid: Option<String>,
    ) -> Result<Swap, Error> {
        if !instance_id.to_ascii_uppercase().starts_with("USB\\") {
            return Err(Error::Invalid(format!("not a USB device: {instance_id}")));
        }
        if !inf::valid_app_name(app) {
            return Err(Error::Invalid(format!("app name: {app}")));
        }
        // Windows' own spelling, so journals and locks agree across callers.
        let instance_id = device::canonical_id(instance_id).ok_or(Error::NotPresent)?;
        let key = inf::device_key(&instance_id);
        let base = journal::base_dir();
        // The lock lives in the protected folder, so secure it first.
        security::secure_dir(&base)?;
        let lock = DeviceLock::acquire(&key, 0)?.ok_or(Error::Busy)?;
        // Leftovers from a crash on this device come first.
        let jpath = journal::journal_path(&base, &key);
        if jpath.exists() {
            match undo(&jpath)? {
                UndoOutcome::Cleaned => {}
                UndoOutcome::FutureVersion => {
                    return Err(Error::Invalid(
                        "a journal from a newer winusb-swap version covers this device".into(),
                    ));
                }
            }
        }
        if !device::is_present(&instance_id) {
            return Err(Error::NotPresent);
        }
        let service_now = device::service(&instance_id).unwrap_or_default();
        if service_now.eq_ignore_ascii_case("winusb") {
            if let Some((_, expected_service)) = expect
                && !expected_service.eq_ignore_ascii_case("winusb")
            {
                return Err(Error::Invalid(
                    "the device changed while the swap was starting".into(),
                ));
            }
            return Ok(Swap {
                instance_id,
                journal_path: None,
                journal: None,
                _lock: lock,
                restored: true,
            });
        }
        let hardware_id = device::hardware_ids(&instance_id)
            .into_iter()
            .next()
            .ok_or_else(|| Error::Invalid("no hardware ID".into()))?;
        if !inf::valid_hardware_id(&hardware_id) {
            return Err(Error::Invalid(format!("hardware ID: {hardware_id}")));
        }
        if let Some((expected_hw, expected_service)) = expect
            && (!hardware_id.eq_ignore_ascii_case(expected_hw)
                || !service_now.eq_ignore_ascii_case(expected_service))
        {
            return Err(Error::Invalid(
                "the device changed while the swap was starting".into(),
            ));
        }

        let work = journal::work_dir(&base, &key);
        let mut j = Journal::new(&instance_id, app, &hardware_id, work.clone());
        j.save(&jpath)?;
        let mut s = Swap {
            instance_id: instance_id.clone(),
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
        let days = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_secs() / 86_400) as i64)
            .unwrap_or_default();
        std::fs::write(
            &inf_path,
            inf::inf_text(
                &stem,
                &hardware_id,
                app,
                &inf::driver_ver_date(days),
                user_sid.as_deref(),
            ),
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

        // Trust the certificate only while the package is staged. Record the
        // staged package before untrusting, so a failure in between still
        // leaves a journal that can remove the package.
        j.cert_thumbprint = Some(cert.thumbprint()?);
        j.save(&jpath)?;
        s.journal = Some(j.clone());
        cert.trust()?;
        let staged = device::stage(&inf_path);
        if let Ok(oem) = &staged {
            j.oem_inf = Some(oem.clone());
            j.installed = true;
            j.save(&jpath)?;
            s.journal = Some(j.clone());
        }
        let untrusted = pki::untrust(j.cert_thumbprint.as_deref().unwrap_or_default());
        let _oem = staged?;
        untrusted?;
        j.cert_thumbprint = None;
        j.save(&jpath)?;
        s.journal = Some(j);

        // The device may have been exchanged while staging (a position-based
        // instance ID passes to whatever is plugged into the port next).
        // Only install on the device the INF was built for.
        let hw_now = device::hardware_ids(&instance_id)
            .into_iter()
            .next()
            .unwrap_or_default();
        let svc_now = device::service(&instance_id).unwrap_or_default();
        if !hw_now.eq_ignore_ascii_case(&hardware_id)
            || !(svc_now.eq_ignore_ascii_case(&service_now)
                || svc_now.eq_ignore_ascii_case("winusb"))
        {
            return Err(Error::Invalid(
                "the device changed while the swap was starting".into(),
            ));
        }
        device::install_best(&instance_id)?;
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
            let result = match &self.journal_path {
                Some(p) => undo(p).map(|_| ()),
                None => Ok(()),
            };
            // Only a successful undo counts as restored; a failed one is
            // retried on drop and by the next recover().
            if result.is_ok() {
                self.restored = true;
            }
            result
        }
    }

    impl Drop for Swap {
        fn drop(&mut self) {
            let _ = self.restore_inner();
        }
    }

    enum UndoOutcome {
        /// The journal's changes were undone (or there was nothing to undo).
        Cleaned,
        /// The journal belongs to a newer version and was left untouched.
        FutureVersion,
    }

    /// Moves a journal that cannot be trusted aside (kept for inspection)
    /// and removes what a swap with this device key may have left behind:
    /// staged packages and the work folder. Certificates are swept by
    /// [`recover`], which knows every journal's thumbprint.
    fn quarantine(path: &Path, key: &str) -> Result<(), Error> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let aside = path.with_extension(format!("bad-{stamp}"));
        std::fs::rename(path, &aside)?;
        security::log(&format!(
            "moved an unreadable journal aside: {}",
            aside.display()
        ));
        sweep_packages_for_key(key)?;
        let work = journal::work_dir(&journal::base_dir(), key);
        if work.exists() {
            std::fs::remove_dir_all(&work)?;
        }
        Ok(())
    }

    /// Removes staged winusb-swap packages for one device key. The caller
    /// holds the device lock (or the package is not in use).
    fn sweep_packages_for_key(key: &str) -> Result<(), Error> {
        for (oem, pkg_key) in device::our_packages() {
            if pkg_key == key {
                device::unstage(&oem)?;
                security::log(&format!("removed leftover driver package {oem}"));
            }
        }
        Ok(())
    }

    /// Undoes what a journal records, then deletes it. The caller holds the device lock.
    ///
    /// Failures keep the journal, so the next attempt can retry; a journal
    /// that cannot be read or trusted is moved aside and its leftovers are
    /// swept by device key instead, so one bad file cannot block a device
    /// forever.
    fn undo(path: &Path) -> Result<UndoOutcome, Error> {
        let key_from_name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let j = match Journal::load(path) {
            Ok(j) => j,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(UndoOutcome::Cleaned);
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                quarantine(path, &key_from_name)?;
                return Ok(UndoOutcome::Cleaned);
            }
            Err(e) => return Err(e.into()),
        };
        if j.is_future_version() {
            return Ok(UndoOutcome::FutureVersion);
        }
        // Never act on a journal that points anywhere a swap does not write, or that someone other
        // than SYSTEM or an administrator wrote.
        let base = journal::base_dir();
        if !security::writable_only_by_admins(path)
            || !j.is_sane(&base)
            || key_from_name != inf::device_key(&j.instance_id)
        {
            quarantine(path, &key_from_name)?;
            return Ok(UndoOutcome::Cleaned);
        }
        if let Some(t) = &j.cert_thumbprint {
            pki::untrust(t)?;
        }
        if let Some(oem) = &j.oem_inf
            && device::is_our_package(oem)
        {
            device::unstage(oem)?;
        }
        if j.installed {
            let present = device::is_present(&j.instance_id);
            match device::remove_instance(&j.instance_id) {
                Ok(()) => {}
                // Already gone is the state we want.
                Err(_) if !device::is_present(&j.instance_id) => {}
                Err(e) => return Err(e.into()),
            }
            if present {
                device::rescan().or_else(|_| {
                    std::thread::sleep(Duration::from_millis(500));
                    device::rescan()
                })?;
            }
        }
        if j.work_dir.exists() {
            std::fs::remove_dir_all(&j.work_dir)?;
        }
        std::fs::remove_file(path)?;
        Ok(UndoOutcome::Cleaned)
    }

    /// Undoes swaps left behind by processes that ended without restoring (any app using this crate).
    /// Devices another process is working on right now are skipped. Returns the instance IDs cleaned up.
    ///
    /// Also removes leftovers whose journal was lost entirely: staged
    /// packages, trusted temporary certificates and signing keys that no
    /// live journal accounts for.
    pub fn recover() -> Result<Vec<String>, Error> {
        let base = journal::base_dir();
        if !base.exists() {
            return Ok(Vec::new());
        }
        security::secure_dir(&base)?;
        let mut done = Vec::new();
        let mut live_thumbprints = std::collections::HashSet::new();
        for (path, j) in journal::list(&base) {
            // Unreadable journals still go through undo(), which moves them
            // aside and sweeps by the key in the file name.
            let key = match &j {
                Ok(j) => {
                    if let Some(t) = &j.cert_thumbprint {
                        live_thumbprints.insert(t.clone());
                    }
                    inf::device_key(&j.instance_id)
                }
                Err(_) => path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            };
            if let Ok(_) = &j
                && path.file_stem().is_none_or(|s| s != key.as_str())
            {
                continue;
            }
            let Some(_lock) = DeviceLock::acquire(&key, 0)? else {
                continue;
            };
            match undo(&path) {
                Ok(UndoOutcome::Cleaned) => {
                    if let Ok(j) = j {
                        done.push(j.instance_id);
                    }
                }
                Ok(UndoOutcome::FutureVersion) => {}
                Err(e) => security::log(&format!("could not undo {}: {e}", path.display())),
            }
        }
        sweep_leftovers(&live_thumbprints);
        Ok(done)
    }

    /// Removes staged packages, trusted certificates and signing keys that
    /// no journal accounts for (their journal was lost, e.g. to a power cut
    /// before it was flushed). Devices in use are skipped via their locks.
    fn sweep_leftovers(live_thumbprints: &std::collections::HashSet<String>) {
        for (oem, key) in device::our_packages() {
            let Ok(Some(_lock)) = DeviceLock::acquire(&key, 0) else {
                continue;
            };
            // A journal may have appeared since the list was read.
            if journal::journal_path(&journal::base_dir(), &key).exists() {
                continue;
            }
            match device::unstage(&oem) {
                Ok(()) => security::log(&format!("removed leftover driver package {oem}")),
                Err(e) => security::log(&format!("could not remove package {oem}: {e}")),
            }
        }
        let removed = pki::sweep_certs(live_thumbprints);
        if removed > 0 {
            security::log(&format!(
                "removed {removed} leftover temporary certificate(s)"
            ));
        }
        for name in pki::list_key_containers() {
            let Some(key) = name.strip_prefix("winusb-swap-") else {
                continue;
            };
            let Ok(Some(_lock)) = DeviceLock::acquire(key, 0) else {
                continue;
            };
            if pki::delete_key_container(&name) {
                security::log(&format!("removed leftover signing key {name}"));
            }
        }
    }
}
