use crate::config::Config;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tracing::{debug, info};
use zbus::zvariant::OwnedValue;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NowPlayingInfo {
    pub playing: bool,
    pub player: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Local path to cached album art image, if available
    pub art_path: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct DesktopState {
    pub screen_locked: bool,
    pub sleeping: bool,
    pub now_playing: Option<NowPlayingInfo>,
}

impl DesktopState {
    pub fn is_idle_or_asleep(&self) -> bool {
        self.screen_locked || self.sleeping
    }
}

pub struct DesktopWatcher {
    state: Arc<Mutex<DesktopState>>,
}

impl DesktopWatcher {
    pub fn spawn<F>(running: Arc<AtomicBool>, on_power_change: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        let state = Arc::new(Mutex::new(DesktopState::default()));
        let state_clone = Arc::clone(&state);
        let cb = Arc::new(on_power_change);

        let _ = thread::Builder::new()
            .name("kraken-desktop".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(run_desktop_loop(running, state_clone, cb));
            });

        Self { state }
    }

    pub fn snapshot(&self) -> DesktopState {
        self.state.lock().unwrap().clone()
    }
}

async fn run_desktop_loop<F>(
    running: Arc<AtomicBool>,
    state: Arc<Mutex<DesktopState>>,
    on_power_change: Arc<F>,
) where
    F: Fn() + Send + Sync + 'static,
{
    let session = match zbus::Connection::session().await {
        Ok(c) => Some(c),
        Err(e) => {
            debug!("Session D-Bus unavailable for desktop watcher: {e}");
            None
        }
    };

    // Spawn PrepareForSleep listener on system bus if accessible
    if let Ok(sys_conn) = zbus::Connection::system().await {
        let sleep_state = Arc::clone(&state);
        let sleep_cb = Arc::clone(&on_power_change);
        let sleep_run = Arc::clone(&running);
        tokio::spawn(async move {
            let Ok(proxy) = zbus::Proxy::new(
                &sys_conn,
                "org.freedesktop.login1",
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
            )
            .await
            else {
                return;
            };
            let Ok(mut stream) = proxy.receive_signal("PrepareForSleep").await else {
                return;
            };
            use futures_util::StreamExt;
            while sleep_run.load(Ordering::Relaxed) {
                match stream.next().await {
                    Some(msg) => {
                        if let Ok(going_to_sleep) = msg.body().deserialize::<bool>() {
                            info!(
                                "logind PrepareForSleep({going_to_sleep})"
                            );
                            sleep_state.lock().unwrap().sleeping = going_to_sleep;
                            sleep_cb();
                        }
                    }
                    None => break,
                }
            }
        });
    }

    let mut art_cache: HashMap<String, Option<String>> = HashMap::new();

    while running.load(Ordering::Relaxed) {
        if let Some(conn) = &session {
            let locked = query_screensaver_active(conn).await.unwrap_or(false);
            let media = query_mpris_now_playing(conn, &mut art_cache).await;

            let mut power_changed = false;
            {
                let mut st = state.lock().unwrap();
                if st.screen_locked != locked {
                    info!("Screen lock state changed: locked={locked}");
                    st.screen_locked = locked;
                    power_changed = true;
                }
                st.now_playing = media;
            }
            if power_changed {
                on_power_change();
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn query_screensaver_active(conn: &zbus::Connection) -> Option<bool> {
    let proxy = zbus::Proxy::new(
        conn,
        "org.freedesktop.ScreenSaver",
        "/ScreenSaver",
        "org.freedesktop.ScreenSaver",
    )
    .await
    .ok()?;
    let active: bool = proxy.call("GetActive", &()).await.ok()?;
    Some(active)
}

async fn query_mpris_now_playing(
    conn: &zbus::Connection,
    art_cache: &mut HashMap<String, Option<String>>,
) -> Option<NowPlayingInfo> {
    let dbus_proxy = zbus::Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await
    .ok()?;
    let names: Vec<String> = dbus_proxy.call("ListNames", &()).await.ok()?;

    for name in names
        .into_iter()
        .filter(|n| n.starts_with("org.mpris.MediaPlayer2."))
    {
        let Ok(proxy) = zbus::Proxy::new(
            conn,
            name.as_str(),
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
        )
        .await
        else {
            continue;
        };

        let status: String = match proxy.get_property("PlaybackStatus").await {
            Ok(s) => s,
            Err(_) => continue,
        };
        if !status.eq_ignore_ascii_case("Playing") {
            continue;
        }

        let meta: HashMap<String, OwnedValue> = match proxy.get_property("Metadata").await {
            Ok(m) => m,
            Err(_) => continue,
        };

        let title = meta
            .get("xesam:title")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("")
            .trim()
            .to_string();
        if title.is_empty() {
            continue;
        }

        let artist = meta
            .get("xesam:artist")
            .and_then(|v| Vec::<String>::try_from(v.clone()).ok())
            .map(|v| v.join(", "))
            .or_else(|| {
                meta.get("xesam:artist")
                    .and_then(|v| <&str>::try_from(v).ok())
                    .map(str::to_string)
            })
            .unwrap_or_default();

        let album = meta
            .get("xesam:album")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("")
            .trim()
            .to_string();

        let art_url = meta
            .get("mpris:artUrl")
            .and_then(|v| <&str>::try_from(v).ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let art_path = art_url.and_then(|url| resolve_art_url(&url, art_cache));
        let identity = if let Ok(root_proxy) = zbus::Proxy::new(
            conn,
            name.as_str(),
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2",
        )
        .await
        {
            root_proxy
                .get_property::<String>("Identity")
                .await
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        let player = identity.unwrap_or_else(|| prettify_player_bus_name(&name));

        return Some(NowPlayingInfo {
            playing: true,
            player,
            title,
            artist,
            album,
            art_path,
        });
    }
    None
}

fn resolve_art_url(
    url: &str,
    cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    if let Some(local) = url.strip_prefix("file://") {
        let decoded = percent_decode(local);
        if PathBuf::from(&decoded).exists() {
            return Some(decoded);
        }
        return None;
    }
    if let Some(cached) = cache.get(url) {
        return cached.clone();
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        let art_dir = Config::runtime_dir().join("art");
        let _ = fs::create_dir_all(&art_dir);
        let mut hasher = DefaultHasher::new();
        url.hash(&mut hasher);
        let dest = art_dir.join(format!("{:016x}.img", hasher.finish()));
        if !dest.exists() {
            let ok = Command::new("curl")
                .args(["-fsSL", "--max-time", "3", "-o"])
                .arg(&dest)
                .arg(url)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                let _ = fs::remove_file(&dest);
                cache.insert(url.to_string(), None);
                return None;
            }
        }
        let path_str = dest.to_string_lossy().to_string();
        if cache.len() > 24 {
            cache.clear();
        }
        cache.insert(url.to_string(), Some(path_str.clone()));
        return Some(path_str);
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn prettify_player_bus_name(bus_name: &str) -> String {
    let raw = bus_name
        .strip_prefix("org.mpris.MediaPlayer2.")
        .unwrap_or(bus_name)
        .split('.')
        .next()
        .unwrap_or("Media");
    let trimmed = raw
        .strip_prefix("io_")
        .or_else(|| raw.strip_prefix("org_"))
        .or_else(|| raw.strip_prefix("com_"))
        .unwrap_or(raw);
    trimmed.replace('_', " ")
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
