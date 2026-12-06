//! Reading and writing one-line JSON messages on a pipe handle.

use crate::protocol::{MAX_LINE, encode, take_line};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, ERROR_NO_DATA, HANDLE};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::Pipes::{
    PIPE_NOWAIT, PIPE_READMODE_BYTE, PIPE_WAIT, SetNamedPipeHandleState,
};

/// A pipe handle that closes on drop and may move to another thread
/// (the pipe is used by one thread at a time).
pub struct PipeHandle(pub HANDLE);

unsafe impl Send for PipeHandle {}

impl Drop for PipeHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Reads one message, giving up after `timeout` instead of waiting forever.
///
/// The pipe is switched to non-blocking reads for the wait and back to
/// blocking reads afterwards, so a peer that connects and then says nothing
/// cannot hold the thread (and, in the service, the swap) indefinitely.
pub fn read_msg_deadline<T: DeserializeOwned>(
    h: HANDLE,
    buf: &mut Vec<u8>,
    timeout: Duration,
) -> Option<T> {
    let nowait = PIPE_READMODE_BYTE | PIPE_NOWAIT;
    let wait = PIPE_READMODE_BYTE | PIPE_WAIT;
    unsafe {
        let _ = SetNamedPipeHandleState(h, Some(&nowait), None, None);
    }
    let deadline = Instant::now() + timeout;
    let result = loop {
        if let Some(line) = take_line(buf) {
            break serde_json::from_slice(&line).ok();
        }
        if buf.len() > MAX_LINE {
            break None;
        }
        let mut chunk = [0u8; 1024];
        let mut n = 0u32;
        match unsafe { ReadFile(h, Some(&mut chunk), Some(&mut n), None) } {
            Ok(()) => {
                if n == 0 {
                    break None;
                }
                buf.extend_from_slice(&chunk[..n as usize]);
            }
            Err(e) if e.code() == ERROR_NO_DATA.to_hresult() => {
                if Instant::now() >= deadline {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break None,
        }
    };
    unsafe {
        let _ = SetNamedPipeHandleState(h, Some(&wait), None, None);
    }
    result
}

pub fn write_msg<T: Serialize>(h: HANDLE, m: &T) -> bool {
    let data = encode(m);
    let mut off = 0;
    while off < data.len() {
        let mut n = 0u32;
        if unsafe { WriteFile(h, Some(&data[off..]), Some(&mut n), None) }.is_err() || n == 0 {
            return false;
        }
        off += n as usize;
    }
    true
}
