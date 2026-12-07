use crate::config::Config;
use crate::desktop::NowPlayingInfo;
use crate::kraken::KrakenStatus;
use crate::telemetry::{HistoryPoint, SystemTelemetry};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use tracing::{debug, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationPayload {
    pub title: String,
    pub body: String,
    pub duration_secs: f32,
    pub accent: [u8; 3],
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    pub connected: bool,
    pub device_name: Option<String>,
    pub paused: bool,
    pub screen_dimmed: bool,
    pub thermal_alert: Option<String>,
    pub active_profile_id: Option<String>,
    pub active_profile_name: Option<String>,
    pub manual_profile_override: Option<String>,
    pub active_screen_id: Option<String>,
    pub active_screen_name: Option<String>,
    pub brightness: u8,
    pub effective_brightness: u8,
    pub orientation: u16,
    pub cpu_temp: Option<f32>,
    pub gpu_temp: Option<f32>,
    pub kraken: KrakenStatus,
    pub telemetry: SystemTelemetry,
    pub history: Vec<HistoryPoint>,
    pub now_playing: Option<NowPlayingInfo>,
    pub external_controllers: Vec<String>,
    pub cooling_active: bool,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    GetStatus,
    ReloadConfig,
    SetBrightness { value: u8 },
    SetOrientation { degrees: u16 },
    SetPaused { paused: bool },
    TogglePause,
    NextScreen,
    ShowScreen { id: String },
    SetProfileOverride { id: Option<String> },
    Notify(NotificationPayload),
    ClearAlert,
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    Status { snapshot: DaemonSnapshot },
    Ok,
    Error { message: String },
}

pub fn send_request(req: &IpcRequest) -> Result<IpcResponse> {
    let sock_path = Config::socket_path();
    let mut stream = UnixStream::connect(&sock_path)
        .with_context(|| format!("connecting to daemon socket {}", sock_path.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;

    let mut payload = serde_json::to_string(req)?;
    payload.push('\n');
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let resp: IpcResponse =
        serde_json::from_str(line.trim()).context("parsing daemon IPC response")?;
    Ok(resp)
}

/// Ping an already-running `--settings` window to raise/focus itself.
pub fn try_focus_existing_settings() -> bool {
    let sock_path = Config::settings_socket_path();
    if let Ok(mut stream) = UnixStream::connect(&sock_path) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        if stream.write_all(b"focus\n").is_ok() {
            let _ = stream.flush();
            return true;
        }
    }
    false
}

pub fn spawn_server<F>(running: Arc<AtomicBool>, handler: F) -> Result<thread::JoinHandle<()>>
where
    F: Fn(IpcRequest) -> IpcResponse + Send + Sync + 'static,
{
    let runtime_dir = Config::runtime_dir();
    fs::create_dir_all(&runtime_dir)
        .with_context(|| format!("creating runtime dir {}", runtime_dir.display()))?;
    let sock_path = Config::socket_path();
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }

    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("binding IPC socket {}", sock_path.display()))?;
    listener.set_nonblocking(true)?;
    let handler = Arc::new(handler);

    let handle = thread::Builder::new()
        .name("kraken-ipc".into())
        .spawn(move || {
            while running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let h = Arc::clone(&handler);
                        thread::spawn(move || handle_client(stream, &*h));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => {
                        warn!("IPC accept error: {e}");
                        thread::sleep(Duration::from_millis(200));
                    }
                }
            }
            let _ = fs::remove_file(&sock_path);
            debug!("IPC server stopped");
        })?;

    Ok(handle)
}

fn handle_client<F>(mut stream: UnixStream, handler: &F)
where
    F: Fn(IpcRequest) -> IpcResponse,
{
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let mut line = String::new();
    let read_ok = {
        let mut reader = BufReader::new(&stream);
        reader.read_line(&mut line).is_ok()
    };
    if !read_ok || line.trim().is_empty() {
        return;
    }

    let response = match serde_json::from_str::<IpcRequest>(line.trim()) {
        Ok(req) => handler(req),
        Err(err) => IpcResponse::Error {
            message: format!("invalid request: {err}"),
        },
    };

    if let Ok(mut raw) = serde_json::to_string(&response) {
        raw.push('\n');
        let _ = stream.write_all(raw.as_bytes());
        let _ = stream.flush();
    }
}
