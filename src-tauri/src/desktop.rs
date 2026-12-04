//! Desktop-only behaviour: one running copy, start at login, and signed self-updates.
//!
//! Updates: every 6 hours (and on "Check now") the app asks the release feed for a newer
//! version, downloads it in the background and checks its signature against the public key
//! in `tauri.conf.json`. The window then offers "Restart to update". Builds without a public
//! key (local builds before the signing key exists) simply say updates are not set up.

use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Manager, Runtime};
#[cfg(target_os = "macos")]
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::sync::Mutex;

/// Passed by the login item so the app starts hidden in the tray.
pub const AUTOSTART_ARG: &str = "--autostart";
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct Updates {
    inner: Mutex<UpdateInfo>,
    ready: Mutex<Option<(Update, Vec<u8>)>>,
}

#[derive(Clone, Default, Serialize)]
pub struct UpdateInfo {
    /// "idle", "checking", "downloading", "ready", "none" (up to date) or "error".
    state: String,
    version: Option<String>,
    notes: Option<String>,
    last_checked: Option<String>,
    error: Option<String>,
}

#[derive(Serialize)]
pub struct Prefs {
    version: String,
    autostart: bool,
    /// False when this build has no update key, or it's a Linux .deb/.rpm install.
    updates_available: bool,
    /// Why updates are off, in plain words, when they are.
    updates_note: Option<String>,
    update: UpdateInfo,
}

pub fn plugins<R: Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    let autostart = tauri_plugin_autostart::Builder::new().args([AUTOSTART_ARG]);
    // The launcher choice only exists in the macOS build of the plugin.
    #[cfg(target_os = "macos")]
    let autostart = autostart.macos_launcher(MacosLauncher::LaunchAgent);
    builder
        // Must be first: a second launch hands over to the running copy and quits.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_window(app)))
        .plugin(autostart.build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .manage(Updates::default())
}

pub fn show_window<R: Runtime>(app: &AppHandle<R>) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

pub fn started_at_login() -> bool {
    std::env::args().any(|a| a == AUTOSTART_ARG)
}

fn update_key<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|u| u.get("pubkey"))
        .and_then(|k| k.as_str())
        .is_some_and(|k| !k.trim().is_empty())
}

/// None when this copy can update itself, otherwise the reason it can't.
fn updates_off_reason<R: Runtime>(app: &AppHandle<R>) -> Option<String> {
    if cfg!(target_os = "linux") && std::env::var_os("APPIMAGE").is_none() {
        return Some("Installed from a .deb or .rpm: updates come through your system's software updates.".into());
    }
    if !update_key(app) {
        return Some("This build isn't set up for updates. Download new versions from getclassets.com.".into());
    }
    None
}

pub async fn prefs<R: Runtime>(app: &AppHandle<R>) -> Result<Prefs, String> {
    let note = updates_off_reason(app);
    Ok(Prefs {
        version: app.package_info().version.to_string(),
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        updates_available: note.is_none(),
        updates_note: note,
        update: app.state::<Updates>().inner.lock().await.clone(),
    })
}

pub fn set_autostart<R: Runtime>(app: &AppHandle<R>, on: bool) -> Result<(), String> {
    let al = app.autolaunch();
    let r = if on { al.enable() } else { al.disable() };
    r.map_err(|e| format!("Couldn't change start at login: {e}"))
}

/// Turn "start at login" on once, after the first pairing. Later the person's choice wins.
/// Skipped for development builds so a debug binary never becomes a login item.
pub fn autostart_first_time<R: Runtime>(app: &AppHandle<R>, data_dir: &Path) {
    if cfg!(debug_assertions) {
        return;
    }
    let marker = data_dir.join("autostart-decided");
    if marker.exists() {
        return;
    }
    if set_autostart(app, true).is_ok() {
        let _ = std::fs::write(marker, b"1");
    }
}

async fn set_info<R: Runtime>(app: &AppHandle<R>, f: impl FnOnce(&mut UpdateInfo)) {
    let updates = app.state::<Updates>();
    let mut info = updates.inner.lock().await;
    f(&mut info);
}

/// Check the feed and, when there is a newer version, download and verify it.
pub async fn check<R: Runtime>(app: &AppHandle<R>) -> Result<UpdateInfo, String> {
    if let Some(note) = updates_off_reason(app) {
        return Err(note);
    }
    if app.state::<Updates>().ready.lock().await.is_some() {
        return Ok(app.state::<Updates>().inner.lock().await.clone());
    }
    set_info(app, |i| {
        i.state = "checking".into();
        i.error = None;
    })
    .await;
    let now = chrono::Local::now().to_rfc3339();
    let result = async {
        let updater = app.updater().map_err(|e| e.to_string())?;
        let Some(update) = updater.check().await.map_err(|e| e.to_string())? else {
            return Ok::<_, String>(None);
        };
        let (version, notes) = (update.version.clone(), update.body.clone());
        set_info(app, |i| {
            i.state = "downloading".into();
            i.version = Some(version.clone());
            i.notes = notes.clone();
        })
        .await;
        // Signature is checked here; a bad or missing signature fails the download.
        let bytes = update.download(|_, _| {}, || {}).await.map_err(|e| e.to_string())?;
        *app.state::<Updates>().ready.lock().await = Some((update, bytes));
        Ok(Some(()))
    }
    .await;
    set_info(app, |i| {
        i.last_checked = Some(now);
        match &result {
            Ok(Some(())) => i.state = "ready".into(),
            Ok(None) => {
                i.state = "none".into();
                i.version = None;
                i.notes = None;
            }
            Err(e) => {
                i.state = "error".into();
                i.error = Some(friendly(e));
            }
        }
    })
    .await;
    result.map(|_| ())?;
    Ok(app.state::<Updates>().inner.lock().await.clone())
}

fn friendly(e: &str) -> String {
    if e.contains("signature") {
        "The download didn't match Classets' signature, so it was thrown away.".into()
    } else if e.contains("error sending request") || e.contains("dns") || e.contains("connect") {
        "Couldn't reach the update server. Classets tries again later.".into()
    } else {
        format!("Couldn't check for updates: {e}")
    }
}

/// Install the downloaded update and start the new version.
pub async fn install<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let ready = app.state::<Updates>().ready.lock().await.take();
    let Some((update, bytes)) = ready else {
        return Err("No update is downloaded yet.".into());
    };
    // On Windows the installer takes over and closes this copy itself.
    update.install(bytes).map_err(|e| format!("The update couldn't be installed: {e}"))?;
    app.restart();
}

/// Background checks: once shortly after start, then every 6 hours.
pub fn spawn_checks<R: Runtime>(app: &AppHandle<R>) {
    if updates_off_reason(app).is_some() {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK_AFTER).await;
        loop {
            let _ = check(&app).await;
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}
