//! Orchestrates synchronisation for all configured [`SyncFolder`]s: performs
//! an initial recursive pull from Drive, then watches the local filesystem
//! for changes (pushing them to Drive) and polls Drive's Changes API for
//! remote changes (pulling them locally), applying the configured file
//! ownership after every local write.
//!
//! Transfers are sequential within each folder. Live Drive ancestry is used
//! to discover new items and reconcile remote moves, including across restarts.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gdrive_common::{local_roots, AppConfig, CommonError, SyncFolder};
use tokio::sync::{broadcast, mpsc, watch, Semaphore};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::drive_client::{DriveClient, DriveFile, FOLDER_MIME_TYPE};
use crate::error::SyncError;
use crate::google_document;
use crate::local_fs::{blocking_fs, LocalFs};
use crate::local_watcher::{is_internal_path, path_key, LocalChange, LocalWatcher};
use crate::ownership::resolve_owner;
use crate::recovery::Recovery;
use crate::state_db::{FileStateEntry, PendingUpload, StateDb};
use crate::sync_status::{FolderRun, StatusTracker};

/// Status/progress events the engine emits, consumed by the D-Bus service
/// layer in `gdrived` to report state to the Qt UI.
#[derive(Debug, Clone)]
pub enum SyncEvent {
    FolderStarted {
        folder_id: Uuid,
    },
    InitialSyncComplete {
        folder_id: Uuid,
        files_synced: usize,
    },
    LocalChangeUploaded {
        folder_id: Uuid,
        path: PathBuf,
    },
    RemoteChangeApplied {
        folder_id: Uuid,
        path: PathBuf,
    },
    Error {
        folder_id: Option<Uuid>,
        message: String,
    },
}

/// A running or completed sync engine, cloneable/shareable across the D-Bus
/// service layer so it can start/stop individual folders on demand (e.g. when
/// the user adds, removes or toggles a folder from the Qt UI) without
/// restarting the whole daemon.
#[derive(Clone)]
pub struct SyncEngine {
    poll_interval_secs: u64,
    state_db: Arc<StateDb>,
    drive: Arc<DriveClient>,
    events: broadcast::Sender<SyncEvent>,
    tasks: Arc<Mutex<HashMap<Uuid, JoinHandle<()>>>>,
    status: StatusTracker,
    generation: Arc<AtomicU64>,
    roots: Arc<RootRegistry>,
    blocked_roots: Arc<Mutex<HashSet<Uuid>>>,
}

async fn inspect_root<T: Send + 'static>(
    gate: Arc<Semaphore>,
    deadline: Duration,
    inspect: impl FnOnce() -> T + Send + 'static,
) -> Result<T, SyncError> {
    tokio::time::timeout(deadline, async move {
        let permit = gate.acquire_owned().await.map_err(std::io::Error::other)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            inspect()
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error)))
    })
    .await
    .map_err(|source| SyncError::Timeout {
        operation: "resolving a worker local root",
        source: Box::new(source),
    })?
}

struct RootEntry {
    folder_id: Uuid,
    root: Option<local_roots::ResolvedRoot>,
    retiring: bool,
}

struct RootRegistry {
    resolution: Arc<Semaphore>,
    active: Mutex<HashMap<u64, RootEntry>>,
    changes: watch::Sender<()>,
}

impl Default for RootRegistry {
    fn default() -> Self {
        Self {
            resolution: Arc::new(Semaphore::new(1)),
            active: Mutex::default(),
            changes: watch::channel(()).0,
        }
    }
}

impl RootRegistry {
    fn retire(&self, folder_id: Uuid) {
        for entry in self.active.lock().unwrap().values_mut() {
            if entry.folder_id == folder_id {
                entry.retiring = true;
            }
        }
        self.changes.send_replace(());
    }
}

struct RootLease {
    roots: Arc<RootRegistry>,
    generation: u64,
}

impl RootLease {
    fn register(roots: Arc<RootRegistry>, folder_id: Uuid, generation: u64) -> Self {
        roots.active.lock().unwrap().insert(
            generation,
            RootEntry {
                folder_id,
                root: None,
                retiring: false,
            },
        );
        Self { roots, generation }
    }

    #[cfg(test)]
    async fn acquire(
        roots: Arc<RootRegistry>,
        folder_id: Uuid,
        generation: u64,
        root: &local_roots::ResolvedRoot,
    ) -> Result<Self, SyncError> {
        let lease = Self::register(roots, folder_id, generation);
        lease.admit(root).await?;
        Ok(lease)
    }

    async fn admit(&self, root: &local_roots::ResolvedRoot) -> Result<(), SyncError> {
        let acquire = async {
            let mut changes = self.roots.changes.subscribe();
            loop {
                {
                    let mut active = self.roots.active.lock().unwrap();
                    if active
                        .get(&self.generation)
                        .is_none_or(|entry| entry.retiring)
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "folder stopped before local root admission",
                        )
                        .into());
                    }
                    let conflicts: Vec<_> = active
                        .iter()
                        .filter(|(generation, _)| **generation != self.generation)
                        .filter_map(|(_, entry)| entry.root.as_ref().map(|root| (entry, root)))
                        .filter(|(_, other)| root.overlaps(other))
                        .collect();
                    if let Some((_, other)) = conflicts.iter().find(|(entry, _)| !entry.retiring) {
                        return Err(CommonError::OverlappingRoots {
                            first: root.path.clone(),
                            second: other.path.clone(),
                        }
                        .into());
                    }
                    if conflicts.is_empty() {
                        active.get_mut(&self.generation).unwrap().root = Some(root.clone());
                        return Ok(());
                    }
                }
                changes.changed().await.map_err(std::io::Error::other)?;
            }
        };
        tokio::time::timeout(Duration::from_secs(2), acquire)
            .await
            .map_err(|source| SyncError::Timeout {
                operation: "waiting for a retiring local root",
                source: Box::new(source),
            })?
    }
}

impl Drop for RootLease {
    fn drop(&mut self) {
        self.roots.active.lock().unwrap().remove(&self.generation);
        self.roots.changes.send_replace(());
    }
}

impl SyncEngine {
    pub fn new(config: AppConfig, state_db: StateDb, access_token: String) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            poll_interval_secs: config.poll_interval_secs,
            state_db: Arc::new(state_db),
            drive: Arc::new(DriveClient::new(access_token)),
            events,
            tasks: Arc::new(Mutex::new(HashMap::new())),
            status: StatusTracker::default(),
            generation: Arc::new(AtomicU64::new(0)),
            roots: Arc::default(),
            blocked_roots: Arc::default(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SyncEvent> {
        self.events.subscribe()
    }

    pub fn sync_status(&self) -> gdrive_common::dbus_api::SyncStatus {
        self.status.snapshot()
    }

    pub fn subscribe_status(&self) -> tokio::sync::watch::Receiver<u64> {
        self.status.subscribe()
    }

    pub fn is_authenticated(&self) -> bool {
        self.drive.is_authenticated()
    }

    pub fn subscribe_authentication(&self) -> watch::Receiver<bool> {
        self.drive.subscribe_authentication()
    }

    pub async fn maintain_authentication(&self) {
        self.drive.maintain_authentication().await;
    }

    /// Replaces a bare Drive API access token and discards refresh metadata.
    /// An empty token invalidates refreshes in flight. Does not start folders;
    /// OAuth sign-in and startup use save/restore to retain refresh metadata.
    pub fn set_access_token(&self, access_token: impl Into<String>) {
        self.drive.set_access_token(access_token);
    }

    /// Restores cached tokens, including refresh metadata, before starting sync.
    pub fn restore_token(&self, token: crate::auth::StoredToken, path: PathBuf) {
        self.drive.restore_token(token, path);
    }

    /// Saves a new session without allowing an older refresh to overwrite it.
    pub fn save_token(
        &self,
        token: crate::auth::StoredToken,
        path: &std::path::Path,
    ) -> Result<(), SyncError> {
        self.drive.save_token(token, path)
    }

    /// Lists the direct sub-folders of a Drive folder (`folder_id = "root"`
    /// for "My Drive"'s top level), for the "browse Drive folder" picker in
    /// the UI. Returns `(id, name)` pairs.
    pub async fn list_child_folders(
        &self,
        folder_id: &str,
    ) -> Result<Vec<(String, String)>, SyncError> {
        let folders = self.drive.list_child_folders(folder_id).await?;
        Ok(folders.into_iter().map(|f| (f.id, f.name)).collect())
    }

    /// Resolves an available Drive folder's actual name for automatic display names.
    pub async fn drive_folder_name(&self, folder_id: &str) -> Result<String, SyncError> {
        let file = tokio::time::timeout(Duration::from_secs(25), self.drive.get_file(folder_id))
            .await
            .map_err(|source| SyncError::Timeout {
                operation: "looking up the Drive folder name",
                source: Box::new(source),
            })??;
        file.filter(|file| {
            file.mime_type == FOLDER_MIME_TYPE && !file.trashed && !file.name.is_empty()
        })
        .map(|file| file.name)
        .ok_or_else(|| SyncError::Api("Drive folder is missing, trashed, or invalid".into()))
    }

    /// Starts (or restarts) synchronisation for a single folder, spawning a
    /// background task that runs until [`Self::stop_folder`] is called or the
    /// task fails fatally. Restarting an already-running folder first aborts
    /// its previous task. Root leases reject overlapping workers
    /// and survive stop/abort until the old worker has actually dropped.
    pub fn start_folder(&self, mut folder: SyncFolder) {
        let mut tasks = self.tasks.lock().unwrap();
        let previous = tasks.remove(&folder.id);
        self.roots.retire(folder.id);
        self.blocked_roots.lock().unwrap().remove(&folder.id);
        if let Some(previous) = &previous {
            previous.abort();
        }

        let state_db = Arc::clone(&self.state_db);
        let drive = Arc::clone(&self.drive);
        let events = self.events.clone();
        let poll_interval = Duration::from_secs(self.poll_interval_secs.max(5));
        let folder_id = folder.id;
        let generation = self.generation.fetch_add(1, Ordering::Relaxed);
        let run = self.status.start(folder_id, generation);
        let lease = RootLease::register(Arc::clone(&self.roots), folder_id, generation);
        let resolution = Arc::clone(&self.roots.resolution);

        let handle = tokio::spawn(async move {
            let result = async {
                let root = loop {
                    let path = folder.local_path.clone();
                    let result = async {
                        let root = inspect_root(
                            Arc::clone(&resolution),
                            Duration::from_secs(3),
                            move || local_roots::ResolvedRoot::new(&path),
                        )
                        .await??;
                        lease.admit(&root).await?;
                        Ok::<_, SyncError>(root)
                    }
                    .await;
                    match result {
                        Ok(root) => break root,
                        Err(error @ SyncError::Timeout { .. }) => {
                            run.finish("local roots", Err(error.to_string()));
                            let _ = events.send(SyncEvent::Error {
                                folder_id: Some(folder_id),
                                message: error.to_string(),
                            });
                            tokio::time::sleep(poll_interval).await;
                        }
                        Err(error) => return Err(error),
                    }
                };
                folder.local_path = root.path.clone();
                run.finish("local roots", Ok(()));
                run_folder(
                    folder.clone(),
                    state_db,
                    drive,
                    events.clone(),
                    poll_interval,
                    &run,
                )
                .await
            }
            .await;
            if let Err(err) = result {
                run.finish("initial sync", Err(err.to_string()));
                let _ = events.send(SyncEvent::Error {
                    folder_id: Some(folder.id),
                    message: err.to_string(),
                });
            }
        });

        tasks.insert(folder_id, handle);
    }

    /// Stops the background task synchronising `folder_id`, if one is running.
    /// A no-op if the folder was never started or was already stopped.
    pub fn stop_folder(&self, folder_id: Uuid) {
        let mut tasks = self.tasks.lock().unwrap();
        self.roots.retire(folder_id);
        if let Some(handle) = tasks.remove(&folder_id) {
            handle.abort();
        }
        self.blocked_roots.lock().unwrap().remove(&folder_id);
        self.status.stop(folder_id);
    }

    /// Returns the ids of all folders currently being synchronised.
    pub fn running_folders(&self) -> Vec<Uuid> {
        self.tasks
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, task)| !task.is_finished())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Starts every enabled folder in `config` concurrently. Intended for
    /// initial daemon startup; use [`Self::start_folder`]/[`Self::stop_folder`]
    /// afterwards to react to configuration changes at runtime.
    pub fn start_all(&self, config: &AppConfig) {
        self.start_all_inspected(config, local_roots::errors(&config.sync_folders));
    }

    /// Apply diagnostics prepared from the same configuration without filesystem I/O.
    pub fn start_all_inspected(&self, config: &AppConfig, errors: Vec<(Uuid, CommonError)>) {
        let errors: HashMap<_, _> = errors.into_iter().collect();
        for folder in config.sync_folders.iter().filter(|f| f.enabled) {
            if let Some(error) = errors.get(&folder.id) {
                self.block_root(folder.id, &error.to_string());
                continue;
            }
            self.start_folder(folder.clone());
        }
    }

    pub fn stop_folder_and_reconcile(&self, folder_id: Uuid, config: &AppConfig) {
        self.stop_folder_in_config(folder_id, config);
        self.reconcile_blocked_roots(config);
    }

    /// Stop immediately, retaining retry eligibility for a remaining duplicate binding.
    pub fn stop_folder_in_config(&self, folder_id: Uuid, config: &AppConfig) {
        let was_blocked = self.blocked_roots.lock().unwrap().contains(&folder_id);
        self.stop_folder(folder_id);
        if was_blocked
            && config
                .sync_folders
                .iter()
                .any(|folder| folder.id == folder_id && folder.enabled)
        {
            self.blocked_roots.lock().unwrap().insert(folder_id);
        }
    }

    /// Retry only bindings blocked by startup root validation, not unrelated failures.
    pub fn reconcile_blocked_roots(&self, config: &AppConfig) {
        self.reconcile_roots_inspected(config, local_roots::errors(&config.sync_folders));
    }

    /// Reconcile root-blocked workers using diagnostics for this configuration.
    pub fn reconcile_roots_inspected(&self, config: &AppConfig, errors: Vec<(Uuid, CommonError)>) {
        let blocked = self.blocked_roots.lock().unwrap().clone();
        if blocked.is_empty() {
            return;
        }
        let errors: HashSet<_> = errors.into_iter().map(|(id, _)| id).collect();
        for folder in config.sync_folders.iter().filter(|folder| {
            folder.enabled && blocked.contains(&folder.id) && !errors.contains(&folder.id)
        }) {
            self.start_folder(folder.clone());
        }
    }

    pub fn root_inspection_failed(
        &self,
        config: &AppConfig,
        error: &SyncError,
        only_blocked: bool,
    ) {
        let blocked = self.blocked_roots.lock().unwrap().clone();
        for folder in config
            .sync_folders
            .iter()
            .filter(|folder| folder.enabled && (!only_blocked || blocked.contains(&folder.id)))
        {
            self.block_root(folder.id, &error.to_string());
        }
    }

    fn block_root(&self, folder_id: Uuid, message: &str) {
        self.stop_folder(folder_id);
        let generation = self.generation.fetch_add(1, Ordering::Relaxed);
        let run = self.status.start(folder_id, generation);
        run.finish("local roots", Err(message.to_owned()));
        self.blocked_roots.lock().unwrap().insert(folder_id);
        let _ = self.events.send(SyncEvent::Error {
            folder_id: Some(folder_id),
            message: message.to_owned(),
        });
    }
}

async fn run_folder(
    folder: SyncFolder,
    state_db: Arc<StateDb>,
    drive: Arc<DriveClient>,
    events: broadcast::Sender<SyncEvent>,
    poll_interval: Duration,
    status: &FolderRun,
) -> Result<(), SyncError> {
    let _ = events.send(SyncEvent::FolderStarted {
        folder_id: folder.id,
    });

    LocalFs(&folder.local_path).create_dir_all(&folder.local_path)?;
    let (owner_uid, owner_gid) = resolve_owner(&folder.owner_user, &folder.owner_group);

    let root_folder_id = folder
        .drive_folder_id
        .clone()
        .unwrap_or_else(|| "root".to_string());

    let (local_tx, mut local_rx) = mpsc::unbounded_channel::<Result<LocalChange, SyncError>>();
    let mut watcher = LocalWatcher::watch(
        &folder.local_path,
        folder.id,
        Arc::clone(&state_db),
        local_tx,
    )?;
    scan_local_changes(&folder, &state_db).await?;

    // Retry Drive access itself rather than probing an unrelated internet host.
    let mut synced = 0;
    loop {
        status.active();
        let result = async {
            if state_db.get_page_token(folder.id)?.is_none() {
                let token = drive.get_start_page_token().await?;
                state_db.set_page_token(folder.id, &token)?;
            }
            initial_pull(
                &folder,
                &drive,
                &state_db,
                &root_folder_id,
                "",
                (owner_uid, owner_gid),
                &mut synced,
            )
            .await
        }
        .await;
        match result {
            Ok(()) => break,
            Err(error) if is_connection_failure(&error) => {
                status.finish("initial sync", Err(error.to_string()));
                let _ = events.send(SyncEvent::Error {
                    folder_id: Some(folder.id),
                    message: error.to_string(),
                });
                tokio::time::sleep(poll_interval).await;
            }
            Err(error) => return Err(error),
        }
    }
    let _ = events.send(SyncEvent::InitialSyncComplete {
        folder_id: folder.id,
        files_synced: synced,
    });

    status.finish("initial sync", Ok(()));

    let mut poll_timer = tokio::time::interval(poll_interval);
    poll_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let registration = watcher.refresh();
        status.finish(
            "local watch registrations",
            registration
                .as_ref()
                .map(|_| ())
                .map_err(ToString::to_string),
        );
        if let Err(error) = registration {
            let _ = events.send(SyncEvent::Error {
                folder_id: Some(folder.id),
                message: error.to_string(),
            });
        }
        tokio::select! {
            Some(change) = local_rx.recv() => {
                if !coalesce_local_notifications(change, &mut local_rx, folder.id, &events, status) {
                    continue;
                }
                let result = sync_local_changes(&folder, &drive, &state_db, &root_folder_id, (owner_uid, owner_gid), &events, status).await;
                if let Err(err) = result {
                    status.finish("local retry queue", Err(err.to_string()));
                    let _ = events.send(SyncEvent::Error { folder_id: Some(folder.id), message: err.to_string() });
                }
            }
            _ = poll_timer.tick() => {
                if let Err(err) = sync_local_changes(&folder, &drive, &state_db, &root_folder_id, (owner_uid, owner_gid), &events, status).await {
                    status.finish("local retry queue", Err(err.to_string()));
                    let _ = events.send(SyncEvent::Error { folder_id: Some(folder.id), message: err.to_string() });
                }
                let result = poll_remote_changes(&folder, &drive, &state_db, owner_uid, owner_gid, &events, status).await;
                status.finish("remote changes", result.as_ref().map(|_| ()).map_err(ToString::to_string));
                if let Err(err) = result {
                    let _ = events.send(SyncEvent::Error { folder_id: Some(folder.id), message: err.to_string() });
                }
            }
        }
    }
}

fn coalesce_local_notifications(
    first: Result<LocalChange, SyncError>,
    receiver: &mut mpsc::UnboundedReceiver<Result<LocalChange, SyncError>>,
    folder_id: Uuid,
    events: &broadcast::Sender<SyncEvent>,
    status: &FolderRun,
) -> bool {
    let mut next = Some(first);
    let mut changed = false;
    let mut remaining = receiver.len();
    while let Some(notification) = next {
        match notification {
            Ok(_) => changed = true,
            Err(error) => {
                status.finish("local watcher", Err(error.to_string()));
                let _ = events.send(SyncEvent::Error {
                    folder_id: Some(folder_id),
                    message: error.to_string(),
                });
            }
        }
        if remaining == 0 {
            break;
        }
        remaining -= 1;
        next = receiver.try_recv().ok();
    }
    changed
}

async fn scan_local_changes(folder: &SyncFolder, state_db: &StateDb) -> Result<(), SyncError> {
    restore_local_intents(folder, state_db)?;
    queue_dirty_descendants(folder, state_db, &folder.local_path).await?;
    for existing in state_db.file_states(folder.id)? {
        if local_metadata(folder, &folder.local_path.join(&existing.local_rel_path))
            .await?
            .is_none()
        {
            state_db.queue_local_change(folder.id, &existing.local_rel_path)?;
        }
    }
    Ok(())
}

fn restore_local_intents(folder: &SyncFolder, state_db: &StateDb) -> Result<(), SyncError> {
    Recovery::new(&folder.local_path, folder.id).restore_interrupted(
        |path, expected_version| {
            let relative = path
                .strip_prefix(&folder.local_path)
                .map_err(|source| std::io::Error::new(std::io::ErrorKind::InvalidData, source))?;
            let key = path_key(relative).map_err(std::io::Error::other)?;
            state_db
                .file_state_version(folder.id, &key)
                .map(|version| {
                    version.is_some()
                        && expected_version
                            .is_none_or(|expected| version.as_deref() == Some(expected))
                })
                .map_err(std::io::Error::other)
        },
    )?;
    Ok(())
}

async fn sync_local_changes(
    folder: &SyncFolder,
    drive: &DriveClient,
    state_db: &StateDb,
    root_folder_id: &str,
    owner: (nix::unistd::Uid, nix::unistd::Gid),
    events: &broadcast::Sender<SyncEvent>,
    status: &FolderRun,
) -> Result<(), SyncError> {
    scan_local_changes(folder, state_db).await?;
    let mut untracked = false;
    for key in state_db.pending_local_paths(folder.id)? {
        if state_db.find_by_local_path(folder.id, &key)?.is_none()
            && local_metadata(folder, &folder.local_path.join(&key))
                .await?
                .is_some()
        {
            untracked = true;
            break;
        }
    }
    if untracked {
        status.active();
        let mut synced = 0;
        initial_pull(
            folder,
            drive,
            state_db,
            root_folder_id,
            "",
            owner,
            &mut synced,
        )
        .await?;
    }
    for key in state_db.pending_local_paths(folder.id)? {
        let Some(existing) = state_db.find_by_local_path(folder.id, &key)? else {
            continue;
        };
        if existing.is_folder
            || existing
                .remote_mime_type
                .as_deref()
                .and_then(google_document::kind)
                .is_some()
            || local_metadata(folder, &folder.local_path.join(&key))
                .await?
                .is_some()
            || !local_file_changed(folder, &folder.local_path.join(&key), &existing).await?
        {
            continue;
        }
        let mut blocked_by_file = false;
        for parent in Path::new(&key).ancestors().skip(1) {
            if local_metadata(folder, &folder.local_path.join(parent))
                .await?
                .is_some_and(|metadata| !metadata.is_dir())
            {
                blocked_by_file = true;
                break;
            }
        }
        if blocked_by_file {
            continue;
        }
        let Some(id) = &existing.drive_file_id else {
            continue;
        };
        let Some(remote) = drive.get_file(id).await? else {
            continue;
        };
        if !remote.trashed && remote_content_changed(&existing, &remote)? {
            status.active();
            let content = drive.download_file(id).await?;
            save_conflict(folder, state_db, &key, &content, "remote").await?;
            // Advance the comparison baseline only after the remote version is safe.
            record_state(folder.id, state_db, &key, &remote, false)?;
        }
    }
    retry_local_changes(
        folder,
        drive,
        state_db,
        root_folder_id,
        owner,
        events,
        status,
    )
    .await
}

fn remote_content_changed(
    existing: &FileStateEntry,
    remote: &DriveFile,
) -> Result<bool, SyncError> {
    if google_document::kind(&remote.mime_type).is_some() {
        return Ok(existing.md5_checksum != remote_checksum(remote)?);
    }
    Ok(existing.md5_checksum != remote.md5_checksum
        || (remote.md5_checksum.is_none() && existing.drive_modified_time != remote.modified_time))
}

fn conflict_path(key: &str, side: &str, identity: &str) -> Result<PathBuf, SyncError> {
    suffixed_path(key, &format!(".{side}-conflict-{identity}"), 255)
}

fn retained_path(key: &str, replacement_id: &str, max_bytes: usize) -> Result<PathBuf, SyncError> {
    let suffix = format!(".remote-history-{:x}", md5::compute(replacement_id));
    let retained = suffixed_path(key, &suffix, max_bytes)?;
    if retained == Path::new(key) {
        return suffixed_path(key, &format!("{suffix}.1"), max_bytes);
    }
    Ok(retained)
}

fn suffixed_path(key: &str, suffix: &str, max_bytes: usize) -> Result<PathBuf, SyncError> {
    let path = Path::new(key);
    let name = path
        .file_name()
        .ok_or_else(|| SyncError::Api("conflict has no filename".into()))?;
    let name = path_key(Path::new(name))?;
    let mut length = name.len().min(max_bytes - suffix.len());
    while !name.is_char_boundary(length) {
        length -= 1;
    }
    Ok(path.with_file_name(format!("{}{suffix}", &name[..length])))
}

async fn save_conflict(
    folder: &SyncFolder,
    state_db: &StateDb,
    key: &str,
    content: &[u8],
    side: &str,
) -> Result<String, SyncError> {
    let digest = format!("{:x}", md5::compute(content));
    let mut conflict = conflict_path(key, side, &digest)?;
    if LocalFs(&folder.local_path).try_exists(&folder.local_path.join(&conflict))? {
        if LocalFs(&folder.local_path).read(&folder.local_path.join(&conflict))? == content {
            let key = path_key(&conflict)?;
            state_db.queue_local_change(folder.id, &key)?;
            return Ok(key);
        }
        conflict = conflict_path(key, side, &Uuid::new_v4().to_string())?;
    }
    let key = path_key(&conflict)?;
    atomic_download(folder, &folder.local_path.join(&conflict), content).await?;
    let (uid, gid) = resolve_owner(&folder.owner_user, &folder.owner_group);
    LocalFs(&folder.local_path).chown(&folder.local_path.join(&conflict), uid, gid)?;
    state_db.queue_local_change(folder.id, &key)?;
    Ok(key)
}

async fn preserve_local_path(
    folder: &SyncFolder,
    state_db: &StateDb,
    key: &str,
) -> Result<String, SyncError> {
    let path = Path::new(key);
    let conflict = conflict_path(key, "local", &Uuid::new_v4().to_string())?;
    let conflict_key = path_key(&conflict)?;
    let version = state_db.file_state_version(folder.id, key)?;
    Recovery::new(&folder.local_path, folder.id).move_with_intent(
        &folder.local_path.join(path),
        &folder.local_path.join(&conflict),
        version.as_deref(),
    )?;
    state_db.queue_local_change(folder.id, &conflict_key)?;
    if LocalFs(&folder.local_path)
        .metadata(&folder.local_path.join(&conflict))?
        .is_dir()
    {
        queue_dirty_descendants(folder, state_db, &folder.local_path.join(&conflict)).await?;
    }
    Ok(conflict_key)
}

async fn atomic_download(
    folder: &SyncFolder,
    path: &Path,
    content: &[u8],
) -> Result<(), SyncError> {
    atomic_download_checked(folder, path, content, None)
        .await
        .map(|_| ())
}

async fn download_tracked(
    folder: &SyncFolder,
    path: &Path,
    content: &[u8],
    existing: &FileStateEntry,
) -> Result<bool, SyncError> {
    let current = match LocalFs(&folder.local_path).read(path) {
        Ok(current) => current,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::NotADirectory
                    | std::io::ErrorKind::IsADirectory
            ) =>
        {
            return Ok(false)
        }
        Err(error) => return Err(error.into()),
    };
    if existing.md5_checksum.as_ref() != Some(&format!("{:x}", md5::compute(&current))) {
        return Ok(false);
    }
    atomic_download_checked(folder, path, content, Some(&current)).await
}

async fn atomic_download_checked(
    folder: &SyncFolder,
    path: &Path,
    content: &[u8],
    expected: Option<&[u8]>,
) -> Result<bool, SyncError> {
    atomic_download_with(folder, path, content, expected, |_| Ok(())).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DownloadPhase {
    Staged,
    Checked,
    Archived,
}

async fn atomic_download_with(
    folder: &SyncFolder,
    path: &Path,
    content: &[u8],
    expected: Option<&[u8]>,
    mut before_publish: impl FnMut(DownloadPhase) -> std::io::Result<()>,
) -> Result<bool, SyncError> {
    use std::io::Write;
    let fs = LocalFs(&folder.local_path);
    let recovery = Recovery::new(&folder.local_path, folder.id);
    let parent = path
        .parent()
        .ok_or_else(|| SyncError::Api("download has no parent".into()))?;
    if expected.is_some() {
        if !fs.try_exists(parent)? {
            return Ok(false);
        }
    } else {
        fs.create_dir_all(parent)?;
    }
    let temporary = parent.join(format!(".gdrive-download-{}", Uuid::new_v4()));
    let result = async {
        blocking_fs(|| {
            let mut file = fs.create_new(&temporary)?;
            match fs.metadata(path) {
                Ok(metadata) => file.set_permissions(metadata.permissions())?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            file.write_all(content)?;
            file.sync_all()
        })?;
        before_publish(DownloadPhase::Staged)?;
        if let Some(expected) = expected {
            let unchanged = match fs.read(path) {
                Ok(current) => current == expected,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound
                            | std::io::ErrorKind::NotADirectory
                            | std::io::ErrorKind::IsADirectory
                    ) =>
                {
                    false
                }
                Err(error) => return Err(error.into()),
            };
            if !unchanged {
                fs.remove_file(&temporary)?;
                return Ok(false);
            }
        }
        before_publish(DownloadPhase::Checked)?;
        let archived = recovery.archive_replacement(path)?;
        if expected.is_some() && archived.is_none() {
            fs.remove_file(&temporary)?;
            return Ok(false);
        }
        before_publish(DownloadPhase::Archived)?;
        fs.rename_no_replace(&temporary, path)?;
        fs.sync_dir(parent)?;
        if let Some(archived) = archived {
            recovery.complete_replacement(&archived)?;
        }
        Ok::<bool, SyncError>(true)
    }
    .await;
    if result.is_err() {
        if let Err(error) = fs.remove_file(&temporary) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("could not remove incomplete download: {error}");
            }
        }
    }
    result
}

async fn retry_local_changes(
    folder: &SyncFolder,
    drive: &DriveClient,
    state_db: &StateDb,
    root_folder_id: &str,
    owner: (nix::unistd::Uid, nix::unistd::Gid),
    events: &broadcast::Sender<SyncEvent>,
    status: &FolderRun,
) -> Result<(), SyncError> {
    let mut paths = Vec::new();
    for key in state_db.pending_local_paths(folder.id)? {
        paths.push((
            local_metadata(folder, &folder.local_path.join(&key))
                .await?
                .is_none(),
            key,
        ));
    }
    paths.sort();
    let mut failed_write = false;
    for (missing, rel_path) in paths {
        if missing && failed_write {
            continue;
        }
        let Some(revision) = state_db.pending_local_revision(folder.id, &rel_path)? else {
            continue;
        };
        let change = LocalChange {
            path: folder.local_path.join(&rel_path),
            kind: crate::local_watcher::LocalChangeKind::Other,
        };
        let work = format!("local {rel_path}");
        let result = handle_local_change(
            folder,
            drive,
            state_db,
            root_folder_id,
            &change,
            owner.0,
            owner.1,
            status,
        )
        .await;
        match result {
            Ok(applied) => {
                let existing = state_db.find_by_local_path(folder.id, &rel_path)?;
                let changed_again = match existing {
                    Some(existing) => local_file_changed(folder, &change.path, &existing).await?,
                    None => local_metadata(folder, &change.path).await?.is_some(),
                };
                if !changed_again {
                    state_db.complete_local_revision(folder.id, &rel_path, revision)?;
                }
                status.finish(&work, Ok(()));
                if applied {
                    let _ = events.send(SyncEvent::LocalChangeUploaded {
                        folder_id: folder.id,
                        path: change.path,
                    });
                }
            }
            Err(error) => {
                failed_write |= !missing;
                status.finish(&work, Err(error.to_string()));
                let _ = events.send(SyncEvent::Error {
                    folder_id: Some(folder.id),
                    message: error.to_string(),
                });
            }
        }
    }
    status.clear_error("local retry queue");
    Ok(())
}

fn is_connection_failure(error: &SyncError) -> bool {
    let transport_failure = |error: &reqwest::Error| {
        error.is_connect() || error.is_timeout() || error.is_request() || error.is_body()
    };
    match error {
        SyncError::Http(error) => transport_failure(error),
        SyncError::HttpBody(_) => true,
        SyncError::OAuthTransport(crate::auth::ReqwestOAuthError::Reqwest(error)) => {
            transport_failure(error)
        }
        SyncError::OAuthTransport(crate::auth::ReqwestOAuthError::Body(_)) => true,
        SyncError::OAuthTransport(crate::auth::ReqwestOAuthError::Unavailable(_)) => true,
        SyncError::Timeout { .. } => true,
        _ => false,
    }
}

/// Recursively downloads everything under `drive_folder_id` into
/// `folder.local_path/local_rel_prefix`, skipping files whose Drive
/// `modifiedTime`/checksum already match what's recorded in the state db.
async fn initial_pull(
    folder: &SyncFolder,
    drive: &DriveClient,
    state_db: &StateDb,
    drive_folder_id: &str,
    local_rel_prefix: &str,
    owner: (nix::unistd::Uid, nix::unistd::Gid),
    synced: &mut usize,
) -> Result<(), SyncError> {
    let (owner_uid, owner_gid) = owner;
    let children = drive.list_children(drive_folder_id).await?;

    for child in children {
        validate_remote_name(&child.name)?;
        let rel_path = if local_rel_prefix.is_empty() {
            google_document::local_name(&child)
        } else {
            format!("{local_rel_prefix}/{}", google_document::local_name(&child))
        };
        let local_path = folder.local_path.join(&rel_path);
        if state_db.pending_upload(folder.id, &rel_path)?.is_some() {
            continue;
        }
        if let Some(at_path) = state_db.find_by_local_path(folder.id, &rel_path)? {
            if at_path.drive_file_id.as_deref() != Some(&child.id) {
                let live = match &at_path.drive_file_id {
                    Some(id) => drive.get_file(id).await?,
                    None => None,
                };
                let live_path = match live.as_ref().filter(|file| !file.trashed) {
                    Some(file) => remote_path(folder, drive, file).await?,
                    None => None,
                };
                if let Some(chain) = live_path {
                    let mut destination = PathBuf::new();
                    for item in chain {
                        validate_remote_name(&item.name)?;
                        destination.push(google_document::local_name(&item));
                    }
                    let destination = path_key(&destination)?;
                    if destination == rel_path {
                        return Err(SyncError::Api(
                            "multiple Drive items map to the same local path".into(),
                        ));
                    }
                    if !relocate_remote_entry(
                        folder,
                        state_db,
                        live.as_ref().unwrap(),
                        &destination,
                    )
                    .await?
                    {
                        continue;
                    }
                } else {
                    let archived = if local_file_changed(folder, &local_path, &at_path).await?
                        || (at_path.is_folder
                            && queue_dirty_descendants(folder, state_db, &local_path).await?)
                    {
                        if LocalFs(&folder.local_path).try_exists(&local_path)? {
                            preserve_local_path(folder, state_db, &rel_path).await?;
                        }
                        None
                    } else {
                        Recovery::new(&folder.local_path, folder.id).archive_removal(&local_path)?
                    };
                    state_db.remove_file_state(folder.id, &rel_path)?;
                    if let Some(archived) = archived {
                        Recovery::new(&folder.local_path, folder.id)
                            .complete_replacement(&archived)?;
                    }
                }
            }
        }
        if !relocate_remote_entry(folder, state_db, &child, &rel_path).await? {
            continue;
        }
        if child.mime_type == FOLDER_MIME_TYPE {
            if let Some(existing) = state_db.find_by_drive_id(folder.id, &child.id)? {
                if local_file_changed(folder, &local_path, &existing).await? {
                    state_db.queue_local_change(folder.id, &existing.local_rel_path)?;
                    continue;
                }
            } else if LocalFs(&folder.local_path).try_exists(&local_path)?
                && !LocalFs(&folder.local_path).metadata(&local_path)?.is_dir()
            {
                preserve_local_path(folder, state_db, &rel_path).await?;
            }
            LocalFs(&folder.local_path).create_dir_all(&local_path)?;
            LocalFs(&folder.local_path).chown(&local_path, owner_uid, owner_gid)?;
            record_state(folder.id, state_db, &rel_path, &child, true)?;
            Box::pin(initial_pull(
                folder, drive, state_db, &child.id, &rel_path, owner, synced,
            ))
            .await?;
        } else {
            if let Some(existing) = state_db.find_by_drive_id(folder.id, &child.id)? {
                if local_file_changed(folder, &local_path, &existing).await? {
                    if remote_content_changed(&existing, &child)? && existing.md5_checksum.is_some()
                    {
                        let content = download_content(drive, &child).await?;
                        save_conflict(folder, state_db, &rel_path, &content, "remote").await?;
                        record_state(folder.id, state_db, &rel_path, &child, false)?;
                    }
                    state_db.queue_local_change(folder.id, &existing.local_rel_path)?;
                    continue;
                }
            }
            if !needs_download(state_db, folder.id, &rel_path, &child)? {
                continue;
            }
            let content = download_content(drive, &child).await?;
            if let Some(existing) = state_db.find_by_drive_id(folder.id, &child.id)? {
                if !download_tracked(folder, &local_path, &content, &existing).await? {
                    state_db.queue_local_change(folder.id, &existing.local_rel_path)?;
                    continue;
                }
            } else {
                if LocalFs(&folder.local_path).try_exists(&local_path)? {
                    preserve_local_path(folder, state_db, &rel_path).await?;
                }
                atomic_download(folder, &local_path, &content).await?;
            }
            LocalFs(&folder.local_path).chown(&local_path, owner_uid, owner_gid)?;
            record_state(folder.id, state_db, &rel_path, &child, false)?;
            *synced += 1;
        }
    }

    Ok(())
}

fn validate_remote_name(name: &str) -> Result<(), SyncError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || is_internal_path(Path::new(name))
        || name.contains('/')
        || name.contains('\0')
    {
        return Err(SyncError::Api(
            "Drive name cannot be represented safely as a local filename".into(),
        ));
    }
    Ok(())
}

async fn relocate_remote_entry(
    folder: &SyncFolder,
    state_db: &StateDb,
    remote: &DriveFile,
    rel_path: &str,
) -> Result<bool, SyncError> {
    let Some(existing) = state_db.find_by_drive_id(folder.id, &remote.id)? else {
        return Ok(true);
    };
    if existing.local_rel_path == rel_path {
        return Ok(true);
    }
    let old = folder.local_path.join(&existing.local_rel_path);
    if state_db.has_pending_local_change(folder.id, &existing.local_rel_path)?
        || local_file_changed(folder, &old, &existing).await?
        || (existing.is_folder && queue_dirty_descendants(folder, state_db, &old).await?)
    {
        state_db.queue_local_change(folder.id, &existing.local_rel_path)?;
        return Ok(false);
    }
    let new = folder.local_path.join(rel_path);
    if LocalFs(&folder.local_path).try_exists(&new)? {
        if state_db.find_by_local_path(folder.id, rel_path)?.is_some() {
            return Err(SyncError::Api(
                "remote move targets another tracked Drive item".into(),
            ));
        }
        for key in state_db.pending_local_paths(folder.id)? {
            if (Path::new(&key).starts_with(rel_path) || Path::new(rel_path).starts_with(&key))
                && state_db.pending_upload(folder.id, &key)?.is_some()
            {
                return Ok(false);
            }
        }
        preserve_local_path(folder, state_db, rel_path).await?;
        state_db.complete_local_change(folder.id, rel_path)?;
    }
    if state_db.has_pending_local_change(folder.id, rel_path)? {
        return Ok(false);
    }
    if let Some(parent) = new.parent() {
        LocalFs(&folder.local_path).create_dir_all(parent)?;
    }
    let version = state_db.file_state_version(folder.id, &existing.local_rel_path)?;
    let intent = match Recovery::new(&folder.local_path, folder.id).move_with_intent(
        &old,
        &new,
        version.as_deref(),
    ) {
        Ok(intent) => intent,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    state_db.relocate_file_state(folder.id, &existing.local_rel_path, rel_path)?;
    Recovery::new(&folder.local_path, folder.id).complete_replacement(&intent)?;
    Ok(true)
}

/// Resolve live ancestry rather than trusting stale directory mappings after moves.
async fn remote_path(
    folder: &SyncFolder,
    drive: &DriveClient,
    file: &DriveFile,
) -> Result<Option<Vec<DriveFile>>, SyncError> {
    let mut root_id = folder
        .drive_folder_id
        .as_deref()
        .unwrap_or("root")
        .to_owned();
    let mut chain = vec![file.clone()];
    let mut visited = HashSet::new();
    for _ in 0..256 {
        let current = chain.last().unwrap();
        if current.id == root_id {
            chain.pop();
            chain.reverse();
            return Ok(Some(chain));
        }
        if !visited.insert(current.id.clone()) {
            return Err(SyncError::Api("cycle in Drive parent hierarchy".into()));
        }
        let Some(parent) = current.parents.first() else {
            return Ok(None);
        };
        if parent == &root_id {
            chain.reverse();
            return Ok(Some(chain));
        }
        if root_id == "root" {
            root_id = drive
                .get_file("root")
                .await?
                .ok_or_else(|| SyncError::Api("Drive root is unavailable".into()))?
                .id;
            if parent == &root_id {
                chain.reverse();
                return Ok(Some(chain));
            }
        }
        let Some(parent_file) = drive.get_file(parent).await? else {
            return Ok(None);
        };
        if parent_file.trashed {
            return Ok(None);
        }
        chain.push(parent_file);
    }
    Err(SyncError::Api("Drive hierarchy exceeds 256 levels".into()))
}

async fn local_metadata(
    folder: &SyncFolder,
    path: &Path,
) -> Result<Option<std::fs::Metadata>, SyncError> {
    match LocalFs(&folder.local_path).metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

async fn local_file_changed(
    folder: &SyncFolder,
    path: &Path,
    existing: &FileStateEntry,
) -> Result<bool, SyncError> {
    let Some(metadata) = local_metadata(folder, path).await? else {
        return Ok(true);
    };
    if metadata.is_dir() != existing.is_folder {
        return Ok(true);
    }
    if existing.is_folder {
        return Ok(false);
    }
    match LocalFs(&folder.local_path).read(path) {
        Ok(content) => Ok(existing
            .md5_checksum
            .as_ref()
            .is_none_or(|checksum| checksum != &format!("{:x}", md5::compute(content)))),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(true)
        }
        Err(error) => Err(error.into()),
    }
}

async fn queue_dirty_descendants(
    folder: &SyncFolder,
    state_db: &StateDb,
    directory: &Path,
) -> Result<bool, SyncError> {
    let mut directories = vec![directory.to_path_buf()];
    let mut dirty = false;
    while let Some(directory) = directories.pop() {
        let entries = match LocalFs(&folder.local_path).read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let (name, file_type) = entry?;
            let path = directory.join(&name);
            if name == crate::recovery::DIRECTORY {
                Recovery::new(&folder.local_path, folder.id).validate(&path)?;
                continue;
            }
            let relative = path.strip_prefix(&folder.local_path)?;
            if is_internal_path(relative) {
                continue;
            }
            let key = path_key(relative)?;
            let existing = state_db.find_by_local_path(folder.id, &key)?;
            let changed = match existing {
                Some(existing) => local_file_changed(folder, &path, &existing).await?,
                None => true,
            };
            if changed {
                state_db.queue_local_change(folder.id, &key)?;
                dirty = true;
            }
            if file_type.is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    format!("descendant symbolic links are not supported: {key}"),
                )
                .into());
            }
            if file_type.is_dir() {
                directories.push(path);
            }
        }
    }
    Ok(dirty)
}

fn needs_download(
    state_db: &StateDb,
    folder_id: Uuid,
    rel_path: &str,
    remote: &DriveFile,
) -> Result<bool, SyncError> {
    match state_db.find_by_drive_id(folder_id, &remote.id)? {
        Some(existing) => Ok(existing.local_rel_path != rel_path
            || existing.md5_checksum != remote_checksum(remote)?),
        None => Ok(true),
    }
}

fn record_state(
    folder_id: Uuid,
    state_db: &StateDb,
    rel_path: &str,
    remote: &DriveFile,
    is_folder: bool,
) -> Result<(), SyncError> {
    state_db.upsert_file_state(&FileStateEntry {
        sync_folder_id: folder_id,
        local_rel_path: rel_path.to_string(),
        drive_file_id: Some(remote.id.clone()),
        is_folder,
        local_mtime_secs: Some(now_secs()),
        drive_modified_time: remote.modified_time.clone(),
        md5_checksum: remote_checksum(remote)?,
        remote_mime_type: Some(remote.mime_type.clone()),
    })
}

fn remote_checksum(remote: &DriveFile) -> Result<Option<String>, SyncError> {
    Ok(match google_document::content(remote)? {
        Some(content) => Some(format!("{:x}", md5::compute(content))),
        None => remote.md5_checksum.clone(),
    })
}

async fn download_content(
    drive: &DriveClient,
    remote: &DriveFile,
) -> Result<bytes::Bytes, SyncError> {
    match google_document::content(remote)? {
        Some(content) => Ok(content.into()),
        None => drive.download_file(&remote.id).await,
    }
}

async fn handle_local_change(
    folder: &SyncFolder,
    drive: &DriveClient,
    state_db: &StateDb,
    root_folder_id: &str,
    change: &LocalChange,
    owner_uid: nix::unistd::Uid,
    owner_gid: nix::unistd::Gid,
    status: &FolderRun,
) -> Result<bool, SyncError> {
    let Ok(rel_path) = change.path.strip_prefix(&folder.local_path) else {
        return Ok(false);
    };
    let rel_path_str = path_key(rel_path)?;
    if rel_path_str.is_empty() {
        return Ok(false);
    }

    let mut pending = state_db.pending_upload(folder.id, &rel_path_str)?;
    let mut completed_pending = false;
    if let Some(upload) = &mut pending {
        status.active();
        let uploaded = match &upload.uploaded {
            Some(file) => Some(file.clone()),
            None => drive.get_file(&upload.file_id).await?,
        };
        if let Some(file) = uploaded {
            upload.uploaded = Some(file);
            state_db.set_pending_upload(folder.id, &rel_path_str, Some(upload))?;
            finish_upload(folder, drive, state_db, &rel_path_str, upload).await?;
            pending = None;
            completed_pending = true;
        }
    }
    let metadata = match local_metadata(folder, &change.path).await? {
        Some(metadata) => metadata,
        None => {
            state_db.set_pending_upload(folder.id, &rel_path_str, None)?;
            if let Some(existing) = find_local_state(state_db, folder.id, &rel_path_str)? {
                if let Some(drive_id) = existing.drive_file_id {
                    status.active();
                    drive.trash_file(&drive_id).await?;
                }
                state_db.remove_file_state(folder.id, &rel_path_str)?;
                return Ok(true);
            }
            status.clear_error(&format!("local {rel_path_str}"));
            return Ok(completed_pending);
        }
    };

    let existing = find_local_state(state_db, folder.id, &rel_path_str)?;
    if metadata.is_dir() && existing.as_ref().is_some_and(|entry| entry.is_folder) {
        return Ok(completed_pending);
    }
    let content = if metadata.is_dir() {
        None
    } else {
        Some(LocalFs(&folder.local_path).read(&change.path)?)
    };
    if let Some(content) = &content {
        let checksum = format!("{:x}", md5::compute(content));
        let native = existing
            .as_ref()
            .and_then(|entry| entry.remote_mime_type.as_deref())
            .and_then(google_document::kind)
            .is_some();
        let linked_source = match google_document::linked_id(content) {
            Some(id) => state_db.find_by_drive_id(folder.id, id)?,
            None => None,
        };
        let matches_native_source = linked_source.as_ref().is_some_and(|source| {
            source
                .remote_mime_type
                .as_deref()
                .and_then(google_document::kind)
                .is_some()
                && source.md5_checksum.as_deref() == Some(&checksum)
                && source.local_rel_path != rel_path_str
        });
        if !native
            && (matches_native_source
                || (google_document::is_link_name(rel_path) && existing.is_none()))
        {
            let id = google_document::linked_id(content).ok_or_else(|| {
                SyncError::Api(
                    "malformed Google document browser link; the source document was not changed"
                        .into(),
                )
            })?;
            return move_document_link(
                folder,
                drive,
                state_db,
                root_folder_id,
                rel_path,
                id,
                content,
            )
            .await;
        }
        if existing
            .as_ref()
            .and_then(|entry| entry.md5_checksum.as_deref())
            == Some(checksum.as_str())
        {
            return Ok(completed_pending);
        }
        if native {
            return Err(SyncError::Api(
                "Google document browser links are read-only; edit the document in your browser, or restore the link contents".into(),
            ));
        }
    }
    let name = rel_path
        .file_name()
        .map(|name| path_key(Path::new(name)))
        .transpose()?
        .ok_or_else(|| SyncError::Api("local file has no name".into()))?;
    let parent_drive_id = parent_drive_folder_id(folder, state_db, root_folder_id, rel_path)?;

    status.active();
    LocalFs(&folder.local_path).chown(&change.path, owner_uid, owner_gid)?;
    let mut upload = match pending {
        Some(upload) => upload,
        None => PendingUpload {
            file_id: drive.generate_file_id().await?,
            previous_drive_id: existing.and_then(|entry| entry.drive_file_id),
            is_folder: metadata.is_dir(),
            uploaded: None,
        },
    };
    upload.is_folder = metadata.is_dir();
    state_db.set_pending_upload(folder.id, &rel_path_str, Some(&upload))?;
    let uploaded = match content {
        Some(content) => {
            drive
                .upload_file(&upload.file_id, &name, &parent_drive_id, content)
                .await?
        }
        None => {
            drive
                .create_folder(&upload.file_id, &name, &parent_drive_id)
                .await?
        }
    };
    if uploaded.id != upload.file_id {
        return Err(SyncError::Api(
            "Drive returned an unexpected uploaded file ID".into(),
        ));
    }
    upload.uploaded = Some(uploaded);
    state_db.set_pending_upload(folder.id, &rel_path_str, Some(&upload))?;
    finish_upload(folder, drive, state_db, &rel_path_str, &upload).await?;

    Ok(true)
}

async fn move_document_link(
    folder: &SyncFolder,
    drive: &DriveClient,
    state_db: &StateDb,
    root_folder_id: &str,
    destination: &Path,
    id: &str,
    content: &[u8],
) -> Result<bool, SyncError> {
    let key = path_key(destination)?;
    if state_db.find_by_local_path(folder.id, &key)?.is_some() {
        return Err(SyncError::Api(
            "Google document move targets another tracked item; neither remote item was changed"
                .into(),
        ));
    }
    let existing = state_db.find_by_drive_id(folder.id, id)?
        .ok_or_else(|| SyncError::Api("untracked Google document browser link; bind its remote folder instead of uploading the link".into()))?;
    let mime = existing
        .remote_mime_type
        .as_deref()
        .filter(|mime| google_document::kind(mime).is_some())
        .ok_or_else(|| {
            SyncError::Api("browser-link ID does not identify a tracked Google document".into())
        })?;
    if LocalFs(&folder.local_path).try_exists(&folder.local_path.join(&existing.local_rel_path))?
        || existing.md5_checksum.as_deref() != Some(&format!("{:x}", md5::compute(content)))
    {
        return Err(SyncError::Api(
            "Google document links can be moved, but not copied or edited locally".into(),
        ));
    }
    let local_name = destination
        .file_name()
        .ok_or_else(|| SyncError::Api("browser link has no filename".into()))?;
    let local_name = path_key(Path::new(local_name))?;
    let name = google_document::remote_name(&local_name, mime)?;
    validate_remote_name(name)?;
    let parent = parent_drive_folder_id(folder, state_db, root_folder_id, destination)?;
    let remote = drive
        .get_file(id)
        .await?
        .filter(|file| !file.trashed && file.mime_type == mime)
        .ok_or_else(|| {
            SyncError::Api("Google document is unavailable; its local link was preserved".into())
        })?;
    let moved = drive.move_document(&remote, name, &parent).await?;
    if moved.id != id || moved.mime_type != mime {
        return Err(SyncError::Api(
            "Drive returned an unexpected moved document".into(),
        ));
    }
    state_db.relocate_file_state(folder.id, &existing.local_rel_path, &key)?;
    record_state(folder.id, state_db, &key, &moved, false)?;
    let path = folder.local_path.join(destination);
    let installed = atomic_download_checked(
        folder,
        &path,
        &google_document::content(&moved)?
            .ok_or_else(|| SyncError::Api("moved document has no browser link".into()))?,
        Some(content),
    )
    .await?;
    if !installed {
        state_db.queue_local_change(folder.id, &key)?;
        if LocalFs(&folder.local_path).try_exists(&path)? {
            return Err(SyncError::Api("local browser link changed during the remote move; local edits were preserved, restore the link contents to resume".into()));
        }
    } else {
        let (uid, gid) = resolve_owner(&folder.owner_user, &folder.owner_group);
        LocalFs(&folder.local_path).chown(&path, uid, gid)?;
    }
    Ok(true)
}

async fn finish_upload(
    folder: &SyncFolder,
    drive: &DriveClient,
    state_db: &StateDb,
    rel_path: &str,
    upload: &PendingUpload,
) -> Result<(), SyncError> {
    let uploaded = drive.get_file(&upload.file_id).await?;
    let Some(uploaded) = uploaded.filter(|file| !file.trashed) else {
        state_db.set_pending_upload(folder.id, rel_path, None)?;
        return Err(SyncError::Api(
            "replacement is missing or trashed; previous Drive copy was preserved and a new upload will be retried".into(),
        ));
    };
    if uploaded.id != upload.file_id {
        return Err(SyncError::Api(
            "pending replacement is unavailable or has an unexpected ID".into(),
        ));
    }
    if let Some(previous) = &upload.previous_drive_id {
        let existing = state_db.find_by_local_path(folder.id, rel_path)?;
        if let Some(remote) = drive.get_file(previous).await? {
            if !remote.trashed {
                if let Some(existing) = &existing {
                    if !existing.is_folder && remote_content_changed(existing, &remote)? {
                        let content = download_content(drive, &remote).await?;
                        save_conflict(folder, state_db, rel_path, &content, "remote").await?;
                        record_state(folder.id, state_db, rel_path, &remote, false)?;
                    }
                }
                let path = Path::new(rel_path);
                let name = path
                    .file_name()
                    .ok_or_else(|| SyncError::Api("replacement has no filename".into()))?;
                let local_name = google_document::local_name(&remote);
                if local_name == path_key(Path::new(name))? {
                    let link_suffix_bytes = local_name.len() - remote.name.len();
                    let remote_path = path.with_file_name(&remote.name);
                    let retained = retained_path(
                        &path_key(&remote_path)?,
                        &upload.file_id,
                        255 - link_suffix_bytes,
                    )?;
                    let name = retained
                        .file_name()
                        .ok_or_else(|| SyncError::Api("retained version has no filename".into()))?;
                    drive
                        .rename_file(previous, &path_key(Path::new(name))?)
                        .await?;
                }
            }
        }
        if existing
            .as_ref()
            .and_then(|entry| entry.drive_file_id.as_deref())
            == Some(previous.as_str())
        {
            state_db.release_replaced_state(folder.id, rel_path)?;
        }
    }
    record_state(folder.id, state_db, rel_path, &uploaded, upload.is_folder)?;
    state_db.set_pending_upload(folder.id, rel_path, None)?;
    Ok(())
}

fn find_local_state(
    state_db: &StateDb,
    folder_id: Uuid,
    rel_path: &str,
) -> Result<Option<FileStateEntry>, SyncError> {
    state_db.find_by_local_path(folder_id, rel_path)
}

/// Looks up (or queues creation of) the Drive folder corresponding to the
/// parent directory of `rel_path`, so newly created files/folders are
/// uploaded into the right place.
fn parent_drive_folder_id(
    folder: &SyncFolder,
    state_db: &StateDb,
    root_folder_id: &str,
    rel_path: &Path,
) -> Result<String, SyncError> {
    match rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        None => Ok(root_folder_id.to_string()),
        Some(parent_rel) => {
            let parent_rel_str = path_key(parent_rel)?;
            match state_db.find_by_local_path(folder.id, &parent_rel_str)? {
                Some(entry) if entry.is_folder && entry.drive_file_id.is_some() => {
                    Ok(entry.drive_file_id.unwrap())
                }
                _ => {
                    state_db.queue_local_change(folder.id, &parent_rel_str)?;
                    Err(SyncError::Api(format!(
                        "local parent folder {parent_rel_str} has not synced yet"
                    )))
                }
            }
        }
    }
}

async fn poll_remote_changes(
    folder: &SyncFolder,
    drive: &DriveClient,
    state_db: &StateDb,
    owner_uid: nix::unistd::Uid,
    owner_gid: nix::unistd::Gid,
    events: &broadcast::Sender<SyncEvent>,
    status: &FolderRun,
) -> Result<(), SyncError> {
    let Some(page_token) = state_db.get_page_token(folder.id)? else {
        return Ok(());
    };
    restore_local_intents(folder, state_db)?;

    let (changes, new_token) = drive.list_changes(&page_token).await?;
    let mut classified = Vec::new();
    for change in changes {
        let resolved = match change
            .file
            .as_ref()
            .filter(|file| !change.removed && !file.trashed && !file.parents.is_empty())
        {
            Some(file) => Some(remote_path(folder, drive, file).await?),
            None => None,
        };
        classified.push((change, resolved));
    }
    // Moves out of the root release paths just like deletions do.
    classified.sort_by_key(|(change, resolved)| {
        !(change.removed
            || change.file.as_ref().is_none_or(|file| file.trashed)
            || matches!(resolved, Some(None)))
    });

    let mut deferred = false;
    for (change, resolved) in classified {
        let mut existing = state_db.find_by_drive_id(folder.id, &change.file_id)?;
        let outside = matches!(&resolved, Some(None));
        if let Some(remote) = change
            .file
            .as_ref()
            .filter(|file| !file.trashed && !change.removed)
        {
            if let Some(Some(chain)) = resolved {
                let mut rel_path = PathBuf::new();
                let mut blocked = false;
                for item in &chain {
                    validate_remote_name(&item.name)?;
                    rel_path.push(google_document::local_name(item));
                    let key = path_key(&rel_path)?;
                    if !relocate_remote_entry(folder, state_db, item, &key).await?
                        || state_db.has_pending_local_change(folder.id, &key)?
                    {
                        deferred = true;
                        blocked = true;
                        break;
                    }
                    if let Some(at_path) = state_db.find_by_local_path(folder.id, &key)? {
                        if at_path.drive_file_id.as_deref() != Some(&item.id) {
                            return Err(SyncError::Api(
                                "multiple Drive items map to the same local path".into(),
                            ));
                        }
                    }
                    if item.mime_type == FOLDER_MIME_TYPE {
                        let path = folder.local_path.join(&rel_path);
                        if state_db.find_by_drive_id(folder.id, &item.id)?.is_none()
                            && LocalFs(&folder.local_path).try_exists(&path)?
                            && !LocalFs(&folder.local_path).metadata(&path)?.is_dir()
                        {
                            preserve_local_path(folder, state_db, &key).await?;
                        }
                        LocalFs(&folder.local_path)
                            .create_dir_all(&folder.local_path.join(&rel_path))?;
                        LocalFs(&folder.local_path).chown(
                            &folder.local_path.join(&rel_path),
                            owner_uid,
                            owner_gid,
                        )?;
                        record_state(folder.id, state_db, &key, item, true)?;
                    }
                }
                if blocked {
                    continue;
                }
                if chain.is_empty() {
                    continue;
                }
                existing = state_db.find_by_drive_id(folder.id, &change.file_id)?;
                if remote.mime_type == FOLDER_MIME_TYPE {
                    status.active();
                    let mut synced = 0;
                    initial_pull(
                        folder,
                        drive,
                        state_db,
                        &remote.id,
                        &path_key(&rel_path)?,
                        (owner_uid, owner_gid),
                        &mut synced,
                    )
                    .await?;
                    continue;
                }
                if existing.is_none() {
                    status.active();
                    let content = download_content(drive, remote).await?;
                    let path = folder.local_path.join(&rel_path);
                    if state_db.has_pending_local_change(folder.id, &path_key(&rel_path)?)? {
                        deferred = true;
                        continue;
                    }
                    if LocalFs(&folder.local_path).try_exists(&path)? {
                        preserve_local_path(folder, state_db, &path_key(&rel_path)?).await?;
                    }
                    atomic_download(folder, &path, &content).await?;
                    LocalFs(&folder.local_path).chown(&path, owner_uid, owner_gid)?;
                    record_state(folder.id, state_db, &path_key(&rel_path)?, remote, false)?;
                    let _ = events.send(SyncEvent::RemoteChangeApplied {
                        folder_id: folder.id,
                        path,
                    });
                    continue;
                }
            }
        }
        let Some(existing) = existing else { continue };

        let local_path = folder.local_path.join(&existing.local_rel_path);
        let deleted =
            outside || change.removed || change.file.as_ref().is_none_or(|file| file.trashed);
        if deleted && LocalFs(&folder.local_path).try_exists(&local_path)? {
            let dirty = local_file_changed(folder, &local_path, &existing).await?
                || (existing.is_folder
                    && queue_dirty_descendants(folder, state_db, &local_path).await?);
            if dirty {
                status.active();
                preserve_local_path(folder, state_db, &existing.local_rel_path).await?;
                state_db.remove_file_state(folder.id, &existing.local_rel_path)?;
                continue;
            }
        }
        if state_db.has_pending_local_change(folder.id, &existing.local_rel_path)? {
            deferred = true;
            continue;
        }
        if local_file_changed(folder, &local_path, &existing).await? {
            state_db.queue_local_change(folder.id, &existing.local_rel_path)?;
            deferred = true;
            continue;
        }
        if existing.is_folder {
            let dirty = queue_dirty_descendants(folder, state_db, &local_path).await?;
            if dirty || state_db.has_pending_local_change(folder.id, &existing.local_rel_path)? {
                deferred = true;
                continue;
            }
        }

        if deleted {
            status.active();
            let archived =
                Recovery::new(&folder.local_path, folder.id).archive_removal(&local_path)?;
            state_db.remove_file_state(folder.id, &existing.local_rel_path)?;
            if let Some(archived) = archived {
                Recovery::new(&folder.local_path, folder.id).complete_replacement(&archived)?;
            }
            continue;
        }

        if let Some(remote_file) = change.file {
            if remote_checksum(&remote_file)? == existing.md5_checksum {
                if google_document::kind(&remote_file.mime_type).is_some() {
                    record_state(
                        folder.id,
                        state_db,
                        &existing.local_rel_path,
                        &remote_file,
                        false,
                    )?;
                }
                continue; // Unchanged content, e.g. a metadata-only update.
            }
            status.active();
            let content = download_content(drive, &remote_file).await?;
            if !download_tracked(folder, &local_path, &content, &existing).await? {
                state_db.queue_local_change(folder.id, &existing.local_rel_path)?;
                deferred = true;
                continue;
            }
            LocalFs(&folder.local_path).chown(&local_path, owner_uid, owner_gid)?;
            record_state(
                folder.id,
                state_db,
                &existing.local_rel_path,
                &remote_file,
                existing.is_folder,
            )?;
            let _ = events.send(SyncEvent::RemoteChangeApplied {
                folder_id: folder.id,
                path: local_path,
            });
        }
    }

    if !deferred {
        state_db.set_page_token(folder.id, &new_token)?;
    }
    Ok(())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive_client::tests::{Reply, Server};

    #[tokio::test]
    async fn drive_folder_name_uses_metadata_and_rejects_unavailable_folders() {
        let server = Server::start(vec![
            Reply::json(
                r#"{"id":"folder","name":"Remote / folder","mimeType":"application/vnd.google-apps.folder"}"#,
            ),
            Reply::error(404),
            Reply::json(
                r#"{"id":"folder","name":"Deleted","mimeType":"application/vnd.google-apps.folder","trashed":true}"#,
            ),
            Reply::json(r#"{"id":"folder","name":"File","mimeType":"text/plain"}"#),
            Reply::json(
                r#"{"id":"folder","name":"","mimeType":"application/vnd.google-apps.folder"}"#,
            ),
        ]);
        let (root, _, engine) = local_fixture(&server, b"old").await;
        assert_eq!(
            engine.drive_folder_name("folder").await.unwrap(),
            "Remote / folder"
        );
        for _ in 0..4 {
            assert!(matches!(
                engine.drive_folder_name("folder").await,
                Err(SyncError::Api(_))
            ));
        }
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 5);
        assert!(requests
            .iter()
            .all(|request| request.starts_with("GET /files/folder?")));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn drive_folder_name_preserves_http_timeout_and_source() {
        let mut reply = Reply::json("{}");
        reply.header_delay = Duration::from_millis(150);
        let server = Server::start(vec![reply]);
        let (root, _, mut engine) = local_fixture(&server, b"old").await;
        engine.drive = Arc::new(server.client(Duration::from_millis(35), Duration::from_secs(2)));
        let error = engine.drive_folder_name("folder").await.unwrap_err();
        assert!(matches!(error, SyncError::Http(ref source) if source.is_timeout()));
        assert!(std::error::Error::source(&error).is_some());
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn startup_blocks_all_overlapping_roots_without_touching_them() {
        let server = Server::start((0..10).map(|_| Reply::json(
            r#"{"startPageToken":"start","files":[],"changes":[],"newStartPageToken":"next"}"#
        )).collect());
        let root = std::env::temp_dir().join(format!("gdrive-overlap-{}", Uuid::new_v4()));
        let first = SyncFolder::new("one", root.join("files"), "", "");
        let second = SyncFolder::new("two", root.join("files/nested"), "", "");
        let unrelated = SyncFolder::new("unrelated", root.join("sibling"), "", "");
        let mut config = AppConfig {
            sync_folders: vec![first.clone(), second.clone(), unrelated.clone()],
            ..AppConfig::default()
        };
        let mut engine = SyncEngine::new(
            config.clone(),
            StateDb::open(&root.join("state.sqlite")).unwrap(),
            String::new(),
        );
        engine.drive = Arc::new(server.client(Duration::from_secs(1), Duration::from_secs(2)));
        let mut events = engine.subscribe();
        engine.start_all(&config);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(events.recv().await.unwrap(),
                SyncEvent::InitialSyncComplete { folder_id, .. } if folder_id == unrelated.id)
            {
            }
        })
        .await
        .unwrap();
        assert!(!first.local_path.exists());
        assert!(!second.local_path.exists());
        for id in [first.id, second.id] {
            let snapshot = engine.sync_status();
            let state = snapshot
                .folders
                .iter()
                .find(|state| state.folder_id == id.to_string())
                .unwrap();
            assert!(!state.syncing);
            assert!(state
                .errors
                .iter()
                .any(|error| error.contains("roots overlap")));
        }
        assert_eq!(engine.running_folders(), vec![unrelated.id]);
        let unrelated_task = engine.tasks.lock().unwrap()[&unrelated.id].id();
        config.sync_folders[1].enabled = false;
        engine.stop_folder(second.id);
        engine.reconcile_blocked_roots(&config);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(events.recv().await.unwrap(),
                SyncEvent::InitialSyncComplete { folder_id, .. } if folder_id == first.id)
            {
            }
        })
        .await
        .unwrap();
        assert_eq!(
            engine.tasks.lock().unwrap()[&unrelated.id].id(),
            unrelated_task
        );
        assert!(engine.running_folders().contains(&first.id));
        assert!(engine
            .sync_status()
            .folders
            .iter()
            .all(|folder| folder.errors.is_empty()));
        engine.stop_folder(first.id);
        engine.stop_folder(unrelated.id);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !engine.roots.active.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn runtime_root_leases_reject_overlap_and_survive_until_worker_cancellation() {
        let mut reply = Reply::json(r#"{"startPageToken":"start"}"#);
        reply.header_delay = Duration::from_millis(500);
        let server = Server::start(vec![reply]);
        let (root, first, engine) = local_fixture(&server, b"old").await;
        let second = SyncFolder::new("nested", first.local_path.join("nested"), "", "");
        let mut events = engine.subscribe();
        engine.start_folder(first.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(events.recv().await.unwrap(),
                SyncEvent::FolderStarted { folder_id } if folder_id == first.id)
            {}
        })
        .await
        .unwrap();
        engine.start_folder(second.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(events.recv().await.unwrap(),
                SyncEvent::Error { folder_id: Some(id), message } if id == second.id && message.contains("roots overlap")) {}
        }).await.unwrap();
        assert!(!second.local_path.exists());
        assert_eq!(
            std::fs::read(first.local_path.join("file.txt")).unwrap(),
            b"old"
        );
        engine.stop_folder(first.id);
        assert!(!engine.roots.active.lock().unwrap().is_empty());
        engine.start_folder(second.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(events.recv().await.unwrap(),
                SyncEvent::FolderStarted { folder_id } if folder_id == second.id)
            {}
        })
        .await
        .unwrap();
        engine.stop_folder(second.id);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !engine.roots.active.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn workers_retry_resolution_timeouts_without_manual_restart() {
        let server = Server::start(vec![]);
        let (root, first, mut engine) = local_fixture(&server, b"old").await;
        engine.poll_interval_secs = 5;
        let second = SyncFolder::new("other", root.join("other"), "", "");
        let permit = Arc::clone(&engine.roots.resolution)
            .acquire_owned()
            .await
            .unwrap();
        let mut events = engine.subscribe();
        engine.start_folder(first.clone());
        engine.start_folder(second.clone());
        let mut waiting = HashSet::new();
        tokio::time::timeout(Duration::from_secs(4), async {
            while waiting.len() < 2 {
                if let SyncEvent::Error {
                    folder_id: Some(id),
                    message,
                } = events.recv().await.unwrap()
                {
                    assert!(message.contains("resolving a worker local root"));
                    waiting.insert(id);
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(waiting, HashSet::from([first.id, second.id]));
        assert_eq!(engine.running_folders().len(), 2);
        drop(permit);
        let mut started = HashSet::new();
        tokio::time::timeout(Duration::from_secs(7), async {
            while started.len() < 2 {
                if let SyncEvent::FolderStarted { folder_id } = events.recv().await.unwrap() {
                    started.insert(folder_id);
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(started, waiting);
        engine.stop_folder(first.id);
        engine.stop_folder(second.id);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !engine.roots.active.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn worker_inspection_keeps_its_slot_after_timeout_without_accumulating_jobs() {
        let gate = Arc::new(Semaphore::new(1));
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, stalled) = std::sync::mpsc::channel();
        let first = tokio::spawn(inspect_root(
            Arc::clone(&gate),
            Duration::from_millis(20),
            move || {
                started.send(()).unwrap();
                stalled.recv().unwrap();
            },
        ));
        tokio::time::timeout(Duration::from_secs(2), ready)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            first.await.unwrap(),
            Err(SyncError::Timeout { .. })
        ));
        assert_eq!(gate.available_permits(), 0);
        let invoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second = inspect_root(Arc::clone(&gate), Duration::from_millis(20), {
            let invoked = Arc::clone(&invoked);
            move || invoked.store(true, Ordering::SeqCst)
        })
        .await;
        assert!(matches!(second, Err(SyncError::Timeout { .. })));
        assert!(!invoked.load(Ordering::SeqCst));
        release.send(()).unwrap();
        let permit = tokio::time::timeout(Duration::from_secs(2), gate.acquire_owned())
            .await
            .unwrap()
            .unwrap();
        drop(permit);
    }

    #[tokio::test]
    async fn cancellation_before_admission_cannot_publish_an_active_root() {
        let path = std::env::temp_dir().join(format!("gdrive-pending-root-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        let root = local_roots::ResolvedRoot::new(&path).unwrap();
        let roots = Arc::new(RootRegistry::default());
        let id = Uuid::new_v4();
        let pending = RootLease::register(Arc::clone(&roots), id, 1);
        roots.retire(id);
        assert!(matches!(pending.admit(&root).await,
            Err(SyncError::Io(error)) if error.kind() == std::io::ErrorKind::Interrupted));
        let replacement = RootLease::acquire(Arc::clone(&roots), Uuid::new_v4(), 2, &root)
            .await
            .unwrap();
        assert!(roots.active.lock().unwrap()[&1].retiring);
        drop(pending);
        drop(replacement);
        assert!(roots.active.lock().unwrap().is_empty());
        std::fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn duplicate_ids_cannot_consume_a_startup_overlap_error() {
        let server = Server::start(vec![]);
        let (root, first, engine) = local_fixture(&server, b"keep").await;
        let mut second = first.clone();
        second.local_path = first.local_path.join("nested");
        let config = AppConfig {
            sync_folders: vec![first.clone(), second],
            ..AppConfig::default()
        };
        engine.start_all(&config);
        assert!(engine.running_folders().is_empty());
        assert!(engine.sync_status().folders[0].errors[0].contains("duplicate enabled"));
        assert!(!first.local_path.join("nested").exists());
        assert_eq!(
            std::fs::read(first.local_path.join("file.txt")).unwrap(),
            b"keep"
        );
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_a_worker_cannot_release_its_root_during_a_filesystem_mutation() {
        let path = std::env::temp_dir().join(format!("gdrive-root-lifetime-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        let root = local_roots::ResolvedRoot::new(&path).unwrap();
        let roots = Arc::new(RootRegistry::default());
        let folder_id = Uuid::new_v4();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let worker = tokio::spawn({
            let roots = Arc::clone(&roots);
            let root = root.clone();
            async move {
                let _lease = RootLease::acquire(roots, folder_id, 1, &root)
                    .await
                    .unwrap();
                blocking_fs(|| {
                    entered.send(()).unwrap();
                    gate.recv_timeout(Duration::from_secs(3))
                        .map_err(std::io::Error::other)?;
                    std::fs::write(root.path.join("finished"), b"old mutation finished")
                })
                .unwrap();
            }
        });
        tokio::time::timeout(Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap();
        roots.retire(folder_id);
        worker.abort();
        let mut replacement = tokio::spawn({
            let roots = Arc::clone(&roots);
            async move {
                let _lease = RootLease::acquire(roots, Uuid::new_v4(), 2, &root)
                    .await
                    .unwrap();
                assert_eq!(
                    std::fs::read(root.path.join("finished")).unwrap(),
                    b"old mutation finished"
                );
            }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut replacement)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), replacement)
            .await
            .unwrap()
            .unwrap();
        let _ = worker.await;
        assert!(roots.active.lock().unwrap().is_empty());
        std::fs::remove_dir_all(path).unwrap();
    }

    const UPLOADED_NEW: &str = r#"{"id":"new-id","name":"file.txt","mimeType":"text/plain","md5Checksum":"22af645d1859cb5ca6da0c484f1f37ea"}"#;
    const REMOTE_OLD: &str = r#"{"id":"old-id","name":"file.txt","mimeType":"text/plain","md5Checksum":"149603e6c03516362a8da23f624db945"}"#;

    #[tokio::test]
    async fn malformed_moved_native_links_cannot_be_uploaded_before_source_deletion() {
        let server = Server::start(vec![]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        let remote: DriveFile = serde_json::from_str(
            r#"{"id":"doc-id","name":"Notes","mimeType":"application/vnd.google-apps.document"}"#,
        )
        .unwrap();
        let source = google_document::local_name(&remote);
        let destination = "Renamed.gdoc.desktop";
        record_state(folder.id, &engine.state_db, &source, &remote, false).unwrap();
        tokio::fs::write(
            folder.local_path.join(destination),
            b"[Desktop Entry]\nType=Link\nURL=https://example.com/\n",
        )
        .await
        .unwrap();
        engine
            .state_db
            .queue_local_change(folder.id, &source)
            .unwrap();
        engine
            .state_db
            .queue_local_change(folder.id, destination)
            .unwrap();
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(server.requests.try_iter().next().is_none());
        assert!(engine
            .state_db
            .find_by_drive_id(folder.id, "doc-id")
            .unwrap()
            .is_some());
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .contains(&source));
        assert!(engine.sync_status().folders[0]
            .errors
            .iter()
            .any(|message| message.contains("malformed")));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn ordinary_text_containing_a_link_marker_is_uploaded_normally() {
        let content = b"ordinary text\nX-GDrive-Id=not-a-native-link\n";
        let uploaded: &'static str = Box::leak(format!(
            r#"{{"id":"ordinary-id","name":"file.txt","mimeType":"text/plain","md5Checksum":"{:x}"}}"#, md5::compute(content),
        ).into_boxed_str());
        let server = Server::start(vec![
            Reply::json(r#"{"ids":["ordinary-id"]}"#),
            Reply::json(uploaded),
            Reply::json(uploaded),
        ]);
        let (root, folder, engine) = local_fixture(&server, content).await;
        engine
            .state_db
            .remove_file_state(folder.id, "file.txt")
            .unwrap();
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        assert!(engine.sync_status().folders[0].errors.is_empty());
        assert!(server
            .requests
            .try_iter()
            .any(|request| request.starts_with("POST ")
                && request.contains("X-GDrive-Id=not-a-native-link")));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn native_moves_reject_tracked_destinations_before_contacting_drive() {
        let server = Server::start(vec![]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        let remote: DriveFile = serde_json::from_str(
            r#"{"id":"doc-id","name":"Notes","mimeType":"application/vnd.google-apps.document"}"#,
        )
        .unwrap();
        let source = google_document::local_name(&remote);
        let destination = "Target.gdoc.desktop";
        record_state(folder.id, &engine.state_db, &source, &remote, false).unwrap();
        let target: DriveFile = serde_json::from_str(r#"{"id":"target-id","name":"Target.gdoc.desktop","mimeType":"text/plain","md5Checksum":"ordinary"}"#).unwrap();
        record_state(folder.id, &engine.state_db, destination, &target, false).unwrap();
        tokio::fs::write(
            folder.local_path.join(destination),
            google_document::content(&remote).unwrap().unwrap(),
        )
        .await
        .unwrap();
        engine
            .state_db
            .queue_local_change(folder.id, &source)
            .unwrap();
        engine
            .state_db
            .queue_local_change(folder.id, destination)
            .unwrap();
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(server.requests.try_iter().next().is_none());
        assert_eq!(
            engine
                .state_db
                .find_by_local_path(folder.id, destination)
                .unwrap()
                .unwrap()
                .drive_file_id
                .as_deref(),
            Some("target-id")
        );
        assert_eq!(
            engine
                .state_db
                .find_by_drive_id(folder.id, "doc-id")
                .unwrap()
                .unwrap()
                .local_rel_path,
            source
        );
        assert!(engine.sync_status().folders[0]
            .errors
            .iter()
            .any(|message| message.contains("another tracked")));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn native_moves_preserve_intervening_edits_and_deletions_and_record_remote_success() {
        for deleted in [false, true] {
            const DOC: &str = r#"{"id":"doc-id","name":"Notes","mimeType":"application/vnd.google-apps.document","parents":["root"]}"#;
            let mut moved = Reply::json(
                r#"{"id":"doc-id","name":"Renamed","mimeType":"application/vnd.google-apps.document","parents":["root"]}"#,
            );
            moved.header_delay = Duration::from_millis(150);
            let server = Server::start(vec![Reply::json(DOC), moved]);
            let (root, folder, engine) = local_fixture(&server, b"old").await;
            let remote: DriveFile = serde_json::from_str(DOC).unwrap();
            record_state(
                folder.id,
                &engine.state_db,
                &google_document::local_name(&remote),
                &remote,
                false,
            )
            .unwrap();
            let key = "Renamed.gdoc.desktop";
            let path = folder.local_path.join(key);
            tokio::fs::write(&path, google_document::content(&remote).unwrap().unwrap())
                .await
                .unwrap();
            engine.state_db.queue_local_change(folder.id, key).unwrap();
            let status = engine.status.start(folder.id, 1);
            let change = LocalChange {
                path: path.clone(),
                kind: crate::local_watcher::LocalChangeKind::Modified,
            };
            let (result, ()) = tokio::join!(
                handle_local_change(
                    &folder,
                    &engine.drive,
                    &engine.state_db,
                    "root",
                    &change,
                    nix::unistd::Uid::current(),
                    nix::unistd::Gid::current(),
                    &status
                ),
                async {
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while !server
                            .requests
                            .try_iter()
                            .any(|request| request.starts_with("PATCH "))
                        {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                    if deleted {
                        tokio::fs::remove_file(&path).await.unwrap();
                    } else {
                        tokio::fs::write(&path, b"edited during move")
                            .await
                            .unwrap();
                    }
                }
            );
            if deleted {
                assert!(result.unwrap());
                assert!(!path.exists());
            } else {
                assert!(result.is_err());
                assert_eq!(tokio::fs::read(&path).await.unwrap(), b"edited during move");
            }
            assert_eq!(
                engine
                    .state_db
                    .find_by_drive_id(folder.id, "doc-id")
                    .unwrap()
                    .unwrap()
                    .local_rel_path,
                key
            );
            assert!(engine
                .state_db
                .pending_local_paths(folder.id)
                .unwrap()
                .contains(&key.to_string()));
            drop(engine);
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }

    #[tokio::test]
    async fn native_browser_edits_do_not_create_conflict_pointers_after_local_moves_or_deletions() {
        for moved in [false, true] {
            let server = Server::start(vec![Reply::json(
                r#"{"files":[{"id":"doc-id","name":"Notes","mimeType":"application/vnd.google-apps.document","modifiedTime":"updated-in-browser"}]}"#,
            )]);
            let (root, folder, engine) = local_fixture(&server, b"old").await;
            engine
                .state_db
                .complete_local_change(folder.id, "file.txt")
                .unwrap();
            let remote: DriveFile = serde_json::from_str(r#"{"id":"doc-id","name":"Notes","mimeType":"application/vnd.google-apps.document","modifiedTime":"before"}"#).unwrap();
            let key = google_document::local_name(&remote);
            record_state(folder.id, &engine.state_db, &key, &remote, false).unwrap();
            if moved {
                tokio::fs::write(
                    folder.local_path.join("Renamed.gdoc.desktop"),
                    google_document::content(&remote).unwrap().unwrap(),
                )
                .await
                .unwrap();
            }
            initial_pull(
                &folder,
                &engine.drive,
                &engine.state_db,
                "root",
                "",
                (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
                &mut 0,
            )
            .await
            .unwrap();
            assert_eq!(
                engine.state_db.pending_local_paths(folder.id).unwrap(),
                vec![key]
            );
            assert_eq!(server.requests.try_iter().count(), 1);
            drop(engine);
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }

    #[tokio::test]
    async fn native_documents_are_browser_links_and_follow_remote_renames_without_media_downloads()
    {
        let server = Server::start(vec![
            Reply::json(
                r#"{"files":[{"id":"doc-id","name":"Notes","mimeType":"application/vnd.google-apps.document"},{"id":"sheet-id","name":"Budget","mimeType":"application/vnd.google-apps.spreadsheet"},{"id":"slides-id","name":"Talk","mimeType":"application/vnd.google-apps.presentation"}]}"#,
            ),
            Reply::json(
                r#"{"changes":[{"fileId":"doc-id","removed":false,"file":{"id":"doc-id","name":"Renamed","mimeType":"application/vnd.google-apps.document","parents":["root-id"],"modifiedTime":"updated"}}],"newStartPageToken":"next"}"#,
            ),
        ]);
        let (root, mut folder, mut engine) = local_fixture(&server, b"old").await;
        folder.drive_folder_id = Some("root-id".into());
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        let mut synced = 0;
        initial_pull(
            &folder,
            &engine.drive,
            &engine.state_db,
            "root-id",
            "",
            (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
            &mut synced,
        )
        .await
        .unwrap();
        assert_eq!(synced, 3);
        for (name, application, id) in [
            ("Notes.gdoc.desktop", "document", "doc-id"),
            ("Budget.gsheet.desktop", "spreadsheets", "sheet-id"),
            ("Talk.gslides.desktop", "presentation", "slides-id"),
        ] {
            let link = tokio::fs::read_to_string(folder.local_path.join(name))
                .await
                .unwrap();
            assert!(link.contains(&format!(
                "URL=https://docs.google.com/{application}/d/{id}/edit"
            )));
            engine.state_db.queue_local_change(folder.id, name).unwrap();
        }
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        engine.state_db = Arc::new(StateDb::open(&root.join("state.sqlite")).unwrap());
        engine
            .state_db
            .set_page_token(folder.id, "offline")
            .unwrap();
        poll_fixture(&folder, &engine).await.unwrap();
        assert!(!folder.local_path.join("Notes.gdoc.desktop").exists());
        assert!(
            tokio::fs::read_to_string(folder.local_path.join("Renamed.gdoc.desktop"))
                .await
                .unwrap()
                .contains("Name=Renamed")
        );
        let entry = engine
            .state_db
            .find_by_drive_id(folder.id, "doc-id")
            .unwrap()
            .unwrap();
        assert_eq!(
            entry.remote_mime_type.as_deref(),
            Some("application/vnd.google-apps.document")
        );
        assert_eq!(entry.drive_modified_time.as_deref(), Some("updated"));
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .all(|request| !request.contains("alt=media")));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn moving_a_native_document_link_updates_metadata_and_keeps_its_id() {
        const DOC: &str = r#"{"id":"doc-id","name":"Notes","mimeType":"application/vnd.google-apps.document","parents":["root-id"]}"#;
        const MOVED: &str = r#"{"id":"doc-id","name":"Renamed","mimeType":"application/vnd.google-apps.document","parents":["root-id"]}"#;
        let server = Server::start(vec![
            Reply::json(DOC),
            Reply::json(MOVED),
            Reply::json("{}"),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        let remote: DriveFile = serde_json::from_str(DOC).unwrap();
        let old = google_document::local_name(&remote);
        let new = "Renamed.gdoc.desktop";
        tokio::fs::write(
            folder.local_path.join(new),
            google_document::content(&remote).unwrap().unwrap(),
        )
        .await
        .unwrap();
        record_state(folder.id, &engine.state_db, &old, &remote, false).unwrap();
        engine.state_db.queue_local_change(folder.id, &old).unwrap();
        engine.state_db.queue_local_change(folder.id, new).unwrap();
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        assert_eq!(
            engine
                .state_db
                .find_by_drive_id(folder.id, "doc-id")
                .unwrap()
                .unwrap()
                .local_rel_path,
            new
        );
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].starts_with("PATCH /files/doc-id?"));
        assert!(requests[1].contains(r#""name":"Renamed""#));
        assert!(!requests[1].contains(r#""trashed":true"#));
        tokio::fs::remove_file(folder.local_path.join(new))
            .await
            .unwrap();
        engine.state_db.queue_local_change(folder.id, new).unwrap();
        retry_fixture(&folder, &engine, &status).await;
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("PATCH /files/doc-id "));
        assert!(requests[0].contains(r#""trashed":true"#));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn editing_a_native_browser_link_never_uploads_or_trashes_its_document() {
        let server = Server::start(vec![]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        let remote: DriveFile = serde_json::from_str(
            r#"{"id":"doc-id","name":"Notes","mimeType":"application/vnd.google-apps.document"}"#,
        )
        .unwrap();
        let key = google_document::local_name(&remote);
        record_state(folder.id, &engine.state_db, &key, &remote, false).unwrap();
        tokio::fs::write(folder.local_path.join(&key), b"locally modified link")
            .await
            .unwrap();
        engine.state_db.queue_local_change(folder.id, &key).unwrap();
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine.sync_status().folders[0]
            .errors
            .iter()
            .any(|message| message.contains("read-only")));
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .contains(&key));
        assert!(server.requests.try_iter().next().is_none());
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn a_directory_replacing_a_tracked_file_is_queued_not_a_fatal_download_error() {
        let server = Server::start(vec![]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        let path = folder.local_path.join("file.txt");
        let existing = engine
            .state_db
            .find_by_local_path(folder.id, "file.txt")
            .unwrap()
            .unwrap();
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(!download_tracked(&folder, &path, b"remote", &existing)
            .await
            .unwrap());
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"old").unwrap();
        assert!(
            !atomic_download_with(&folder, &path, b"remote", Some(b"old"), |phase| {
                if phase == DownloadPhase::Staged {
                    std::fs::remove_file(&path)?;
                    std::fs::create_dir(&path)?;
                }
                Ok(())
            })
            .await
            .unwrap()
        );
        scan_local_changes(&folder, &engine.state_db).await.unwrap();
        assert!(engine
            .state_db
            .has_pending_local_change(folder.id, "file.txt")
            .unwrap());
        assert!(path.is_dir());
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn staged_publication_keeps_late_writes_and_never_replaces_a_new_destination() {
        use std::io::Write;
        let server = Server::start(vec![]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        let path = folder.local_path.join("file.txt");
        let mut writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        atomic_download_with(&folder, &path, b"remote", Some(b"old"), |phase| {
            if phase == DownloadPhase::Archived {
                writer.write_all(b"-late")?;
            }
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"remote");
        let recovery = path.parent().unwrap().join(crate::recovery::DIRECTORY);
        let entries: Vec<_> = std::fs::read_dir(&recovery)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|entry| {
                entry.is_dir() && entry.file_name() != Some(std::ffi::OsStr::new("pending"))
            })
            .collect();
        assert_eq!(
            std::fs::read(entries[0].join("file.txt")).unwrap(),
            b"old-late"
        );
        let error = atomic_download_with(&folder, &path, b"new remote", Some(b"remote"), |phase| {
            if phase == DownloadPhase::Archived {
                std::fs::write(&path, b"new local")?;
            }
            Ok(())
        })
        .await
        .unwrap_err();
        assert!(matches!(error, SyncError::Io(ref source)
            if source.kind() == std::io::ErrorKind::AlreadyExists));
        assert_eq!(std::fs::read(&path).unwrap(), b"new local");
        assert!(
            !atomic_download_with(&folder, &path, b"remote", Some(b"new local"), |phase| {
                if phase == DownloadPhase::Checked {
                    std::fs::remove_file(&path)?;
                }
                Ok(())
            })
            .await
            .unwrap()
        );
        assert!(!path.exists());
        assert!(std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".gdrive-download-")));
        queue_dirty_descendants(&folder, &engine.state_db, &folder.local_path)
            .await
            .unwrap();
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .iter()
            .all(|key| !key.contains(crate::recovery::DIRECTORY)));
        assert!(validate_remote_name(crate::recovery::DIRECTORY).is_err());
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_publication_restores_before_local_retry_can_trash_drive() {
        for fail_during_publish in [false, true] {
            let server = Server::start(vec![]);
            let (root, folder, mut engine) = local_fixture(&server, b"old").await;
            let path = folder.local_path.join("file.txt");
            if fail_during_publish {
                assert!(
                    atomic_download_with(&folder, &path, b"remote", Some(b"old"), |phase| {
                        if phase == DownloadPhase::Archived {
                            return Err(std::io::Error::from(std::io::ErrorKind::StorageFull));
                        }
                        Ok(())
                    })
                    .await
                    .is_err()
                );
            } else {
                Recovery::new(&folder.local_path, folder.id)
                    .archive_replacement(&path)
                    .unwrap()
                    .unwrap();
            }
            assert!(!path.exists());
            engine.state_db = Arc::new(StateDb::open(&root.join("state.sqlite")).unwrap());
            let status = engine.status.start(folder.id, 1);
            sync_local_changes(
                &folder,
                &engine.drive,
                &engine.state_db,
                "root",
                (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
                &engine.events,
                &status,
            )
            .await
            .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"old");
            assert_eq!(server.requests.try_iter().count(), 0);
            assert!(engine
                .state_db
                .pending_local_paths(folder.id)
                .unwrap()
                .is_empty());
            assert_eq!(
                engine
                    .state_db
                    .find_by_local_path(folder.id, "file.txt")
                    .unwrap()
                    .unwrap()
                    .drive_file_id
                    .as_deref(),
                Some("old-id")
            );
            drop(engine);
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }

    #[tokio::test]
    async fn interrupted_removals_and_moves_reconcile_against_committed_state() {
        for moved in [false, true] {
            for committed in [false, true] {
                let server = Server::start(vec![]);
                let (root, folder, mut engine) = local_fixture(&server, b"old").await;
                let original = folder.local_path.join("file.txt");
                let target = folder.local_path.join("renamed.txt");
                if moved {
                    let version = engine
                        .state_db
                        .file_state_version(folder.id, "file.txt")
                        .unwrap();
                    Recovery::new(&folder.local_path, folder.id)
                        .move_with_intent(&original, &target, version.as_deref())
                        .unwrap();
                } else {
                    Recovery::new(&folder.local_path, folder.id)
                        .archive_removal(&original)
                        .unwrap()
                        .unwrap();
                }
                if committed {
                    if moved {
                        engine
                            .state_db
                            .relocate_file_state(folder.id, "file.txt", "renamed.txt")
                            .unwrap();
                    } else {
                        engine
                            .state_db
                            .remove_file_state(folder.id, "file.txt")
                            .unwrap();
                    }
                }
                engine.state_db = Arc::new(StateDb::open(&root.join("state.sqlite")).unwrap());
                let status = engine.status.start(folder.id, 1);
                sync_local_changes(
                    &folder,
                    &engine.drive,
                    &engine.state_db,
                    "root",
                    (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
                    &engine.events,
                    &status,
                )
                .await
                .unwrap();
                assert_eq!(original.exists(), !committed);
                assert_eq!(target.exists(), moved && committed);
                assert_eq!(server.requests.try_iter().count(), 0);
                assert!(engine
                    .state_db
                    .pending_local_paths(folder.id)
                    .unwrap()
                    .is_empty());
                drop(engine);
                tokio::fs::remove_dir_all(root).await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn completed_rebindings_do_not_restore_conflicts_over_a_user_deletion() {
        for (original_mapping, same_drive_id) in [(false, false), (true, false), (true, true)] {
            let server = Server::start(vec![Reply::json("{}")]);
            let (root, folder, mut engine) = local_fixture(&server, b"old").await;
            let path = folder.local_path.join("file.txt");
            let mut replacement = engine
                .state_db
                .find_by_local_path(folder.id, "file.txt")
                .unwrap()
                .unwrap();
            if !original_mapping {
                engine
                    .state_db
                    .remove_file_state(folder.id, "file.txt")
                    .unwrap();
            }
            let conflict = preserve_local_path(&folder, &engine.state_db, "file.txt")
                .await
                .unwrap();
            std::fs::write(&path, b"replacement").unwrap();
            let id = if same_drive_id { "old-id" } else { "new-id" };
            replacement.drive_file_id = Some(id.into());
            engine.state_db.upsert_file_state(&replacement).unwrap();
            std::fs::remove_file(&path).unwrap();
            engine.state_db = Arc::new(StateDb::open(&root.join("state.sqlite")).unwrap());
            scan_local_changes(&folder, &engine.state_db).await.unwrap();
            assert!(!path.exists());
            assert_eq!(
                std::fs::read(folder.local_path.join(conflict)).unwrap(),
                b"old"
            );
            let status = engine.status.start(folder.id, 1);
            assert!(handle_local_change(
                &folder,
                &engine.drive,
                &engine.state_db,
                "root",
                &LocalChange {
                    path,
                    kind: crate::local_watcher::LocalChangeKind::Modified
                },
                nix::unistd::Uid::current(),
                nix::unistd::Gid::current(),
                &status,
            )
            .await
            .unwrap());
            let requests: Vec<_> = server.requests.try_iter().collect();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].starts_with(&format!("PATCH /files/{id} ")));
            assert!(requests[0].contains(r#""trashed":true"#));
            drop(engine);
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }

    #[tokio::test]
    async fn staged_downloads_preserve_restricted_and_executable_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let server = Server::start(vec![]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        let path = folder.local_path.join("file.txt");
        for mode in [0o600, 0o750] {
            tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .await
                .unwrap();
            atomic_download(&folder, &path, b"remote").await.unwrap();
            assert_eq!(
                tokio::fs::metadata(&path)
                    .await
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                mode
            );
        }
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn restart_resumes_pending_retirement_before_treating_staged_ids_as_duplicates() {
        let server = Server::start(vec![
            Reply::json(
                r#"{"files":[{"id":"old-id","name":"file.txt","mimeType":"text/plain"},{"id":"new-id","name":"file.txt","mimeType":"text/plain"}]}"#,
            ),
            Reply::json(UPLOADED_NEW),
            Reply::json(REMOTE_OLD),
            Reply::json("{}"),
            Reply::json(r#"{"changes":[],"newStartPageToken":"next"}"#),
        ]);
        let (root, folder, mut engine) = local_fixture(&server, b"new").await;
        engine.state_db.set_page_token(folder.id, "start").unwrap();
        engine
            .state_db
            .set_pending_upload(
                folder.id,
                "file.txt",
                Some(&PendingUpload {
                    file_id: "new-id".into(),
                    previous_drive_id: Some("old-id".into()),
                    is_folder: false,
                    uploaded: Some(serde_json::from_str(UPLOADED_NEW).unwrap()),
                }),
            )
            .unwrap();
        engine.state_db = Arc::new(StateDb::open(&root.join("state.sqlite")).unwrap());
        engine.start_folder(folder.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref()
                != Some("next")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        engine.stop_folder(folder.id);
        tokio::task::yield_now().await;
        assert_eq!(
            engine
                .state_db
                .find_by_local_path(folder.id, "file.txt")
                .unwrap()
                .unwrap()
                .drive_file_id
                .as_deref(),
            Some("new-id")
        );
        assert!(server
            .requests
            .try_iter()
            .all(|request| !request.starts_with("POST ")));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn tracked_directory_replaced_with_a_file_stays_queued_at_its_original_path() {
        let server = Server::start(vec![Reply::json(
            r#"{"files":[{"id":"old-id","name":"file.txt","mimeType":"application/vnd.google-apps.folder"}]}"#,
        )]);
        let (root, folder, engine) = local_fixture(&server, b"replacement").await;
        let mut existing = engine
            .state_db
            .find_by_local_path(folder.id, "file.txt")
            .unwrap()
            .unwrap();
        existing.is_folder = true;
        existing.md5_checksum = None;
        engine.state_db.upsert_file_state(&existing).unwrap();
        initial_pull(
            &folder,
            &engine.drive,
            &engine.state_db,
            "root",
            "",
            (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
            &mut 0,
        )
        .await
        .unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join("file.txt"))
                .await
                .unwrap(),
            b"replacement"
        );
        assert_eq!(
            engine.state_db.pending_local_paths(folder.id).unwrap(),
            vec!["file.txt"]
        );
        assert_eq!(server.requests.try_iter().count(), 1);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn remote_rename_preserves_a_queued_untracked_destination_before_moving() {
        let server = Server::start(vec![Reply::json(
            r#"{"files":[{"id":"old-id","name":"b.txt","mimeType":"text/plain","md5Checksum":"149603e6c03516362a8da23f624db945"}]}"#,
        )]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        tokio::fs::write(folder.local_path.join("b.txt"), b"untracked local")
            .await
            .unwrap();
        scan_local_changes(&folder, &engine.state_db).await.unwrap();
        initial_pull(
            &folder,
            &engine.drive,
            &engine.state_db,
            "root",
            "",
            (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
            &mut 0,
        )
        .await
        .unwrap();
        assert!(!folder.local_path.join("file.txt").exists());
        assert_eq!(
            tokio::fs::read(folder.local_path.join("b.txt"))
                .await
                .unwrap(),
            b"old"
        );
        let pending = engine.state_db.pending_local_paths(folder.id).unwrap();
        let conflict = pending
            .iter()
            .find(|key| key.starts_with("b.txt.local-conflict-"))
            .unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join(conflict))
                .await
                .unwrap(),
            b"untracked local"
        );
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn long_utf8_conflicts_and_reserved_ancestor_names_do_not_block_local_scans() {
        let server = Server::start(vec![]);
        let (root, mut folder, engine) = local_fixture(&server, b"old").await;
        let parent = root.join(".gdrive-download-parent");
        tokio::fs::create_dir(&parent).await.unwrap();
        let destination = parent.join("files");
        tokio::fs::rename(&folder.local_path, &destination)
            .await
            .unwrap();
        folder.local_path = destination;
        let key = "\u{e9}".repeat(120);
        tokio::fs::write(folder.local_path.join(&key), b"local")
            .await
            .unwrap();
        scan_local_changes(&folder, &engine.state_db).await.unwrap();
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .contains(&key));
        let first = save_conflict(&folder, &engine.state_db, &key, b"remote", "remote")
            .await
            .unwrap();
        assert!(first.len() <= 255);
        tokio::fs::write(folder.local_path.join(&first), b"user edited conflict")
            .await
            .unwrap();
        let second = save_conflict(&folder, &engine.state_db, &key, b"remote", "remote")
            .await
            .unwrap();
        assert_ne!(first, second);
        assert!(second.len() <= 255);
        let local = preserve_local_path(&folder, &engine.state_db, &key)
            .await
            .unwrap();
        assert!(local.len() <= 255);
        assert_eq!(
            tokio::fs::read(folder.local_path.join(local))
                .await
                .unwrap(),
            b"local"
        );
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn coalescing_notifications_retains_watcher_errors() {
        let server = Server::start(vec![
            Reply::json(r#"{"startPageToken":"start"}"#),
            Reply::json(r#"{"files":[]}"#),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        let status = engine.status.start(folder.id, 1);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let change = || {
            Ok(LocalChange {
                path: folder.local_path.join("file.txt"),
                kind: crate::local_watcher::LocalChangeKind::Modified,
            })
        };
        tx.send(change()).unwrap();
        tx.send(Err(SyncError::Api("watcher persistence failed".into())))
            .unwrap();
        tx.send(change()).unwrap();
        assert!(coalesce_local_notifications(
            change(),
            &mut rx,
            folder.id,
            &engine.events,
            &status
        ));
        assert!(rx.try_recv().is_err());
        assert!(engine.sync_status().folders[0]
            .errors
            .iter()
            .any(|message| message.contains("watcher persistence failed")));
        status.finish(
            "local watch registrations",
            Err("registration failed".into()),
        );
        let mut events = engine.subscribe();
        let worker = tokio::spawn({
            let folder = folder.clone();
            let state_db = Arc::clone(&engine.state_db);
            let drive = Arc::clone(&engine.drive);
            let events = engine.events.clone();
            async move {
                run_folder(
                    folder,
                    state_db,
                    drive,
                    events,
                    Duration::from_secs(60),
                    &status,
                )
                .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(
                events.recv().await.unwrap(),
                SyncEvent::InitialSyncComplete { .. }
            ) {}
        })
        .await
        .unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        let errors = &engine.sync_status().folders[0].errors;
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("watcher persistence failed"));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn editing_maximum_length_history_names_retains_to_a_distinct_name() {
        for event_id in ["old-id", "new-id"] {
            let key = path_key(&retained_path(&"x".repeat(207), event_id, 255).unwrap()).unwrap();
            assert_eq!(key.len(), 255);
            let mut previous: DriveFile = serde_json::from_str(REMOTE_OLD).unwrap();
            previous.name = key.clone();
            let mut uploaded: DriveFile = serde_json::from_str(UPLOADED_NEW).unwrap();
            uploaded.name = key.clone();
            let server = Server::start(vec![
                Reply::json(serde_json::to_string(&uploaded).unwrap()),
                Reply::json(serde_json::to_string(&previous).unwrap()),
                Reply::json("{}"),
            ]);
            let (root, folder, engine) = local_fixture(&server, b"new").await;
            tokio::fs::rename(
                folder.local_path.join("file.txt"),
                folder.local_path.join(&key),
            )
            .await
            .unwrap();
            engine
                .state_db
                .relocate_file_state(folder.id, "file.txt", &key)
                .unwrap();
            let upload = PendingUpload {
                file_id: uploaded.id.clone(),
                previous_drive_id: Some(previous.id),
                is_folder: false,
                uploaded: Some(uploaded),
            };
            finish_upload(&folder, &engine.drive, &engine.state_db, &key, &upload)
                .await
                .unwrap();
            let requests: Vec<_> = server.requests.try_iter().collect();
            assert_eq!(requests.len(), 3);
            let patch: serde_json::Value =
                serde_json::from_str(requests[2].split_once("\r\n\r\n").unwrap().1).unwrap();
            let name = patch["name"].as_str().unwrap();
            assert_ne!(name, key);
            assert!(name.len() <= 255);
            assert_eq!(patch.as_object().unwrap().len(), 1);
            assert_eq!(
                engine
                    .state_db
                    .find_by_local_path(folder.id, &key)
                    .unwrap()
                    .unwrap()
                    .drive_file_id
                    .as_deref(),
                Some("new-id")
            );
            drop(engine);
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }

    #[tokio::test]
    async fn replacing_native_links_with_directories_retains_safe_distinct_browser_link_names() {
        for name in ["Notes".to_string(), "é".repeat(120)] {
            let mut previous: DriveFile = serde_json::from_str(REMOTE_OLD).unwrap();
            previous.name = name;
            previous.mime_type = "application/vnd.google-apps.document".into();
            previous.md5_checksum = None;
            let key = google_document::local_name(&previous);
            let mut uploaded: DriveFile = serde_json::from_str(UPLOADED_NEW).unwrap();
            uploaded.name = key.clone();
            uploaded.mime_type = FOLDER_MIME_TYPE.into();
            uploaded.md5_checksum = None;
            let suffix_bytes = key.len() - previous.name.len();
            let mut history = previous.clone();
            history.name =
                path_key(&retained_path(&previous.name, &uploaded.id, 255 - suffix_bytes).unwrap())
                    .unwrap();
            let local_history = google_document::local_name(&history);
            let server = Server::start(vec![
                Reply::json(serde_json::to_string(&uploaded).unwrap()),
                Reply::json(serde_json::to_string(&previous).unwrap()),
                Reply::json("{}"),
                Reply::json(serde_json::json!({ "files": [uploaded, history] }).to_string()),
                Reply::json(r#"{"files":[]}"#),
            ]);
            let (root, folder, engine) = local_fixture(&server, b"new").await;
            tokio::fs::remove_file(folder.local_path.join("file.txt"))
                .await
                .unwrap();
            tokio::fs::create_dir(folder.local_path.join(&key))
                .await
                .unwrap();
            engine
                .state_db
                .remove_file_state(folder.id, "file.txt")
                .unwrap();
            engine
                .state_db
                .complete_local_change(folder.id, "file.txt")
                .unwrap();
            record_state(folder.id, &engine.state_db, &key, &previous, false).unwrap();
            let upload = PendingUpload {
                file_id: uploaded.id.clone(),
                previous_drive_id: Some(previous.id),
                is_folder: true,
                uploaded: Some(uploaded),
            };
            finish_upload(&folder, &engine.drive, &engine.state_db, &key, &upload)
                .await
                .unwrap();
            initial_pull(
                &folder,
                &engine.drive,
                &engine.state_db,
                "root",
                "",
                (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
                &mut 0,
            )
            .await
            .unwrap();
            assert!(folder.local_path.join(&key).is_dir());
            assert!(folder.local_path.join(&local_history).is_file());
            assert_ne!(local_history, key);
            assert!(local_history.len() <= 255);
            assert_eq!(
                engine
                    .state_db
                    .find_by_local_path(folder.id, &key)
                    .unwrap()
                    .unwrap()
                    .drive_file_id
                    .as_deref(),
                Some("new-id")
            );
            assert_eq!(
                engine
                    .state_db
                    .find_by_local_path(folder.id, &local_history)
                    .unwrap()
                    .unwrap()
                    .drive_file_id
                    .as_deref(),
                Some("old-id")
            );
            let requests: Vec<_> = server.requests.try_iter().collect();
            assert_eq!(requests.len(), 5);
            assert!(requests
                .iter()
                .all(|request| !request.contains(r#""trashed":true"#)));
            drop(engine);
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }

    #[tokio::test]
    async fn remote_edit_after_final_metadata_is_retained_without_trashing_either_version() {
        #[derive(Default)]
        struct Previous {
            metadata_read: bool,
            content: &'static str,
            name: String,
            trashed: bool,
        }
        let previous = Arc::new(std::sync::Mutex::new(Previous::default()));
        let observed = previous.clone();
        let server = Server::start_with_handler(3, move |request| {
            if request.starts_with("GET /files/new-id?") {
                return Reply::json(UPLOADED_NEW);
            }
            if request.starts_with("GET /files/old-id?") {
                observed.lock().unwrap().metadata_read = true;
                return Reply::json(REMOTE_OLD);
            }
            assert!(request.starts_with("PATCH /files/old-id "));
            let mut previous = observed.lock().unwrap();
            assert!(previous.metadata_read);
            // This edit is committed after the final GET, just before the write.
            previous.content = "edited by another client after metadata";
            let patch: serde_json::Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            previous.trashed = patch["trashed"] == true;
            previous.name = patch["name"].as_str().unwrap_or("file.txt").into();
            Reply::json("{}")
        });
        let (root, folder, engine) = local_fixture(&server, b"new").await;
        let upload = PendingUpload {
            file_id: "new-id".into(),
            previous_drive_id: Some("old-id".into()),
            is_folder: false,
            uploaded: Some(serde_json::from_str(UPLOADED_NEW).unwrap()),
        };
        engine
            .state_db
            .set_pending_upload(folder.id, "file.txt", Some(&upload))
            .unwrap();
        finish_upload(
            &folder,
            &engine.drive,
            &engine.state_db,
            "file.txt",
            &upload,
        )
        .await
        .unwrap();
        {
            let previous = previous.lock().unwrap();
            assert!(
                !previous.trashed,
                "a concurrent remote edit must remain live"
            );
            assert_eq!(previous.content, "edited by another client after metadata");
            assert!(previous.name.starts_with("file.txt.remote-history-"));
        }
        assert_eq!(
            engine
                .state_db
                .find_by_local_path(folder.id, "file.txt")
                .unwrap()
                .unwrap()
                .drive_file_id
                .as_deref(),
            Some("new-id")
        );
        assert!(engine
            .state_db
            .pending_upload(folder.id, "file.txt")
            .unwrap()
            .is_none());
        assert_eq!(
            tokio::fs::read(folder.local_path.join("file.txt"))
                .await
                .unwrap(),
            b"new"
        );
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn retained_versions_restart_with_distinct_paths_and_follow_later_remote_edits() {
        let history = path_key(&retained_path("file.txt", "new-id", 255).unwrap()).unwrap();
        let old: DriveFile = serde_json::from_str(REMOTE_OLD).unwrap();
        let active: DriveFile = serde_json::from_str(UPLOADED_NEW).unwrap();
        let mut archived = old.clone();
        archived.name = history.clone();
        let listing = serde_json::json!({ "files": [active, archived] });
        archived.md5_checksum = Some(format!("{:x}", md5::compute(b"edited history")));
        let changes = serde_json::json!({
            "changes": [{ "fileId": "old-id", "removed": false, "file": archived }],
            "newStartPageToken": "updated"
        });
        let server = Server::start(vec![
            Reply::json(UPLOADED_NEW),
            Reply::json(REMOTE_OLD),
            Reply::json("{}"),
            Reply::json(listing.to_string()),
            Reply::json("old"),
            Reply::json(changes.to_string()),
            Reply::json("edited history"),
        ]);
        let (root, folder, mut engine) = local_fixture(&server, b"new").await;
        let upload = PendingUpload {
            file_id: "new-id".into(),
            previous_drive_id: Some("old-id".into()),
            is_folder: false,
            uploaded: Some(active),
        };
        finish_upload(
            &folder,
            &engine.drive,
            &engine.state_db,
            "file.txt",
            &upload,
        )
        .await
        .unwrap();
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        engine.state_db = Arc::new(StateDb::open(&root.join("state.sqlite")).unwrap());
        initial_pull(
            &folder,
            &engine.drive,
            &engine.state_db,
            "root",
            "",
            (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
            &mut 0,
        )
        .await
        .unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join(&history))
                .await
                .unwrap(),
            b"old"
        );
        engine.state_db.set_page_token(folder.id, "start").unwrap();
        poll_fixture(&folder, &engine).await.unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join(&history))
                .await
                .unwrap(),
            b"edited history"
        );
        assert_eq!(
            tokio::fs::read(folder.local_path.join("file.txt"))
                .await
                .unwrap(),
            b"new"
        );
        assert_eq!(
            engine
                .state_db
                .find_by_local_path(folder.id, "file.txt")
                .unwrap()
                .unwrap()
                .drive_file_id
                .as_deref(),
            Some("new-id")
        );
        assert_eq!(
            engine
                .state_db
                .find_by_local_path(folder.id, &history)
                .unwrap()
                .unwrap()
                .drive_file_id
                .as_deref(),
            Some("old-id")
        );
        assert_eq!(
            engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref(),
            Some("updated")
        );
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 7);
        assert!(requests
            .iter()
            .all(|request| !request.contains(r#""trashed":true"#)));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn retry_after_retention_or_another_clients_rename_does_not_rename_again() {
        for name in [
            path_key(&retained_path("file.txt", "new-id", 255).unwrap()).unwrap(),
            "renamed-by-another-client.txt".into(),
        ] {
            let mut remote: DriveFile = serde_json::from_str(REMOTE_OLD).unwrap();
            remote.name = name;
            let server = Server::start(vec![
                Reply::json(UPLOADED_NEW),
                Reply::json(serde_json::to_string(&remote).unwrap()),
            ]);
            let (root, folder, engine) = local_fixture(&server, b"new").await;
            let upload = PendingUpload {
                file_id: "new-id".into(),
                previous_drive_id: Some("old-id".into()),
                is_folder: false,
                uploaded: Some(serde_json::from_str(UPLOADED_NEW).unwrap()),
            };
            finish_upload(
                &folder,
                &engine.drive,
                &engine.state_db,
                "file.txt",
                &upload,
            )
            .await
            .unwrap();
            assert!(server
                .requests
                .try_iter()
                .all(|request| request.starts_with("GET ")));
            assert_eq!(
                engine
                    .state_db
                    .find_by_local_path(folder.id, "file.txt")
                    .unwrap()
                    .unwrap()
                    .drive_file_id
                    .as_deref(),
                Some("new-id")
            );
            drop(engine);
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }

    #[tokio::test]
    async fn replacing_a_directory_retains_children_without_replaying_stale_deletions() {
        let server = Server::start(vec![
            Reply::json(UPLOADED_NEW),
            Reply::json(
                r#"{"id":"old-id","name":"file.txt","mimeType":"application/vnd.google-apps.folder"}"#,
            ),
            Reply::json("{}"),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"new").await;
        let mut parent = engine
            .state_db
            .find_by_local_path(folder.id, "file.txt")
            .unwrap()
            .unwrap();
        parent.is_folder = true;
        parent.md5_checksum = None;
        engine.state_db.upsert_file_state(&parent).unwrap();
        let mut child = parent.clone();
        child.local_rel_path = "file.txt/child".into();
        child.drive_file_id = Some("child-id".into());
        child.is_folder = false;
        engine.state_db.upsert_file_state(&child).unwrap();
        engine
            .state_db
            .queue_local_change(folder.id, &child.local_rel_path)
            .unwrap();
        let mut uploaded_child: DriveFile = serde_json::from_str(UPLOADED_NEW).unwrap();
        uploaded_child.id = "uploaded-child".into();
        engine
            .state_db
            .set_pending_upload(
                folder.id,
                &child.local_rel_path,
                Some(&PendingUpload {
                    file_id: uploaded_child.id.clone(),
                    previous_drive_id: Some("child-id".into()),
                    is_folder: false,
                    uploaded: Some(uploaded_child),
                }),
            )
            .unwrap();
        engine
            .state_db
            .set_pending_upload(
                folder.id,
                "file.txt",
                Some(&PendingUpload {
                    file_id: "new-id".into(),
                    previous_drive_id: Some("old-id".into()),
                    is_folder: false,
                    uploaded: Some(serde_json::from_str(UPLOADED_NEW).unwrap()),
                }),
            )
            .unwrap();
        let status = engine.status.start(folder.id, 1);
        sync_local_changes(
            &folder,
            &engine.drive,
            &engine.state_db,
            "root",
            (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
            &engine.events,
            &status,
        )
        .await
        .unwrap();
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        assert!(engine
            .state_db
            .find_by_drive_id(folder.id, "child-id")
            .unwrap()
            .is_none());
        assert_eq!(
            engine
                .state_db
                .find_by_local_path(folder.id, "file.txt")
                .unwrap()
                .unwrap()
                .drive_file_id
                .as_deref(),
            Some("new-id")
        );
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].contains(".remote-history-"));
        assert!(requests
            .iter()
            .all(|request| !request.contains(r#""trashed":true"#)));
        drop(status);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_remote_edit_is_saved_before_retention_and_is_not_duplicated_on_retry() {
        const EDIT: &str = r#"{"id":"old-id","name":"file.txt","mimeType":"text/plain","md5Checksum":"changed-remotely"}"#;
        let server = Server::start(vec![
            Reply::json(r#"{"ids":["new-id"]}"#),
            Reply::json(UPLOADED_NEW),
            Reply::json(UPLOADED_NEW),
            Reply::json(EDIT),
            Reply::json("remote edit"),
            Reply::error(503),
            Reply::json(UPLOADED_NEW),
            Reply::json(EDIT),
            Reply::json("{}"),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"new").await;
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        let conflict = format!(
            "file.txt.remote-conflict-{:x}",
            md5::compute(b"remote edit")
        );
        assert_eq!(
            tokio::fs::read(folder.local_path.join(&conflict))
                .await
                .unwrap(),
            b"remote edit"
        );
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert!(requests[4].contains("alt=media"));
        assert!(requests[5].starts_with("PATCH /files/old-id "));
        // Finish only the staged retirement; the conflict copy remains queued for upload.
        let change = LocalChange {
            path: folder.local_path.join("file.txt"),
            kind: crate::local_watcher::LocalChangeKind::Modified,
        };
        handle_local_change(
            &folder,
            &engine.drive,
            &engine.state_db,
            "root",
            &change,
            nix::unistd::Uid::current(),
            nix::unistd::Gid::current(),
            &status,
        )
        .await
        .unwrap();
        assert_eq!(server.requests.try_iter().count(), 3);
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .contains(&conflict));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn offline_descendant_symlink_cannot_pull_into_another_binding() {
        let directory = r#"{"id":"directory","name":"sub","mimeType":"application/vnd.google-apps.folder","parents":["root"]}"#;
        let server = Server::start(vec![
            Reply::json(format!(r#"{{"files":[{directory}]}}"#)),
            Reply::json(
                r#"{"files":[{"id":"new","name":"new.txt","mimeType":"text/plain","md5Checksum":"remote"}]}"#,
            ),
            Reply::json("remote"),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        let other = SyncFolder::new("other", root.join("other"), "", "");
        std::fs::create_dir(&other.local_path).unwrap();
        std::fs::write(other.local_path.join("sentinel"), b"keep").unwrap();
        std::os::unix::fs::symlink(&other.local_path, folder.local_path.join("sub")).unwrap();
        assert!(local_roots::errors(&[folder.clone(), other.clone()]).is_empty());
        record_state(
            folder.id,
            &engine.state_db,
            "sub",
            &serde_json::from_str::<DriveFile>(directory).unwrap(),
            true,
        )
        .unwrap();
        let result = initial_pull(
            &folder,
            &engine.drive,
            &engine.state_db,
            "root",
            "",
            (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
            &mut 0,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            std::fs::read(other.local_path.join("sentinel")).unwrap(),
            b"keep"
        );
        assert_eq!(std::fs::read_dir(&other.local_path).unwrap().count(), 1);
        assert_eq!(server.requests.try_iter().count(), 1);
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn initial_pull_preserves_preexisting_and_in_flight_local_content_and_queues_local_only_files(
    ) {
        let mut download = Reply::json("remote");
        download.header_delay = Duration::from_millis(150);
        let server = Server::start(vec![
            Reply::json(r#"{"startPageToken":"start"}"#),
            Reply::json(
                r#"{"files":[{"id":"old-id","name":"file.txt","mimeType":"text/plain","md5Checksum":"remote"}]}"#,
            ),
            download,
        ]);
        let (root, folder, engine) = local_fixture(&server, b"preexisting").await;
        engine
            .state_db
            .remove_file_state(folder.id, "file.txt")
            .unwrap();
        tokio::fs::create_dir(folder.local_path.join("local-only"))
            .await
            .unwrap();
        tokio::fs::write(folder.local_path.join("local-only/child.txt"), b"child")
            .await
            .unwrap();
        let mut events = engine.subscribe();
        engine.start_folder(folder.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if server
                    .requests
                    .try_iter()
                    .any(|request| request.contains("alt=media"))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        tokio::fs::write(
            folder.local_path.join("file.txt"),
            b"edited during download",
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(
                    events.recv().await.unwrap(),
                    SyncEvent::InitialSyncComplete { .. }
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        engine.stop_folder(folder.id);
        tokio::task::yield_now().await;
        assert_eq!(
            tokio::fs::read(folder.local_path.join("file.txt"))
                .await
                .unwrap(),
            b"remote"
        );
        let pending = engine.state_db.pending_local_paths(folder.id).unwrap();
        assert!(pending.contains(&"local-only/child.txt".into()));
        let conflict = pending
            .iter()
            .find(|key| key.starts_with("file.txt.local-conflict-"))
            .unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join(conflict))
                .await
                .unwrap(),
            b"edited during download"
        );
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn local_directory_rename_is_scanned_recursively_and_failed_upload_preserves_remote_source(
    ) {
        let server = Server::start(vec![
            Reply::json(r#"{"ids":["new-dir"]}"#),
            Reply::error(503),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        tokio::fs::create_dir(folder.local_path.join("renamed"))
            .await
            .unwrap();
        tokio::fs::rename(
            folder.local_path.join("file.txt"),
            folder.local_path.join("renamed/file.txt"),
        )
        .await
        .unwrap();
        scan_local_changes(&folder, &engine.state_db).await.unwrap();
        let pending = engine.state_db.pending_local_paths(folder.id).unwrap();
        assert!(pending.contains(&"renamed".into()));
        assert!(pending.contains(&"renamed/file.txt".into()));
        assert!(pending.contains(&"file.txt".into()));
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine
            .state_db
            .find_by_local_path(folder.id, "file.txt")
            .unwrap()
            .is_some());
        assert!(server
            .requests
            .try_iter()
            .all(|request| !request.starts_with("PATCH ")));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn startup_reconciles_retired_ids_but_rejects_live_duplicate_names() {
        for duplicate in [false, true] {
            let mut replies = vec![Reply::json(
                r#"{"files":[{"id":"new-id","name":"file.txt","mimeType":"text/plain","md5Checksum":"22af645d1859cb5ca6da0c484f1f37ea"}]}"#,
            )];
            if duplicate {
                replies.push(Reply::json(r#"{"id":"old-id","name":"file.txt","mimeType":"text/plain","parents":["root-id"]}"#));
            } else {
                replies.push(Reply::error(404));
                replies.push(Reply::json("new"));
            }
            let server = Server::start(replies);
            let (root, mut folder, mut engine) = local_fixture(&server, b"old").await;
            folder.drive_folder_id = Some("root-id".into());
            engine
                .state_db
                .complete_local_change(folder.id, "file.txt")
                .unwrap();
            engine.state_db = Arc::new(StateDb::open(&root.join("state.sqlite")).unwrap());
            let mut synced = 0;
            let result = initial_pull(
                &folder,
                &engine.drive,
                &engine.state_db,
                "root-id",
                "",
                (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
                &mut synced,
            )
            .await;
            if duplicate {
                assert!(
                    matches!(result, Err(SyncError::Api(message)) if message.contains("multiple Drive"))
                );
                assert_eq!(
                    tokio::fs::read(folder.local_path.join("file.txt"))
                        .await
                        .unwrap(),
                    b"old"
                );
            } else {
                result.unwrap();
                assert_eq!(synced, 1);
                assert_eq!(
                    tokio::fs::read(folder.local_path.join("file.txt"))
                        .await
                        .unwrap(),
                    b"new"
                );
            }
            drop(engine);
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }

    #[tokio::test]
    async fn moved_out_mapping_releases_its_path_before_an_earlier_creation() {
        let server = Server::start(vec![
            Reply::json(
                r#"{"changes":[{"fileId":"new-id","removed":false,"file":{"id":"new-id","name":"file.txt","mimeType":"text/plain","parents":["root-id"],"md5Checksum":"22af645d1859cb5ca6da0c484f1f37ea"}},{"fileId":"old-id","removed":false,"file":{"id":"old-id","name":"file.txt","mimeType":"text/plain","parents":["outside"]}}],"newStartPageToken":"next"}"#,
            ),
            Reply::json(
                r#"{"id":"outside","name":"outside","mimeType":"application/vnd.google-apps.folder"}"#,
            ),
            Reply::json("new"),
        ]);
        let (root, mut folder, engine) = local_fixture(&server, b"old").await;
        folder.drive_folder_id = Some("root-id".into());
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        engine.state_db.set_page_token(folder.id, "start").unwrap();
        poll_fixture(&folder, &engine).await.unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join("file.txt"))
                .await
                .unwrap(),
            b"new"
        );
        assert_eq!(
            engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref(),
            Some("next")
        );
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn recursive_discovery_preserves_untracked_children_as_conflict_copies() {
        let server = Server::start(vec![
            Reply::json(
                r#"{"changes":[{"fileId":"dir","removed":false,"file":{"id":"dir","name":"dir","mimeType":"application/vnd.google-apps.folder","parents":["root-id"]}}],"newStartPageToken":"next"}"#,
            ),
            Reply::json(
                r#"{"files":[{"id":"remote-child","name":"child.txt","mimeType":"text/plain","md5Checksum":"remote"}]}"#,
            ),
            Reply::json("remote"),
        ]);
        let (root, mut folder, engine) = local_fixture(&server, b"old").await;
        folder.drive_folder_id = Some("root-id".into());
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        engine.state_db.set_page_token(folder.id, "start").unwrap();
        tokio::fs::create_dir(folder.local_path.join("dir"))
            .await
            .unwrap();
        tokio::fs::write(folder.local_path.join("dir/child.txt"), b"local")
            .await
            .unwrap();
        poll_fixture(&folder, &engine).await.unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join("dir/child.txt"))
                .await
                .unwrap(),
            b"remote"
        );
        let pending = engine.state_db.pending_local_paths(folder.id).unwrap();
        let conflict = pending
            .iter()
            .find(|key| key.starts_with("dir/child.txt.local-conflict-"))
            .unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join(conflict))
                .await
                .unwrap(),
            b"local"
        );
        assert_eq!(
            engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref(),
            Some("next")
        );
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    async fn poll_fixture(folder: &SyncFolder, engine: &SyncEngine) -> Result<(), SyncError> {
        let status = engine.status.start(folder.id, 100);
        poll_remote_changes(
            folder,
            &engine.drive,
            &engine.state_db,
            nix::unistd::Uid::current(),
            nix::unistd::Gid::current(),
            &engine.events,
            &status,
        )
        .await
    }

    #[tokio::test]
    async fn discovers_nested_remote_files_and_replays_a_failed_poll_after_restart() {
        let changes = r#"{"changes":[{"fileId":"new-id","removed":false,"file":{"id":"new-id","name":"new.txt","mimeType":"text/plain","parents":["dir"],"md5Checksum":"22af645d1859cb5ca6da0c484f1f37ea"}}],"newStartPageToken":"next"}"#;
        let parent = r#"{"id":"dir","name":"nested","mimeType":"application/vnd.google-apps.folder","parents":["root-id"]}"#;
        let server = Server::start(vec![
            Reply::json(changes),
            Reply::json(parent),
            Reply::error(503),
            Reply::json(changes),
            Reply::json(parent),
            Reply::json("new"),
        ]);
        let (root, mut folder, mut engine) = local_fixture(&server, b"old").await;
        folder.drive_folder_id = Some("root-id".into());
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        engine
            .state_db
            .set_page_token(folder.id, "offline")
            .unwrap();
        assert!(poll_fixture(&folder, &engine).await.is_err());
        assert_eq!(
            engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref(),
            Some("offline")
        );
        engine.state_db = Arc::new(StateDb::open(&root.join("state.sqlite")).unwrap());
        poll_fixture(&folder, &engine).await.unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join("nested/new.txt"))
                .await
                .unwrap(),
            b"new"
        );
        assert_eq!(
            engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref(),
            Some("next")
        );
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert!(requests[3].contains("pageToken=offline"));
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn remote_rename_relocates_the_file_without_downloading_unchanged_content() {
        let server = Server::start(vec![Reply::json(
            r#"{"changes":[{"fileId":"old-id","removed":false,"file":{"id":"old-id","name":"renamed.txt","mimeType":"text/plain","parents":["root-id"],"md5Checksum":"149603e6c03516362a8da23f624db945"}}],"newStartPageToken":"next"}"#,
        )]);
        let (root, mut folder, engine) = local_fixture(&server, b"old").await;
        folder.drive_folder_id = Some("root-id".into());
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        engine
            .state_db
            .set_page_token(folder.id, "offline")
            .unwrap();
        poll_fixture(&folder, &engine).await.unwrap();
        assert!(!folder.local_path.join("file.txt").exists());
        assert_eq!(
            tokio::fs::read(folder.local_path.join("renamed.txt"))
                .await
                .unwrap(),
            b"old"
        );
        assert!(engine
            .state_db
            .find_by_local_path(folder.id, "file.txt")
            .unwrap()
            .is_none());
        assert_eq!(server.requests.try_iter().count(), 1);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn remote_directory_move_relocates_descendants_and_ignores_outside_creations() {
        let server = Server::start(vec![
            Reply::json(
                r#"{"changes":[{"fileId":"dir","removed":false,"file":{"id":"dir","name":"renamed","mimeType":"application/vnd.google-apps.folder","parents":["root-id"]}},{"fileId":"outside","removed":false,"file":{"id":"outside","name":"secret.txt","mimeType":"text/plain","parents":["unrelated"]}}],"newStartPageToken":"next"}"#,
            ),
            Reply::json(
                r#"{"id":"unrelated","name":"unrelated","mimeType":"application/vnd.google-apps.folder"}"#,
            ),
            Reply::json(r#"{"files":[]}"#),
        ]);
        let (root, mut folder, engine) = local_fixture(&server, b"old").await;
        folder.drive_folder_id = Some("root-id".into());
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        tokio::fs::create_dir(folder.local_path.join("dir"))
            .await
            .unwrap();
        tokio::fs::rename(
            folder.local_path.join("file.txt"),
            folder.local_path.join("dir/file.txt"),
        )
        .await
        .unwrap();
        engine
            .state_db
            .relocate_file_state(folder.id, "file.txt", "dir/file.txt")
            .unwrap();
        let dir = DriveFile {
            id: "dir".into(),
            name: "dir".into(),
            mime_type: FOLDER_MIME_TYPE.into(),
            parents: vec![],
            modified_time: None,
            trashed: false,
            md5_checksum: None,
            size: None,
        };
        record_state(folder.id, &engine.state_db, "dir", &dir, true).unwrap();
        engine
            .state_db
            .set_page_token(folder.id, "offline")
            .unwrap();
        poll_fixture(&folder, &engine).await.unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join("renamed/file.txt"))
                .await
                .unwrap(),
            b"old"
        );
        assert!(engine
            .state_db
            .find_by_local_path(folder.id, "dir/file.txt")
            .unwrap()
            .is_none());
        assert!(engine
            .state_db
            .find_by_local_path(folder.id, "renamed/file.txt")
            .unwrap()
            .is_some());
        assert!(!folder.local_path.join("secret.txt").exists());
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn same_name_remote_replacement_is_applied_even_when_creation_precedes_trash() {
        let server = Server::start(vec![
            Reply::json(
                r#"{"changes":[{"fileId":"new-id","removed":false,"file":{"id":"new-id","name":"file.txt","mimeType":"text/plain","parents":["root-id"],"md5Checksum":"22af645d1859cb5ca6da0c484f1f37ea"}},{"fileId":"old-id","removed":true}],"newStartPageToken":"next"}"#,
            ),
            Reply::json("new"),
        ]);
        let (root, mut folder, engine) = local_fixture(&server, b"old").await;
        folder.drive_folder_id = Some("root-id".into());
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        engine
            .state_db
            .set_page_token(folder.id, "offline")
            .unwrap();
        poll_fixture(&folder, &engine).await.unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join("file.txt"))
                .await
                .unwrap(),
            b"new"
        );
        assert_eq!(
            engine
                .state_db
                .find_by_local_path(folder.id, "file.txt")
                .unwrap()
                .unwrap()
                .drive_file_id
                .as_deref(),
            Some("new-id")
        );
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn moved_out_remote_folder_removes_its_local_subtree() {
        let server = Server::start(vec![
            Reply::json(
                r#"{"changes":[{"fileId":"dir","removed":false,"file":{"id":"dir","name":"dir","mimeType":"application/vnd.google-apps.folder","parents":["elsewhere"]}}],"newStartPageToken":"next"}"#,
            ),
            Reply::json(
                r#"{"id":"elsewhere","name":"outside","mimeType":"application/vnd.google-apps.folder"}"#,
            ),
        ]);
        let (root, mut folder, engine) = local_fixture(&server, b"old").await;
        folder.drive_folder_id = Some("root-id".into());
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        tokio::fs::create_dir(folder.local_path.join("dir"))
            .await
            .unwrap();
        tokio::fs::rename(
            folder.local_path.join("file.txt"),
            folder.local_path.join("dir/file.txt"),
        )
        .await
        .unwrap();
        engine
            .state_db
            .relocate_file_state(folder.id, "file.txt", "dir/file.txt")
            .unwrap();
        let dir = DriveFile {
            id: "dir".into(),
            name: "dir".into(),
            mime_type: FOLDER_MIME_TYPE.into(),
            parents: vec![],
            modified_time: None,
            trashed: false,
            md5_checksum: None,
            size: None,
        };
        record_state(folder.id, &engine.state_db, "dir", &dir, true).unwrap();
        engine
            .state_db
            .set_page_token(folder.id, "offline")
            .unwrap();
        poll_fixture(&folder, &engine).await.unwrap();
        assert!(!folder.local_path.join("dir").exists());
        assert!(engine
            .state_db
            .find_by_local_path(folder.id, "dir/file.txt")
            .unwrap()
            .is_none());
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    async fn local_fixture(server: &Server, content: &[u8]) -> (PathBuf, SyncFolder, SyncEngine) {
        let root = std::env::temp_dir().join(format!("gclient-local-retry-{}", Uuid::new_v4()));
        let folder = SyncFolder::new("fixture", root.join("files"), "", "");
        tokio::fs::create_dir_all(&folder.local_path).await.unwrap();
        tokio::fs::write(folder.local_path.join("file.txt"), content)
            .await
            .unwrap();
        let mut engine = SyncEngine::new(
            AppConfig::default(),
            StateDb::open(&root.join("state.sqlite")).unwrap(),
            String::new(),
        );
        engine.drive = Arc::new(server.client(Duration::from_secs(2), Duration::from_secs(2)));
        record_state(
            folder.id,
            &engine.state_db,
            "file.txt",
            &DriveFile {
                id: "old-id".into(),
                name: "file.txt".into(),
                mime_type: "text/plain".into(),
                md5_checksum: Some(format!("{:x}", md5::compute(b"old"))),
                parents: vec!["root".into()],
                modified_time: None,
                trashed: false,
                size: None,
            },
            false,
        )
        .unwrap();
        engine
            .state_db
            .queue_local_change(folder.id, "file.txt")
            .unwrap();
        (root, folder, engine)
    }

    async fn retry_fixture(folder: &SyncFolder, engine: &SyncEngine, status: &FolderRun) {
        retry_local_changes(
            folder,
            &engine.drive,
            &engine.state_db,
            "root",
            (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
            &engine.events,
            status,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn failed_upload_retries_same_id_without_trashing_the_existing_copy() {
        let server = Server::start(vec![
            Reply::json(r#"{"ids":["new-id"]}"#),
            Reply::error(503),
            Reply::error(404),
            Reply::json(UPLOADED_NEW),
            Reply::json(UPLOADED_NEW),
            Reply::json(REMOTE_OLD),
            Reply::json("{}"),
        ]);
        let (root, folder, mut engine) = local_fixture(&server, b"new").await;
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(!engine.sync_status().folders[0].errors.is_empty());
        assert_eq!(
            engine
                .state_db
                .find_by_local_path(folder.id, "file.txt")
                .unwrap()
                .unwrap()
                .drive_file_id
                .as_deref(),
            Some("old-id")
        );
        assert!(engine
            .state_db
            .pending_upload(folder.id, "file.txt")
            .unwrap()
            .unwrap()
            .uploaded
            .is_none());
        assert_eq!(server.requests.try_iter().count(), 2);

        engine.state_db = Arc::new(StateDb::open(&root.join("state.sqlite")).unwrap());
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        assert!(engine.sync_status().folders[0].errors.is_empty());
        assert_eq!(
            engine
                .state_db
                .find_by_local_path(folder.id, "file.txt")
                .unwrap()
                .unwrap()
                .drive_file_id
                .as_deref(),
            Some("new-id")
        );
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert!(requests[0].starts_with("GET /files/new-id?"));
        assert!(requests[1].starts_with("POST /files?"));
        assert!(requests[1].contains(r#""id":"new-id""#));
        assert!(requests[2].starts_with("GET /files/new-id?"));
        assert!(requests[3].starts_with("GET /files/old-id?"));
        assert!(requests[4].starts_with("PATCH /files/old-id "));
        assert!(requests[4].contains(".remote-history-"));
        assert!(!requests[4].contains(r#""trashed":true"#));
        drop(status);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn failed_retention_resumes_uploaded_replacement_after_restart() {
        let server = Server::start(vec![
            Reply::json(r#"{"ids":["new-id"]}"#),
            Reply::json(UPLOADED_NEW),
            Reply::json(UPLOADED_NEW),
            Reply::json(REMOTE_OLD),
            Reply::error(503),
            Reply::json(UPLOADED_NEW),
            Reply::json(REMOTE_OLD),
            Reply::json("{}"),
        ]);
        let (root, folder, mut engine) = local_fixture(&server, b"new").await;
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine
            .state_db
            .pending_upload(folder.id, "file.txt")
            .unwrap()
            .unwrap()
            .uploaded
            .is_some());
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert!(requests[1].starts_with("POST /files?"));
        assert!(requests[4].starts_with("PATCH /files/old-id "));
        engine.state_db = Arc::new(StateDb::open(&root.join("state.sqlite")).unwrap());
        retry_fixture(&folder, &engine, &status).await;
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 3, "retry must not create another copy");
        assert!(requests[0].starts_with("GET /files/new-id?"));
        assert!(requests[2].starts_with("PATCH /files/old-id "));
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        assert!(engine.sync_status().folders[0].errors.is_empty());
        drop(status);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn lost_upload_response_recovers_created_id_instead_of_uploading_again() {
        let server = Server::start(vec![
            Reply::json(r#"{"ids":["new-id"]}"#),
            Reply::truncated(UPLOADED_NEW),
            Reply::json(UPLOADED_NEW),
            Reply::json(UPLOADED_NEW),
            Reply::json(REMOTE_OLD),
            Reply::json("{}"),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"new").await;
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(!engine.sync_status().folders[0].errors.is_empty());
        retry_fixture(&folder, &engine, &status).await;
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(
            requests.iter().filter(|r| r.starts_with("POST ")).count(),
            1
        );
        assert!(requests[2].starts_with("GET /files/new-id?"));
        assert!(requests[3].starts_with("GET /files/new-id?"));
        assert!(requests[5].starts_with("PATCH /files/old-id "));
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        drop(status);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn local_deletion_is_trashed_and_failed_trash_is_retried() {
        let server = Server::start(vec![Reply::error(503), Reply::json("{}")]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        tokio::fs::remove_file(folder.local_path.join("file.txt"))
            .await
            .unwrap();
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine
            .state_db
            .find_by_local_path(folder.id, "file.txt")
            .unwrap()
            .is_some());
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine
            .state_db
            .find_by_local_path(folder.id, "file.txt")
            .unwrap()
            .is_none());
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        assert!(engine.sync_status().folders[0].errors.is_empty());
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .all(|r| r.starts_with("PATCH /files/old-id ") && r.contains(r#""trashed":true"#)));
        drop(status);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn remote_writes_and_deletions_do_not_echo_back_to_drive() {
        let server = Server::start(vec![
            Reply::json(
                r#"{"changes":[{"fileId":"old-id","removed":false,"file":{"id":"old-id","name":"file.txt","mimeType":"text/plain","md5Checksum":"22af645d1859cb5ca6da0c484f1f37ea"}}],"newStartPageToken":"updated"}"#,
            ),
            Reply::json("new"),
            Reply::json(
                r#"{"changes":[{"fileId":"old-id","removed":true}],"newStartPageToken":"removed"}"#,
            ),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        engine.state_db.set_page_token(folder.id, "start").unwrap();
        for expected in ["updated", "removed"] {
            poll_remote_changes(
                &folder,
                &engine.drive,
                &engine.state_db,
                nix::unistd::Uid::current(),
                nix::unistd::Gid::current(),
                &engine.events,
                &status,
            )
            .await
            .unwrap();
            engine
                .state_db
                .queue_local_change(folder.id, "file.txt")
                .unwrap();
            retry_fixture(&folder, &engine, &status).await;
            assert_eq!(
                engine
                    .state_db
                    .get_page_token(folder.id)
                    .unwrap()
                    .as_deref(),
                Some(expected)
            );
        }
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|r| r.starts_with("GET ")));
        assert!(engine.sync_status().folders[0].errors.is_empty());
        drop(status);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn local_edit_during_remote_download_is_preserved_and_queued() {
        let mut download = Reply::json("new");
        download.header_delay = Duration::from_millis(200);
        let server = Server::start(vec![
            Reply::json(
                r#"{"changes":[{"fileId":"old-id","removed":false,"file":{"id":"old-id","name":"file.txt","mimeType":"text/plain","md5Checksum":"22af645d1859cb5ca6da0c484f1f37ea"}}],"newStartPageToken":"updated"}"#,
            ),
            download,
        ]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        engine.state_db.set_page_token(folder.id, "start").unwrap();
        let status = engine.status.start(folder.id, 1);
        let (result, ()) = tokio::join!(
            poll_remote_changes(
                &folder,
                &engine.drive,
                &engine.state_db,
                nix::unistd::Uid::current(),
                nix::unistd::Gid::current(),
                &engine.events,
                &status
            ),
            async {
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        if server
                            .requests
                            .try_iter()
                            .any(|request| request.starts_with("GET /files/old-id?"))
                        {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                tokio::fs::write(folder.local_path.join("file.txt"), b"edited locally")
                    .await
                    .unwrap();
            }
        );
        result.unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join("file.txt"))
                .await
                .unwrap(),
            b"edited locally"
        );
        assert_eq!(
            engine.state_db.pending_local_paths(folder.id).unwrap(),
            vec!["file.txt"]
        );
        drop(status);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn missing_local_parent_is_queued_and_created_before_retrying_child() {
        let server = Server::start(vec![
            Reply::json(r#"{"ids":["parent-id"]}"#),
            Reply::json(
                r#"{"id":"parent-id","name":"dir","mimeType":"application/vnd.google-apps.folder"}"#,
            ),
            Reply::json(
                r#"{"id":"parent-id","name":"dir","mimeType":"application/vnd.google-apps.folder"}"#,
            ),
            Reply::json(r#"{"ids":["new-id"]}"#),
            Reply::json(UPLOADED_NEW),
            Reply::json(UPLOADED_NEW),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        tokio::fs::create_dir(folder.local_path.join("dir"))
            .await
            .unwrap();
        tokio::fs::write(folder.local_path.join("dir/file.txt"), b"new")
            .await
            .unwrap();
        engine
            .state_db
            .queue_local_change(folder.id, "dir/file.txt")
            .unwrap();
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert_eq!(
            engine.state_db.pending_local_paths(folder.id).unwrap(),
            vec!["dir", "dir/file.txt"]
        );
        assert!(server.requests.try_iter().next().is_none());
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        assert!(engine.sync_status().folders[0].errors.is_empty());
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert!(requests[1].starts_with("POST /files?"));
        assert!(requests[4].contains(r#""parents":["parent-id"]"#));
        drop(status);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn backslash_filename_is_replayed_verbatim_not_as_a_directory() {
        const UPLOADED: &str = r#"{"id":"new-id","name":"report\\2026.txt","mimeType":"text/plain","md5Checksum":"22af645d1859cb5ca6da0c484f1f37ea"}"#;
        let server = Server::start(vec![
            Reply::json(r#"{"ids":["new-id"]}"#),
            Reply::json(UPLOADED),
            Reply::json(UPLOADED),
            Reply::json(REMOTE_OLD.replace("file.txt", r"report\\2026.txt")),
            Reply::json("{}"),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"new").await;
        let name = r"report\2026.txt";
        tokio::fs::rename(
            folder.local_path.join("file.txt"),
            folder.local_path.join(name),
        )
        .await
        .unwrap();
        let mut entry = engine
            .state_db
            .find_by_local_path(folder.id, "file.txt")
            .unwrap()
            .unwrap();
        engine
            .state_db
            .remove_file_state(folder.id, "file.txt")
            .unwrap();
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        entry.local_rel_path = path_key(Path::new(name)).unwrap();
        engine.state_db.upsert_file_state(&entry).unwrap();
        engine
            .state_db
            .queue_local_change(folder.id, &entry.local_rel_path)
            .unwrap();
        let status = engine.status.start(folder.id, 1);
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        assert_eq!(
            engine
                .state_db
                .find_by_local_path(folder.id, name)
                .unwrap()
                .unwrap()
                .drive_file_id
                .as_deref(),
            Some("new-id")
        );
        assert!(!folder.local_path.join("report").exists());
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert!(requests[1].contains(r#""name":"report\\2026.txt""#));
        assert!(requests[4].starts_with("PATCH /files/old-id "));
        drop(status);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn missing_checksum_preserves_offline_edit_during_initial_pull() {
        let server = Server::start(vec![Reply::json(
            r#"{"files":[{"id":"old-id","name":"file.txt","mimeType":"text/plain","md5Checksum":"22af645d1859cb5ca6da0c484f1f37ea"}]}"#,
        )]);
        let (root, folder, engine) = local_fixture(&server, b"offline edit").await;
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        let mut entry = engine
            .state_db
            .find_by_local_path(folder.id, "file.txt")
            .unwrap()
            .unwrap();
        entry.md5_checksum = None;
        engine.state_db.upsert_file_state(&entry).unwrap();
        let mut synced = 0;
        initial_pull(
            &folder,
            &engine.drive,
            &engine.state_db,
            "root",
            "",
            (nix::unistd::Uid::current(), nix::unistd::Gid::current()),
            &mut synced,
        )
        .await
        .unwrap();
        assert_eq!(synced, 0);
        assert_eq!(
            tokio::fs::read(folder.local_path.join("file.txt"))
                .await
                .unwrap(),
            b"offline edit"
        );
        assert_eq!(
            engine.state_db.pending_local_paths(folder.id).unwrap(),
            vec!["file.txt"]
        );
        assert_eq!(server.requests.try_iter().count(), 1);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn missing_or_trashed_replacement_never_retires_the_surviving_old_copy() {
        for gone in [
            Reply::error(404),
            Reply::json(
                r#"{"id":"new-id","name":"file.txt","mimeType":"text/plain","trashed":true}"#,
            ),
        ] {
            let server = Server::start(vec![gone]);
            let (root, folder, engine) = local_fixture(&server, b"new").await;
            engine
                .state_db
                .set_pending_upload(
                    folder.id,
                    "file.txt",
                    Some(&PendingUpload {
                        file_id: "new-id".into(),
                        previous_drive_id: Some("old-id".into()),
                        is_folder: false,
                        uploaded: Some(serde_json::from_str(UPLOADED_NEW).unwrap()),
                    }),
                )
                .unwrap();
            let status = engine.status.start(folder.id, 1);
            retry_fixture(&folder, &engine, &status).await;
            let requests: Vec<_> = server.requests.try_iter().collect();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].starts_with("GET /files/new-id?"));
            assert_eq!(
                engine
                    .state_db
                    .find_by_local_path(folder.id, "file.txt")
                    .unwrap()
                    .unwrap()
                    .drive_file_id
                    .as_deref(),
                Some("old-id")
            );
            assert_eq!(
                engine.state_db.pending_local_paths(folder.id).unwrap(),
                vec!["file.txt"]
            );
            assert!(engine
                .state_db
                .pending_upload(folder.id, "file.txt")
                .unwrap()
                .is_none());
            assert!(!engine.sync_status().folders[0].errors.is_empty());
            drop(status);
            drop(engine);
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }

    #[tokio::test]
    async fn directory_deletion_protects_offline_and_in_flight_child_edits() {
        for edit_in_flight in [false, true] {
            let mut removal = Reply::json(
                r#"{"changes":[{"fileId":"dir-id","removed":true}],"newStartPageToken":"removed"}"#,
            );
            removal.header_delay = Duration::from_millis(200);
            let server = Server::start(vec![removal]);
            let (root, folder, engine) = local_fixture(&server, b"old").await;
            let directory = folder.local_path.join("dir");
            tokio::fs::create_dir(&directory).await.unwrap();
            tokio::fs::rename(
                folder.local_path.join("file.txt"),
                directory.join("file.txt"),
            )
            .await
            .unwrap();
            let mut child = engine
                .state_db
                .find_by_local_path(folder.id, "file.txt")
                .unwrap()
                .unwrap();
            engine
                .state_db
                .remove_file_state(folder.id, "file.txt")
                .unwrap();
            engine
                .state_db
                .complete_local_change(folder.id, "file.txt")
                .unwrap();
            child.local_rel_path = "dir/file.txt".into();
            engine.state_db.upsert_file_state(&child).unwrap();
            let mut parent = child.clone();
            parent.local_rel_path = "dir".into();
            parent.drive_file_id = Some("dir-id".into());
            parent.is_folder = true;
            parent.md5_checksum = None;
            engine.state_db.upsert_file_state(&parent).unwrap();
            let mut replaced_directory = parent.clone();
            replaced_directory.local_rel_path = "dir/former-directory".into();
            replaced_directory.drive_file_id = Some("former-dir-id".into());
            engine
                .state_db
                .upsert_file_state(&replaced_directory)
                .unwrap();
            tokio::fs::write(
                directory.join("former-directory"),
                b"replaced directory locally",
            )
            .await
            .unwrap();
            tokio::fs::write(directory.join("local-only.txt"), b"created offline")
                .await
                .unwrap();
            if !edit_in_flight {
                tokio::fs::write(directory.join("file.txt"), b"edited offline")
                    .await
                    .unwrap();
            }
            engine.state_db.set_page_token(folder.id, "start").unwrap();
            let status = engine.status.start(folder.id, 1);
            let (result, ()) = tokio::join!(
                poll_remote_changes(
                    &folder,
                    &engine.drive,
                    &engine.state_db,
                    nix::unistd::Uid::current(),
                    nix::unistd::Gid::current(),
                    &engine.events,
                    &status
                ),
                async {
                    if edit_in_flight {
                        tokio::time::timeout(Duration::from_secs(2), async {
                            while server.requests.try_recv().is_err() {
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .unwrap();
                        tokio::fs::write(directory.join("file.txt"), b"edited offline")
                            .await
                            .unwrap();
                    }
                }
            );
            result.unwrap();
            let pending = engine.state_db.pending_local_paths(folder.id).unwrap();
            let conflict = pending
                .iter()
                .find(|key| key.starts_with("dir.local-conflict-") && !key.contains('/'))
                .unwrap();
            let preserved = folder.local_path.join(conflict);
            assert!(!directory.exists());
            assert_eq!(
                tokio::fs::read(preserved.join("file.txt")).await.unwrap(),
                b"edited offline"
            );
            assert_eq!(
                tokio::fs::read(preserved.join("local-only.txt"))
                    .await
                    .unwrap(),
                b"created offline"
            );
            assert!(pending.contains(&format!("{conflict}/file.txt")));
            assert!(pending.contains(&format!("{conflict}/former-directory")));
            assert!(pending.contains(&format!("{conflict}/local-only.txt")));
            assert!(engine
                .state_db
                .find_by_drive_id(folder.id, "dir-id")
                .unwrap()
                .is_none());
            assert_eq!(
                engine
                    .state_db
                    .get_page_token(folder.id)
                    .unwrap()
                    .as_deref(),
                Some("removed")
            );
            drop(status);
            drop(engine);
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }

    #[tokio::test]
    async fn watcher_persists_local_only_file_before_transfer_cancellation() {
        let mut stalled = Reply::json("old");
        stalled.header_delay = Duration::from_secs(1);
        let server = Server::start(vec![stalled]);
        let (root, folder, engine) = local_fixture(&server, b"old").await;
        engine
            .state_db
            .complete_local_change(folder.id, "file.txt")
            .unwrap();
        let (sender, receiver) = mpsc::unbounded_channel();
        let watcher = LocalWatcher::watch(
            &folder.local_path,
            folder.id,
            Arc::clone(&engine.state_db),
            sender,
        )
        .unwrap();
        let drive = Arc::clone(&engine.drive);
        let transfer = tokio::spawn(async move { drive.download_file("old-id").await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while server.requests.try_recv().is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let name = r"created\offline.txt";
        tokio::fs::write(folder.local_path.join(name), b"local only")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !engine
                .state_db
                .pending_local_paths(folder.id)
                .unwrap()
                .iter()
                .any(|path| path == name)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            !transfer.is_finished(),
            "queue intake must not wait for the transfer"
        );
        transfer.abort();
        assert!(transfer.await.unwrap_err().is_cancelled());
        drop(watcher);
        drop(receiver);
        let reopened = StateDb::open(&root.join("state.sqlite")).unwrap();
        assert_eq!(reopened.pending_local_paths(folder.id).unwrap(), vec![name]);
        drop(reopened);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn deferred_remote_edit_replays_when_failed_local_upload_is_reverted() {
        const REMOTE_EDIT: &str = r#"{"changes":[{"fileId":"old-id","removed":false,"file":{"id":"old-id","name":"file.txt","mimeType":"text/plain","md5Checksum":"22af645d1859cb5ca6da0c484f1f37ea"}}],"newStartPageToken":"updated"}"#;
        let server = Server::start(vec![
            Reply::error(503),
            Reply::json(REMOTE_EDIT),
            Reply::json(REMOTE_EDIT),
            Reply::json("new"),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"new").await;
        let status = engine.status.start(folder.id, 1);
        engine.state_db.set_page_token(folder.id, "start").unwrap();
        retry_fixture(&folder, &engine, &status).await;
        assert!(!engine.sync_status().folders[0].errors.is_empty());
        poll_remote_changes(
            &folder,
            &engine.drive,
            &engine.state_db,
            nix::unistd::Uid::current(),
            nix::unistd::Gid::current(),
            &engine.events,
            &status,
        )
        .await
        .unwrap();
        assert_eq!(
            engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref(),
            Some("start")
        );
        tokio::fs::write(folder.local_path.join("file.txt"), b"old")
            .await
            .unwrap();
        retry_fixture(&folder, &engine, &status).await;
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        poll_remote_changes(
            &folder,
            &engine.drive,
            &engine.state_db,
            nix::unistd::Uid::current(),
            nix::unistd::Gid::current(),
            &engine.events,
            &status,
        )
        .await
        .unwrap();
        assert_eq!(
            tokio::fs::read(folder.local_path.join("file.txt"))
                .await
                .unwrap(),
            b"new"
        );
        assert_eq!(
            engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref(),
            Some("updated")
        );
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert!(requests[2].contains("pageToken=start"));
        drop(status);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn worker_retries_persisted_local_upload_without_another_filesystem_event() {
        let server = Server::start(vec![
            Reply::json(r#"{"startPageToken":"start"}"#),
            Reply::json(
                r#"{"files":[{"id":"old-id","name":"file.txt","mimeType":"text/plain","md5Checksum":"149603e6c03516362a8da23f624db945"}]}"#,
            ),
            Reply::json(r#"{"ids":["new-id"]}"#),
            Reply::error(503),
            Reply::json(r#"{"changes":[],"newStartPageToken":"retry"}"#),
            Reply::error(404),
            Reply::json(UPLOADED_NEW),
            Reply::json(UPLOADED_NEW),
            Reply::json(REMOTE_OLD),
            Reply::json("{}"),
            Reply::json(r#"{"changes":[],"newStartPageToken":"polled"}"#),
        ]);
        let (root, folder, engine) = local_fixture(&server, b"new").await;
        let mut events = engine.subscribe();
        let run = engine.status.start(folder.id, 1);
        let worker = tokio::spawn({
            let folder = folder.clone();
            let engine = engine.clone();
            async move {
                run_folder(
                    folder,
                    engine.state_db,
                    engine.drive,
                    engine.events,
                    Duration::from_millis(50),
                    &run,
                )
                .await
            }
        });
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if matches!(
                    events.recv().await.unwrap(),
                    SyncEvent::LocalChangeUploaded { .. }
                ) {
                    break;
                }
            }
            while engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref()
                != Some("polled")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        worker.abort();
        let _ = worker.await;
        tokio::task::yield_now().await;
        assert!(engine
            .state_db
            .pending_local_paths(folder.id)
            .unwrap()
            .is_empty());
        assert_eq!(
            tokio::fs::read(folder.local_path.join("file.txt"))
                .await
                .unwrap(),
            b"new"
        );
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn initial_sync_retries_transient_oauth_server_failures_without_signing_out() {
        let server = Server::start(vec![
            Reply::error(503),
            Reply::json(r#"{"access_token":"renewed","token_type":"Bearer","expires_in":3600}"#),
            Reply::json(r#"{"startPageToken":"recovered"}"#),
            Reply::json(r#"{"files":[]}"#),
            Reply::json(r#"{"changes":[],"newStartPageToken":"polled"}"#),
        ]);
        let root = std::env::temp_dir().join(format!("gclient-oauth-recovery-{}", Uuid::new_v4()));
        let folder = SyncFolder::new("fixture", root.join("files"), "", "");
        let mut engine = SyncEngine::new(
            AppConfig::default(),
            StateDb::open(&root.join("state.sqlite")).unwrap(),
            String::new(),
        );
        engine.poll_interval_secs = 0;
        engine.drive = Arc::new(server.client(Duration::from_secs(1), Duration::from_secs(2)));
        let token_path = root.join("token.json");
        engine
            .save_token(
                crate::auth::StoredToken {
                    access_token: "expired".into(),
                    refresh_token: Some("offline-refresh-token".into()),
                    expires_at: Some(0),
                },
                &token_path,
            )
            .unwrap();
        let mut events = engine.subscribe();
        engine.start_folder(folder.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(events.recv().await.unwrap(), SyncEvent::Error { .. }) {}
        })
        .await
        .unwrap();
        assert!(engine.is_authenticated());
        assert_eq!(engine.running_folders(), vec![folder.id]);
        assert_eq!(
            crate::auth::load_token(&token_path)
                .unwrap()
                .unwrap()
                .access_token,
            "expired"
        );
        tokio::time::timeout(Duration::from_secs(8), async {
            while !matches!(
                events.recv().await.unwrap(),
                SyncEvent::InitialSyncComplete { .. }
            ) {}
            while engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref()
                != Some("polled")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(engine.sync_status().folders[0].errors.is_empty());
        assert_eq!(
            crate::auth::load_token(&token_path)
                .unwrap()
                .unwrap()
                .access_token,
            "renewed"
        );
        engine.stop_folder(folder.id);
        tokio::task::yield_now().await;
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn initial_connection_timeout_retries_and_downloads_after_recovery() {
        let mut stalled = Reply::json(r#"{"files":[]}"#);
        stalled.header_delay = Duration::from_millis(750);
        let server = Server::start(vec![
            stalled,
            Reply::json(r#"{"startPageToken":"recovered"}"#),
            Reply::json(
                r#"{"files":[{"id":"remote-file","name":"file.txt","mimeType":"text/plain","md5Checksum":"5aa922017b17cac6405dc17ad2880ec0"}]}"#,
            ),
            Reply::json("updated while offline"),
            Reply::json(r#"{"changes":[],"newStartPageToken":"polled"}"#),
        ]);
        let root = std::env::temp_dir().join(format!("gclient-recovery-{}", Uuid::new_v4()));
        let folder = SyncFolder::new("fixture", root.join("files"), "", "");
        let mut engine = SyncEngine::new(
            AppConfig::default(),
            StateDb::open(&root.join("state.sqlite")).unwrap(),
            String::new(),
        );
        engine.poll_interval_secs = 0;
        engine.drive = Arc::new(server.client(Duration::from_millis(250), Duration::from_secs(2)));
        let mut events = engine.subscribe();
        engine.start_folder(folder.clone());

        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(events.recv().await.unwrap(), SyncEvent::Error { .. }) {}
        })
        .await
        .unwrap();
        let snapshot = engine.sync_status();
        assert!(!snapshot.folders[0].syncing);
        assert!(!snapshot.folders[0].errors.is_empty());
        assert_eq!(engine.running_folders(), vec![folder.id]);
        assert!(!folder.local_path.join("file.txt").exists());

        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let SyncEvent::InitialSyncComplete { files_synced, .. } =
                    events.recv().await.unwrap()
                {
                    assert_eq!(files_synced, 1);
                    break;
                }
            }
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref()
                != Some("polled")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            engine.sync_status().folders[0].errors.is_empty(),
            "{:?}",
            engine.sync_status()
        );
        engine.stop_folder(folder.id);
        tokio::task::yield_now().await;
        assert_eq!(
            tokio::fs::read(folder.local_path.join("file.txt"))
                .await
                .unwrap(),
            b"updated while offline"
        );
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn partial_pull_counts_downloads_and_replays_deletions_during_retry() {
        let server = Server::start(vec![
            Reply::json(r#"{"startPageToken":"before-pull"}"#),
            Reply::json(
                r#"{"files":[{"id":"a","name":"deleted.txt","mimeType":"text/plain","md5Checksum":"a989fcd914f3f5ba28e59b49a51a558a"},{"id":"b","name":"retained.txt","mimeType":"text/plain","md5Checksum":"97976ee534ef5442764ab8c6b436a3ab"}]}"#,
            ),
            Reply::json("downloaded before interruption"),
            Reply::truncated("interrupted download"),
            Reply::json(
                r#"{"files":[{"id":"b","name":"retained.txt","mimeType":"text/plain","md5Checksum":"97976ee534ef5442764ab8c6b436a3ab"}]}"#,
            ),
            Reply::json("downloaded after recovery"),
            Reply::json(
                r#"{"changes":[{"fileId":"a","removed":true}],"newStartPageToken":"polled"}"#,
            ),
        ]);
        let root =
            std::env::temp_dir().join(format!("gclient-partial-recovery-{}", Uuid::new_v4()));
        let folder = SyncFolder::new("fixture", root.join("files"), "", "");
        let mut engine = SyncEngine::new(
            AppConfig::default(),
            StateDb::open(&root.join("state.sqlite")).unwrap(),
            String::new(),
        );
        engine.poll_interval_secs = 0;
        engine.drive = Arc::new(server.client(Duration::from_secs(1), Duration::from_secs(2)));
        let mut events = engine.subscribe();
        engine.start_folder(folder.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(events.recv().await.unwrap(), SyncEvent::Error { .. }) {}
        })
        .await
        .unwrap();
        assert!(folder.local_path.join("deleted.txt").exists());
        assert!(!folder.local_path.join("retained.txt").exists());
        assert_eq!(
            engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref(),
            Some("before-pull")
        );
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let SyncEvent::InitialSyncComplete { files_synced, .. } =
                    events.recv().await.unwrap()
                {
                    assert_eq!(files_synced, 2);
                    break;
                }
            }
            while engine
                .state_db
                .get_page_token(folder.id)
                .unwrap()
                .as_deref()
                != Some("polled")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!folder.local_path.join("deleted.txt").exists());
        assert!(engine
            .state_db
            .find_by_drive_id(folder.id, "a")
            .unwrap()
            .is_none());
        assert!(engine.sync_status().folders[0].errors.is_empty());
        engine.stop_folder(folder.id);
        tokio::task::yield_now().await;
        assert_eq!(
            tokio::fs::read(folder.local_path.join("retained.txt"))
                .await
                .unwrap(),
            b"downloaded after recovery"
        );
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn stopping_folder_cancels_initial_connection_retry() {
        let mut stalled = Reply::json(r#"{"files":[]}"#);
        stalled.header_delay = Duration::from_millis(750);
        let server = Server::start(vec![stalled]);
        let root = std::env::temp_dir().join(format!("gclient-offline-stop-{}", Uuid::new_v4()));
        let folder = SyncFolder::new("fixture", root.join("files"), "", "");
        let mut engine = SyncEngine::new(
            AppConfig::default(),
            StateDb::open(&root.join("state.sqlite")).unwrap(),
            String::new(),
        );
        engine.drive = Arc::new(server.client(Duration::from_millis(250), Duration::from_secs(2)));
        let mut events = engine.subscribe();
        engine.start_folder(folder.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(events.recv().await.unwrap(), SyncEvent::Error { .. }) {}
        })
        .await
        .unwrap();
        let task = engine
            .tasks
            .lock()
            .unwrap()
            .get(&folder.id)
            .unwrap()
            .abort_handle();
        engine.stop_folder(folder.id);
        tokio::task::yield_now().await;
        assert!(task.is_finished());
        assert!(engine.running_folders().is_empty());
        assert!(engine.sync_status().folders.is_empty());
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn malformed_initial_listing_is_fatal_not_a_connection_retry() {
        let server = Server::start(vec![
            Reply::json(r#"{"startPageToken":"before-pull"}"#),
            Reply::json(r#"{"unexpected":[]}"#),
        ]);
        let root = std::env::temp_dir().join(format!("gclient-invalid-list-{}", Uuid::new_v4()));
        let folder = SyncFolder::new("fixture", root.join("files"), "", "");
        let mut engine = SyncEngine::new(
            AppConfig::default(),
            StateDb::open(&root.join("state.sqlite")).unwrap(),
            String::new(),
        );
        engine.drive = Arc::new(server.client(Duration::from_secs(1), Duration::from_secs(2)));
        let mut events = engine.subscribe();
        engine.start_folder(folder.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(events.recv().await.unwrap(), SyncEvent::Error { .. }) {}
            while !engine.running_folders().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!engine.sync_status().folders[0].syncing);
        assert!(!engine.sync_status().folders[0].errors.is_empty());
        engine.stop_folder(folder.id);
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn fatal_initial_failure_is_reported_and_stop_restart_clear_it() {
        let root = std::env::temp_dir().join(format!("gclient-status-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&root).await.unwrap();
        let path = root.join("not-a-directory");
        tokio::fs::write(&path, b"fixture").await.unwrap();
        let folder = SyncFolder::new("fixture", path, "", "");
        let engine = SyncEngine::new(
            AppConfig::default(),
            StateDb::open(&root.join("state.sqlite")).unwrap(),
            String::new(),
        );
        let mut changes = engine.subscribe_status();
        engine.start_folder(folder.clone());
        assert!(engine.sync_status().folders[0].syncing);
        tokio::time::timeout(Duration::from_secs(2), async {
            while engine.sync_status().folders[0].errors.is_empty() {
                changes.changed().await.unwrap();
            }
            while !engine.running_folders().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let status = engine.sync_status();
        assert!(!status.folders[0].syncing);
        assert!(status.folders[0].errors[0].contains("initial sync"));
        engine.start_folder(folder.clone());
        assert!(engine.sync_status().folders[0].errors.is_empty());
        engine.stop_folder(folder.id);
        tokio::task::yield_now().await;
        assert!(engine.sync_status().folders.is_empty());
        drop(engine);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn vanished_rename_sources_clear_only_untracked_work_errors() {
        let root = std::env::temp_dir().join(format!("gclient-rename-{}", Uuid::new_v4()));
        let db = StateDb::open(&root.join("state.sqlite")).unwrap();
        let folder = SyncFolder::new("fixture", root.join("files"), "", "");
        tokio::fs::create_dir(&folder.local_path).await.unwrap();
        let drive = DriveClient::new(String::new());

        for (name, tracked) in [("untracked.txt", false), ("tracked.txt", true)] {
            let source = folder.local_path.join(name);
            tokio::fs::write(&source, b"fixture").await.unwrap();
            if tracked {
                db.upsert_file_state(&FileStateEntry {
                    sync_folder_id: folder.id,
                    local_rel_path: name.into(),
                    drive_file_id: Some("remote-file".into()),
                    is_folder: false,
                    local_mtime_secs: None,
                    drive_modified_time: None,
                    md5_checksum: None,
                    remote_mime_type: None,
                })
                .unwrap();
            }
            let tracker = StatusTracker::default();
            let status = tracker.start(folder.id, 1);
            let work = format!("local {name}");
            status.finish(&work, Err("upload failed".into()));
            status.finish("local unrelated.txt", Err("another failure".into()));
            let renamed = format!("renamed-{name}");
            tokio::fs::rename(&source, folder.local_path.join(&renamed))
                .await
                .unwrap();
            let change = LocalChange {
                path: source,
                kind: crate::local_watcher::LocalChangeKind::Modified,
            };
            let result = handle_local_change(
                &folder,
                &drive,
                &db,
                "root",
                &change,
                nix::unistd::Uid::current(),
                nix::unistd::Gid::current(),
                &status,
            )
            .await;
            if tracked {
                assert!(matches!(result, Err(SyncError::NotAuthenticated)));
            } else {
                assert!(!result.unwrap());
            }
            status.finish(&format!("local {renamed}"), Ok(()));
            let snapshot = tracker.snapshot();
            let errors = &snapshot.folders[0].errors;
            assert_eq!(
                errors.iter().any(|error| error.starts_with(&work)),
                tracked,
                "a vanished source only retains work with a pending remote deletion"
            );
            assert!(errors
                .iter()
                .any(|error| error.starts_with("local unrelated.txt:")));
            assert!(!snapshot.folders[0].syncing);
        }

        drop(db);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn empty_poll_and_disappeared_local_file_never_start_activity() {
        let root = std::env::temp_dir().join(format!("gclient-idle-{}", Uuid::new_v4()));
        let db = StateDb::open(&root.join("state.sqlite")).unwrap();
        let folder = SyncFolder::new("fixture", root.join("files"), "", "");
        let drive = DriveClient::new(String::new());
        let tracker = StatusTracker::default();
        let status = tracker.start(folder.id, 1);
        status.finish("initial sync", Ok(()));
        let before = tracker.snapshot();
        let (events, _) = broadcast::channel(1);
        poll_remote_changes(
            &folder,
            &drive,
            &db,
            nix::unistd::Uid::current(),
            nix::unistd::Gid::current(),
            &events,
            &status,
        )
        .await
        .unwrap();
        let change = LocalChange {
            path: folder.local_path.join("vanished"),
            kind: crate::local_watcher::LocalChangeKind::Modified,
        };
        assert!(!handle_local_change(
            &folder,
            &drive,
            &db,
            "root",
            &change,
            nix::unistd::Uid::current(),
            nix::unistd::Gid::current(),
            &status,
        )
        .await
        .unwrap());
        assert_eq!(tracker.snapshot(), before);
        drop(db);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }
}
