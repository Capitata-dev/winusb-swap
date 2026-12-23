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
  <a href="README_JP.md">日本語</a> ·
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

winusb-swap is a Rust crate and a small Windows service that put Windows'
built-in WinUSB driver on one USB device instance for as long as your app
needs it, then give the device back to its usual driver.

Your app needs this when Windows binds a driver that does not let it talk to
a device directly. For example, Windows binds the MTP driver to Android
phones, so an app cannot send them the vendor requests that switch them to
Android Open Accessory mode; after the switch, the accessory device has no
driver at all, so the app cannot open it either.
[aoa-link](https://github.com/Capitata-dev/aoa-link) uses winusb-swap for
both steps.

- **One device instance only.** winusb-swap changes the driver of the
  instance you name and nothing else, and never leaves the driver replaced.
- **Changes are recorded first.** Before it changes anything, winusb-swap
  writes down what it will change, so a later run from any app can undo a
  swap that was interrupted.
- **Several apps at the same time.** Apps that use winusb-swap do not fight
  over a device.
- **No administrator prompt in daily use.** Your app's installer registers
  a small on-demand service once; after that, your app swaps without
  administrator rights.
- **No driver binary and no paid certificate.** The generated INF only
  includes Windows' own `winusb.inf`.

## How a swap works

1. **Lock.** winusb-swap takes a machine-wide lock for the device: a lock
   file in its protected work folder
   (`%ProgramData%\winusb-swap\locks\<hash>.lock`), opened without sharing.
   Windows releases the lock when the holding process ends.
2. **Journal.** It records what it will change in
   `%ProgramData%\winusb-swap\journal\<hash>.json`.
3. **INF.** It generates an INF that matches only this device's hardware ID
   and contains only `Include = winusb.inf` and `Needs = WINUSB.NT`, and a
   catalog for it.
4. **Sign.** It creates a temporary key and a self-signed code-signing
   certificate, signs the catalog, and deletes the key at once, so nothing
   else can ever be signed with it.
5. **Stage.** It trusts the certificate in the LocalMachine Root and
   TrustedPublisher stores only while it stages the package to the driver
   store, then removes the certificate. The trust lasts a second or two.
6. **Install.** It installs the staged package on the device instance.

To restore the device, winusb-swap deletes the package from the driver
store and removes the device instance. When the device appears again,
Windows chooses its usual driver. If a process ends in the middle of a
swap, the next run of winusb-swap from any app undoes the swap from the
journal.

The design is described in detail in [the design notes](docs/design.md),
in Japanese.

## Requirements

- Windows on x64.
- The device must have a USB hardware ID.
- While a device is swapped, its usual function, such as MTP file access,
  is not available.

## Using it

### 1. Install the service once, as administrator

Run this from your app's installer. Give your own app name (letters,
digits, `-` and `_`, up to 40 characters) and list the programs that may
use the service:

```powershell
winusb-swap.exe install --app MyApp --allow "C:\Program Files\MyApp\MyApp.exe"
```

This registers the service `winusb-swap-MyApp`. The service starts when
your app needs it and stops after a minute with nothing to do. Install your
app under `Program Files`, where standard users cannot replace your
program: the installation checks both the service program and the allowed
programs, and refuses any that standard users could replace.

Run this from your uninstaller. It removes the service and undoes any swap
left behind:

```powershell
winusb-swap.exe uninstall --app MyApp
```

### 2. Swap from your app, without administrator rights

```toml
[dependencies]
winusb-swap = { git = "https://github.com/Capitata-dev/winusb-swap" }
```

```rust
use winusb_swap::client;

// The device keeps WinUSB for as long as `swap` lives.
let swap = client::swap_via_service("MyApp", r"USB\VID_18D1&PID_4EE1\0123456789ABCDEF")?;
let path = swap.path(); // open it with WinUSB, or find the device with nusb
// ... use the device ...
swap.restore()?;        // or drop `swap`; closing the connection to the service also restores the device
```

The service swaps a device only when all of these hold:

- The caller is one of the programs registered with `--allow`.
- The device is connected and is one of these: an MTP device
  (`WUDFWpdMtp`), an Android phone in accessory mode with no driver
  (`VID_18D1&PID_2D00`–`2D05`), or a device already on WinUSB.
- The same device was not swapped in the last 3 seconds.

An Android phone that has just switched to accessory mode has no driver, so
libraries such as nusb cannot list it yet. Find it with:

```rust
let ids: Vec<String> = winusb_swap::android_accessories();
```

### Without the service

A program that already runs as administrator can swap a device directly:

```rust
let swap = winusb_swap::swap(instance_id, "MyApp")?;
let path = swap.wait_device_path(std::time::Duration::from_secs(15))?;
// ...
swap.restore()?;
```

### Cleaning up

`winusb-swap.exe recover`, run as administrator, undoes the swaps left
behind by processes that ended without restoring their devices. The service
does the same each time it starts.

## Security

Installing a driver requires administrator rights, so the service is
designed to accept only narrow requests from the programs you registered.

| Measure | Detail |
| --- | --- |
| Started on demand | The service's start type is manual, and it stops when idle. Only interactive users can start it. |
| Local pipe only | `\\.\pipe\winusb-swap-<app>` accepts SYSTEM, Administrators and interactive users, and rejects remote clients. The service creates it with `FILE_FLAG_FIRST_PIPE_INSTANCE`, so another program cannot take the name first. If the name is taken, the service retries for 30 seconds. |
| Registered programs only | The caller's executable must match a path in the service's `Parameters\AllowedClients` registry value, which only administrators can change. A program that was signed when it was registered must still carry a trusted signature from the same signer. |
| Narrow requests | The service accepts only "swap this connected device" and "restore", only for the device kinds listed above, with a rate limit for each device. It accepts at most 8 connections at once, requires the first request within 30 seconds, and holds a swap for at most 24 hours. It records refusals and cleanup results in the Windows event log. |
| Access for the requesting user only | While a device is swapped, only SYSTEM, Administrators and the requesting user can open its device interface. Other local processes cannot open it. |
| Tied to the connection | If your app closes the pipe or crashes, the service restores the device. |
| The client checks the server | The client accepts the pipe server only if its process is the one the Service Control Manager reports for the service, asked again after connecting in case the service restarted. The client connects with `SECURITY_IDENTIFICATION`, so the service cannot impersonate it. |
| Protected work folder | The service resets `%ProgramData%\winusb-swap` to SYSTEM and Administrators only, and moves aside a folder that someone else created. It moves aside journals that anyone else can write to or that point outside the expected places, renaming them with a `.bad-…` suffix, and cleans up that device's staged package and work folder. It deletes from the driver store only packages whose INF begins with `; Generated by winusb-swap`. |
| Short-lived trust | winusb-swap deletes the signing key right after signing, and trusts the certificate only for the staging step. |

## Sharing devices with other apps

- The lock is for each device, so different devices can be swapped at the
  same time.
- All apps keep their journals in one shared place, so any app's copy of
  winusb-swap can clean up what another app left behind.
- Package names contain the app name (`winusb-swap-<app>-<hash>.inf`), and
  each app has its own service, so uninstalling one app never removes
  another app's service.
- winusb-swap leaves a device that already uses WinUSB as it is, because
  another app may have installed it, and uses it as it is.
- winusb-swap opens devices through `GUID_DEVINTERFACE_USB_DEVICE`, which
  the USB hub registers, so it can open a device on WinUSB whoever installed
  the driver.

## Build and test

```powershell
cargo build --release
cargo test
cargo clippy --all-targets
```

GitHub Actions runs the same checks on every pull request.

`examples/aoa_start.rs` switches a connected Android phone to accessory
mode. Run it as administrator, or through an installed service with
`--service`. Replace `0123456789ABCDEF` with your phone's serial number, shown in Device Manager under Details, Device instance path:

```powershell
cargo run --example aoa_start -- "USB\VID_18D1&PID_4EE1\0123456789ABCDEF"
cargo run --example aoa_start -- "USB\VID_18D1&PID_4EE1\0123456789ABCDEF" MyApp --service
```

| Path | Contents |
| --- | --- |
| `src/bin/winusb-swap.rs` | The command line (`install`, `uninstall`, `recover`) and the service itself. |
| `src/client.rs`, `src/protocol.rs` | The app side of the service, and the messages on the pipe. |
| `src/service.rs` | The service: checks, a swap for each connection, cleanup and the event log. |
| `src/inf.rs`, `src/journal.rs` | The generated INF and the journal. |
| `src/win` | The Windows parts: devices, the lock, the pipe, signing and the security checks. |
| `examples` | `aoa_start`. |
| `docs` | [The design notes](docs/design.md), in Japanese. |

## Reporting a vulnerability

Please report security problems privately, not in public issues:
[Report a vulnerability](https://github.com/Capitata-dev/winusb-swap/security/advisories/new).

## License

winusb-swap is available under the [Apache License 2.0](LICENSE).
It is made by [Capitata](https://capitata.dev).

Copyright 2026 Capitata

<p align="center">
  <a href="https://capitata.dev">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/assets/capitata-dark.png">
      <img src="docs/assets/capitata-light.png" alt="Capitata" width="160">
    </picture>
  </a>
</p>
