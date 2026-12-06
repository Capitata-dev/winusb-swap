//! Messages between an app and its winusb-swap service: one JSON object per line over a named pipe.
//!
//! A swap lives as long as the pipe connection: if the app closes the pipe (or dies), the service
//! restores the device.

use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Put WinUSB on this device instance for this connection.
    Swap { version: u32, instance_id: String },
    /// Give the device back now.
    Restore,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    /// Path to open the device with WinUSB (answer to `Swap`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Another process is working on this device.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub busy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok(path: Option<String>) -> Self {
        Response {
            ok: true,
            path,
            ..Default::default()
        }
    }
    pub fn error(msg: impl Into<String>) -> Self {
        Response {
            error: Some(msg.into()),
            ..Default::default()
        }
    }
    pub fn busy() -> Self {
        Response {
            busy: true,
            error: Some("another app is using this device".into()),
            ..Default::default()
        }
    }
}

/// Service name for an app: `winusb-swap-<app>`. One service per app, so uninstalling one app never
/// removes another app's service.
pub fn service_name(app: &str) -> String {
    format!("winusb-swap-{app}")
}

pub fn pipe_name(app: &str) -> String {
    format!("\\\\.\\pipe\\winusb-swap-{app}")
}

/// Longest line either side accepts.
pub const MAX_LINE: usize = 4096;

/// Encodes a message as one line.
pub fn encode<T: Serialize>(m: &T) -> Vec<u8> {
    let mut v = serde_json::to_vec(m).unwrap_or_default();
    v.push(b'\n');
    v
}

/// Splits the first complete line off `buf`.
pub fn take_line(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let i = buf.iter().position(|&b| b == b'\n')?;
    let line: Vec<u8> = buf.drain(..=i).collect();
    Some(line[..line.len() - 1].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let r = Request::Swap {
            version: VERSION,
            instance_id: "USB\\VID_1&PID_2\\S".into(),
        };
        let mut buf = encode(&r);
        buf.extend(encode(&Request::Restore));
        let a: Request = serde_json::from_slice(&take_line(&mut buf).unwrap()).unwrap();
        let b: Request = serde_json::from_slice(&take_line(&mut buf).unwrap()).unwrap();
        assert_eq!(a, r);
        assert_eq!(b, Request::Restore);
        assert!(take_line(&mut buf).is_none());
    }

    #[test]
    fn response_shape() {
        let s = String::from_utf8(encode(&Response::ok(Some("p".into())))).unwrap();
        assert_eq!(s, "{\"ok\":true,\"path\":\"p\"}\n");
        let b: Response = serde_json::from_str("{\"ok\":false,\"busy\":true}").unwrap();
        assert!(b.busy && !b.ok);
    }

    #[test]
    fn names() {
        assert_eq!(service_name("MTO"), "winusb-swap-MTO");
        assert_eq!(pipe_name("MTO"), "\\\\.\\pipe\\winusb-swap-MTO");
    }
}
