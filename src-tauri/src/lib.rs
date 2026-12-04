//! Classets app shell: wraps the `classets-core` engine in Tauri commands, runs the sync
//! loop in the background, and (on desktop) lives in the system tray.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use classets_core::api::{Browse, Folder, Me, PendingPairing};
use classets_core::roots::Link;
use classets_core::{ActivityItem, Engine, EngineConfig, EngineError, EngineStatus, LocalFolder, PairStart, PairStatus, SyncReport};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager, State};
use tokio::sync::{oneshot, Mutex};

#[cfg(desktop)]
mod desktop;

const MAX_LOG: usize = 50;

#[derive(Default)]
struct AppState {
    engine: Mutex<Option<Arc<Engine>>>,
    stop: Mutex<Option<oneshot::Sender<()>>>,
    /// True from the moment the sync loop starts until it has fully ended.
    running: AtomicBool,
    paused: AtomicBool,
    /// True while a saved device is being reopened (the OS keychain may be asking first).
    starting: AtomicBool,
    me: Mutex<Option<Me>>,
    log: Mutex<Vec<LogEntry>>,
    data_dir: std::sync::OnceLock<PathBuf>,
}

#[derive(Clone, Serialize)]
struct LogEntry {
    at: String,
    text: String,
    ok: bool,
}

#[derive(Serialize)]
struct UiState {
    starting: bool,
    configured: bool,
    paired: bool,
    syncing: bool,
    paused: bool,
    os: &'static str,
    mobile: bool,
    server_url: Option<String>,
    device_name: Option<String>,
    sync_root: Option<String>,
    links: Vec<Link>,
    excluded: Vec<String>,
    default_device_name: String,
    default_sync_root: String,
    status: Option<EngineStatus>,
    me: Option<Me>,
    log: Vec<LogEntry>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn is_mobile() -> bool {
    cfg!(any(target_os = "ios", target_os = "android"))
}

fn data_dir(state: &AppState) -> PathBuf {
    state.data_dir.get().cloned().unwrap_or_else(|| PathBuf::from("."))
}

fn make_engine(config: EngineConfig) -> Result<Engine, EngineError> {
    // Unsigned local builds count as a new app on every rebuild, so the keychain asks again
    // each time. `CLASSETS_SECRET_STORE=file` keeps the keys in a 0600 file in the data dir.
    if std::env::var("CLASSETS_SECRET_STORE").as_deref() == Ok("file") {
        return Engine::new(config);
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let store = classets_core::KeyringStore::new(format!("app.classets.desktop:{}", config.data_dir.display()));
        return Engine::with_secret_store(config, Box::new(store));
    }
    #[allow(unreachable_code)]
    Engine::new(config)
}

async fn push_log(state: &AppState, text: String, ok: bool) {
    let mut log = state.log.lock().await;
    log.insert(0, LogEntry { at: chrono::Local::now().to_rfc3339(), text, ok });
    log.truncate(MAX_LOG);
}

fn describe(r: &SyncReport) -> String {
    let mut parts = vec![];
    if r.uploaded > 0 { parts.push(format!("{} uploaded", r.uploaded)); }
    if r.downloaded > 0 { parts.push(format!("{} downloaded", r.downloaded)); }
    if r.deleted > 0 { parts.push(format!("{} deleted", r.deleted)); }
    if r.conflicts > 0 { parts.push(format!("{} conflict copies kept", r.conflicts)); }
    if !r.errors.is_empty() { parts.push(format!("{} problems", r.errors.len())); }
    if parts.is_empty() { "Up to date".into() } else { parts.join(", ") }
}

/// Start the background sync loop (desktop only; phones never keep folders in sync).
async fn start_loop(app: &AppHandle, engine: Arc<Engine>) {
    if is_mobile() {
        return;
    }
    let state = app.state::<AppState>();
    if state.paused.load(Ordering::SeqCst) {
        return;
    }
    let mut stop = state.stop.lock().await;
    if stop.is_some() {
        return;
    }
    let (tx, rx) = oneshot::channel::<()>();
    *stop = Some(tx);
    let app = app.clone();
    // Background passes go to the window's activity list, same as "Sync now".
    let (rtx, mut rrx) = tokio::sync::mpsc::unbounded_channel::<SyncReport>();
    let log_app = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(r) = rrx.recv().await {
            let state = log_app.state::<AppState>();
            push_log(&state, describe(&r), r.errors.is_empty()).await;
            for e in &r.errors {
                push_log(&state, e.clone(), false).await;
            }
        }
    });
    tauri::async_runtime::spawn(async move {
        let shutdown = async move {
            let _ = rx.await;
        };
        app.state::<AppState>().running.store(true, Ordering::SeqCst);
        let result = engine
            .run_loop(shutdown, move |r| {
                let _ = rtx.send(r.clone());
            })
            .await;
        let state = app.state::<AppState>();
        *state.stop.lock().await = None;
        state.running.store(false, Ordering::SeqCst);
        if let Err(e) = result {
            let text = match &e {
                EngineError::Revoked { wipe: true } => "This device was revoked. Its synced files were removed.".to_string(),
                EngineError::Revoked { .. } => "This device was revoked on the web.".to_string(),
                other => format!("Sync stopped: {other}"),
            };
            push_log(&state, text, false).await;
        }
    });
}

async fn stop_loop(state: &AppState) {
    if let Some(tx) = state.stop.lock().await.take() {
        let _ = tx.send(());
    }
}

/// Stops the sync loop and waits (up to 30 s) until it has really ended.
async fn stop_loop_and_wait(state: &AppState) -> Result<(), String> {
    stop_loop(state).await;
    for _ in 0..600 {
        if !state.running.load(Ordering::SeqCst) {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Err("Syncing didn't stop in time. Try again in a moment.".into())
}

async fn engine(state: &AppState) -> Result<Arc<Engine>, String> {
    state.engine.lock().await.clone().ok_or_else(|| "Not set up yet".to_string())
}

#[tauri::command]
async fn app_state(state: State<'_, AppState>, app: AppHandle) -> Result<UiState, String> {
    let eng = state.engine.lock().await.clone();
    let home = app.path().home_dir().map_err(err)?;
    let default_root = if is_mobile() { data_dir(&state).join("files") } else { home.join("Classets") };
    let host = gethostname::gethostname().to_string_lossy().trim_end_matches(".local").to_string();
    // After a sign-out, offer the previous server and name again.
    let last: serde_json::Value = std::fs::read(data_dir(&state).join("last.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let last_str = |k: &str| last.get(k).and_then(|v| v.as_str()).map(str::to_string);
    Ok(UiState {
        starting: state.starting.load(Ordering::SeqCst),
        configured: eng.is_some(),
        paired: eng.as_ref().map(|e| e.is_paired()).unwrap_or(false),
        syncing: state.stop.lock().await.is_some(),
        paused: state.paused.load(Ordering::SeqCst),
        os: std::env::consts::OS,
        mobile: is_mobile(),
        server_url: eng.as_ref().map(|e| e.config().server_url.clone()).or_else(|| last_str("server_url")),
        device_name: eng.as_ref().map(|e| e.config().device_name.clone()).or_else(|| last_str("device_name")),
        sync_root: eng.as_ref().map(|e| e.config().sync_root.display().to_string()),
        links: eng.as_ref().map(|e| e.config().links.clone()).unwrap_or_default(),
        excluded: eng.as_ref().map(|e| e.config().excluded.clone()).unwrap_or_default(),
        default_device_name: if is_mobile() { (if cfg!(target_os = "ios") { "iPhone" } else { "Android phone" }).to_string() } else { host },
        default_sync_root: default_root.display().to_string(),
        status: eng.as_ref().map(|e| e.status()),
        me: state.me.lock().await.clone(),
        log: state.log.lock().await.clone(),
    })
}

#[tauri::command]
async fn configure(state: State<'_, AppState>, app: AppHandle, server_url: String, device_name: String, sync_root: String) -> Result<(), String> {
    let server_url = server_url.trim().trim_end_matches('/').to_string();
    if !(server_url.starts_with("https://") || server_url.starts_with("http://")) {
        return Err("The server address must start with https://".into());
    }
    let root = PathBuf::from(sync_root.trim());
    if !is_mobile() {
        classets_core::relocate::check_root(&root, app.path().home_dir().ok().as_deref(), &data_dir(&state))?;
    }
    std::fs::create_dir_all(&root).map_err(|e| format!("Can't use that folder: {e}"))?;
    let config = EngineConfig::new(server_url, root, data_dir(&state), device_name.trim().to_string());
    config.save().map_err(err)?;
    stop_loop(&state).await;
    *state.engine.lock().await = Some(Arc::new(make_engine(config).map_err(err)?));
    Ok(())
}

/// Opens the system folder picker. `None` when the person cancels.
#[cfg(desktop)]
#[tauri::command]
async fn choose_folder(app: AppHandle, start: Option<String>, title: Option<String>) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let (tx, rx) = oneshot::channel();
    let mut dialog = app.dialog().file().set_title(title.as_deref().unwrap_or("Choose the Classets folder"));
    if let Some(dir) = start.map(PathBuf::from) {
        // Open in the folder that holds the current choice, so it shows among its neighbours.
        if let Some(at) = dir.parent().filter(|p| p.is_dir()) {
            dialog = dialog.set_directory(at);
        }
    }
    dialog.pick_folder(move |p| {
        let _ = tx.send(p);
    });
    let picked = rx.await.map_err(err)?;
    Ok(picked.and_then(|p| p.into_path().ok()).map(|p| p.display().to_string()))
}

/// Whether a folder exists and how many (non-hidden) items it already has.
#[tauri::command]
fn folder_info(path: String) -> Result<classets_core::relocate::FolderInfo, String> {
    classets_core::relocate::folder_info(std::path::Path::new(path.trim())).map_err(err)
}

/// Moves the synced files to a new folder and keeps syncing from there.
#[cfg(desktop)]
#[tauri::command]
async fn move_sync_root(state: State<'_, AppState>, app: AppHandle, sync_root: String) -> Result<(), String> {
    use classets_core::relocate;
    let old_engine = engine(&state).await?;
    let old = old_engine.config().sync_root.clone();
    let new = PathBuf::from(sync_root.trim());
    relocate::check_root(&new, app.path().home_dir().ok().as_deref(), &data_dir(&state))?;
    relocate::check_move(&old, &new)?;

    stop_loop_and_wait(&state).await?;
    let moved = {
        let _hold = old_engine.hold().await;
        let (from, to) = (old.clone(), new.clone());
        tauri::async_runtime::spawn_blocking(move || relocate::move_root(&from, &to)).await.map_err(err)?
    };
    let result = match moved {
        Ok(()) => {
            let mut config = old_engine.config().clone();
            config.sync_root = new.clone();
            config.save().map_err(err)?;
            let eng = Arc::new(make_engine(config).map_err(err)?);
            *state.engine.lock().await = Some(eng);
            push_log(&state, format!("Sync folder moved to {}", new.display()), true).await;
            Ok(())
        }
        Err(e) => Err(format!("Couldn't move the files: {e}. Nothing was changed.")),
    };
    // Keep syncing either way (from the new place, or the old one if the move failed).
    if let Ok(eng) = engine(&state).await {
        if eng.is_paired() {
            start_loop(&app, eng).await;
        }
    }
    result
}

/// Stops syncing, changes the engine's folders with `change` (which saves the new config),
/// opens a new engine with it and syncs again. Syncing restarts even when `change` fails.
#[cfg(desktop)]
async fn reconfigure(
    state: &AppState,
    app: &AppHandle,
    change: impl FnOnce(&Engine) -> Result<EngineConfig, String> + Send + 'static,
) -> Result<(), String> {
    let old = engine(state).await?;
    stop_loop_and_wait(state).await?;
    let changed = {
        let _hold = old.hold().await;
        let eng = old.clone();
        tauri::async_runtime::spawn_blocking(move || change(&eng)).await.map_err(err)?
    };
    let result = match changed {
        Ok(config) => match make_engine(config) {
            Ok(e) => {
                *state.engine.lock().await = Some(Arc::new(e));
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        },
        Err(e) => Err(e),
    };
    if let Ok(eng) = engine(state).await {
        if eng.is_paired() {
            start_loop(app, eng).await;
        }
    }
    result
}

/// Links a folder anywhere on this computer as the top-level Classets folder `folder`.
#[cfg(desktop)]
#[tauri::command]
async fn link_folder(state: State<'_, AppState>, app: AppHandle, folder: String, path: String) -> Result<(), String> {
    let folder = folder.trim().to_string();
    classets_core::roots::check_name(&folder)?;
    let path = PathBuf::from(path.trim());
    classets_core::relocate::check_root(&path, app.path().home_dir().ok().as_deref(), &data_dir(&state))?;
    let eng = engine(&state).await?;
    let api = eng.api().map_err(err)?;
    let server = api.folders().await.map_err(|e| format!("Can't reach Classets to check the folder: {e}"))?;
    if !server.iter().any(|f| f.path.trim_matches('/') == folder) {
        // A new top-level folder: only owners and admins can make one.
        let me = api.me().await.map_err(err)?;
        if !matches!(me.role.as_str(), "owner" | "admin") {
            return Err(format!("There's no “{folder}” folder you can sync, and only owners and admins can add new top-level folders. Pick an existing folder's name, or ask an admin."));
        }
    } else if server.iter().any(|f| f.path.trim_matches('/') == folder && f.mode != "sync") {
        return Err(format!("“{folder}” is set not to sync on this device. Change it on the web under Devices first."));
    }
    let shown = path.display().to_string();
    let name = folder.clone();
    reconfigure(&state, &app, move |e| e.link_folder(&name, &path, &server)).await?;
    push_log(&state, format!("“{folder}” now syncs with {shown}"), true).await;
    Ok(())
}

/// Stops syncing a linked folder here; its files stay on disk and in Classets.
#[cfg(desktop)]
#[tauri::command]
async fn unlink_folder(state: State<'_, AppState>, app: AppHandle, folder: String) -> Result<(), String> {
    let name = folder.clone();
    reconfigure(&state, &app, move |e| e.unlink_folder(&name)).await?;
    push_log(&state, format!("“{folder}” no longer syncs on this computer. Its files were kept."), true).await;
    Ok(())
}

/// Syncs a folder that was unlinked into the main Classets folder again.
#[cfg(desktop)]
#[tauri::command]
async fn include_folder(state: State<'_, AppState>, app: AppHandle, folder: String) -> Result<(), String> {
    let name = folder.clone();
    reconfigure(&state, &app, move |e| e.include_folder(&name)).await?;
    push_log(&state, format!("“{folder}” syncs into the Classets folder again."), true).await;
    Ok(())
}

/// Recent file activity, newest first.
#[tauri::command]
async fn activity(state: State<'_, AppState>, limit: Option<usize>) -> Result<Vec<ActivityItem>, String> {
    Ok(engine(&state).await?.activity(limit.unwrap_or(100)))
}

/// Files and bytes on this computer per top-level folder.
#[tauri::command]
async fn local_folders(state: State<'_, AppState>) -> Result<Vec<LocalFolder>, String> {
    engine(&state).await?.local_folders().map_err(err)
}

/// Opens a folder in Finder / Explorer.
#[tauri::command]
async fn open_path(app: AppHandle, path: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener().open_path(path, None::<&str>).map_err(err)
}

#[tauri::command]
async fn pair_start(state: State<'_, AppState>) -> Result<PairStart, String> {
    engine(&state).await?.pair_start().await.map_err(err)
}

/// Returns "pending", "approved" or the reason it ended.
#[tauri::command]
async fn pair_poll(state: State<'_, AppState>, app: AppHandle) -> Result<String, String> {
    let eng = engine(&state).await?;
    match eng.pair_poll().await.map_err(err)? {
        PairStatus::Pending => Ok("pending".into()),
        PairStatus::Approved { .. } => {
            if let Ok(api) = eng.api() {
                *state.me.lock().await = api.me().await.ok();
            }
            push_log(&state, "This device was approved.".into(), true).await;
            #[cfg(desktop)]
            desktop::autostart_first_time(&app, &data_dir(&state));
            start_loop(&app, eng).await;
            Ok("approved".into())
        }
        PairStatus::Expired { reason } => Ok(reason),
    }
}

#[tauri::command]
async fn sync_now(state: State<'_, AppState>) -> Result<SyncReport, String> {
    let eng = engine(&state).await?;
    match eng.sync_once().await {
        Ok(r) => {
            push_log(&state, describe(&r), r.errors.is_empty()).await;
            for e in &r.errors {
                push_log(&state, e.clone(), false).await;
            }
            Ok(r)
        }
        Err(e) => {
            push_log(&state, e.to_string(), false).await;
            Err(err(e))
        }
    }
}

#[tauri::command]
async fn set_paused(state: State<'_, AppState>, app: AppHandle, paused: bool) -> Result<(), String> {
    state.paused.store(paused, Ordering::SeqCst);
    if paused {
        stop_loop(&state).await;
        push_log(&state, "Syncing paused.".into(), true).await;
    } else if let Ok(eng) = engine(&state).await {
        push_log(&state, "Syncing resumed.".into(), true).await;
        start_loop(&app, eng).await;
    }
    Ok(())
}

#[tauri::command]
async fn me(state: State<'_, AppState>) -> Result<Me, String> {
    let m = engine(&state).await?.api().map_err(err)?.me().await.map_err(err)?;
    *state.me.lock().await = Some(m.clone());
    Ok(m)
}

#[tauri::command]
async fn folders(state: State<'_, AppState>) -> Result<Vec<Folder>, String> {
    engine(&state).await?.api().map_err(err)?.folders().await.map_err(err)
}

#[tauri::command]
async fn browse(state: State<'_, AppState>, path: String) -> Result<Browse, String> {
    engine(&state).await?.api().map_err(err)?.browse(&path).await.map_err(err)
}

/// A one-file link for downloading or opening a file (opened by the system browser).
#[tauri::command]
async fn download_link(state: State<'_, AppState>, version_id: i64) -> Result<String, String> {
    Ok(engine(&state).await?.api().map_err(err)?.download_url(version_id).await.map_err(err)?.url)
}

/// Upload bytes picked in the app (phone photos, files) into a folder.
#[tauri::command]
async fn upload_bytes(state: State<'_, AppState>, folder: String, name: String, bytes: Vec<u8>) -> Result<String, String> {
    use classets_core::api::{FileIntent, IntentResponse};
    let eng = engine(&state).await?;
    let api = eng.api().map_err(err)?;
    let name = name.replace(['/', '\\'], "_");
    let tmp = data_dir(&state).join(format!("upload-{}.tmp", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
    tokio::fs::write(&tmp, &bytes).await.map_err(err)?;
    let sha = hex::encode(Sha256::digest(&bytes));
    let intent = FileIntent {
        path: format!("{}/{}", folder.trim_end_matches('/'), name),
        sha256: sha,
        size: bytes.len() as u64,
        modified_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        base_version_id: None,
    };
    let result = async {
        match api.file_intent(&intent).await.map_err(err)? {
            IntentResponse::Done { .. } => Ok::<_, String>(()),
            IntentResponse::Upload { upload_id, url, method, headers, .. } => {
                api.upload(&method, &url, &headers, &tmp).await.map_err(err)?;
                api.file_commit(&upload_id).await.map_err(err)?;
                Ok(())
            }
        }
    }
    .await;
    let _ = tokio::fs::remove_file(&tmp).await;
    result.map(|_| intent.path)
}

#[tauri::command]
async fn pending_pairings(state: State<'_, AppState>) -> Result<Vec<PendingPairing>, String> {
    engine(&state).await?.api().map_err(err)?.pending_pairings().await.map_err(err)
}

#[tauri::command]
async fn lookup_pairing(state: State<'_, AppState>, code: String) -> Result<PendingPairing, String> {
    engine(&state).await?.api().map_err(err)?.lookup_pairing(&code).await.map_err(err)
}

#[tauri::command]
async fn decide_pairing(state: State<'_, AppState>, code: String, approve: bool) -> Result<(), String> {
    let api = engine(&state).await?.api().map_err(err)?;
    if approve {
        api.approve_pairing(&code).await.map_err(err)?;
    } else {
        api.deny_pairing(&code).await.map_err(err)?;
    }
    Ok(())
}

#[tauri::command]
async fn sign_out(state: State<'_, AppState>) -> Result<(), String> {
    stop_loop(&state).await;
    if let Some(eng) = state.engine.lock().await.take() {
        eng.sign_out().map_err(err)?;
    }
    *state.me.lock().await = None;
    // Keep the server and name so pairing again only needs a tap; drop the rest.
    let dir = data_dir(&state);
    if let Ok(c) = EngineConfig::load(&dir) {
        let last = serde_json::json!({ "server_url": c.server_url, "device_name": c.device_name });
        let _ = std::fs::write(dir.join("last.json"), last.to_string());
    }
    let _ = std::fs::remove_file(dir.join("config.json"));
    Ok(())
}

#[cfg(desktop)]
#[tauri::command]
async fn prefs(app: AppHandle) -> Result<desktop::Prefs, String> {
    desktop::prefs(&app).await
}

#[cfg(desktop)]
#[tauri::command]
fn set_autostart(app: AppHandle, on: bool) -> Result<(), String> {
    desktop::set_autostart(&app, on)?;
    // The person decided; don't turn it back on by itself later.
    let _ = std::fs::write(data_dir(&app.state::<AppState>()).join("autostart-decided"), b"1");
    Ok(())
}

#[cfg(desktop)]
#[tauri::command]
async fn check_update(app: AppHandle) -> Result<desktop::Prefs, String> {
    desktop::check(&app).await?;
    desktop::prefs(&app).await
}

#[cfg(desktop)]
#[tauri::command]
async fn install_update(app: AppHandle) -> Result<(), String> {
    desktop::install(&app).await
}

#[cfg(desktop)]
fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    use tauri::tray::TrayIconBuilder;

    let open = MenuItem::with_id(app, "open", "Open Classets", true, None::<&str>)?;
    let sync = MenuItem::with_id(app, "sync", "Sync now", true, None::<&str>)?;
    let pause = MenuItem::with_id(app, "pause", "Pause / resume syncing", true, None::<&str>)?;
    let folder = MenuItem::with_id(app, "folder", "Open Classets folder", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Classets", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &sync, &pause, &folder, &PredefinedMenuItem::separator(app)?, &quit])?;

    TrayIconBuilder::with_id("main")
        .icon(app.default_window_icon().cloned().expect("app icon"))
        .tooltip("Classets")
        .menu(&menu)
        .on_menu_event(|app, event| {
            let app = app.clone();
            match event.id.as_ref() {
                "open" => desktop::show_window(&app),
                "sync" => {
                    tauri::async_runtime::spawn(async move {
                        let state = app.state::<AppState>();
                        if let Ok(eng) = engine(&state).await {
                            let r = eng.sync_once().await;
                            push_log(&state, r.map(|r| describe(&r)).unwrap_or_else(|e| e.to_string()), true).await;
                        }
                    });
                }
                "pause" => {
                    tauri::async_runtime::spawn(async move {
                        let state = app.state::<AppState>();
                        let now = !state.paused.load(Ordering::SeqCst);
                        state.paused.store(now, Ordering::SeqCst);
                        if now {
                            stop_loop(&state).await;
                        } else if let Ok(eng) = engine(&state).await {
                            start_loop(&app, eng).await;
                        }
                    });
                }
                "folder" => {
                    tauri::async_runtime::spawn(async move {
                        let state = app.state::<AppState>();
                        if let Ok(eng) = engine(&state).await {
                            use tauri_plugin_opener::OpenerExt;
                            let _ = app.opener().open_path(eng.config().sync_root.display().to_string(), None::<&str>);
                        }
                    });
                }
                "quit" => app.exit(0),
                _ => {}
            }
        })
        .build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(desktop)]
    let builder = desktop::plugins(builder);
    builder
        .plugin(tauri_plugin_opener::init())
        .manage(AppState::default())
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            let state = app.state::<AppState>();
            let _ = state.data_dir.set(dir.clone());

            // Resume a configured device off the main thread: reading the device key from the
            // OS keychain can wait on a system prompt, and the window must stay responsive.
            if let Ok(mut config) = EngineConfig::load(&dir) {
                config.data_dir = dir.clone();
                state.starting.store(true, Ordering::SeqCst);
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let made = tauri::async_runtime::spawn_blocking(move || {
                        // Reads the saved secrets once here (they are then kept in memory).
                        make_engine(config).inspect(|e| {
                            let _ = e.is_paired();
                        })
                    })
                    .await;
                    let state = handle.state::<AppState>();
                    if let Ok(Ok(eng)) = made {
                        let eng = Arc::new(eng);
                        *state.engine.lock().await = Some(eng.clone());
                        state.starting.store(false, Ordering::SeqCst);
                        if eng.is_paired() {
                            if let Ok(api) = eng.api() {
                                *state.me.lock().await = api.me().await.ok();
                            }
                            start_loop(&handle, eng).await;
                        }
                    } else {
                        state.starting.store(false, Ordering::SeqCst);
                        push_log(&state, "Could not open this device's saved key.".into(), false).await;
                    }
                });
            }

            #[cfg(desktop)]
            {
                setup_tray(app)?;
                // Started by the login item, Classets stays in the tray until someone opens it.
                // The window is created visible on purpose: on macOS a window created hidden
                // never draws its page when shown later, so we hide it here instead.
                if desktop::started_at_login() {
                    if let Some(w) = app.get_webview_window("main") {
                        let _ = w.hide();
                    }
                }
                desktop::spawn_checks(app.handle());
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps Classets syncing in the tray.
            #[cfg(desktop)]
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
            #[cfg(not(desktop))]
            let _ = (window, event);
        })
        .invoke_handler(tauri::generate_handler![
            app_state,
            configure,
            pair_start,
            pair_poll,
            sync_now,
            set_paused,
            me,
            folders,
            browse,
            download_link,
            upload_bytes,
            pending_pairings,
            lookup_pairing,
            decide_pairing,
            sign_out,
            folder_info,
            activity,
            local_folders,
            open_path,
            #[cfg(desktop)]
            link_folder,
            #[cfg(desktop)]
            unlink_folder,
            #[cfg(desktop)]
            include_folder,
            #[cfg(desktop)]
            choose_folder,
            #[cfg(desktop)]
            move_sync_root,
            #[cfg(desktop)]
            prefs,
            #[cfg(desktop)]
            set_autostart,
            #[cfg(desktop)]
            check_update,
            #[cfg(desktop)]
            install_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running the Classets app");
}
