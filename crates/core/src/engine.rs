//! The sync engine: pairing, one-pass two-way sync, and the watch loop.
//!
//! A pass pulls remote changes first (from the stored `/changes` cursor), then scans the
//! sync root and pushes local new/changed/deleted files. When both sides changed a file,
//! both copies are kept: the local one is renamed to a conflict copy and uploaded as new.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{NaiveDate, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::api::{
    ApiClient, ApiError, Change, DeviceAuth, FileIntent, Folder, Heartbeat, IntentResponse,
    PairPoll, PairStartRequest,
};
use crate::crypto::{CryptoError, DeviceKey};
use crate::direct::{self, DirectError, DirectNode};
use crate::index::{FileRow, Index};
use crate::roots::{self, Link, Roots, top};
use crate::scan::{self, Known, LocalFile, normalize};
use crate::secrets::{CachedStore, FileStore, SecretError, SecretStore, keys};

const CURSOR_KEY: &str = "cursor";
const LAST_SYNC_KEY: &str = "last_sync";
const LAST_REPORT_KEY: &str = "last_report";
const ACTIVITY_KEY: &str = "activity";
/// Top-level folders whose changes are fetched again from the start (just linked or re-included).
const REPLAY_KEY: &str = "replay";
const MAX_ACTIVITY: usize = 200;
const CHANGES_PAGE: u32 = 500;
const IDLE_WAIT: Duration = Duration::from_secs(30);
const DEBOUNCE: Duration = Duration::from_millis(1500);

/// Engine failures that stop a pass. Per-file problems go into [`SyncReport::errors`].
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("this device is not paired")]
    NotPaired,
    #[error("no pairing in progress; call pair_start first")]
    NoPairing,
    #[error("device revoked (synced files wiped: {wipe})")]
    Revoked { wipe: bool },
    #[error(transparent)]
    Api(ApiError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("index: {0}")]
    Index(#[from] rusqlite::Error),
    #[error(transparent)]
    Secrets(#[from] SecretError),
    #[error("device key: {0}")]
    Crypto(#[from] CryptoError),
    #[error("file watcher: {0}")]
    Watch(#[from] notify::Error),
    #[error("config: {0}")]
    Config(String),
    /// The file lives on devices only and none that has it is reachable now; retried later.
    #[error("waiting for a device that has it ({0})")]
    Waiting(String),
}

impl From<ApiError> for EngineError {
    fn from(e: ApiError) -> Self {
        match e {
            ApiError::Revoked { wipe } => EngineError::Revoked { wipe },
            other => EngineError::Api(other),
        }
    }
}

impl EngineError {
    /// True when the pass must stop (auth lost, local storage broken).
    fn is_fatal(&self) -> bool {
        matches!(
            self,
            EngineError::NotPaired
                | EngineError::Revoked { .. }
                | EngineError::Api(ApiError::Unauthorized)
                | EngineError::Index(_)
                | EngineError::Secrets(_)
        )
    }
}

/// Engine settings. Saved as `config.json` in the data dir after pairing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EngineConfig {
    /// Server origin, e.g. `https://classets.example.com` (the client adds `/api/v1`).
    pub server_url: String,
    /// Local folder that mirrors the workspace.
    pub sync_root: PathBuf,
    /// Engine state: `index.db`, `secrets.json`, `config.json`.
    pub data_dir: PathBuf,
    /// Device name shown on the web and used in conflict copies.
    pub device_name: String,
    /// Top-level Classets folders kept somewhere else on this computer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    /// Top-level Classets folders this computer leaves out (unlinked ones).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<String>,
}

impl EngineConfig {
    /// A config with no linked folders.
    pub fn new(server_url: String, sync_root: PathBuf, data_dir: PathBuf, device_name: String) -> Self {
        Self {
            server_url,
            sync_root,
            data_dir,
            device_name,
            links: vec![],
            excluded: vec![],
        }
    }

    /// Where each Classets folder lives on disk.
    pub fn roots(&self) -> Roots {
        Roots::new(self.sync_root.clone(), self.links.clone(), self.excluded.clone())
    }

    fn file(data_dir: &Path) -> PathBuf {
        data_dir.join("config.json")
    }

    /// Loads `config.json` from `data_dir`.
    pub fn load(data_dir: &Path) -> Result<Self, EngineError> {
        let bytes = std::fs::read(Self::file(data_dir))?;
        serde_json::from_slice(&bytes).map_err(|e| EngineError::Config(e.to_string()))
    }

    /// Writes `config.json` into the data dir.
    pub fn save(&self) -> Result<(), EngineError> {
        std::fs::create_dir_all(&self.data_dir)?;
        let json =
            serde_json::to_vec_pretty(self).map_err(|e| EngineError::Config(e.to_string()))?;
        std::fs::write(Self::file(&self.data_dir), json)?;
        Ok(())
    }
}

/// What the person sees while pairing.
#[derive(Debug, Clone, Serialize)]
pub struct PairStart {
    pub user_code: String,
    pub verification_url: String,
    /// Seconds until the code expires.
    pub expires_in: u64,
    /// Seconds to wait between polls.
    pub interval: u64,
}

/// Outcome of [`Engine::pair_poll`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum PairStatus {
    Pending,
    Approved {
        device_id: String,
    },
    /// Expired, denied or already claimed (`reason` is the server's status).
    Expired {
        reason: String,
    },
}

/// Result of one sync pass.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncReport {
    pub uploaded: u32,
    pub downloaded: u32,
    pub deleted: u32,
    pub conflicts: u32,
    /// Files that only another device has, none of which is reachable right now.
    #[serde(default)]
    pub waiting: u32,
    pub errors: Vec<String>,
}

/// One thing that happened to a file, newest first in [`Engine::activity`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActivityItem {
    /// ISO-8601 UTC.
    pub at: String,
    /// `uploaded`, `downloaded`, `removed` (deleted here because it went elsewhere),
    /// `deleted` (deleted here, so deleted in Classets), `conflict`, `folder`.
    pub kind: String,
    pub path: String,
    #[serde(default)]
    pub size: u64,
}

/// What the current pass is doing, for a progress bar.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct SyncProgress {
    /// True while a pass runs.
    pub active: bool,
    /// `checking`, `downloading` or `uploading`.
    pub phase: String,
    /// Files this pass plans to move, and how many have finished.
    pub files_total: u32,
    pub files_done: u32,
    pub bytes_total: u64,
    pub bytes_done: u64,
    /// The file moving right now.
    pub current: Option<String>,
}

/// A file found on disk that doesn't sync, and why.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NotSynced {
    pub path: String,
    pub reason: String,
}

/// Files and bytes this computer holds per top-level folder.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LocalFolder {
    pub folder: String,
    pub files: u64,
    pub bytes: u64,
}

/// Snapshot for the UI.
#[derive(Debug, Clone, Serialize)]
pub struct EngineStatus {
    pub paired: bool,
    pub device_id: Option<String>,
    /// ISO-8601 UTC time of the last completed pass.
    pub last_sync: Option<String>,
    pub last_report: Option<SyncReport>,
    /// Last pass-stopping error, if the last attempt failed.
    pub last_error: Option<String>,
    pub progress: SyncProgress,
    /// Files on disk that don't sync, from the last pass.
    pub not_synced: Vec<NotSynced>,
    /// Linked folders whose place on disk isn't there now (a drive that isn't plugged in).
    pub offline: Vec<String>,
}

/// The sync engine. Cheap to share behind an `Arc`; passes are serialised internally.
pub struct Engine {
    config: EngineConfig,
    http: reqwest::Client,
    secrets: Box<dyn SecretStore>,
    index: Mutex<Index>,
    last_error: Mutex<Option<String>>,
    pass_lock: tokio::sync::Mutex<()>,
    /// Direct sync endpoint while [`Engine::run_loop`] runs.
    direct: Mutex<Option<Arc<DirectNode>>>,
    roots: Roots,
    activity: Mutex<VecDeque<ActivityItem>>,
    progress: Mutex<SyncProgress>,
    /// Bytes of the file moving right now.
    inflight: Arc<AtomicU64>,
    not_synced: Mutex<Vec<NotSynced>>,
}

impl Engine {
    /// Opens the engine with a [`FileStore`] for secrets in the data dir.
    pub fn new(config: EngineConfig) -> Result<Self, EngineError> {
        let store = FileStore::in_dir(&config.data_dir);
        Self::with_secret_store(config, Box::new(store))
    }

    /// Opens the engine with a custom secret store (e.g. `KeyringStore`).
    pub fn with_secret_store(
        config: EngineConfig,
        secrets: Box<dyn SecretStore>,
    ) -> Result<Self, EngineError> {
        let secrets: Box<dyn SecretStore> = Box::new(CachedStore::new(secrets));
        std::fs::create_dir_all(&config.data_dir)?;
        let index = Index::open(&config.data_dir.join("index.db"))?;
        let activity: VecDeque<ActivityItem> = index
            .get_state(ACTIVITY_KEY)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let http = reqwest::Client::builder()
            .user_agent(concat!("classets/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| EngineError::Api(ApiError::Network(e.to_string())))?;
        Ok(Self {
            http,
            secrets,
            index: Mutex::new(index),
            last_error: Mutex::new(None),
            pass_lock: tokio::sync::Mutex::new(()),
            direct: Mutex::new(None),
            roots: config.roots(),
            activity: Mutex::new(activity),
            progress: Mutex::new(SyncProgress::default()),
            inflight: Arc::new(AtomicU64::new(0)),
            not_synced: Mutex::new(vec![]),
            config,
        })
    }

    /// The engine's configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    // ---- pairing ----

    /// Creates a device key and starts pairing. Show `user_code` and `verification_url`.
    pub async fn pair_start(&self) -> Result<PairStart, EngineError> {
        let key = DeviceKey::generate();
        let os = std::env::consts::OS.to_string();
        let kind = if matches!(os.as_str(), "ios" | "android") {
            "mobile"
        } else {
            "desktop"
        };
        let req = PairStartRequest {
            name: self.config.device_name.clone(),
            os,
            app_version: crate::version().to_string(),
            public_key: key.public_key_b64(),
            kind: kind.to_string(),
        };
        let resp = ApiClient::new(self.http.clone(), &self.config.server_url)?
            .pair_start(&req)
            .await?;
        for k in [keys::DEVICE_ID, keys::TOKEN] {
            self.secrets.delete(k)?;
        }
        self.secrets
            .set(keys::DEVICE_SECRET_KEY, &key.secret_b64())?;
        self.secrets.set(keys::PAIRING_ID, &resp.pairing_id)?;
        self.secrets
            .set(keys::SERVER_URL, &self.config.server_url)?;
        Ok(PairStart {
            user_code: resp.user_code,
            verification_url: resp.verification_url,
            expires_in: resp.expires_in,
            interval: resp.interval,
        })
    }

    /// Polls the pairing once. On approval stores device id + token (the key is already stored).
    pub async fn pair_poll(&self) -> Result<PairStatus, EngineError> {
        let pairing_id = self
            .secrets
            .get(keys::PAIRING_ID)?
            .ok_or(EngineError::NoPairing)?;
        let api = ApiClient::new(self.http.clone(), &self.server_url()?)?;
        match api.pair_poll(&pairing_id).await? {
            PairPoll::Pending => Ok(PairStatus::Pending),
            PairPoll::Approved {
                device_id, token, ..
            } => {
                self.secrets.set(keys::DEVICE_ID, &device_id)?;
                self.secrets.set(keys::TOKEN, &token)?;
                self.secrets.delete(keys::PAIRING_ID)?;
                self.with_index(|i| i.clear())?;
                Ok(PairStatus::Approved { device_id })
            }
            PairPoll::Gone { status } => {
                self.secrets.delete(keys::PAIRING_ID)?;
                self.secrets.delete(keys::DEVICE_SECRET_KEY)?;
                Ok(PairStatus::Expired { reason: status })
            }
        }
    }

    /// True when a device id, token and key are stored.
    pub fn is_paired(&self) -> bool {
        self.auth().is_ok()
    }

    /// A signed API client for this device.
    pub fn api(&self) -> Result<ApiClient, EngineError> {
        Ok(ApiClient::new(self.http.clone(), &self.server_url()?)?
            .with_auth(self.auth()?)
            .with_progress(self.inflight.clone()))
    }

    // ---- status ----

    /// Paired state plus the last pass's time and report.
    pub fn status(&self) -> EngineStatus {
        let auth = self.auth().ok();
        let last_sync = self
            .with_index(|i| i.get_state(LAST_SYNC_KEY))
            .ok()
            .flatten();
        let last_report = self
            .with_index(|i| i.get_state(LAST_REPORT_KEY))
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok());
        EngineStatus {
            paired: auth.is_some(),
            device_id: auth.map(|a| a.device_id),
            last_sync,
            last_report,
            last_error: lock(&self.last_error).clone(),
            progress: self.progress(),
            not_synced: lock(&self.not_synced).clone(),
            offline: self
                .roots
                .links()
                .iter()
                .filter(|l| !l.path.is_dir())
                .map(|l| l.folder.clone())
                .collect(),
        }
    }

    /// Where each Classets folder lives on disk.
    pub fn roots(&self) -> &Roots {
        &self.roots
    }

    /// What the running pass is doing (counts include the file moving now).
    pub fn progress(&self) -> SyncProgress {
        let mut p = lock(&self.progress).clone();
        if p.current.is_some() {
            p.bytes_done += self.inflight.load(Ordering::Relaxed);
            p.bytes_done = p.bytes_done.min(p.bytes_total.max(p.bytes_done));
        }
        p
    }

    /// Recent file activity, newest first.
    pub fn activity(&self, limit: usize) -> Vec<ActivityItem> {
        lock(&self.activity).iter().take(limit).cloned().collect()
    }

    /// Files and bytes held on this computer, per top-level folder.
    pub fn local_folders(&self) -> Result<Vec<LocalFolder>, EngineError> {
        let mut by: std::collections::BTreeMap<String, (u64, u64)> = Default::default();
        for r in self.with_index(|i| i.all())? {
            if r.synced_sha256.is_none() {
                continue;
            }
            let e = by.entry(top(&r.path).to_string()).or_default();
            e.0 += 1;
            e.1 += r.size;
        }
        Ok(by
            .into_iter()
            .map(|(folder, (files, bytes))| LocalFolder { folder, files, bytes })
            .collect())
    }

    fn note(&self, kind: &str, path: &str, size: u64) {
        let mut a = lock(&self.activity);
        a.push_front(ActivityItem {
            at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            kind: kind.into(),
            path: path.into(),
            size,
        });
        a.truncate(MAX_ACTIVITY);
    }

    fn save_activity(&self) {
        let json = serde_json::to_string(&*lock(&self.activity)).unwrap_or_default();
        let _ = self.with_index(|i| i.set_state(ACTIVITY_KEY, &json));
    }

    fn plan(&self, files: u32, bytes: u64) {
        let mut p = lock(&self.progress);
        p.files_total += files;
        p.bytes_total += bytes;
    }

    fn phase(&self, phase: &str) {
        lock(&self.progress).phase = phase.into();
    }

    fn begin_file(&self, path: &str) {
        self.inflight.store(0, Ordering::Relaxed);
        lock(&self.progress).current = Some(path.into());
    }

    fn end_file(&self, size: u64) {
        self.inflight.store(0, Ordering::Relaxed);
        let mut p = lock(&self.progress);
        p.current = None;
        p.files_done += 1;
        p.bytes_done += size;
    }

    // ---- sync ----

    /// Waits for a running pass to end, then keeps new passes from starting until the guard
    /// is dropped (used while the sync folder moves).
    pub async fn hold(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.pass_lock.lock().await
    }

    /// One full pass: pull remote changes, then push local changes.
    pub async fn sync_once(&self) -> Result<SyncReport, EngineError> {
        let _pass = self.pass_lock.lock().await;
        *lock(&self.progress) = SyncProgress {
            active: true,
            phase: "checking".into(),
            ..Default::default()
        };
        let result = self.pass().await;
        *lock(&self.progress) = SyncProgress::default();
        self.inflight.store(0, Ordering::Relaxed);
        self.save_activity();
        match &result {
            Ok(report) => {
                let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
                let json = serde_json::to_string(report).unwrap_or_default();
                self.with_index(|i| {
                    i.set_state(LAST_SYNC_KEY, &now)?;
                    i.set_state(LAST_REPORT_KEY, &json)
                })?;
                *lock(&self.last_error) = None;
            }
            Err(EngineError::Revoked { wipe }) => {
                self.handle_revoked(*wipe)?;
                *lock(&self.last_error) = Some(format!("device revoked (wipe: {wipe})"));
            }
            Err(e) => *lock(&self.last_error) = Some(e.to_string()),
        }
        result
    }

    /// Sends a heartbeat with the local byte count.
    pub async fn heartbeat(&self) -> Result<(), EngineError> {
        let local_bytes = self.with_index(|i| i.total_bytes())?;
        let hb = Heartbeat {
            pending_up: 0,
            pending_down: 0,
            local_bytes,
        };
        let api = self.api()?;
        match api.heartbeat(&hb).await {
            Ok(()) => {
                self.direct_hello(&api).await;
                Ok(())
            }
            Err(ApiError::Revoked { wipe }) => {
                self.handle_revoked(wipe)?;
                Err(EngineError::Revoked { wipe })
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Syncs, waits for a file change (debounced) or 30 s, and repeats until `shutdown`
    /// resolves. Sends a heartbeat after each pass. Returns on shutdown, unpairing or revoke.
    /// `on_report` gets every pass that moved something or hit a problem, so a UI can show it.
    pub async fn run_loop(
        &self,
        shutdown: impl Future<Output = ()>,
        on_report: impl Fn(&SyncReport),
    ) -> Result<(), EngineError> {
        use notify::Watcher as _;
        tokio::pin!(shutdown);
        std::fs::create_dir_all(&self.config.sync_root)?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let roots = self.roots.clone();
        let data_dir = self.config.data_dir.clone();
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if let Ok(ev) = res {
                    let relevant = ev.paths.iter().any(|p| {
                        !p.starts_with(&data_dir)
                            && roots.rel(p).is_some_and(|rel| !scan::skipped(&rel, false))
                    });
                    if relevant {
                        let _ = tx.send(());
                    }
                }
            })?;
        watcher.watch(&self.config.sync_root, notify::RecursiveMode::Recursive)?;
        // Linked folders; one on a drive that isn't plugged in is skipped until the next start.
        for l in self.roots.links() {
            if l.path.is_dir() {
                let _ = watcher.watch(&l.path, notify::RecursiveMode::Recursive);
            }
        }

        // Direct sync: listen for peers while the loop runs. Without it, sync still works
        // through the cloud; direct-only files then wait.
        let node = self.auth().ok().and_then(|a| {
            match DirectNode::start(&a.device_id, a.key, direct::ANY, true) {
                Ok(n) => Some(Arc::new(n)),
                Err(e) => {
                    *lock(&self.last_error) = Some(format!("direct sync off: {e}"));
                    None
                }
            }
        });
        *lock(&self.direct) = node.clone();
        let files = |sha: &str, size: u64| {
            self.with_index(|i| i.find_synced(sha, size))
                .ok()
                .flatten()
                .map(|p| self.roots.abs(&p))
                .filter(|p| p.is_file())
        };
        let serving = async {
            match &node {
                Some(n) => n.serve(&files).await,
                None => std::future::pending().await,
            }
        };
        let result = tokio::select! {
            r = self.watch_loop(&mut shutdown, &mut rx, &on_report) => r,
            () = serving => Ok(()),
        };
        *lock(&self.direct) = None;
        result
    }

    async fn watch_loop(
        &self,
        shutdown: &mut std::pin::Pin<&mut impl Future<Output = ()>>,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
        on_report: &impl Fn(&SyncReport),
    ) -> Result<(), EngineError> {
        loop {
            match self.sync_once().await {
                Ok(r) => {
                    if r != SyncReport::default() {
                        on_report(&r);
                    }
                }
                Err(e @ (EngineError::Revoked { .. } | EngineError::NotPaired)) => return Err(e),
                Err(_) => {} // recorded in status().last_error; retry next round
            }
            if let Err(e @ EngineError::Revoked { .. }) = self.heartbeat().await {
                return Err(e);
            }
            tokio::select! {
                _ = shutdown.as_mut() => return Ok(()),
                _ = tokio::time::sleep(IDLE_WAIT) => {}
                Some(()) = rx.recv() => {
                    // Debounce: wait until the tree is quiet for DEBOUNCE.
                    loop {
                        tokio::select! {
                            _ = shutdown.as_mut() => return Ok(()),
                            r = tokio::time::timeout(DEBOUNCE, rx.recv()) => {
                                if !matches!(r, Ok(Some(()))) { break; }
                            }
                        }
                    }
                }
            }
        }
    }

    // ---- linked folders ----

    /// Links the top-level Classets folder `folder` to `path` on this computer. Call with
    /// syncing stopped (see [`Engine::hold`]). Saves and returns the new config; open a new
    /// engine with it. A copy already in the main folder moves there (nothing syncs again);
    /// otherwise the folder's files download there, and files already in `path` upload.
    pub fn link_folder(
        &self,
        folder: &str,
        path: &Path,
        server_folders: &[Folder],
    ) -> Result<EngineConfig, String> {
        use crate::relocate::{folder_info, move_root, resolve};
        roots::check_name(folder)?;
        let folder = folder.trim().to_string();
        let (p, main) = (resolve(path), resolve(&self.config.sync_root));
        if p.starts_with(&main) || main.starts_with(&p) {
            return Err("Pick a folder outside the main Classets folder (folders inside it already sync).".into());
        }
        for l in &self.config.links {
            if l.folder == folder {
                return Err(format!("“{folder}” is already linked to {}.", l.path.display()));
            }
            let lp = resolve(&l.path);
            if p.starts_with(&lp) || lp.starts_with(&p) {
                return Err(format!("That folder overlaps “{}”, which is already linked.", l.folder));
            }
        }
        let here = self.config.sync_root.join(&folder);
        let here_items = folder_info(&here).map(|i| i.items).unwrap_or(0);
        if here.is_dir() && here_items > 0 {
            if folder_info(path).map(|i| i.items).unwrap_or(1) > 0 {
                return Err(format!(
                    "“{folder}” is already in {}. To keep it somewhere else, pick an empty folder and its files move there.",
                    here.display()
                ));
            }
            move_root(&here, path).map_err(|e| format!("Couldn't move the files: {e}"))?;
        } else {
            if here.is_dir() {
                let _ = std::fs::remove_dir_all(&here); // empty apart from hidden files
            }
            std::fs::create_dir_all(path).map_err(|e| format!("Can't use that folder: {e}"))?;
            let on_server = server_folders.iter().any(|f| f.path.trim_matches('/') == folder);
            if on_server {
                self.with_index(|i| i.forget_folder(&folder)).map_err(|e| e.to_string())?;
                self.replay_add(&folder).map_err(|e| e.to_string())?;
            }
        }
        let mut config = self.config.clone();
        config.excluded.retain(|f| f != &folder);
        config.links.push(Link {
            folder: folder.clone(),
            path: path.to_path_buf(),
        });
        config.save().map_err(|e| e.to_string())?;
        self.note("linked", &folder, 0);
        self.save_activity();
        Ok(config)
    }

    /// Stops syncing a linked folder on this computer. Its files stay where they are, and the
    /// Classets copy stays in the cloud. Returns the saved config.
    pub fn unlink_folder(&self, folder: &str) -> Result<EngineConfig, String> {
        let mut config = self.config.clone();
        if !config.links.iter().any(|l| l.folder == folder) {
            return Err(format!("“{folder}” isn't linked."));
        }
        self.with_index(|i| i.forget_folder(folder)).map_err(|e| e.to_string())?;
        config.links.retain(|l| l.folder != folder);
        if !config.excluded.iter().any(|f| f == folder) {
            config.excluded.push(folder.to_string());
        }
        config.save().map_err(|e| e.to_string())?;
        self.note("unlinked", folder, 0);
        self.save_activity();
        Ok(config)
    }

    /// Syncs a left-out folder into the main Classets folder again. Returns the saved config.
    pub fn include_folder(&self, folder: &str) -> Result<EngineConfig, String> {
        let mut config = self.config.clone();
        config.excluded.retain(|f| f != folder);
        self.replay_add(folder).map_err(|e| e.to_string())?;
        config.save().map_err(|e| e.to_string())?;
        Ok(config)
    }

    fn replay_list(&self) -> Result<Vec<String>, EngineError> {
        Ok(self
            .with_index(|i| i.get_state(REPLAY_KEY))?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default())
    }

    fn replay_add(&self, folder: &str) -> Result<(), EngineError> {
        let mut list = self.replay_list()?;
        if !list.iter().any(|f| f == folder) {
            list.push(folder.to_string());
        }
        let json = serde_json::to_string(&list).unwrap_or_default();
        self.with_index(|i| i.set_state(REPLAY_KEY, &json))
    }

    /// Fetches every change of folders that were just linked or re-included, from the start.
    async fn replay(
        &self,
        api: &ApiClient,
        folders: &[Folder],
        report: &mut SyncReport,
    ) -> Result<(), EngineError> {
        let list = self.replay_list()?;
        if list.is_empty() {
            return Ok(());
        }
        let mut since = 0;
        loop {
            let page = api.changes(since, CHANGES_PAGE).await?;
            for change in &page.changes {
                since = since.max(change.id);
                let path = normalize(&change.path);
                if !list.iter().any(|f| f == top(&path))
                    || !self.roots.includes(&path)
                    || self.roots.offline(&path)
                    || scan::skipped(&path, false)
                    || !folders.iter().any(|f| f.is_synced() && f.contains(&path))
                {
                    continue;
                }
                let moves = !change.deleted;
                if moves {
                    self.phase("downloading");
                    self.plan(1, change.size.unwrap_or(0));
                    self.begin_file(&path);
                }
                let applied = self.apply_change(api, change, &path, report).await;
                if moves {
                    self.end_file(change.size.unwrap_or(0));
                }
                match applied {
                    Ok(()) => {}
                    Err(EngineError::Waiting(_)) => {
                        let json = serde_json::to_string(change).unwrap_or_default();
                        self.with_index(|i| i.pending_put(&path, &json))?;
                        report.waiting += 1;
                    }
                    // Try the whole folder again next pass.
                    Err(e) => return Self::soft(report, &format!("pull {path}"), e),
                }
            }
            since = since.max(page.cursor);
            if !page.has_more || page.changes.is_empty() {
                break;
            }
        }
        self.with_index(|i| i.set_state(REPLAY_KEY, "[]"))
    }

    // ---- internals ----

    fn with_index<T>(
        &self,
        f: impl FnOnce(&Index) -> rusqlite::Result<T>,
    ) -> Result<T, EngineError> {
        Ok(f(&lock(&self.index))?)
    }

    fn server_url(&self) -> Result<String, EngineError> {
        Ok(self
            .secrets
            .get(keys::SERVER_URL)?
            .unwrap_or_else(|| self.config.server_url.clone()))
    }

    fn auth(&self) -> Result<DeviceAuth, EngineError> {
        let get = |k| {
            self.secrets
                .get(k)
                .ok()
                .flatten()
                .ok_or(EngineError::NotPaired)
        };
        let key = DeviceKey::from_secret_b64(&get(keys::DEVICE_SECRET_KEY)?)?;
        Ok(DeviceAuth {
            device_id: get(keys::DEVICE_ID)?,
            token: get(keys::TOKEN)?,
            key,
        })
    }

    /// Sign this device out: forget its key, token and index. Synced files stay on disk.
    pub fn sign_out(&self) -> Result<(), EngineError> {
        self.handle_revoked(false)
    }

    /// Revoked: drop secrets and index; with `wipe`, also delete the sync root's contents.
    fn handle_revoked(&self, wipe: bool) -> Result<(), EngineError> {
        if wipe && self.config.sync_root.is_dir() {
            for entry in std::fs::read_dir(&self.config.sync_root)? {
                let p = entry?.path();
                if p == self.config.data_dir || self.config.data_dir.starts_with(&p) {
                    continue; // never delete our own state dir if it sits inside the root
                }
                let meta = std::fs::symlink_metadata(&p)?;
                if meta.is_dir() {
                    std::fs::remove_dir_all(&p)?
                } else {
                    std::fs::remove_file(&p)?
                }
            }
        }
        if wipe {
            // Linked folders are the person's own places: remove only the files that synced.
            for r in self.with_index(|i| i.all())? {
                let linked = self.roots.links().iter().any(|l| l.folder == top(&r.path));
                if linked && r.synced_sha256.is_some() {
                    let _ = std::fs::remove_file(self.roots.abs(&r.path));
                }
            }
        }
        for k in keys::ALL {
            self.secrets.delete(k)?;
        }
        self.with_index(|i| i.clear())?;
        Ok(())
    }

    async fn pass(&self) -> Result<SyncReport, EngineError> {
        let api = self.api()?;
        let mut report = SyncReport::default();
        let folders = api.folders().await?;
        tokio::fs::create_dir_all(&self.config.sync_root).await?;
        self.pull(&api, &folders, &mut report).await?;
        self.push(&api, &folders, &mut report).await?;
        Ok(report)
    }

    /// Records a per-file error, or returns it when the pass must stop.
    fn soft(report: &mut SyncReport, what: &str, e: EngineError) -> Result<(), EngineError> {
        if e.is_fatal() {
            return Err(e);
        }
        report.errors.push(format!("{what}: {e}"));
        Ok(())
    }

    // ---- pull ----

    async fn pull(
        &self,
        api: &ApiClient,
        folders: &[Folder],
        report: &mut SyncReport,
    ) -> Result<(), EngineError> {
        self.retry_waiting(api, folders, report).await?;
        self.replay(api, folders, report).await?;
        let mut cursor: i64 = self
            .with_index(|i| i.get_state(CURSOR_KEY))?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        loop {
            let page = api.changes(cursor, CHANGES_PAGE).await?;
            for change in &page.changes {
                let path = normalize(&change.path);
                let synced = self.roots.includes(&path)
                    && folders.iter().any(|f| f.is_synced() && f.contains(&path));
                if synced && !scan::skipped(&path, false) {
                    if self.roots.offline(&path) {
                        // Its linked drive isn't plugged in: keep it for when it is.
                        let json = serde_json::to_string(change).unwrap_or_default();
                        self.with_index(|i| i.pending_put(&path, &json))?;
                        cursor = cursor.max(change.id);
                        continue;
                    }
                    // A newer change for this path replaces one that was waiting.
                    self.with_index(|i| i.pending_remove(&path))?;
                    let moves = !change.deleted
                        && self
                            .with_index(|i| i.get(&path))?
                            .and_then(|r| r.version_id)
                            .is_none_or(|v| v < change.version_id);
                    if moves {
                        self.phase("downloading");
                        self.plan(1, change.size.unwrap_or(0));
                        self.begin_file(&path);
                    }
                    let applied = self.apply_change(api, change, &path, report).await;
                    if moves {
                        self.end_file(change.size.unwrap_or(0));
                    }
                    if let Err(EngineError::Waiting(_)) = &applied {
                        // Only another device has it: remember it and keep going.
                        let json = serde_json::to_string(change).unwrap_or_default();
                        self.with_index(|i| i.pending_put(&path, &json))?;
                        report.waiting += 1;
                    } else if let Err(e) = applied {
                        // Stop at the first failure so the change is retried next pass.
                        Self::soft(report, &format!("pull {path}"), e)?;
                        self.with_index(|i| i.set_state(CURSOR_KEY, &cursor.to_string()))?;
                        return Ok(());
                    }
                }
                cursor = cursor.max(change.id);
            }
            cursor = cursor.max(page.cursor);
            self.with_index(|i| i.set_state(CURSOR_KEY, &cursor.to_string()))?;
            if !page.has_more || page.changes.is_empty() {
                return Ok(());
            }
        }
    }

    async fn apply_change(
        &self,
        api: &ApiClient,
        c: &Change,
        path: &str,
        report: &mut SyncReport,
    ) -> Result<(), EngineError> {
        let local = self.roots.abs(path);
        let row = self.with_index(|i| i.get(path))?;
        let local_state = if local.is_file() {
            Some(stat_async(&local, row.as_ref().map(known_of)).await?)
        } else {
            None
        };

        if c.deleted {
            match local_state {
                None => self.with_index(|i| i.remove(path))?,
                Some((size, mtime_ns, sha)) => {
                    if row.as_ref().and_then(|r| r.synced_sha256.as_deref()) == Some(sha.as_str()) {
                        tokio::fs::remove_file(&local).await?;
                        self.with_index(|i| i.remove(path))?;
                        report.deleted += 1;
                        self.note("removed", path, size);
                    } else {
                        // Local edits survive a remote delete; they upload as a new file.
                        let r = FileRow {
                            path: path.into(),
                            sha256: sha,
                            size,
                            mtime_ns,
                            version_id: None,
                            synced_sha256: None,
                        };
                        self.with_index(|i| i.upsert(&r))?;
                    }
                }
            }
            return Ok(());
        }

        let remote_sha = c
            .sha256
            .clone()
            .ok_or_else(|| ApiError::Decode(format!("change {} has no sha256", c.id)))?;
        // Already at (or past) this version, e.g. the echo of our own upload.
        if row
            .as_ref()
            .and_then(|r| r.version_id)
            .is_some_and(|v| v >= c.version_id)
        {
            return Ok(());
        }
        match local_state {
            Some((size, mtime_ns, sha)) if sha.eq_ignore_ascii_case(&remote_sha) => {
                let r = FileRow {
                    path: path.into(),
                    sha256: sha.clone(),
                    size,
                    mtime_ns,
                    version_id: Some(c.version_id),
                    synced_sha256: Some(sha),
                };
                self.with_index(|i| i.upsert(&r))?;
            }
            None => {
                self.download_to(api, c.version_id, path, Some(&remote_sha), c.stored)
                    .await?;
                report.downloaded += 1;
                self.note("downloaded", path, c.size.unwrap_or(0));
            }
            Some((_, _, sha)) => {
                let local_edits = row
                    .as_ref()
                    .is_none_or(|r| r.synced_sha256.as_deref() != Some(sha.as_str()));
                // Fetch first, so a file that has to wait for a device keeps its local copy.
                let tmp_name = format!("{path}.classets-incoming.tmp");
                self.download_to(api, c.version_id, &tmp_name, Some(&remote_sha), c.stored)
                    .await?;
                self.with_index(|i| i.remove(&tmp_name))?;
                if local_edits {
                    // Both changed: keep both. Local becomes a conflict copy, pushed later.
                    let conflict = self.unique_conflict_path(path);
                    tokio::fs::rename(&local, self.roots.abs(&conflict)).await?;
                    report.conflicts += 1;
                    self.note("conflict", &conflict, 0);
                }
                tokio::fs::rename(self.roots.abs(&tmp_name), &local).await?;
                let meta = tokio::fs::metadata(&local).await?;
                let r = FileRow {
                    path: path.into(),
                    sha256: remote_sha.to_ascii_lowercase(),
                    size: meta.len(),
                    mtime_ns: scan::mtime_ns(&meta),
                    version_id: Some(c.version_id),
                    synced_sha256: Some(remote_sha.to_ascii_lowercase()),
                };
                self.with_index(|i| i.upsert(&r))?;
                report.downloaded += 1;
                self.note("downloaded", path, meta.len());
            }
        }
        Ok(())
    }

    /// Downloads a version into `path` and records it as synced.
    ///
    /// `stored` is false for versions the server never had (`direct_only` folders): those come
    /// from another device or wait. Stored versions come from a device on the same network when
    /// one is around (saves cloud bandwidth), else from the cloud.
    async fn download_to(
        &self,
        api: &ApiClient,
        version_id: i64,
        path: &str,
        sha: Option<&str>,
        stored: bool,
    ) -> Result<(), EngineError> {
        let dest = self.roots.abs(path);
        let node = lock(&self.direct).clone();
        let mut got = None;
        if !stored || node.as_ref().is_some_and(|n| n.has_nearby_peer()) {
            match self
                .fetch_direct(api, node.as_deref(), version_id, &dest)
                .await
            {
                Ok(sha) => got = Some(sha),
                Err(e) if !stored => return Err(e),
                Err(_) => {} // fall back to the cloud
            }
        }
        let got = match got {
            Some(g) => g,
            None => match api.download_url(version_id).await {
                Ok(link) => api.download(&link.url, &dest, sha).await?,
                // The server has no copy after all (folder became Direct only).
                Err(ApiError::NotStored) => {
                    self.fetch_direct(api, node.as_deref(), version_id, &dest)
                        .await?
                }
                Err(e) => return Err(e.into()),
            },
        };
        let meta = tokio::fs::metadata(&dest).await?;
        let r = FileRow {
            path: path.into(),
            sha256: got.clone(),
            size: meta.len(),
            mtime_ns: scan::mtime_ns(&meta),
            version_id: Some(version_id),
            synced_sha256: Some(got),
        };
        self.with_index(|i| i.upsert(&r))?;
        Ok(())
    }

    /// Fetches one version from another device: ticket from the server, then QUIC.
    async fn fetch_direct(
        &self,
        api: &ApiClient,
        node: Option<&DirectNode>,
        version_id: i64,
        dest: &Path,
    ) -> Result<String, EngineError> {
        let node = node.ok_or_else(|| EngineError::Waiting("direct sync isn't running".into()))?;
        let ticket = match api.direct_ticket(version_id).await {
            Ok(t) => t,
            Err(e @ (ApiError::Revoked { .. } | ApiError::Unauthorized)) => return Err(e.into()),
            Err(e) => return Err(EngineError::Waiting(e.to_string())),
        };
        if ticket.peers.is_empty() {
            return Err(EngineError::Waiting(
                "no device that has it is online".into(),
            ));
        }
        let got = node.fetch(&ticket, dest).await.map_err(|e| match e {
            DirectError::NoPeer(why) => EngineError::Waiting(why),
            other => EngineError::Waiting(other.to_string()),
        })?;
        // Logging is best effort: the file is already here.
        let _ = api
            .direct_done(version_id, &got.from_device_id, got.size)
            .await;
        Ok(got.sha256)
    }

    /// Retries changes that were waiting for another device.
    async fn retry_waiting(
        &self,
        api: &ApiClient,
        folders: &[Folder],
        report: &mut SyncReport,
    ) -> Result<(), EngineError> {
        for (path, json) in self.with_index(|i| i.pending_all())? {
            let Ok(change) = serde_json::from_str::<Change>(&json) else {
                self.with_index(|i| i.pending_remove(&path))?;
                continue;
            };
            if !self.roots.includes(&path)
                || !folders.iter().any(|f| f.is_synced() && f.contains(&path))
            {
                self.with_index(|i| i.pending_remove(&path))?;
                continue;
            }
            if self.roots.offline(&path) {
                continue; // its drive isn't plugged in yet
            }
            match self.apply_change(api, &change, &path, report).await {
                Ok(()) => self.with_index(|i| i.pending_remove(&path))?,
                Err(EngineError::Waiting(_)) => report.waiting += 1,
                Err(e) => Self::soft(report, &format!("pull {path}"), e)?,
            }
        }
        Ok(())
    }

    /// Tells the server where this device listens (with every heartbeat). Best effort: an
    /// older server without direct sync just answers 404.
    async fn direct_hello(&self, api: &ApiClient) {
        let Some(node) = lock(&self.direct).clone() else {
            return;
        };
        let addrs: Vec<String> = direct::local_addresses()
            .iter()
            .map(|ip| ip.to_string())
            .collect();
        if let Ok(key) = api.direct_hello(node.port(), &addrs).await {
            node.set_server_key(&key);
        }
    }

    // ---- push ----

    async fn push(
        &self,
        api: &ApiClient,
        folders: &[Folder],
        report: &mut SyncReport,
    ) -> Result<(), EngineError> {
        let rows: HashMap<String, FileRow> = self
            .with_index(|i| i.all())?
            .into_iter()
            .map(|r| (r.path.clone(), r))
            .collect();
        let known: HashMap<String, Known> =
            rows.iter().map(|(p, r)| (p.clone(), known_of(r))).collect();
        let roots = self.roots.clone();
        let scanned = tokio::task::spawn_blocking(move || roots.scan(&known))
            .await
            .map_err(|e| EngineError::Io(std::io::Error::other(e)))?;
        report.errors.extend(scanned.errors);
        let folder_of = |p: &str| {
            folders
                .iter()
                .filter(|f| f.is_synced() && f.contains(p))
                .max_by_key(|f| f.path.len())
        };
        // A top-level folder the server doesn't know yet (made here, or a new linked folder):
        // uploading into it creates it.
        let is_new_top = |p: &str| !folders.iter().any(|f| f.path.trim_matches('/') == top(p));

        let mut not_synced = vec![];
        let mut seen = HashSet::new();
        let mut to_push: Vec<&LocalFile> = vec![];
        for file in &scanned.files {
            seen.insert(file.path.clone());
            if !file.path.contains('/') {
                not_synced.push(NotSynced {
                    path: file.path.clone(),
                    reason: "Files at the top of the Classets folder don't sync. Move it into a folder.".into(),
                });
                continue;
            }
            let row = rows.get(&file.path);
            let unchanged =
                row.is_some_and(|r| r.synced_sha256.as_deref() == Some(file.sha256.as_str()));
            let pushable = match folder_of(&file.path) {
                Some(f) => f.can_push(),
                None if is_new_top(&file.path) => true,
                None => continue, // a folder this computer doesn't sync
            };
            if unchanged || !pushable {
                // Refresh size/mtime/hash so the next scan can skip hashing.
                if let Some(r) = row.filter(|r| {
                    r.size != file.size || r.mtime_ns != file.mtime_ns || r.sha256 != file.sha256
                }) {
                    let r = FileRow {
                        sha256: file.sha256.clone(),
                        size: file.size,
                        mtime_ns: file.mtime_ns,
                        ..r.clone()
                    };
                    self.with_index(|i| i.upsert(&r))?;
                }
                continue;
            }
            to_push.push(file);
        }

        if !to_push.is_empty() {
            self.phase("uploading");
            self.plan(
                to_push.len() as u32,
                to_push.iter().map(|f| f.size).sum(),
            );
        }
        for file in to_push {
            let base = rows.get(&file.path).and_then(|r| r.version_id);
            self.begin_file(&file.path);
            let pushed = self.push_file(api, file, base, report).await;
            self.end_file(file.size);
            match pushed {
                Ok(Some(reason)) => not_synced.push(NotSynced {
                    path: file.path.clone(),
                    reason,
                }),
                Ok(None) => {}
                Err(e) => Self::soft(report, &format!("push {}", file.path), e)?,
            }
        }
        *lock(&self.not_synced) = not_synced;

        // Local deletions: known, last synced, gone from disk.
        for (path, row) in &rows {
            if seen.contains(path) || self.roots.abs(path).exists() {
                continue;
            }
            if self.roots.offline(path) || !self.roots.includes(path) {
                continue; // its drive isn't plugged in: not a delete
            }
            let pushable = folder_of(path).is_some_and(|f| f.can_push());
            match (pushable, row.version_id, row.synced_sha256.is_some()) {
                (true, Some(version_id), true) => match api.delete(path, version_id).await {
                    Ok(()) => {
                        self.with_index(|i| i.remove(path))?;
                        report.deleted += 1;
                        self.note("deleted", path, row.size);
                    }
                    // Changed remotely since: drop our row; the newer version arrives via /changes.
                    Err(ApiError::Conflict { current_version_id }) => {
                        self.with_index(|i| i.remove(path))?;
                        if let Some(v) = current_version_id {
                            match self.download_to(api, v, path, None, true).await {
                                Ok(()) => {
                                    report.downloaded += 1;
                                    self.note("downloaded", path, 0);
                                }
                                Err(e) => Self::soft(report, &format!("restore {path}"), e)?,
                            }
                        }
                    }
                    Err(e) => Self::soft(report, &format!("delete {path}"), e.into())?,
                },
                // Never synced, or a view-only folder: just forget the row.
                _ => self.with_index(|i| i.remove(path))?,
            }
        }
        Ok(())
    }

    /// Uploads one new/changed file; on `409` keeps both copies. `Ok(Some(reason))` when the
    /// file can't sync from here (no edit access), shown under "Not syncing".
    async fn push_file(
        &self,
        api: &ApiClient,
        file: &LocalFile,
        base: Option<i64>,
        report: &mut SyncReport,
    ) -> Result<Option<String>, EngineError> {
        match self.upload_file(api, file, base).await {
            Ok(version_id) => {
                self.record_synced(file, version_id)?;
                report.uploaded += 1;
                self.note("uploaded", &file.path, file.size);
                Ok(None)
            }
            Err(ApiError::Conflict { current_version_id }) => {
                report.conflicts += 1;
                let conflict = self.unique_conflict_path(&file.path);
                tokio::fs::rename(self.roots.abs(&file.path), self.roots.abs(&conflict)).await?;
                self.note("conflict", &conflict, file.size);
                self.with_index(|i| i.remove(&file.path))?;
                let renamed = LocalFile {
                    path: conflict,
                    ..file.clone()
                };
                let version_id = self.upload_file(api, &renamed, None).await?;
                self.record_synced(&renamed, version_id)?;
                report.uploaded += 1;
                self.note("uploaded", &renamed.path, renamed.size);
                if let Some(v) = current_version_id {
                    self.download_to(api, v, &file.path, None, true).await?;
                    report.downloaded += 1;
                    self.note("downloaded", &file.path, 0);
                }
                Ok(None)
            }
            Err(ApiError::Forbidden) => Ok(Some(if !file.path.contains('/') {
                "Files at the top of the Classets folder don't sync. Move it into a folder.".into()
            } else {
                "You can't add files here. New top-level folders need an owner or admin; other folders need edit access.".into()
            })),
            Err(ApiError::StorageFull) => {
                report.errors.push(format!(
                    "push {}: storage full, waiting (free space or use your own R2)",
                    file.path
                ));
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// intent → (PUT → commit) → new version id. Retries the PUT once on a mismatch.
    async fn upload_file(
        &self,
        api: &ApiClient,
        file: &LocalFile,
        base: Option<i64>,
    ) -> Result<i64, ApiError> {
        let intent = FileIntent {
            path: file.path.clone(),
            sha256: file.sha256.clone(),
            size: file.size,
            modified_at: iso_from_ns(file.mtime_ns),
            base_version_id: base,
        };
        match api.file_intent(&intent).await? {
            IntentResponse::Done { version_id } => Ok(version_id),
            IntentResponse::Upload {
                upload_id,
                url,
                method,
                headers,
                ..
            } => {
                let local = self.roots.abs(&file.path);
                let mut attempts = 0;
                loop {
                    attempts += 1;
                    api.upload(&method, &url, &headers, &local).await?;
                    match api.file_commit(&upload_id).await {
                        Ok(c) => return Ok(c.version_id),
                        Err(ApiError::Mismatch) if attempts < 2 => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }

    fn record_synced(&self, file: &LocalFile, version_id: i64) -> Result<(), EngineError> {
        let r = FileRow {
            path: file.path.clone(),
            sha256: file.sha256.clone(),
            size: file.size,
            mtime_ns: file.mtime_ns,
            version_id: Some(version_id),
            synced_sha256: Some(file.sha256.clone()),
        };
        self.with_index(|i| i.upsert(&r))
    }

    /// A conflict-copy path for `path` that does not exist on disk yet.
    fn unique_conflict_path(&self, path: &str) -> String {
        let today = chrono::Local::now().date_naive();
        let mut n = 1;
        loop {
            let candidate = conflict_name(path, &self.config.device_name, today, n);
            if !self.roots.abs(&candidate).exists() {
                return candidate;
            }
            n += 1;
        }
    }
}

/// Conflict copy name from `docs/api.md`: `{name} (conflict {DEVICE} {YYYY-MM-DD}){.ext}`.
/// `n > 1` appends a counter inside the brackets when that name is taken.
pub fn conflict_name(path: &str, device: &str, date: NaiveDate, n: u32) -> String {
    let (dir, name) = match path.rfind('/') {
        Some(i) => (&path[..=i], &path[i + 1..]),
        None => ("", path),
    };
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let device: String = device
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':') {
                '-'
            } else {
                c
            }
        })
        .collect();
    let counter = if n > 1 {
        format!(" {n}")
    } else {
        String::new()
    };
    format!(
        "{dir}{stem} (conflict {device} {}{counter}){ext}",
        date.format("%Y-%m-%d")
    )
}

fn known_of(r: &FileRow) -> Known {
    Known {
        size: r.size,
        mtime_ns: r.mtime_ns,
        sha256: r.sha256.clone(),
    }
}

async fn stat_async(path: &Path, known: Option<Known>) -> std::io::Result<(u64, i64, String)> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || scan::stat_file(&path, known.as_ref()))
        .await
        .map_err(std::io::Error::other)?
}

fn iso_from_ns(ns: i64) -> String {
    chrono::DateTime::<Utc>::from_timestamp(
        ns.div_euclid(1_000_000_000),
        ns.rem_euclid(1_000_000_000) as u32,
    )
    .unwrap_or_default()
    .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_names() {
        let d = NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        assert_eq!(
            conflict_name("Clients/Alab/cover.jpg", "WILLIAM-PC", d, 1),
            "Clients/Alab/cover (conflict WILLIAM-PC 2026-11-27).jpg"
        );
        assert_eq!(
            conflict_name("notes", "Mac", d, 1),
            "notes (conflict Mac 2026-11-27)"
        );
        assert_eq!(
            conflict_name(".env", "Mac", d, 1),
            ".env (conflict Mac 2026-11-27)"
        );
        assert_eq!(
            conflict_name("a/b.tar.gz", "My/PC", d, 2),
            "a/b.tar (conflict My-PC 2026-11-27 2).gz"
        );
    }

    #[test]
    fn link_moves_the_local_copy_and_unlink_leaves_files() {
        let base = tempfile::tempdir().unwrap();
        let main = base.path().join("Classets");
        std::fs::create_dir_all(main.join("Photos/2026")).unwrap();
        std::fs::write(main.join("Photos/2026/a.jpg"), b"a").unwrap();
        let cfg = EngineConfig::new(
            "http://127.0.0.1:1".into(),
            main.clone(),
            base.path().join("data"),
            "Mac".into(),
        );
        let engine = Engine::new(cfg).unwrap();
        let row = FileRow {
            path: "Photos/2026/a.jpg".into(),
            sha256: "x".into(),
            size: 1,
            mtime_ns: 1,
            version_id: Some(4),
            synced_sha256: Some("x".into()),
        };
        engine.with_index(|i| i.upsert(&row)).unwrap();

        // Inside the main folder, or onto a folder that already has files: refused.
        assert!(engine.link_folder("Photos", &main.join("x"), &[]).is_err());
        let full = base.path().join("full");
        std::fs::create_dir_all(&full).unwrap();
        std::fs::write(full.join("keep.txt"), b"k").unwrap();
        assert!(engine.link_folder("Photos", &full, &[]).is_err());

        let ext = base.path().join("Drive/Pictures");
        let cfg = engine.link_folder("Photos", &ext, &[]).unwrap();
        assert!(!main.join("Photos").exists());
        assert_eq!(std::fs::read(ext.join("2026/a.jpg")).unwrap(), b"a");
        assert_eq!(EngineConfig::load(&cfg.data_dir).unwrap(), cfg);
        let engine = Engine::new(cfg).unwrap();
        // The index row still points at the file, now in its new place.
        assert_eq!(engine.roots().abs("Photos/2026/a.jpg"), ext.join("2026/a.jpg"));
        assert_eq!(engine.local_folders().unwrap()[0].files, 1);
        assert!(engine.link_folder("Photos", &base.path().join("other"), &[]).is_err());

        let cfg = engine.unlink_folder("Photos").unwrap();
        assert!(cfg.links.is_empty());
        assert_eq!(cfg.excluded, vec!["Photos".to_string()]);
        assert!(ext.join("2026/a.jpg").exists());
        let engine = Engine::new(cfg).unwrap();
        assert!(engine.with_index(|i| i.all()).unwrap().is_empty());
        assert!(!engine.roots().includes("Photos/2026/a.jpg"));
        let cfg = engine.include_folder("Photos").unwrap();
        assert!(cfg.excluded.is_empty());
        assert_eq!(engine.replay_list().unwrap(), vec!["Photos".to_string()]);
        let kinds: Vec<String> = engine.activity(5).into_iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec!["unlinked".to_string(), "linked".to_string()]); // kept across restarts
    }

    #[test]
    fn iso_times() {
        assert_eq!(
            iso_from_ns(1_764_033_240_000_000_000),
            "2025-11-25T01:14:00Z"
        );
    }
}
