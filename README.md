<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/winusb-swap-logotype-dark.svg">
    <img src="docs/assets/winusb-swap-logotype.svg" alt="winusb-swap" width="380">
  </picture>
</p>

<p align="center">
  WinUSB on one USB device, for as long as your app needs it.<br>
  Windows' own driver, no driver binary and no paid certificate,<br>
  and the device always goes back to its usual driver.
</p>

<p align="center">
  <a href="README.ja.md">日本語</a> ·
  <a href="#using-it">Using it</a> ·
  <a href="#security">Security</a> ·
  <a href="#build-and-test">Build</a> ·
  <a href="https://capitata.dev">capitata.dev</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/how-a-swap-works-dark.svg">
    <img src="docs/assets/how-a-swap-works.svg" alt="The device goes from its usual driver to WinUSB and back. Swap: lock the device, write the journal, make an INF and catalog for this hardware ID, sign and delete the key at once, trust the certificate only while staging, install on the device. Restore: delete the package from the driver store, remove the device instance, the device comes back with its usual driver; anything left behind is undone by the next run." width="820">
  </picture><br>
  <sub>A swap, and how it is undone.</sub>
</p>

winusb-swap puts Windows' built-in **WinUSB** driver on **one** USB device
instance for a moment, then gives the device back to its usual driver. Its
first use is asking an Android phone to start AOA (Android Open Accessory);
see [aoa-link](https://github.com/Capitata-dev/aoa-link). Windows binds the
MTP driver to Android phones, so an app cannot send them vendor requests,
and after the switch the phone's accessory device has no driver at all, so
an app cannot open it either. winusb-swap solves both without leaving
anything changed.

- **One device instance only**, and the driver is never left replaced.
- **What it changes is written down first**, so a later run, from any app,
  can undo a half-finished swap.
- **Several apps at the same time**, without fighting over a device.
- **No administrator prompt in daily use**: an app's installer registers a
  small on-demand service once.
- **No driver binary and no paid certificate**: the INF only includes
  Windows' own `winusb.inf`.

## Status

| Check | Result |
| --- | --- |
| Tested on | Windows 11 (x64) with a Pixel 7a, December 2026. |
| Tried | MTP device → WinUSB → AOA switch, then the accessory device → WinUSB → data transfer, then everything restored, both as administrator and through the service. |
| Not done yet | Publishing to crates.io. Trying ARM64, and the interface of a composite device. |

## How a swap works

1. **Lock.** Take a machine-wide lock for the device: a lock file in the
   protected work folder (`%ProgramData%\winusb-swap\locks\<hash>.lock`),
   opened without sharing. It is released when the holding process ends.
2. **Journal.** Write down what will change in
   `%ProgramData%\winusb-swap\journal\<hash>.json`.
3. **INF.** Generate an INF that matches only this device's hardware ID and
   uses `Include = winusb.inf`, `Needs = WINUSB.NT`, and its catalog.
4. **Sign.** Create a temporary key and a self-signed code-signing
   certificate, sign the catalog, and **delete the key at once**, so nothing
   else can ever be signed with it.
5. **Stage.** Trust the certificate (LocalMachine Root and TrustedPublisher)
   **only while the package is staged** to the driver store, then remove it.
   The trust lasts a second or two.
6. **Install** the staged package on the device instance.

To restore, winusb-swap deletes the package from the driver store and
removes the device instance; when the device shows up again, Windows picks
its usual driver. If a process dies in the middle, the next run of any app
that uses winusb-swap undoes it from the journal.

The full design, with what did and did not work on a real machine, is in
[the design notes](docs/design.md) (Japanese).

## Using it

### 1. Install the service (once, as administrator)

Run this from your app's installer. Use your own app name (letters, digits,
`-`, `_`; up to 40 characters) and list the programs that may use the
service:

```powershell
winusb-swap.exe install --app MyApp --allow "C:\Program Files\MyApp\MyApp.exe"
```

This registers `winusb-swap-MyApp`, a service that starts on demand and
stops after a minute with nothing to do. Install your app under
`Program Files`, where ordinary users cannot replace the program.
Installation checks both the service program and the allowed programs, and
refuses any that standard users could replace.

The uninstaller removes it, and undoes any swap left behind:

```powershell
winusb-swap.exe uninstall --app MyApp
```

### 2. Swap from the app (no administrator rights)

```toml
[dependencies]
winusb-swap = { git = "https://github.com/Capitata-dev/winusb-swap" }
```

```rust
use winusb_swap::client;

// The device keeps WinUSB for as long as `swap` lives.
let swap = client::swap_via_service("MyApp", r"USB\VID_18D1&PID_4EE1\0123456789ABCDEF")?;
let path = swap.path(); // open with WinUSB, or find the device with nusb
// ... use the device ...
swap.restore()?;        // or just drop it; closing the connection also restores
```

The service checks that:

- the caller is one of the programs registered with `--allow`;
- the device is connected and is an MTP device (`WUDFWpdMtp`), an Android
  phone in accessory mode without a driver (`VID_18D1&PID_2D00`–`2D05`), or
  already on WinUSB;
- the same device was not swapped in the last 3 seconds.

To find an Android phone right after it switched to accessory mode (before
it has a driver, so libraries such as nusb cannot list it yet):

```rust
let ids: Vec<String> = winusb_swap::android_accessories();
```

### Without the service

A program that already runs as administrator can swap directly:

```rust
let swap = winusb_swap::swap(instance_id, "MyApp")?;
let path = swap.wait_device_path(std::time::Duration::from_secs(15))?;
// ...
swap.restore()?;
```

### Cleaning up

`winusb-swap.exe recover` (as administrator) undoes swaps left behind by
processes that ended without restoring. The service does the same when it
starts.

## Security

Installing a driver needs administrator rights, so the service is the part
to get right.

| Measure | Detail |
| --- | --- |
| Started on demand | Start type is manual and it stops when idle. Interactive users may start it, nothing else. |
| Local pipe only | `\\.\pipe\winusb-swap-<app>` accepts SYSTEM, Administrators and interactive users, rejects remote clients, and is created with `FILE_FLAG_FIRST_PIPE_INSTANCE` so another program cannot own the name first. If the name is taken, the service retries for 30 seconds. |
| Registered programs only | The caller's executable must match a path in the service's `Parameters\AllowedClients` registry value, which only administrators can change. Programs that were signed at install time must still carry that signer's trusted signature. |
| Narrow requests | Only “swap this connected device” and “restore”, only for the device kinds above, rate-limited per device. At most 8 connections at once; the first request must arrive within 30 seconds, and a swap is held for at most 24 hours. Refusals and cleanup results go to the Windows event log. |
| The device is the user's | While swapped, the device interface admits only SYSTEM, Administrators and the requesting user, so other local processes cannot open it. |
| Tied to the connection | If the app closes the pipe or crashes, the service restores the device. |
| The client checks the server | The pipe server's process must be the process the SCM reports for the service (asked again after connecting, in case the service restarted), and the client connects with `SECURITY_IDENTIFICATION` so the service cannot impersonate it. |
| Protected work folder | `%ProgramData%\winusb-swap` is reset to SYSTEM and Administrators only, and a folder created by someone else is moved aside. Journals that anyone else can write, or that point outside the expected places, are moved aside (with a `.bad-…` suffix), and that device's staged package and work folder are cleaned up. Only packages whose INF begins with `; Generated by winusb-swap` are ever deleted from the driver store. |
| Short-lived trust | The signing key is deleted right after signing; the certificate is trusted for the staging step only. |

## Sharing devices with other apps

- The lock is per device, so different devices can be swapped at the same
  time.
- Journals and cleanup live in one shared place. Any app's copy of
  winusb-swap can clean up what another left behind.
- Package names contain the app name (`winusb-swap-<app>-<hash>.inf`), and
  each app has its own service, so uninstalling one app never removes
  another app's service.
- A device that already uses WinUSB is left alone (another app may have
  installed it) and used as it is.
- Devices are opened through `GUID_DEVINTERFACE_USB_DEVICE`, which the USB
  hub registers, so it works whoever installed WinUSB.

## Limitations

- Windows only. x64 and ARM64 INF sections are generated; only x64 has been
  tried.
- The device must have a USB hardware ID. For a composite device, swap the
  interface (`&MI_xx`) instance, not the parent (not tried yet).
- While swapped, the device's usual function (for example MTP file access)
  is not available.

## Build and test

```powershell
cargo build --release
cargo test
cargo clippy --all-targets
```

The same checks run on every pull request. `examples/aoa_start.rs` switches
a connected Android phone to accessory mode, as administrator or through an
installed service:

```powershell
cargo run --example aoa_start -- "USB\VID_18D1&PID_4EE1\<serial>"
cargo run --example aoa_start -- "USB\VID_18D1&PID_4EE1\<serial>" MyApp --service
```

| Path | Contents |
| --- | --- |
| `src/bin/winusb-swap.rs` | The command line: `install`, `uninstall`, `recover`, and the service itself. |
| `src/client.rs`, `src/protocol.rs` | The app side of the service and the messages on the pipe. |
| `src/service.rs` | The service: checks, swaps per connection, cleanup, the event log. |
| `src/inf.rs`, `src/journal.rs` | The generated INF and the journal. |
| `src/win` | Windows parts: devices, the lock, the pipe, signing and the security checks. |
| `examples` | `aoa_start`. |
| `docs` | [The design notes](docs/design.md) (Japanese). |

## License

winusb-swap is available under the [Apache License 2.0](LICENSE).
It is made by [Capitata](https://capitata.dev).

<p align="center">
  <a href="https://capitata.dev">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/assets/capitata-dark.png">
      <img src="docs/assets/capitata-light.png" alt="Capitata" width="160">
    </picture>
  </a>
</p>
