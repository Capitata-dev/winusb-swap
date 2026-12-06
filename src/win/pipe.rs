//! Reading and writing one-line JSON messages on a pipe handle.

use crate::protocol::{MAX_LINE, encode, take_line};
use serde::Serialize;
use serde::de::DeserializeOwned;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};

/// A handle that may move to another thread (the pipe is used by one thread at a time).
pub struct SendHandle(pub HANDLE);
unsafe impl Send for SendHandle {}

pub fn read_msg<T: DeserializeOwned>(h: HANDLE, buf: &mut Vec<u8>) -> Option<T> {
    loop {
        if let Some(line) = take_line(buf) {
            return serde_json::from_slice(&line).ok();
        }
        if buf.len() > MAX_LINE {
            return None;
        }
        let mut chunk = [0u8; 1024];
        let mut n = 0u32;
        unsafe { ReadFile(h, Some(&mut chunk), Some(&mut n), None) }.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
    }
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
