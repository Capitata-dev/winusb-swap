//! The app side: ask the app's winusb-swap service for a swap. No administrator rights needed.

use crate::Error;
use crate::protocol::{self, Request, Response};
use crate::win::pipe::{read_msg_deadline, write_msg};
use crate::win::security;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows::Win32::System::Services::*;
use windows::core::{HSTRING, PCWSTR};

/// How long to wait for the service's answers.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);

/// A device on WinUSB for as long as this value lives (or until [`RemoteSwap::restore`]).
pub struct RemoteSwap {
    pipe: HANDLE,
    path: String,
    buf: Vec<u8>,
}

unsafe impl Send for RemoteSwap {}

impl RemoteSwap {
    /// Path to open the device with WinUSB.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Gives the device back to its usual driver now.
    pub fn restore(mut self) -> Result<(), Error> {
        if !write_msg(self.pipe, &Request::Restore) {
            return Err(Error::Service("the service went away".into()));
        }
        match read_msg_deadline::<Response>(self.pipe, &mut self.buf, ANSWER_TIMEOUT) {
            Some(r) if r.ok => Ok(()),
            Some(r) => Err(Error::Service(r.error.unwrap_or_default())),
            None => Err(Error::Service("no answer from the service".into())),
        }
    }
}

impl Drop for RemoteSwap {
    fn drop(&mut self) {
        // Closing the pipe makes the service restore the device.
        unsafe {
            let _ = CloseHandle(self.pipe);
        }
    }
}

/// True if the app's service is installed.
pub fn service_installed(app: &str) -> bool {
    unsafe {
        let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return false;
        };
        let svc = OpenServiceW(
            scm,
            &HSTRING::from(protocol::service_name(app)),
            SERVICE_QUERY_STATUS,
        );
        if let Ok(s) = &svc {
            let _ = CloseServiceHandle(*s);
        }
        let _ = CloseServiceHandle(scm);
        svc.is_ok()
    }
}

/// Starts the service if needed and returns its process ID.
fn ensure_started(app: &str) -> Result<u32, Error> {
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)?;
        let svc = OpenServiceW(
            scm,
            &HSTRING::from(protocol::service_name(app)),
            SERVICE_START | SERVICE_QUERY_STATUS,
        );
        let _ = CloseServiceHandle(scm);
        let svc =
            svc.map_err(|_| Error::Service(format!("the service for {app} is not installed")))?;
        let result = (|| {
            let t = Instant::now();
            let mut started = false;
            loop {
                let s = crate::service::query(svc)?;
                if s.dwCurrentState == SERVICE_RUNNING && s.dwProcessId != 0 {
                    return Ok(s.dwProcessId);
                }
                if s.dwCurrentState == SERVICE_STOPPED && !started {
                    if let Err(e) = StartServiceW(svc, None)
                        && e.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult()
                    {
                        return Err(e.into());
                    }
                    started = true;
                }
                if t.elapsed() > Duration::from_secs(15) {
                    return Err(Error::Timeout);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })();
        let _ = CloseServiceHandle(svc);
        result
    }
}

/// Asks the app's service to put WinUSB on `instance_id`.
pub fn swap_via_service(app: &str, instance_id: &str) -> Result<RemoteSwap, Error> {
    ensure_started(app)?;
    let name = HSTRING::from(protocol::pipe_name(app));
    let t = Instant::now();
    let pipe = loop {
        let h = unsafe {
            CreateFileW(
                &name,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                // The service may only identify us, not act as us.
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        };
        match h {
            Ok(h) => break h,
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => unsafe {
                let _ = WaitNamedPipeW(&name, 2000);
            },
            Err(_) if t.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(100))
            }
            Err(e) => return Err(e.into()),
        }
    };
    // Make sure we talk to the service, not to a program that took the pipe
    // name: the server PID must be the service's current PID (asked again,
    // in case the service restarted), and that process must be the service
    // program the SCM has registered.
    let mut server_pid = 0u32;
    let verified = unsafe { GetNamedPipeServerProcessId(pipe, &mut server_pid) }.is_ok()
        && ensure_started(app).is_ok_and(|pid| pid == server_pid)
        && security::ProcessHandle::open(server_pid).is_some_and(|process| {
            let mut pid_again = 0u32;
            unsafe { GetNamedPipeServerProcessId(pipe, &mut pid_again) }.is_ok()
                && pid_again == server_pid
                && match (process.image_path(), service_exe(app)) {
                    (Some(image), Some(exe)) => security::same_path(&image, &exe),
                    _ => false,
                }
        });
    if !verified {
        unsafe {
            let _ = CloseHandle(pipe);
        }
        return Err(Error::Service(
            "the pipe does not belong to the service".into(),
        ));
    }
    let mut s = RemoteSwap {
        pipe,
        path: String::new(),
        buf: Vec::new(),
    };
    if !write_msg(
        pipe,
        &Request::Swap {
            version: protocol::VERSION,
            instance_id: instance_id.to_string(),
        },
    ) {
        return Err(Error::Service("could not send the request".into()));
    }
    match read_msg_deadline::<Response>(pipe, &mut s.buf, ANSWER_TIMEOUT) {
        Some(r) if r.ok => match r.path.filter(|p| !p.is_empty()) {
            Some(path) => {
                s.path = path;
                Ok(s)
            }
            None => Err(Error::Service(
                "the service answered without a device path".into(),
            )),
        },
        Some(r) if r.busy => Err(Error::Busy),
        Some(r) => Err(Error::Service(r.error.unwrap_or_default())),
        None => Err(Error::Service("no answer from the service".into())),
    }
}

/// The service program registered with the SCM (the quoted path at the
/// start of its binary path).
fn service_exe(app: &str) -> Option<std::path::PathBuf> {
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).ok()?;
        let svc = OpenServiceW(
            scm,
            &HSTRING::from(protocol::service_name(app)),
            SERVICE_QUERY_CONFIG,
        );
        let _ = CloseServiceHandle(scm);
        let svc = svc.ok()?;
        let result = (|| {
            let mut needed = 0u32;
            let _ = QueryServiceConfigW(svc, None, 0, &mut needed);
            if needed == 0 {
                return None;
            }
            let mut buf = vec![0u8; needed as usize];
            QueryServiceConfigW(svc, Some(buf.as_mut_ptr().cast()), needed, &mut needed).ok()?;
            let config = &*(buf.as_ptr() as *const QUERY_SERVICE_CONFIGW);
            let bin = config.lpBinaryPathName.to_string().ok()?;
            let exe = bin
                .strip_prefix('"')
                .and_then(|b| b.split('"').next())
                .unwrap_or(&bin);
            Some(std::path::PathBuf::from(exe))
        })();
        let _ = CloseServiceHandle(svc);
        result
    }
}
