mod config;
mod cycler;
mod desktop;
mod ipc;
mod kraken;
mod media;
mod render;
mod telemetry;
mod tray;
mod ui;

use anyhow::{Context, Result};
use clap::Parser;
use config::Config;
use cycler::DaemonController;
use ipc::{
    IpcRequest, IpcResponse, NotificationPayload, send_request, try_focus_existing_settings,
};
use signal_hook::consts::signal::{SIGINT, SIGTERM};
use signal_hook::flag;
use std::fs::{self, OpenOptions};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use telemetry::{TelemetryCollector, detect_external_fan_controllers};
use tracing::{info, warn};

#[derive(Debug, Parser)]
#[command(
    name = "kraken-lcd",
    version,
    about = "NZXT Kraken Z LCD cycler with native USB HID/Bulk driver, system tray icon, and settings UI"
)]
struct Cli {
    /// Open (or focus) the graphical configuration window
    #[arg(long)]
    settings: bool,

    /// Run daemon without creating a system tray icon
    #[arg(long)]
    no_tray: bool,

    /// Print status from the running daemon (or probe hardware directly)
    #[arg(long)]
    status: bool,

    /// Advance the running daemon to the next screen immediately
    #[arg(long)]
    next: bool,

    /// Pause screen cycling on the running daemon
    #[arg(long)]
    pause: bool,

    /// Resume screen cycling on the running daemon
    #[arg(long)]
    resume: bool,

    /// Toggle pause state on the running daemon
    #[arg(long)]
    toggle_pause: bool,

    /// Set LCD brightness (0-100) on the running daemon
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=100))]
    brightness: Option<u8>,

    /// Jump to a specific screen ID on the running daemon
    #[arg(long)]
    screen: Option<String>,

    /// Activate a manual profile override (or "auto" to return to automatic detection)
    #[arg(long)]
    profile: Option<String>,

    /// Flash a transient notification banner on the LCD with this title
    #[arg(long)]
    notify: Option<String>,

    /// Optional subtitle/body text for `--notify`
    #[arg(long, default_value = "")]
    body: String,

    /// Display duration in seconds for `--notify`
    #[arg(long, default_value_t = 6.0)]
    seconds: f32,

    /// Accent color for `--notify`: green, amber, red, blue, purple
    #[arg(long, default_value = "green")]
    accent: String,

    /// Ask the running daemon to reload config.toml
    #[arg(long)]
    reload: bool,

    /// Render LCD showcase images and capture all Settings UI tabs into DIR
    #[arg(long, hide = true)]
    capture_screenshots: Option<std::path::PathBuf>,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();

    if let Some(dir) = cli.capture_screenshots {
        return ui::run_screenshot_capture(&dir);
    }

    if cli.settings {
        return run_settings_single_instance();
    }

    if let Some(title) = cli.notify {
        let accent = match cli.accent.to_ascii_lowercase().as_str() {
            "red" => [240, 90, 80],
            "amber" | "yellow" => [240, 190, 70],
            "blue" | "cyan" => [110, 180, 240],
            "purple" => [165, 135, 245],
            _ => [80, 210, 120],
        };
        return send_cli_command(IpcRequest::Notify(NotificationPayload {
            title,
            body: cli.body,
            duration_secs: cli.seconds,
            accent,
        }));
    }

    if cli.status {
        return print_status();
    }
    if cli.next {
        return send_cli_command(IpcRequest::NextScreen);
    }
    if cli.pause {
        return send_cli_command(IpcRequest::SetPaused { paused: true });
    }
    if cli.resume {
        return send_cli_command(IpcRequest::SetPaused { paused: false });
    }
    if cli.toggle_pause {
        return send_cli_command(IpcRequest::TogglePause);
    }
    if let Some(value) = cli.brightness {
        return send_cli_command(IpcRequest::SetBrightness { value });
    }
    if let Some(id) = cli.screen {
        return send_cli_command(IpcRequest::ShowScreen { id });
    }
    if let Some(prof) = cli.profile {
        let id = if prof.eq_ignore_ascii_case("auto") || prof.is_empty() {
            None
        } else {
            Some(prof)
        };
        return send_cli_command(IpcRequest::SetProfileOverride { id });
    }
    if cli.reload {
        return send_cli_command(IpcRequest::ReloadConfig);
    }

    run_daemon(cli.no_tray)
}

fn run_settings_single_instance() -> Result<()> {
    let runtime_dir = Config::runtime_dir();
    fs::create_dir_all(&runtime_dir).ok();
    let lock_path = runtime_dir.join("settings.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;

    if lock_file.try_lock().is_err() {
        let _ = try_focus_existing_settings();
        info!("Focused existing settings window");
        return Ok(());
    }

    let result = ui::run_settings_ui();
    drop(lock_file);
    result
}

fn send_cli_command(req: IpcRequest) -> Result<()> {
    match send_request(&req)? {
        IpcResponse::Ok => Ok(()),
        IpcResponse::Status { snapshot } => {
            println!("{}", serde_json::to_string_pretty(&snapshot)?);
            Ok(())
        }
        IpcResponse::Error { message } => anyhow::bail!("{message}"),
    }
}

fn print_status() -> Result<()> {
    if let Ok(IpcResponse::Status { snapshot }) = send_request(&IpcRequest::GetStatus) {
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
        return Ok(());
    }

    let cfg = Config::load().unwrap_or_default();
    let mut collector = TelemetryCollector::new();
    let mut dev = kraken::KrakenDevice::open()?;
    let lcd = dev.query_lcd_info().ok();
    let status = dev.read_status()?;
    let tel = collector.sample(&cfg.sensors, Some(status));
    let out = serde_json::json!({
        "daemon": "offline",
        "device": dev.model().name,
        "resolution": dev.resolution(),
        "brightness": lcd.map(|i| i.brightness),
        "orientation_deg": lcd.map(|i| u16::from(i.orientation_code) * 90),
        "external_controllers": detect_external_fan_controllers(),
        "telemetry": tel,
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

fn run_daemon(no_tray: bool) -> Result<()> {
    let cfg = Config::load()?;
    let running = Arc::new(AtomicBool::new(true));

    let term_flag = Arc::new(AtomicBool::new(false));
    flag::register(SIGTERM, Arc::clone(&term_flag))?;
    flag::register(SIGINT, Arc::clone(&term_flag))?;

    let ctrl = DaemonController::new(cfg, Arc::clone(&running));

    let signal_ctrl = Arc::clone(&ctrl);
    std::thread::Builder::new()
        .name("kraken-signal".into())
        .spawn(move || {
            while signal_ctrl.is_running() {
                if term_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    info!("Received termination signal, shutting down...");
                    signal_ctrl.request_shutdown();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        })?;

    let ipc_ctrl = Arc::clone(&ctrl);
    let ipc_handle = ipc::spawn_server(Arc::clone(&running), move |req| {
        ipc_ctrl.handle_request(req)
    })?;

    let tray_handle = if !no_tray {
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
            || std::env::var_os("XDG_RUNTIME_DIR").is_some()
        {
            tray::KrakenTray::spawn(Arc::clone(&ctrl))
        } else {
            warn!("No session D-Bus environment detected; running without system tray");
            None
        }
    } else {
        None
    };

    info!(
        "kraken-lcd daemon started (config: {})",
        Config::config_path().display()
    );
    cycler::run_cycler(Arc::clone(&ctrl));

    if let Some(handle) = tray_handle {
        handle.shutdown();
    }
    let _ = ipc_handle.join();
    Ok(())
}
