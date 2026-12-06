//! The service an app installs once (as administrator), so the app itself never needs to be elevated.
//!
//! - Started on demand by the app; stops after a minute with nothing to do.
//! - Accepts requests only from the programs listed at install time, over a local pipe.
//! - Only swaps USB devices that use the standard MTP driver, Android phones in accessory mode
//!   that have no driver yet, or devices that already use WinUSB.
//! - A swap lasts as long as the app's pipe connection; when it closes, the device is restored.

use crate::Error;
use crate::protocol::{self, Request, Response};
use crate::win::pipe::{SendHandle, read_msg, write_msg};
use crate::win::{device, security};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Security::DACL_SECURITY_INFORMATION;
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Services::*;
use windows::core::{HSTRING, PCWSTR, PWSTR};

/// How long the service stays up with no app connected.
const IDLE: Duration = Duration::from_secs(60);
/// Shortest time between two swaps of the same device.
const MIN_INTERVAL: Duration = Duration::from_secs(3);
/// Only devices on these drivers may be swapped.
const ALLOWED_SERVICES: [&str; 2] = ["WUDFWpdMtp", "WinUSB"];

struct State {
    app: String,
    /// The SERVICE_STATUS_HANDLE, kept as a number so the state can be shared between threads.
    status: AtomicUsize,
    stop: AtomicBool,
    active: AtomicUsize,
    last: Mutex<Instant>,
    recent: Mutex<HashMap<String, Instant>>,
}

static STATE: OnceLock<State> = OnceLock::new();

fn params_key(app: &str) -> String {
    format!(
        "SYSTEM\\CurrentControlSet\\Services\\{}\\Parameters",
        protocol::service_name(app)
    )
}

/// Programs allowed to call the service (set at install time; only administrators can change them).
pub fn allowed_clients(app: &str) -> Vec<PathBuf> {
    let key = HSTRING::from(params_key(app));
    let name = HSTRING::from("AllowedClients");
    let mut size = 0u32;
    unsafe {
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            &name,
            RRF_RT_REG_MULTI_SZ,
            None,
            None,
            Some(&mut size),
        )
        .is_err()
        {
            return Vec::new();
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            &name,
            RRF_RT_REG_MULTI_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .is_err()
        {
            return Vec::new();
        }
        buf.split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(|s| PathBuf::from(String::from_utf16_lossy(s)))
            .collect()
    }
}

fn set_allowed_clients(app: &str, clients: &[PathBuf]) -> Result<(), Error> {
    let mut data: Vec<u16> = Vec::new();
    for c in clients {
        data.extend(c.as_os_str().to_string_lossy().encode_utf16());
        data.push(0);
    }
    data.push(0);
    let bytes: Vec<u8> = data.iter().flat_map(|w| w.to_le_bytes()).collect();
    unsafe {
        let mut hk = HKEY::default();
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(params_key(app)),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hk,
            None,
        )
        .ok()?;
        let r = RegSetValueExW(
            hk,
            &HSTRING::from("AllowedClients"),
            None,
            REG_MULTI_SZ,
            Some(&bytes),
        );
        let _ = RegCloseKey(hk);
        r.ok()?;
    }
    Ok(())
}

struct Sc(SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

/// Registers the service (run as administrator, e.g. from the app's installer).
/// `exe` is the program that contains [`run_as_service`] (it is started as `"<exe>" run --app <app>`).
pub fn install(app: &str, exe: &Path, allowed: &[PathBuf]) -> Result<(), Error> {
    if !crate::inf::valid_app_name(app) {
        return Err(Error::Invalid(format!("app name: {app}")));
    }
    let name = HSTRING::from(protocol::service_name(app));
    let bin = HSTRING::from(format!("\"{}\" run --app {app}", exe.display()));
    let display = HSTRING::from(format!("winusb-swap ({app})"));
    unsafe {
        let scm = Sc(OpenSCManagerW(
            PCWSTR::null(),
            PCWSTR::null(),
            SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE,
        )?);
        let svc = Sc(CreateServiceW(
            scm.0,
            &name,
            &display,
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_DEMAND_START,
            SERVICE_ERROR_NORMAL,
            &bin,
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )?);
        let mut desc: Vec<u16> = format!(
            "Puts WinUSB on one USB device for a moment when {app} asks, then restores its driver. Starts only when needed."
        )
        .encode_utf16()
        .chain(Some(0))
        .collect();
        let d = SERVICE_DESCRIPTIONW {
            lpDescription: PWSTR(desc.as_mut_ptr()),
        };
        let _ = ChangeServiceConfig2W(
            svc.0,
            SERVICE_CONFIG_DESCRIPTION,
            Some((&d as *const SERVICE_DESCRIPTIONW).cast()),
        );
        let sd = security::Sd::from_sddl(security::SERVICE_SDDL)?;
        SetServiceObjectSecurity(svc.0, DACL_SECURITY_INFORMATION, sd.raw())?;
    }
    set_allowed_clients(app, allowed)?;
    security::secure_dir(&crate::journal::base_dir())?;
    Ok(())
}

/// Stops and removes the service, then undoes any swap left behind.
pub fn uninstall(app: &str) -> Result<(), Error> {
    let name = HSTRING::from(protocol::service_name(app));
    unsafe {
        let scm = Sc(OpenSCManagerW(
            PCWSTR::null(),
            PCWSTR::null(),
            SC_MANAGER_CONNECT,
        )?);
        let svc = Sc(OpenServiceW(
            scm.0,
            &name,
            SERVICE_STOP | SERVICE_QUERY_STATUS | 0x0001_0000, /* DELETE */
        )?);
        let mut st = SERVICE_STATUS::default();
        let _ = ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st);
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(15) {
            if let Ok(s) = query(svc.0)
                && s.dwCurrentState == SERVICE_STOPPED
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        DeleteService(svc.0)?;
    }
    let _ = crate::recover();
    Ok(())
}

pub(crate) fn query(svc: SC_HANDLE) -> windows::core::Result<SERVICE_STATUS_PROCESS> {
    let mut s = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0u32;
    unsafe {
        let buf = std::slice::from_raw_parts_mut(
            (&mut s as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
            size_of::<SERVICE_STATUS_PROCESS>(),
        );
        QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(buf), &mut needed)?;
    }
    Ok(s)
}

/// Entry point when Windows starts the service (`"<exe>" run --app <app>`). Blocks until it stops.
pub fn run_as_service(app: &str) -> Result<(), Error> {
    if !crate::inf::valid_app_name(app) {
        return Err(Error::Invalid(format!("app name: {app}")));
    }
    let _ = STATE.set(State {
        app: app.to_string(),
        status: AtomicUsize::new(0),
        stop: AtomicBool::new(false),
        active: AtomicUsize::new(0),
        last: Mutex::new(Instant::now()),
        recent: Mutex::new(HashMap::new()),
    });
    let mut name: Vec<u16> = protocol::service_name(app)
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr())? };
    Ok(())
}

fn set_state(st: &State, state: SERVICE_STATUS_CURRENT_STATE) {
    let s = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_RUNNING || state == SERVICE_STOPPED {
            0
        } else {
            5000
        },
    };
    let h = SERVICE_STATUS_HANDLE(st.status.load(Ordering::SeqCst) as *mut core::ffi::c_void);
    unsafe {
        let _ = SetServiceStatus(h, &s);
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let Some(st) = STATE.get() else { return };
    let name = HSTRING::from(protocol::service_name(&st.app));
    let Ok(h) = (unsafe { RegisterServiceCtrlHandlerExW(&name, Some(control), None) }) else {
        return;
    };
    st.status.store(h.0 as usize, Ordering::SeqCst);
    set_state(st, SERVICE_START_PENDING);
    let _ = crate::recover();
    set_state(st, SERVICE_RUNNING);
    serve(st);
    set_state(st, SERVICE_STOP_PENDING);
    let _ = crate::recover();
    set_state(st, SERVICE_STOPPED);
}

unsafe extern "system" fn control(
    code: u32,
    _ty: u32,
    _data: *mut core::ffi::c_void,
    _ctx: *mut core::ffi::c_void,
) -> u32 {
    let Some(st) = STATE.get() else { return 0 };
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            set_state(st, SERVICE_STOP_PENDING);
            request_stop(st);
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

/// Stops the accept loop (a dummy connection wakes up the blocking `ConnectNamedPipe`).
fn request_stop(st: &State) {
    st.stop.store(true, Ordering::SeqCst);
    let pipe = HSTRING::from(protocol::pipe_name(&st.app));
    unsafe {
        if let Ok(h) = windows::Win32::Storage::FileSystem::CreateFileW(
            &pipe,
            0,
            windows::Win32::Storage::FileSystem::FILE_SHARE_MODE(0),
            None,
            windows::Win32::Storage::FileSystem::OPEN_EXISTING,
            windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        ) {
            let _ = CloseHandle(h);
        }
    }
}

fn serve(st: &'static State) {
    // Stop after a while with no app connected.
    std::thread::spawn(move || {
        while !st.stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(1));
            if st.active.load(Ordering::SeqCst) == 0 && st.last.lock().unwrap().elapsed() > IDLE {
                request_stop(st);
            }
        }
    });
    let Ok(sd) = security::Sd::from_sddl(security::PIPE_SDDL) else {
        return;
    };
    let sa = sd.attributes();
    let name = HSTRING::from(protocol::pipe_name(&st.app));
    let mut first = true;
    while !st.stop.load(Ordering::SeqCst) {
        // The first instance must be ours: if another program already owns the name, give up.
        let open = if first {
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            PIPE_ACCESS_DUPLEX
        };
        let h = unsafe {
            CreateNamedPipeW(
                &name,
                open,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                Some(&sa),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            if first {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        first = false;
        let connected = unsafe { ConnectNamedPipe(h, None) };
        let ok = connected.is_ok()
            || connected
                .as_ref()
                .is_err_and(|e| e.code() == ERROR_PIPE_CONNECTED.to_hresult());
        if !ok || st.stop.load(Ordering::SeqCst) {
            unsafe {
                let _ = CloseHandle(h);
            }
            continue;
        }
        st.active.fetch_add(1, Ordering::SeqCst);
        let sh = SendHandle(h);
        std::thread::spawn(move || {
            let sh = sh;
            handle_client(st, sh.0);
            // Close without DisconnectNamedPipe: the app can still read our last answer, and a
            // client that never reads cannot hold this thread (as waiting in FlushFileBuffers would).
            unsafe {
                let _ = CloseHandle(sh.0);
            }
            *st.last.lock().unwrap() = Instant::now();
            st.active.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

fn handle_client(st: &State, h: HANDLE) {
    // Who is calling?
    let mut pid = 0u32;
    let caller = unsafe { GetNamedPipeClientProcessId(h, &mut pid) }
        .ok()
        .and_then(|_| security::process_image(pid));
    let allowed = allowed_clients(&st.app);
    let Some(caller) = caller.filter(|c| allowed.iter().any(|a| security::same_path(a, c))) else {
        write_msg(h, &Response::error("this program may not use the service"));
        return;
    };
    let mut buf = Vec::new();
    let Some(Request::Swap {
        version,
        instance_id,
    }) = read_msg::<Request>(h, &mut buf)
    else {
        write_msg(h, &Response::error("expected a swap request"));
        return;
    };
    if version != protocol::VERSION {
        write_msg(
            h,
            &Response::error(format!("protocol version {version} is not supported")),
        );
        return;
    }
    // Only Android-style MTP devices, phones in accessory mode that have no driver yet,
    // or devices already on WinUSB.
    if !instance_id.to_ascii_uppercase().starts_with("USB\\") || !device::is_present(&instance_id) {
        write_msg(h, &Response::error("not a connected USB device"));
        return;
    }
    let svc = device::service(&instance_id).unwrap_or_default();
    let driverless_accessory = svc.is_empty() && crate::inf::is_android_accessory(&instance_id);
    if !driverless_accessory
        && !ALLOWED_SERVICES
            .iter()
            .any(|s| s.eq_ignore_ascii_case(&svc))
    {
        write_msg(
            h,
            &Response::error(format!(
                "only MTP devices and phones in accessory mode can be switched (this one uses {svc:?})"
            )),
        );
        return;
    }
    {
        let mut recent = st.recent.lock().unwrap();
        let key = instance_id.to_ascii_lowercase();
        if recent.get(&key).is_some_and(|t| t.elapsed() < MIN_INTERVAL) {
            write_msg(h, &Response::error("too soon; try again in a few seconds"));
            return;
        }
        recent.insert(key, Instant::now());
    }
    let swap = match crate::swap(&instance_id, &st.app) {
        Ok(s) => s,
        Err(Error::Busy) => {
            write_msg(h, &Response::busy());
            return;
        }
        Err(e) => {
            write_msg(h, &Response::error(e.to_string()));
            return;
        }
    };
    match swap.wait_device_path(Duration::from_secs(10)) {
        Ok(p) => {
            if !write_msg(h, &Response::ok(Some(p))) {
                return; // dropping `swap` restores
            }
        }
        Err(e) => {
            write_msg(h, &Response::error(e.to_string()));
            return;
        }
    }
    let _ = caller;
    // Hold the swap until the app says so or goes away.
    if let Some(Request::Restore) = read_msg::<Request>(h, &mut buf) {
        let r = swap.restore();
        write_msg(
            h,
            &match r {
                Ok(()) => Response::ok(None),
                Err(e) => Response::error(e.to_string()),
            },
        );
    }
}
