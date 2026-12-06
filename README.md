# winusb-swap

Put Windows' built-in WinUSB driver on **one** USB device instance for a moment, then give the device back to its usual driver.

The first use is asking an Android phone to start AOA (Android Open Accessory). Windows binds the standard MTP driver to the phone, so an app cannot send vendor requests through it.

- Changes only the device instance you name, and never leaves the driver replaced.
- Writes down what it changes before it changes it, so any later run can undo a half-finished swap.
- Several apps can use it at the same time without fighting over a device.

Status: works on Windows 11 with a Pixel 7a (see `examples/aoa_start.rs`). Not published yet. Design: [docs/design.md](docs/design.md) (Japanese).

License: Apache-2.0
