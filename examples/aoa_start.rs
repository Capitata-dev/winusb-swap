//! Asks an Android phone to start AOA (Android Open Accessory), then gives the phone back to its driver.
//!
//! As administrator:            `aoa_start <instance ID> [app name]`
//! Through the app's service:   `aoa_start <instance ID> <app name> --service`   (no administrator rights)
//!
//! Example instance ID: `USB\VID_18D1&PID_4EE1\0123456789ABCDEF` (Device Manager → Details → Device instance path).

#[cfg(windows)]
fn send_aoa_start(path: &str) -> Result<u16, Box<dyn std::error::Error>> {
    use windows::Win32::Devices::Usb::*;
    use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE};
    use windows::Win32::Storage::FileSystem::*;
    use windows::core::HSTRING;
    unsafe {
        let h = CreateFileW(
            &HSTRING::from(path),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            // WinUSB requires an overlapped-capable handle; the transfers
            // below pass no OVERLAPPED structure, so they run synchronously.
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
            None,
        )?;
        let mut usb = WINUSB_INTERFACE_HANDLE::default();
        if let Err(e) = WinUsb_Initialize(h, &mut usb) {
            let _ = CloseHandle(h);
            return Err(e.into());
        }
        let ctrl = |request_type: u8, request: u8, index: u16, data: Option<&mut [u8]>| {
            let len = data.as_ref().map_or(0, |d| d.len() as u16);
            let p = WINUSB_SETUP_PACKET {
                RequestType: request_type,
                Request: request,
                Value: 0,
                Index: index,
                Length: len,
            };
            let mut done = 0u32;
            WinUsb_ControlTransfer(usb, p, data, Some(&mut done), None)
        };
        let r = (|| -> windows::core::Result<u16> {
            let mut ver = [0u8; 2];
            ctrl(0xC0, 51, 0, Some(&mut ver))?; // GET_PROTOCOL
            let strings = [
                "Capitata",
                "aoa-start-example",
                "winusb-swap example",
                "0.1",
                "https://github.com/Capitata-dev/winusb-swap",
                "example",
            ];
            for (i, s) in strings.iter().enumerate() {
                let mut b = s.as_bytes().to_vec();
                b.push(0);
                ctrl(0x40, 52, i as u16, Some(&mut b))?; // SEND_STRING
            }
            ctrl(0x40, 53, 0, None)?; // START
            Ok(u16::from_le_bytes(ver))
        })();
        let _ = WinUsb_Free(usb);
        let _ = CloseHandle(h);
        Ok(r?)
    }
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::{Duration, Instant};

    let args: Vec<String> = std::env::args().skip(1).collect();
    let via_service = args.iter().any(|a| a == "--service");
    let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let instance = pos.first().ok_or("give the device instance ID")?.as_str();
    let app = pos
        .get(1)
        .map(|s| s.as_str())
        .unwrap_or("aoa-start-example");
    let t = Instant::now();

    if via_service {
        let swap = winusb_swap::client::swap_via_service(app, instance)?;
        println!(
            "WinUSB (through the service) after {:.1} s: {}",
            t.elapsed().as_secs_f64(),
            swap.path()
        );
        let result = send_aoa_start(swap.path());
        match &result {
            Ok(v) => println!("AOA protocol {v}; start sent"),
            Err(e) => println!("AOA failed: {e}"),
        }
        std::thread::sleep(Duration::from_secs(3));
        swap.restore()?;
        println!("restored");
        return result.map(|_| ());
    }

    let left = winusb_swap::recover()?;
    if !left.is_empty() {
        println!("cleaned up leftovers: {left:?}");
    }
    let swap = winusb_swap::swap(instance, app)?;
    let path = swap.wait_device_path(Duration::from_secs(10))?;
    println!("WinUSB after {:.1} s: {path}", t.elapsed().as_secs_f64());
    let result = send_aoa_start(&path);
    match &result {
        Ok(v) => println!("AOA protocol {v}; start sent"),
        Err(e) => println!("AOA failed: {e}"),
    }
    std::thread::sleep(Duration::from_secs(3));
    swap.restore()?;
    println!("restored");
    result.map(|_| ())
}

#[cfg(not(windows))]
fn main() {}
