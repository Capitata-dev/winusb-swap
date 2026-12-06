//! `winusb-swap install --app <name> --allow <program> [--allow <program> ...]`  (as administrator)
//! `winusb-swap uninstall --app <name>`                                           (as administrator)
//! `winusb-swap recover`                                                          (as administrator)
//! `winusb-swap run --app <name>`  (started by Windows as the service)

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let app = value("--app");
    let r: Result<(), Box<dyn std::error::Error>> = match args.first().map(String::as_str) {
        Some("run") => app
            .ok_or("--app is required".into())
            .and_then(|a| Ok(winusb_swap::service::run_as_service(&a)?)),
        Some("install") => (|| {
            let a = app.ok_or("--app is required")?;
            let allowed: Vec<std::path::PathBuf> = args
                .windows(2)
                .filter(|w| w[0] == "--allow")
                .map(|w| std::path::PathBuf::from(&w[1]))
                .collect();
            if allowed.is_empty() {
                return Err("give at least one --allow <program>".into());
            }
            let exe = std::env::current_exe()?;
            winusb_swap::service::install(&a, &exe, &allowed)?;
            println!("installed {}", winusb_swap::protocol::service_name(&a));
            Ok(())
        })(),
        Some("uninstall") => (|| {
            let a = app.ok_or("--app is required")?;
            winusb_swap::service::uninstall(&a)?;
            println!("removed {}", winusb_swap::protocol::service_name(&a));
            Ok(())
        })(),
        Some("recover") => (|| {
            for id in winusb_swap::recover()? {
                println!("restored {id}");
            }
            Ok(())
        })(),
        _ => Err(
            "usage: winusb-swap install|uninstall|recover|run --app <name> [--allow <program>]"
                .into(),
        ),
    };
    if let Err(e) = r {
        eprintln!("winusb-swap: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("winusb-swap works on Windows only");
    std::process::exit(1);
}
