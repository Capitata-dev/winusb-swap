//! Device instances: their driver, staging and removing driver packages, installing and removing instances.

use std::path::Path;
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_HardwareIds, DEVPKEY_Device_Service, DEVPROPTYPE,
};
use windows::Win32::Devices::Usb::GUID_DEVINTERFACE_USB_DEVICE;
use windows::Win32::Foundation::{DEVPROPKEY, HWND};
use windows::core::{HSTRING, PCWSTR};

fn locate(instance_id: &str, phantom: bool) -> Option<u32> {
    let id = HSTRING::from(instance_id);
    let mut dn = 0u32;
    let flags = if phantom {
        CM_LOCATE_DEVNODE_PHANTOM
    } else {
        CM_LOCATE_DEVNODE_NORMAL
    };
    let r = unsafe { CM_Locate_DevNodeW(&mut dn, &id, flags) };
    (r == CR_SUCCESS).then_some(dn)
}

/// True if the instance is connected now.
pub fn is_present(instance_id: &str) -> bool {
    locate(instance_id, false).is_some()
}

fn string_list(dn: u32, key: &DEVPROPKEY) -> Vec<String> {
    let mut ty = DEVPROPTYPE::default();
    let mut size = 0u32;
    unsafe {
        let _ = CM_Get_DevNode_PropertyW(dn, key, &mut ty, None, &mut size, 0);
    }
    if size == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u8; size as usize];
    let r =
        unsafe { CM_Get_DevNode_PropertyW(dn, key, &mut ty, Some(buf.as_mut_ptr()), &mut size, 0) };
    if r != CR_SUCCESS {
        return Vec::new();
    }
    let words: Vec<u16> = buf
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    words
        .split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// Function driver service of the instance (e.g. `WinUSB`, `WUDFWpdMtp`), if any.
pub fn service(instance_id: &str) -> Option<String> {
    let dn = locate(instance_id, true)?;
    string_list(dn, &DEVPKEY_Device_Service).into_iter().next()
}

/// Hardware IDs of the instance, most specific first.
pub fn hardware_ids(instance_id: &str) -> Vec<String> {
    locate(instance_id, true)
        .map(|dn| string_list(dn, &DEVPKEY_Device_HardwareIds))
        .unwrap_or_default()
}

/// Copies the INF (and its catalog) into the driver store. Returns the published name (`oemNN.inf`).
pub fn stage(inf: &Path) -> windows::core::Result<String> {
    let src = HSTRING::from(inf.as_os_str());
    let mut name = [0u16; 260];
    let mut needed = 0u32;
    unsafe {
        SetupCopyOEMInfW(
            &src,
            PCWSTR::null(),
            SPOST_PATH,
            SP_COPY_STYLE(0),
            Some(&mut name),
            Some(&mut needed),
            None,
        )?;
    }
    let full = String::from_utf16_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(0)]);
    Ok(full.rsplit('\\').next().unwrap_or(&full).to_string())
}

/// Removes a published package from the driver store, even if a device still uses it.
pub fn unstage(oem_inf: &str) -> windows::core::Result<()> {
    let n = HSTRING::from(oem_inf);
    unsafe { SetupUninstallOEMInfW(&n, SUOI_FORCEDELETE, None).ok() }
}

struct DevInfo {
    set: HDEVINFO,
    data: SP_DEVINFO_DATA,
}

impl DevInfo {
    fn open(instance_id: &str) -> windows::core::Result<DevInfo> {
        unsafe {
            let set = SetupDiCreateDeviceInfoList(None, None)?;
            let mut data = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            let id = HSTRING::from(instance_id);
            if let Err(e) = SetupDiOpenDeviceInfoW(set, &id, None, 0, Some(&mut data)) {
                let _ = SetupDiDestroyDeviceInfoList(set);
                return Err(e);
            }
            Ok(DevInfo { set, data })
        }
    }
}

impl Drop for DevInfo {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.set);
        }
    }
}

/// Installs the best driver from the driver store on this one instance (the staged package ranks first
/// because it matches the hardware ID).
pub fn install_best(instance_id: &str) -> windows::core::Result<()> {
    let d = DevInfo::open(instance_id)?;
    unsafe { DiInstallDevice(None, d.set, &d.data, None, DIIDFLAG_NOFINISHINSTALLUI, None) }
}

/// Removes the instance (connected or not). When it shows up again, Windows picks its driver afresh.
pub fn remove_instance(instance_id: &str) -> windows::core::Result<()> {
    let d = DevInfo::open(instance_id)?;
    unsafe { DiUninstallDevice(HWND::default(), d.set, &d.data, 0, None) }
}

/// Asks Windows to look for devices again (installs drivers for connected devices that have none).
pub fn rescan() {
    let mut root = 0u32;
    unsafe {
        if CM_Locate_DevNodeW(&mut root, PCWSTR::null(), CM_LOCATE_DEVNODE_NORMAL) == CR_SUCCESS {
            let _ = CM_Reenumerate_DevNode(root, CM_REENUMERATE_SYNCHRONOUS);
        }
    }
}

/// Path to open the instance with WinUSB (`GUID_DEVINTERFACE_USB_DEVICE`, registered by the USB hub).
/// Works whichever app installed WinUSB on the device.
pub fn usb_device_path(instance_id: &str) -> Option<String> {
    let id = HSTRING::from(instance_id);
    let mut len = 0u32;
    unsafe {
        if CM_Get_Device_Interface_List_SizeW(
            &mut len,
            &GUID_DEVINTERFACE_USB_DEVICE,
            &id,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        ) != CR_SUCCESS
            || len <= 1
        {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        if CM_Get_Device_Interface_ListW(
            &GUID_DEVINTERFACE_USB_DEVICE,
            &id,
            &mut buf,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        ) != CR_SUCCESS
        {
            return None;
        }
        buf.split(|&c| c == 0)
            .find(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
    }
}
