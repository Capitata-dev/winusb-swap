//! What a swap has changed, written before each change so any later run can undo it.
//!
//! One file per device instance under `%ProgramData%\winusb-swap\journal`. The format has a version so
//! different apps (and versions of this crate) can clean up each other's leftovers.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub version: u32,
    /// Device instance ID, e.g. `USB\VID_18D1&PID_4EE1\0123456789ABCDEF`.
    pub instance_id: String,
    /// Name of the app that asked for the swap.
    pub app: String,
    /// Hardware ID the INF matches.
    pub hardware_id: String,
    /// Folder holding the generated INF and catalog.
    pub work_dir: PathBuf,
    /// Thumbprint (SHA-1, hex) of the temporary certificate, while it may be in a trust store.
    #[serde(default)]
    pub cert_thumbprint: Option<String>,
    /// Published name in the driver store (`oemNN.inf`), once staged.
    #[serde(default)]
    pub oem_inf: Option<String>,
    /// True once the device instance may have been switched to WinUSB.
    #[serde(default)]
    pub installed: bool,
}

impl Journal {
    pub fn new(instance_id: &str, app: &str, hardware_id: &str, work_dir: PathBuf) -> Self {
        Journal {
            version: VERSION,
            instance_id: instance_id.to_string(),
            app: app.to_string(),
            hardware_id: hardware_id.to_string(),
            work_dir,
            cert_thumbprint: None,
            oem_inf: None,
            installed: false,
        }
    }

    /// Writes the journal (to a temporary file first, then renames it).
    ///
    /// The temporary file is flushed to disk before the rename and the folder
    /// after it, so a power cut cannot lose a journal that a swap already
    /// acted on (a staged package or a trusted certificate).
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&json)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        if let Some(dir) = path.parent() {
            sync_dir(dir);
        }
        Ok(())
    }

    pub fn load(path: &Path) -> io::Result<Journal> {
        let bytes = std::fs::read(path)?;
        serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// True if this journal was written by a newer version of the crate.
    /// Such a journal is left alone: only the newer version knows how to
    /// undo what it recorded.
    pub fn is_future_version(&self) -> bool {
        self.version > VERSION
    }

    /// Checks that undoing this journal can only touch what a swap creates: a USB device instance,
    /// a published `oemNN.inf`, and the work folder of this device under `base`.
    pub fn is_sane(&self, base: &Path) -> bool {
        let key = crate::inf::device_key(&self.instance_id);
        self.version <= VERSION
            && self.instance_id.to_ascii_uppercase().starts_with("USB\\")
            && crate::inf::valid_app_name(&self.app)
            && self.work_dir == work_dir(base, &key)
            && self.oem_inf.as_deref().is_none_or(valid_oem_name)
            && self
                .cert_thumbprint
                .as_deref()
                .is_none_or(|t| t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit()))
    }
}

/// `oem<digits>.inf`, the only form of published driver package names.
pub fn valid_oem_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower
        .strip_prefix("oem")
        .and_then(|r| r.strip_suffix(".inf"))
        .is_some_and(|d| !d.is_empty() && d.len() <= 6 && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Flushes a folder's directory entry to disk (best effort; the file itself
/// was already synced before the rename).
#[cfg(windows)]
fn sync_dir(dir: &Path) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_WRITE, FILE_SHARE_MODE,
        FlushFileBuffers, OPEN_EXISTING,
    };
    use windows::core::HSTRING;
    unsafe {
        if let Ok(h) = CreateFileW(
            &HSTRING::from(dir.as_os_str()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        ) {
            let _ = FlushFileBuffers(h);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(not(windows))]
fn sync_dir(_dir: &Path) {}

/// `%ProgramData%\winusb-swap`.
pub fn base_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
    PathBuf::from(base).join("winusb-swap")
}

pub fn journal_dir(base: &Path) -> PathBuf {
    base.join("journal")
}

pub fn journal_path(base: &Path, key: &str) -> PathBuf {
    journal_dir(base).join(format!("{key}.json"))
}

pub fn work_dir(base: &Path, key: &str) -> PathBuf {
    base.join("work").join(key)
}

/// All journals left in `base` (unreadable ones are reported as errors).
pub fn list(base: &Path) -> Vec<(PathBuf, io::Result<Journal>)> {
    let Ok(entries) = std::fs::read_dir(journal_dir(base)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .map(|p| {
            let j = Journal::load(&p);
            (p, j)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("winusb-swap-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn save_load_list() {
        let base = temp_base("journal");
        let mut j = Journal::new(
            "USB\\VID_1&PID_2\\S",
            "app",
            "USB\\VID_1&PID_2",
            work_dir(&base, "k"),
        );
        let p = journal_path(&base, "k");
        j.save(&p).unwrap();
        j.oem_inf = Some("oem7.inf".into());
        j.save(&p).unwrap();
        assert_eq!(Journal::load(&p).unwrap(), j);
        let all = list(&base);
        assert_eq!(all.len(), 1);
        assert_eq!(
            all[0].1.as_ref().unwrap().oem_inf.as_deref(),
            Some("oem7.inf")
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn sanity() {
        let base = PathBuf::from("C:\\ProgramData\\winusb-swap");
        let id = "USB\\VID_18D1&PID_4EE1\\SERIAL";
        let key = crate::inf::device_key(id);
        let mut j = Journal::new(id, "MTO", "USB\\VID_18D1&PID_4EE1", work_dir(&base, &key));
        j.oem_inf = Some("oem173.inf".into());
        j.cert_thumbprint = Some("A".repeat(40));
        assert!(j.is_sane(&base));

        let mut bad = j.clone();
        bad.work_dir = PathBuf::from("C:\\Windows");
        assert!(!bad.is_sane(&base));
        let mut bad = j.clone();
        bad.oem_inf = Some("..\\wpdmtp.inf".into());
        assert!(!bad.is_sane(&base));
        let mut bad = j.clone();
        bad.instance_id = "PCI\\VEN_8086".into();
        assert!(!bad.is_sane(&base));
        let mut bad = j;
        bad.cert_thumbprint = Some("zz".into());
        assert!(!bad.is_sane(&base));

        assert!(valid_oem_name("OEM5.INF"));
        assert!(!valid_oem_name("oem.inf"));
        assert!(!valid_oem_name("oem5.inf.bak"));
    }

    #[test]
    fn old_fields_default() {
        let j: Journal = serde_json::from_str(
            r#"{"version":1,"instance_id":"i","app":"a","hardware_id":"h","work_dir":"w"}"#,
        )
        .unwrap();
        assert!(j.oem_inf.is_none() && !j.installed);
    }
}
