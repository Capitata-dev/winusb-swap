//! The service an app installs once (as administrator), so the app itself never needs to be elevated.
//!
//! - Started on demand by the app; stops after a minute with nothing to do.
//! - Accepts requests only from the programs listed at install time, over a local pipe.
//! - Only swaps USB devices that use the standard MTP driver, Android phones in accessory mode
//!   that have no driver yet, or devices that already use WinUSB.
//! - A swap lasts as long as the app's pipe connection; when it closes, the device is restored.

use crate::Error;
use crate::protocol::{self, Request, Response};
use crate::win::pipe::{PipeHandle, read_msg_deadline, write_msg};
use crate::win::{device, pki, security};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Security::DACL_SECURITY_INFORMATION;
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::EventLog::{
    EVENTLOG_ERROR_TYPE, EVENTLOG_INFORMATION_TYPE, EVENTLOG_WARNING_TYPE, REPORT_EVENT_TYPE,
    RegisterEventSourceW, ReportEventW,
};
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
/// Most app connections at once.
const MAX_CLIENTS: usize = 8;
/// How long a new connection may take to send its swap request.
const FIRST_MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest a swap is held for one connection.
const HOLD_TIMEOUT: Duration = Duration::from_secs(24 * 3600);
/// How long to keep trying to claim the pipe name at startup.
const PIPE_CLAIM_TIMEOUT: Duration = Duration::from_secs(30);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned lock means some thread panicked while holding it; the data
    // (timestamps) is still usable, and refusing every later client is worse.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reports one line to the Windows event log (best effort) and to stderr.
fn log_event(app: &str, kind: REPORT_EVENT_TYPE, msg: &str) {
    security::log(msg);
    unsafe {
        if let Ok(h) =
            RegisterEventSourceW(PCWSTR::null(), &HSTRING::from(protocol::service_name(app)))
        {
            let text = HSTRING::from(msg);
            let strings = [PCWSTR(text.as_ptr())];
            let _ = ReportEventW(h, kind, 0, 1, None, 0, Some(&strings), None);
            let _ = windows::Win32::System::EventLog::DeregisterEventSource(h);
        }
    }
}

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
    read_multi_sz(app, "AllowedClients")
        .into_iter()
        .map(PathBuf::from)
        .collect()
}

/// Signer subjects recorded at install time, by program path. A program
/// with a recorded subject must still carry a trusted signature by that
/// signer; a program recorded with an empty subject was unsigned at install
/// time and is matched by path only.
pub fn allowed_signers(app: &str) -> Vec<(PathBuf, String)> {
    read_multi_sz(app, "AllowedSigners")
        .into_iter()
        .filter_map(|e| {
            let (path, subject) = e.split_once('\t')?;
            Some((PathBuf::from(path), subject.to_string()))
        })
        .collect()
}

fn read_multi_sz(app: &str, value: &str) -> Vec<String> {
    let key = HSTRING::from(params_key(app));
    let name = HSTRING::from(value);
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
            .map(String::from_utf16_lossy)
            .collect()
    }
}

fn set_multi_sz(app: &str, value: &str, entries: &[String]) -> Result<(), Error> {
    let mut data: Vec<u16> = Vec::new();
    for c in entries {
        data.extend(c.encode_utf16());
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
        let r = RegSetValueExW(hk, &HSTRING::from(value), None, REG_MULTI_SZ, Some(&bytes));
        let _ = RegCloseKey(hk);
        r.ok()?;
    }
    Ok(())
}

fn set_allowed_clients(app: &str, clients: &[PathBuf]) -> Result<(), Error> {
    let entries: Vec<String> = clients
        .iter()
        .map(|c| c.to_string_lossy().into_owned())
        .collect();
    set_multi_sz(app, "AllowedClients", &entries)?;
    // Record each program's signer while an administrator is present to
    // vouch for the files. Unsigned programs get an empty subject.
    let signers: Vec<String> = clients
        .iter()
        .map(|c| {
            let subject = if pki::verify_signature(c) {
                pki::signer_subject(c).unwrap_or_default()
            } else {
                String::new()
            };
            format!("{}\t{}", c.to_string_lossy(), subject)
        })
        .collect();
    set_multi_sz(app, "AllowedSigners", &signers)
}

struct Sc(SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

/// Checks a program the service will trust: it must exist, and neither it
/// nor any folder above it may be writable by standard users (otherwise the
/// file could be replaced and the service would run or obey it as SYSTEM).
/// Returns the canonical path.
fn checked_program(path: &Path) -> Result<PathBuf, Error> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|_| Error::Invalid(format!("program not found: {}", path.display())))?;
    if !canonical.is_file() {
        return Err(Error::Invalid(format!(
            "not a program file: {}",
            canonical.display()
        )));
    }
    if security::replaceable_by_standard_users(&canonical) {
        return Err(Error::Invalid(format!(
            "{} can be replaced by standard users; install it where only administrators can write (for example under Program Files)",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Registers the service (run as administrator, e.g. from the app's installer).
/// `exe` is the program that contains [`run_as_service`] (it is started as `"<exe>" run --app <app>`).
///
/// The service program and every allowed program must live where standard
/// users cannot replace them; install refuses otherwise.
pub fn install(app: &str, exe: &Path, allowed: &[PathBuf]) -> Result<(), Error> {
    if !crate::inf::valid_app_name(app) {
        return Err(Error::Invalid(format!("app name: {app}")));
    }
    if allowed.is_empty() {
        return Err(Error::Invalid("no allowed programs given".into()));
    }
    let exe = checked_program(exe)?;
    let allowed: Vec<PathBuf> = allowed
        .iter()
        .map(|p| checked_program(p))
        .collect::<Result<_, _>>()?;
    let name = HSTRING::from(protocol::service_name(app));
    let bin = HSTRING::from(format!("\"{}\" run --app {app}", exe.display()));
    let display = HSTRING::from(format!("winusb-swap ({app})"));
    unsafe {
        let scm = Sc(OpenSCManagerW(
            PCWSTR::null(),
            PCWSTR::null(),
            SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE,
        )?);
        // Service names are case-insensitive: an existing service whose name
        // differs only by case belongs to another spelling of the app name.
        if let Ok(existing) = OpenServiceW(scm.0, &name, SERVICE_ALL_ACCESS) {
            let existing = Sc(existing);
            if let Some(installed_app) = service_app_name(existing.0)
                && installed_app != app
            {
                return Err(Error::Invalid(format!(
                    "a service for app {installed_app:?} already exists; app names that differ only by case collide"
                )));
            }
            ChangeServiceConfigW(
                existing.0,
                ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                SERVICE_START_TYPE(SERVICE_NO_CHANGE),
                SERVICE_ERROR(SERVICE_NO_CHANGE),
                &bin,
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
                &display,
            )?;
            finish_install(app, &allowed, existing.0)?;
            return Ok(());
        }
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
        finish_install(app, &allowed, svc.0)?;
    }
    Ok(())
}

/// The `--app` value a service was registered with, if readable.
fn service_app_name(svc: SC_HANDLE) -> Option<String> {
    unsafe {
        let mut needed = 0u32;
        let _ = QueryServiceConfigW(svc, None, 0, &mut needed);
        if needed == 0 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        QueryServiceConfigW(svc, Some(buf.as_mut_ptr().cast()), needed, &mut needed).ok()?;
        let config = &*(buf.as_ptr() as *const QUERY_SERVICE_CONFIGW);
        let bin = config.lpBinaryPathName.to_string().ok()?;
        bin.rsplit(" --app ").next().map(|s| s.trim().to_string())
    }
}

fn finish_install(app: &str, allowed: &[PathBuf], svc: SC_HANDLE) -> Result<(), Error> {
    unsafe {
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
            svc,
            SERVICE_CONFIG_DESCRIPTION,
            Some((&d as *const SERVICE_DESCRIPTIONW).cast()),
        );
        let sd = security::Sd::from_sddl(security::SERVICE_SDDL)?;
        SetServiceObjectSecurity(svc, DACL_SECURITY_INFORMATION, sd.raw())?;
    }
    set_allowed_clients(app, allowed)?;
    register_event_source(app);
    security::secure_dir(&crate::journal::base_dir())?;
    Ok(())
}

fn event_source_key(app: &str) -> String {
    format!(
        r"SYSTEM\CurrentControlSet\Services\EventLog\Application\{}",
        protocol::service_name(app)
    )
}

/// The message file for the event log. The service reports each event as one
/// string under event ID 1; this file, part of .NET Framework 4 that ships with
/// Windows 10 and 11, maps every event ID to "%1", so Event Viewer shows the
/// string as it is. (winusb-swap.exe has no message table of its own.)
const EVENT_MESSAGE_FILE: &str =
    r"%SystemRoot%\Microsoft.NET\Framework\v4.0.30319\EventLogMessages.dll";

/// Lets the service write to the Application event log under its own name.
fn register_event_source(app: &str) {
    unsafe {
        let mut hk = HKEY::default();
        if RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(event_source_key(app)),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hk,
            None,
        )
        .is_err()
        {
            return;
        }
        let file: Vec<u16> = EVENT_MESSAGE_FILE.encode_utf16().chain(Some(0)).collect();
        let bytes: Vec<u8> = file.iter().flat_map(|w| w.to_le_bytes()).collect();
        let _ = RegSetValueExW(
            hk,
            &HSTRING::from("EventMessageFile"),
            None,
            REG_EXPAND_SZ,
            Some(&bytes),
        );
        let types: u32 = 7; // error | warning | information
        let _ = RegSetValueExW(
            hk,
            &HSTRING::from("TypesSupported"),
            None,
            REG_DWORD,
            Some(&types.to_le_bytes()),
        );
        let _ = RegCloseKey(hk);
    }
}

/// Stops and removes the service, then undoes any swap left behind.
/// The cleanup runs even if removing the service fails.
pub fn uninstall(app: &str) -> Result<(), Error> {
    let name = HSTRING::from(protocol::service_name(app));
    let removed = unsafe {
        (|| -> Result<(), Error> {
            let scm = Sc(OpenSCManagerW(
                PCWSTR::null(),
                PCWSTR::null(),
                SC_MANAGER_CONNECT,
            )?);
            let svc = match OpenServiceW(
                scm.0,
                &name,
                SERVICE_STOP | SERVICE_QUERY_STATUS | 0x0001_0000, /* DELETE */
            ) {
                Ok(s) => Sc(s),
                Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                    return Ok(()); // Already gone; still clean up below.
                }
                Err(e) => return Err(e.into()),
            };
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
            Ok(())
        })()
    };
    let _ = crate::recover();
    if removed.is_ok() {
        unsafe {
            let _ = RegDeleteKeyW(HKEY_LOCAL_MACHINE, &HSTRING::from(event_source_key(app)));
        }
    }
    removed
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
    // Report RUNNING before the cleanup: recover() can take a while
    // (driver rescans), and swaps undo their own leftovers under the
    // device lock, so serving during the cleanup is safe.
    set_state(st, SERVICE_RUNNING);
    if let Ok(cleaned) = crate::recover()
        && !cleaned.is_empty()
    {
        log_event(
            &st.app,
            EVENTLOG_INFORMATION_TYPE,
            &format!("restored leftover swaps: {}", cleaned.join(", ")),
        );
    }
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
            if st.active.load(Ordering::SeqCst) == 0 && lock(&st.last).elapsed() > IDLE {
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
    let claim_deadline = Instant::now() + PIPE_CLAIM_TIMEOUT;
    while !st.stop.load(Ordering::SeqCst) {
        // The first instance must be ours: if another program already owns
        // the name, keep trying for a while (it may let go) instead of
        // giving up at once.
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
            if first && Instant::now() >= claim_deadline {
                log_event(
                    &st.app,
                    EVENTLOG_ERROR_TYPE,
                    "another program holds the pipe name; the service cannot start",
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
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
        if st.active.load(Ordering::SeqCst) >= MAX_CLIENTS {
            write_msg(h, &Response::error("too many connections"));
            unsafe {
                let _ = CloseHandle(h);
            }
            continue;
        }
        st.active.fetch_add(1, Ordering::SeqCst);
        let pipe = PipeHandle(h);
        std::thread::spawn(move || {
            handle_client(st, pipe.0);
            // Dropping `pipe` closes it without DisconnectNamedPipe: the app
            // can still read our last answer, and a client that never reads
            // cannot hold this thread (as waiting in FlushFileBuffers would).
            drop(pipe);
            *lock(&st.last) = Instant::now();
            st.active.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// Who is calling, verified as far as a local pipe allows.
///
/// The process handle is opened right after the PID is read and kept for
/// the whole connection: while it is open the PID cannot be reused, so the
/// image and user read from it belong to the process that connected. The
/// path is compared by final path, and a program whose signer was recorded
/// at install time must still carry that signer's trusted signature. (A
/// process of the same user could still inject into the allowed program;
/// that is beyond what path checks can prevent.)
fn authenticate(st: &State, h: HANDLE) -> Option<(security::ProcessHandle, PathBuf)> {
    let mut pid = 0u32;
    unsafe { GetNamedPipeClientProcessId(h, &mut pid) }.ok()?;
    let process = security::ProcessHandle::open(pid)?;
    let image = process.image_path()?;
    // The connection must still belong to the process we opened.
    let mut pid_again = 0u32;
    unsafe { GetNamedPipeClientProcessId(h, &mut pid_again) }.ok()?;
    if pid_again != pid {
        return None;
    }
    let allowed = allowed_clients(&st.app);
    if !allowed.iter().any(|a| security::same_path(a, &image)) {
        return None;
    }
    if let Some((_, subject)) = allowed_signers(&st.app)
        .into_iter()
        .find(|(a, _)| security::same_path(a, &image))
        && !subject.is_empty()
        && !(pki::verify_signature(&image)
            && pki::signer_subject(&image).as_deref() == Some(subject.as_str()))
    {
        log_event(
            &st.app,
            EVENTLOG_WARNING_TYPE,
            &format!(
                "refused {}: signer does not match the recorded signer",
                image.display()
            ),
        );
        return None;
    }
    Some((process, image))
}

fn handle_client(st: &State, h: HANDLE) {
    let Some((process, caller)) = authenticate(st, h) else {
        log_event(
            &st.app,
            EVENTLOG_WARNING_TYPE,
            "refused a program that may not use the service",
        );
        write_msg(h, &Response::error("this program may not use the service"));
        return;
    };
    let mut buf = Vec::new();
    let Some(Request::Swap {
        version,
        instance_id,
    }) = read_msg_deadline::<Request>(h, &mut buf, FIRST_MESSAGE_TIMEOUT)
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
    let hardware_id = device::hardware_ids(&instance_id)
        .into_iter()
        .next()
        .unwrap_or_default();
    {
        let mut recent = lock(&st.recent);
        recent.retain(|_, t| t.elapsed() < Duration::from_secs(3600));
        let key = instance_id.to_ascii_lowercase();
        if recent.get(&key).is_some_and(|t| t.elapsed() < MIN_INTERVAL) {
            write_msg(h, &Response::error("too soon; try again in a few seconds"));
            return;
        }
        recent.insert(key, Instant::now());
    }
    // The swap re-checks the hardware ID and driver under the device lock,
    // so a different device cannot slip in between this check and the switch.
    let swap = match crate::swap_expecting(
        &instance_id,
        &st.app,
        &hardware_id,
        &svc,
        process.user_sid(),
    ) {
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
    // Hold the swap until the app says so or goes away (bounded, so a
    // connection that never speaks again cannot hold a device forever).
    if let Some(Request::Restore) = read_msg_deadline::<Request>(h, &mut buf, HOLD_TIMEOUT) {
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
