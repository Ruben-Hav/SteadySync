mod bandwidth;
mod config;
mod copy;
mod engine;
mod form;
mod log;
mod model;
mod native;
mod neardisk;
mod network;
mod rate;
mod selftest;
mod settings;
mod store;
mod tray;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// `windowless` is the program that starts at sign-in: it has no console to report to.
pub fn start(windowless: bool) {
    if let Err(e) = run(windowless) {
        if windowless {
            warn(&format!("SteadySync stopped.\n\n{e:#}"));
        } else {
            eprintln!("SteadySync failed: {e:#}");
        }
        std::process::exit(1)
    }
}
fn warn(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONWARNING;
    settings::message(std::ptr::null_mut(), text, MB_ICONWARNING);
}
/// Runs the sign-in task that the installer made. Without one there is nothing to start.
fn start_installed() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    let _ = std::process::Command::new("schtasks.exe")
        .args(["/run", "/tn", "SteadySync"])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}
fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a.eq_ignore_ascii_case(name))
}
fn value<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>> {
    if let Some(index) = args.iter().position(|a| a.eq_ignore_ascii_case(name)) {
        Ok(Some(
            args.get(index + 1)
                .filter(|v| !v.starts_with("--"))
                .with_context(|| format!("{name} requires a value"))?,
        ))
    } else {
        Ok(None)
    }
}
fn run(windowless: bool) -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    validate_args(&args)?;
    if flag(&args, "--help") || flag(&args, "-h") || flag(&args, "/?") {
        help();
        return Ok(());
    }
    if flag(&args, "--self-test") {
        return selftest::run();
    }
    if let Some(index) = args.iter().position(|s| s.eq_ignore_ascii_case("--probe")) {
        let root = args
            .get(index + 1)
            .filter(|s| !s.starts_with('-'))
            .map_or("C:\\", String::as_str);
        let mut volume = native::NtfsVolume::open(root)?;
        let journal = volume.query()?;
        let (next, entries, done) = volume.mft(0)?;
        println!(
            "{} {} serial={} journal={} journal_mib={} next_usn={} MFT batch={} next_cursor={} complete={}",
            volume.root,
            volume.filesystem,
            volume.serial,
            journal.id,
            volume.journal_maximum()? >> 20,
            journal.next,
            entries.len(),
            next,
            done
        );
        return Ok(());
    }
    if let Some(index) = args
        .iter()
        .position(|s| s.eq_ignore_ascii_case("--open-id-probe"))
    {
        let path = PathBuf::from(
            args.get(index + 1)
                .context("--open-id-probe requires a local file path")?,
        );
        let info = native::probe_identity(&path)?;
        println!(
            "{}: bytes={}, modified_ticks={}, attributes={:#x}; file-ID round trip passed",
            info.path.display(),
            info.size,
            info.modified,
            info.attributes
        );
        return Ok(());
    }
    let config_path = resolve_config(&args)?;
    let only_settings = flag(&args, "--settings");
    // Without a console there is nobody to ask for a config file, so start with the settings.
    if only_settings || (windowless && !config_path.exists()) {
        let saved = settings::run(&config_path)?;
        if only_settings && saved {
            if native::other_engine_running()? {
                settings::message(
                    std::ptr::null_mut(),
                    "Saved. The running SteadySync uses these settings after it is restarted.",
                    windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONINFORMATION,
                );
            } else if windowless && value(&args, "--config")?.is_none() {
                start_installed();
            }
        }
        if only_settings || !saved {
            return Ok(());
        }
    }
    let mut config = Arc::new(config::Config::load(&config_path)?);
    if flag(&args, "--check-config") {
        println!("Configuration is valid: {}", config_path.display());
        return Ok(());
    }
    if flag(&args, "--network-probe") {
        return network::diagnose(&config);
    }
    if flag(&args, "--status") || value(&args, "--find-job")?.is_some() {
        let store = store::Store::read_only(&config.settings.state_file)?;
        if let Some(key) = value(&args, "--find-job")? {
            println!("{}", serde_json::to_string_pretty(&store.find_job(key)?)?)
        } else {
            println!("{}", serde_json::to_string_pretty(&store.status()?)?)
        }
        return Ok(());
    }
    // The settings window from the Start menu is the same program, and may still be closing.
    let patience = Instant::now() + Duration::from_secs(5);
    while native::other_engine_running()? {
        ensure!(
            Instant::now() < patience,
            "SteadySync is already running. Stop it first"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let _engine = native::named_mutex("Local\\SteadySync.NativeEngine")?;
    let hash = Sha256::digest(config_path.to_string_lossy().as_bytes())
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<String>();
    let _configuration = native::named_mutex(&format!("SteadySync-{}", &hash[..20]))?;
    let background = windowless || flag(&args, "--background") || flag(&args, "--minimized");
    if background {
        native::detach_console();
    }
    let cancel = Arc::new(AtomicBool::new(false));
    if !background {
        let cancelled = cancel.clone();
        ctrlc::set_handler(move || cancelled.store(true, Ordering::Relaxed))?;
    }
    let once = flag(&args, "--once");
    if !background {
        println!("SteadySync is running. Ctrl+C requests a durable shutdown.");
    }
    let saved = Arc::new(AtomicBool::new(false));
    let link = settings::Link {
        config: config_path.clone(),
        apply: {
            let (saved, cancel) = (saved.clone(), cancel.clone());
            Arc::new(move || {
                saved.store(true, Ordering::Relaxed);
                cancel.store(true, Ordering::Relaxed);
            })
        },
    };
    let mut fresh = false;
    loop {
        let snapshot = Arc::new(Mutex::new(Vec::new()));
        let result = serve(config.clone(), &cancel, once, snapshot.clone(), &link);
        // The engine fills the snapshot once it has opened every drive.
        let started = !snapshot.lock().unwrap().is_empty();
        if saved.swap(false, Ordering::Relaxed) {
            cancel.store(false, Ordering::Relaxed);
            fresh = true;
        } else {
            match result {
                Err(e) if fresh && !started => {
                    fresh = false;
                    form::restore(&config_path)?;
                    let text = format!(
                        "The new settings do not work, so SteadySync went back to the previous ones.\n\n{e:#}"
                    );
                    std::thread::spawn(move || warn(&text));
                }
                result => return result,
            }
        }
        config = Arc::new(config::Config::load(&config_path)?);
    }
}
/// Runs the engine with one configuration until it is cancelled.
fn serve(
    config: Arc<config::Config>,
    cancel: &Arc<AtomicBool>,
    once: bool,
    snapshot: Arc<Mutex<Vec<model::Status>>>,
    link: &settings::Link,
) -> Result<()> {
    let log = Arc::new(log::Log::open(&config.settings.log_file)?);
    let store = Arc::new(Mutex::new(store::Store::open(
        &config.settings.state_file,
        &config.settings,
    )?));
    let traffic = Arc::new(rate::Traffic::default());
    let adaptive = !once
        && config.settings.adaptive_bandwidth
        && config
            .mappings
            .iter()
            .any(|m| network::unc_host(&m.remote).is_some());
    let budget = Arc::new(bandwidth::Budget::new(&config, adaptive));
    let _tray = if once {
        None
    } else {
        Some(tray::Tray::start(
            snapshot.clone(),
            traffic.clone(),
            budget.clone(),
            Some(link.clone()),
        )?)
    };
    log.write(
        "INFO",
        concat!("SteadySync ", env!("CARGO_PKG_VERSION"), " starting"),
    );
    let _monitor = if adaptive {
        Some(bandwidth::Monitor::start(
            config.clone(),
            traffic.clone(),
            budget.clone(),
            log.clone(),
            store.clone(),
        )?)
    } else {
        None
    };
    let result = engine::run(
        config,
        store.clone(),
        log.clone(),
        cancel.clone(),
        once,
        snapshot,
        (traffic, budget),
    );
    let flushed = store.lock().unwrap().flush(true);
    log.write("INFO", "Engine stopped; durable claims remain recoverable");
    result.and(flushed)
}
fn resolve_config(args: &[String]) -> Result<PathBuf> {
    if let Some(path) = value(args, "--config")? {
        return native::full_path(Path::new(path));
    }
    let cwd = std::env::current_dir()?.join("config.toml");
    if cwd.exists() {
        return native::full_path(&cwd);
    }
    let executable = std::env::current_exe()?;
    let directory = executable.parent().context("Executable directory")?;
    for candidate in [
        directory.join("config.toml"),
        directory.parent().unwrap_or(directory).join("config.toml"),
    ] {
        if candidate.exists() {
            return native::full_path(&candidate);
        }
    }
    // Where the settings window creates it when there is none yet.
    let roaming =
        std::env::var_os("APPDATA").context("No config.toml found; pass --config <path>")?;
    native::full_path(&Path::new(&roaming).join("SteadySync\\config.toml"))
}
fn validate_args(args: &[String]) -> Result<()> {
    let mut index = 0;
    let mut modes = 0;
    while index < args.len() {
        let arg = args[index].to_ascii_lowercase();
        match arg.as_str() {
            "--config" | "--find-job" | "--open-id-probe" => {
                ensure!(
                    args.get(index + 1).is_some_and(|v| !v.starts_with("--")),
                    "{} requires a value",
                    args[index]
                );
                if arg != "--config" {
                    modes += 1;
                }
                index += 1;
            }
            "--probe" => {
                modes += 1;
                if args.get(index + 1).is_some_and(|v| !v.starts_with('-')) {
                    index += 1;
                }
            }
            "--help" | "-h" | "/?" | "--self-test" | "--status" | "--check-config"
            | "--network-probe" | "--once" | "--settings" => {
                modes += 1;
            }
            "--background" | "--minimized" => {}
            _ => bail!("Unknown argument: {}", args[index]),
        }
        index += 1;
    }
    ensure!(
        modes <= 1,
        "Choose only one diagnostic, test or --once mode"
    );
    Ok(())
}
fn help() {
    println!(
        r#"SteadySync {} - quiet, continuous backup of Windows drives to a NAS

  steadysync-cli.exe [--config <path>] [--once | --background | --minimized]
  steadysync-cli.exe [--config <path>] --settings
  steadysync-cli.exe [--config <path>] --check-config
  steadysync-cli.exe [--config <path>] --status
  steadysync-cli.exe [--config <path>] --network-probe
  steadysync-cli.exe [--config <path>] --find-job <source-key-pattern>
  steadysync-cli.exe --probe [C:\]
  steadysync-cli.exe --open-id-probe <local-file>
  steadysync-cli.exe --self-test

Reading a drive requires administrator rights. Stop the installed SteadySync before
starting a backup here. The self-test uses only its own local files.
"#,
        env!("CARGO_PKG_VERSION")
    )
}
