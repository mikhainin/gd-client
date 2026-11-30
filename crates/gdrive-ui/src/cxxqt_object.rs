//! The `SyncManager` `QObject` exposed to QML: a thin bridge between the
//! Qt/QML UI and `gdrived`'s D-Bus interface (see
//! `gdrive_common::dbus_api::GDrive1`). All the actual synchronisation logic
//! lives in `gdrived`/`gdrive-sync` - this object only lists/adds/removes/
//! toggles sync folders and reports the last error, if any, back to QML.

use cxx_qt::{CxxQtType, Threading};
use serde::Serialize;

use crate::dbus_client::{
    self, AuthenticationEvent, PendingRequest, Request, Response, SyncStatusEvent,
};

fn mutation_outcome(
    result: Result<Response, String>,
    signing_in: bool,
    authentication_changed: bool,
    waiting_for_sign_in: bool,
    current_message: Option<String>,
    success_message: Option<String>,
) -> (Option<String>, bool) {
    let authentication_completed = authentication_changed && (!signing_in || !waiting_for_sign_in);
    let waiting = if signing_in {
        waiting_for_sign_in && matches!(&result, Ok(Response::Done))
    } else {
        waiting_for_sign_in
    };
    let message = match result {
        Ok(Response::Done) if authentication_completed || (!signing_in && waiting) => {
            current_message
        }
        Ok(Response::Done) => success_message,
        Err(error) => Some(match current_message.filter(|_| authentication_completed) {
            Some(authentication) => format!("{error}; {authentication}"),
            None => error,
        }),
        _ => Some("unexpected response to daemon operation".to_string()),
    };
    (message, waiting)
}

fn summarize_sync_status(snapshot: &gdrive_common::dbus_api::SyncStatus) -> (&'static str, String) {
    let errors: Vec<_> = snapshot
        .folders
        .iter()
        .flat_map(|folder| {
            folder
                .errors
                .iter()
                .map(move |error| format!("{}: {error}", folder.folder_id))
        })
        .collect();
    if !errors.is_empty() {
        ("error", errors.join("\n"))
    } else if snapshot.folders.iter().any(|folder| folder.syncing) {
        ("syncing", String::new())
    } else {
        ("idle", String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::{mutation_outcome, summarize_sync_status, Response, SyncManagerRust};
    use gdrive_common::dbus_api::{FolderSyncStatus, SyncStatus};

    #[test]
    fn early_sign_in_failure_survives_method_completion_without_waiting_again() {
        let failure = Some("Sign-in failed".to_string());
        assert_eq!(
            mutation_outcome(
                Ok(Response::Done),
                true,
                true,
                false,
                failure.clone(),
                Some("waiting".into())
            ),
            (failure, false),
        );
        assert_eq!(
            mutation_outcome(
                Ok(Response::Done),
                true,
                true,
                false,
                None,
                Some("waiting".into())
            ),
            (None, false),
        );
        assert_eq!(
            mutation_outcome(
                Ok(Response::Done),
                true,
                false,
                true,
                None,
                Some("waiting".into())
            ),
            (Some("waiting".into()), true),
        );
        assert_eq!(
            mutation_outcome(
                Err("request failed".into()),
                true,
                false,
                true,
                None,
                Some("waiting".into())
            ),
            (Some("request failed".into()), false),
        );
    }

    #[test]
    fn folder_mutations_preserve_sign_in_waits_and_concurrent_failures() {
        assert_eq!(
            mutation_outcome(
                Ok(Response::Done),
                false,
                false,
                true,
                Some("waiting".into()),
                None
            ),
            (Some("waiting".into()), true),
        );
        assert_eq!(
            mutation_outcome(
                Err("folder failed".into()),
                false,
                false,
                true,
                Some("waiting".into()),
                None
            ),
            (Some("folder failed".into()), true),
        );
        assert_eq!(
            mutation_outcome(
                Ok(Response::Done),
                false,
                true,
                false,
                Some("sign-in failed".into()),
                None
            ),
            (Some("sign-in failed".into()), false),
        );
    }

    #[test]
    fn signed_out_events_preserve_pending_consent_and_later_failure() {
        for before_method_reply in [true, false] {
            let mut state = SyncManagerRust {
                waiting_for_sign_in: true,
                operation_message: Some("Waiting for sign-in".into()),
                ..Default::default()
            };
            let revision = state.authentication_revision;
            let deadline = state.sign_in_deadline.begin();
            if before_method_reply {
                state.apply_authentication_change(false);
            }
            let (message, waiting) = mutation_outcome(
                Ok(Response::Done),
                true,
                state.authentication_revision != revision,
                state.waiting_for_sign_in,
                state.operation_message.clone(),
                Some("Waiting for sign-in".into()),
            );
            state.operation_message = message;
            state.waiting_for_sign_in = waiting;
            if !before_method_reply {
                state.apply_authentication_change(false);
            }
            assert!(state.waiting_for_sign_in);
            assert!(state.sign_in_deadline.finish(deadline));
            let deadline = state.sign_in_deadline.begin();
            assert!(state.fail_sign_in("Authorization declined"));
            assert!(!state.waiting_for_sign_in);
            assert!(!state.sign_in_deadline.finish(deadline));
            assert_eq!(
                state.operation_message.as_deref(),
                Some("Authorization declined")
            );
        }
    }

    #[test]
    fn one_folders_error_overrides_another_folders_activity() {
        let mut snapshot = SyncStatus {
            revision: 4,
            folders: vec![
                FolderSyncStatus {
                    folder_id: "failed".into(),
                    syncing: false,
                    errors: vec!["upload denied".into()],
                },
                FolderSyncStatus {
                    folder_id: "active".into(),
                    syncing: true,
                    errors: vec![],
                },
            ],
        };
        let (state, error) = summarize_sync_status(&snapshot);
        assert_eq!(state, "error");
        assert!(error.contains("failed: upload denied"));
        snapshot.folders[0].errors.clear();
        assert_eq!(summarize_sync_status(&snapshot).0, "syncing");
        snapshot.folders[1].syncing = false;
        assert_eq!(summarize_sync_status(&snapshot), ("idle", String::new()));
    }
}

/// One row of `foldersJson`, mirroring [`gdrive_common::dbus_api::SyncFolderRow`]
/// but as a named struct so it serialises to a JSON object per folder (easier
/// to consume from QML/JS than a tuple-shaped array).
#[derive(Serialize)]
struct SyncFolderView {
    id: String,
    #[serde(rename = "displayName")]
    display_name: String,
    #[serde(rename = "driveFolderId")]
    drive_folder_id: String,
    #[serde(rename = "driveFolderPath")]
    drive_folder_path: String,
    #[serde(rename = "localPath")]
    local_path: String,
    #[serde(rename = "ownerUser")]
    owner_user: String,
    #[serde(rename = "ownerGroup")]
    owner_group: String,
    enabled: bool,
    running: bool,
}

/// One row of `driveFoldersJson`: a Google Drive folder id and
/// display name, for the remote folder-browse dialog.
#[derive(Serialize)]
struct DriveFolderView {
    id: String,
    name: String,
}

#[cxx_qt::bridge]
pub mod qobject {
    unsafe extern "C++" {
        include!("cxx-qt-lib/qstring.h");
        type QString = cxx_qt_lib::QString;
    }

    extern "RustQt" {
        /// Bridges `gdrived`'s sync folders to QML: `foldersJson` is a JSON
        /// array of objects (id, displayName, driveFolderId, driveFolderPath, localPath,
        /// ownerUser, ownerGroup, enabled, running), refreshed by calling
        /// `refresh()`; `statusMessage` reports the outcome of the last
        /// operation (including D-Bus/connection errors). `darkMode` is
        /// whether the desktop's dark color scheme preference was detected
        /// by the bounded startup request in `dbus_client`; the QML UI
        /// uses it to apply a matching palette, since Qt Quick Controls'
        /// styles don't reliably auto-detect this on Linux.
        #[qobject]
        #[qml_element]
        #[qproperty(QString, folders_json, cxx_name = "foldersJson")]
        #[qproperty(QString, status_message, cxx_name = "statusMessage")]
        #[qproperty(bool, connected)]
        #[qproperty(bool, authenticated)]
        #[qproperty(bool, authentication_known, cxx_name = "authenticationKnown")]
        #[qproperty(bool, dark_mode, cxx_name = "darkMode")]
        #[qproperty(bool, busy)]
        #[qproperty(bool, refreshing)]
        #[qproperty(QString, sync_state, cxx_name = "syncState")]
        #[qproperty(QString, sync_error, cxx_name = "syncError")]
        #[qproperty(QString, folder_status_json, cxx_name = "folderStatusJson")]
        #[qproperty(QString, logs_text, cxx_name = "logsText")]
        #[qproperty(QString, logs_error, cxx_name = "logsError")]
        #[qproperty(bool, logs_loading, cxx_name = "logsLoading")]
        #[qproperty(QString, drive_folders_json, cxx_name = "driveFoldersJson")]
        #[qproperty(QString, drive_folders_error, cxx_name = "driveFoldersError")]
        #[qproperty(bool, drive_folders_loading, cxx_name = "driveFoldersLoading")]
        #[qproperty(bool, local_picker_loading, cxx_name = "localPickerLoading")]
        type SyncManager = super::SyncManagerRust;

        #[qinvokable]
        fn initialize(self: Pin<&mut Self>);

        /// Re-fetches the list of sync folders from `gdrived` over D-Bus.
        #[qinvokable]
        fn refresh(self: Pin<&mut Self>);

        /// Adds a new sync folder, then refreshes the list.
        #[qinvokable]
        #[cxx_name = "addFolder"]
        fn add_folder(
            self: Pin<&mut Self>,
            display_name: &QString,
            drive_folder_id: &QString,
            drive_folder_path: &QString,
            local_path: &QString,
            owner_user: &QString,
            owner_group: &QString,
            enabled: bool,
        );

        /// Removes a sync folder by id, then refreshes the list.
        #[qinvokable]
        #[cxx_name = "removeFolder"]
        fn remove_folder(self: Pin<&mut Self>, id: &QString);

        /// Enables/disables a sync folder by id, then refreshes the list.
        #[qinvokable]
        #[cxx_name = "setFolderEnabled"]
        fn set_folder_enabled(self: Pin<&mut Self>, id: &QString, enabled: bool);

        /// Starts the interactive Google sign-in flow (opens the browser)
        /// and returns immediately; authentication signals update `authenticated`,
        /// with periodic snapshots retained as a fallback.
        #[qinvokable]
        #[cxx_name = "signIn"]
        fn sign_in(self: Pin<&mut Self>);

        /// Signs out, forgetting the cached token and stopping all sync
        /// folders, then refreshes.
        #[qinvokable]
        #[cxx_name = "signOut"]
        fn sign_out(self: Pin<&mut Self>);

        /// Starts a bounded background listing; results update driveFoldersJson.
        #[qinvokable]
        #[cxx_name = "listDriveFolders"]
        fn list_drive_folders(self: Pin<&mut Self>, parent_id: &QString);

        #[qinvokable]
        #[cxx_name = "cancelDriveFolders"]
        fn cancel_drive_folders(self: Pin<&mut Self>);

        #[qinvokable]
        #[cxx_name = "refreshLogs"]
        fn refresh_logs(self: Pin<&mut Self>);

        #[qinvokable]
        #[cxx_name = "cancelLogs"]
        fn cancel_logs(self: Pin<&mut Self>);

        /// Creates a new local sub-folder named `name` directly inside
        /// `parent_path`, for the "New folder" button in the local folder
        /// browser. Returns whether it succeeded (sets `statusMessage` with
        /// the reason on failure).
        #[qinvokable]
        #[cxx_name = "createLocalFolder"]
        fn create_local_folder(self: Pin<&mut Self>, parent_path: &QString, name: &QString)
            -> bool;

        /// Starts a bounded native picker away from the GUI thread.
        #[qinvokable]
        #[cxx_name = "pickLocalFolderNative"]
        fn pick_local_folder_native(self: Pin<&mut Self>, start_path: &QString);

        #[qinvokable]
        #[cxx_name = "cancelLocalFolderPicker"]
        fn cancel_local_folder_picker(self: Pin<&mut Self>);

        #[qsignal]
        #[cxx_name = "localFolderPicked"]
        fn local_folder_picked(self: Pin<&mut Self>, path: QString);

        #[qsignal]
        #[cxx_name = "localPickerUnavailable"]
        fn local_picker_unavailable(self: Pin<&mut Self>);
    }

    impl cxx_qt::Threading for SyncManager {}
}

use core::pin::Pin;
use cxx_qt_lib::QString;

/// Rust-side state for the [`qobject::SyncManager`] `QObject`.
pub struct SyncManagerRust {
    folders_json: QString,
    status_message: QString,
    connected: bool,
    authenticated: bool,
    authentication_known: bool,
    dark_mode: bool,
    busy: bool,
    refreshing: bool,
    sync_state: QString,
    sync_error: QString,
    folder_status_json: QString,
    logs_text: QString,
    logs_error: QString,
    logs_loading: bool,
    drive_folders_json: QString,
    drive_folders_error: QString,
    drive_folders_loading: bool,
    local_picker_loading: bool,
    initialized: bool,
    operation_message: Option<String>,
    waiting_for_sign_in: bool,
    snapshot: PendingRequest,
    mutation: PendingRequest,
    browse: PendingRequest,
    portal: PendingRequest,
    local_picker: PendingRequest,
    authentication_watch: PendingRequest,
    authentication_ready: bool,
    sign_in_deadline: PendingRequest,
    authentication_revision: u64,
    sync_status_watch: PendingRequest,
    logs: PendingRequest,
}

impl Default for SyncManagerRust {
    fn default() -> Self {
        Self {
            folders_json: QString::default(),
            status_message: QString::default(),
            connected: false,
            authenticated: false,
            authentication_known: false,
            dark_mode: false,
            busy: false,
            refreshing: false,
            sync_state: QString::from("starting"),
            sync_error: QString::from("Waiting for daemon sync status"),
            folder_status_json: QString::from("[]"),
            logs_text: QString::default(),
            logs_error: QString::default(),
            logs_loading: false,
            drive_folders_json: QString::from("[]"),
            drive_folders_error: QString::default(),
            drive_folders_loading: false,
            local_picker_loading: false,
            initialized: false,
            operation_message: None,
            waiting_for_sign_in: false,
            snapshot: PendingRequest::default(),
            mutation: PendingRequest::default(),
            browse: PendingRequest::default(),
            portal: PendingRequest::default(),
            local_picker: PendingRequest::default(),
            authentication_watch: PendingRequest::default(),
            authentication_ready: false,
            sign_in_deadline: PendingRequest::default(),
            authentication_revision: 0,
            sync_status_watch: PendingRequest::default(),
            logs: PendingRequest::default(),
        }
    }
}

impl SyncManagerRust {
    fn apply_authentication_change(&mut self, authenticated: bool) {
        self.authentication_revision = self.authentication_revision.wrapping_add(1);
        if authenticated && self.waiting_for_sign_in {
            self.operation_message = None;
            self.waiting_for_sign_in = false;
            self.sign_in_deadline.cancel();
        }
    }

    fn fail_sign_in(&mut self, message: &str) -> bool {
        if !self.waiting_for_sign_in {
            return false;
        }
        self.authentication_revision = self.authentication_revision.wrapping_add(1);
        self.waiting_for_sign_in = false;
        self.sign_in_deadline.cancel();
        self.operation_message = Some(message.to_owned());
        true
    }
}

impl qobject::SyncManager {
    fn dispatch(
        &self,
        request: Request,
        complete: impl FnOnce(Pin<&mut Self>, Result<Response, String>) + Send + 'static,
    ) -> Result<tokio::task::AbortHandle, String> {
        let qt_thread = self.qt_thread();
        dbus_client::spawn(async move {
            let result = dbus_client::execute(request).await;
            if let Err(error) = qt_thread.queue(move |object| complete(object, result)) {
                tracing::debug!("could not deliver D-Bus result to Qt: {error:?}");
            }
        })
    }

    pub fn initialize(mut self: Pin<&mut Self>) {
        if self.initialized {
            return;
        }
        self.as_mut().rust_mut().initialized = true;
        let qt_thread = self.qt_thread();
        match dbus_client::spawn(dbus_client::watch_sync_status(move |event| {
            if let Err(error) = qt_thread.queue(move |mut object| {
                let (state, error) = match event {
                    SyncStatusEvent::Snapshot(snapshot) => {
                        match serde_json::to_string(&snapshot.folders) {
                            Ok(json) => {
                                object.as_mut().set_folder_status_json(QString::from(json));
                                summarize_sync_status(&snapshot)
                            }
                            Err(error) => {
                                object.as_mut().set_folder_status_json(QString::from("[]"));
                                (
                                    "unavailable",
                                    format!("could not encode folder status: {error}"),
                                )
                            }
                        }
                    }
                    SyncStatusEvent::Unavailable(error) => {
                        object.as_mut().set_folder_status_json(QString::from("[]"));
                        ("unavailable", error)
                    }
                };
                object.as_mut().set_sync_state(QString::from(state));
                object.as_mut().set_sync_error(QString::from(error));
            }) {
                tracing::debug!("could not deliver sync status to Qt: {error:?}");
            }
        })) {
            Ok(handle) => self.as_mut().rust_mut().sync_status_watch.attach(handle),
            Err(error) => {
                tracing::warn!("could not watch sync status: {error}");
                self.as_mut().set_sync_state(QString::from("unavailable"));
                self.as_mut().set_sync_error(QString::from(error));
            }
        }
        let qt_thread = self.qt_thread();
        match dbus_client::spawn(dbus_client::watch_authentication(move |event| {
            if let Err(error) = qt_thread.queue(move |mut object| {
                match event {
                    AuthenticationEvent::Changed(authenticated) => {
                        object
                            .as_mut()
                            .rust_mut()
                            .apply_authentication_change(authenticated);
                        object.as_mut().set_authenticated(authenticated);
                        object.as_mut().set_authentication_known(true);
                    }
                    AuthenticationEvent::Failed(message) => {
                        object.as_mut().fail_sign_in(message);
                    }
                    AuthenticationEvent::Ready => {
                        object.as_mut().rust_mut().authentication_ready = true
                    }
                    AuthenticationEvent::Unavailable => {
                        object.as_mut().rust_mut().authentication_ready = false;
                        object.as_mut().set_authentication_known(false);
                        object.as_mut().fail_sign_in(
                            "Authentication connection interrupted. Check the daemon and retry."
                                .into(),
                        );
                    }
                }
                object.as_mut().rust_mut().snapshot.cancel();
                object.as_mut().set_refreshing(false);
                object.refresh();
            }) {
                tracing::debug!("could not deliver authentication event to Qt: {error:?}");
            }
        })) {
            Ok(handle) => self.as_mut().rust_mut().authentication_watch.attach(handle),
            Err(error) => tracing::warn!("could not watch authentication: {error}"),
        }
        match self.dispatch(Request::DarkMode, |mut object, result| match result {
            Ok(Response::DarkMode(dark)) => object.as_mut().set_dark_mode(dark),
            Err(error) => tracing::warn!("could not read desktop color scheme: {error}"),
            _ => tracing::error!("unexpected response to desktop color scheme request"),
        }) {
            Ok(handle) => self.as_mut().rust_mut().portal.attach(handle),
            Err(error) => tracing::warn!("{error}"),
        }
        self.refresh();
    }

    pub fn refresh(mut self: Pin<&mut Self>) {
        if self.busy || self.refreshing {
            return;
        }
        let generation = self.as_mut().rust_mut().snapshot.begin();
        let authentication_revision = self.authentication_revision;
        self.as_mut().set_refreshing(true);
        match self.dispatch(Request::Refresh, move |mut object, result| {
            if !object.as_mut().rust_mut().snapshot.finish(generation) {
                return;
            }
            object.as_mut().set_refreshing(false);
            let result = match result {
                Ok(Response::Snapshot(rows, authenticated)) => {
                    let folders: Vec<SyncFolderView> = rows
                        .into_iter()
                        .map(
                            |(
                                id,
                                display_name,
                                drive_folder_id,
                                drive_folder_path,
                                local_path,
                                owner_user,
                                owner_group,
                                enabled,
                                running,
                            )| {
                                SyncFolderView {
                                    id,
                                    display_name,
                                    drive_folder_id,
                                    drive_folder_path,
                                    local_path,
                                    owner_user,
                                    owner_group,
                                    enabled,
                                    running,
                                }
                            },
                        )
                        .collect();
                    serde_json::to_string(&folders)
                        .map(|json| (json, folders.len(), authenticated))
                        .map_err(|e| format!("could not encode sync folders: {e}"))
                }
                Err(error) => Err(error),
                _ => Err("unexpected response to sync-folder request".to_string()),
            };
            match result {
                Ok((json, count, authenticated)) => {
                    object.as_mut().set_folders_json(QString::from(&json));
                    let mut authentication_error = None;
                    if object.authentication_revision == authentication_revision {
                        match authenticated {
                            Ok(authenticated) => {
                                object.as_mut().set_authenticated(authenticated);
                                object.as_mut().set_authentication_known(true);
                                if authenticated && object.waiting_for_sign_in {
                                    object.as_mut().rust_mut().operation_message = None;
                                    object.as_mut().rust_mut().waiting_for_sign_in = false;
                                    object.as_mut().rust_mut().sign_in_deadline.cancel();
                                }
                            }
                            Err(error) => {
                                tracing::warn!("authentication status unavailable: {error}");
                                object.as_mut().set_authentication_known(false);
                                authentication_error = Some(error);
                            }
                        }
                    }
                    object.as_mut().set_connected(true);
                    let message = object
                        .operation_message
                        .clone()
                        .unwrap_or_else(|| format!("{count} sync folder(s)"));
                    let message = match authentication_error {
                        Some(error) => {
                            format!("{message}; authentication status unavailable: {error}")
                        }
                        None => message,
                    };
                    object.as_mut().set_status_message(QString::from(&message));
                }
                Err(error) => {
                    object.as_mut().set_connected(false);
                    object.as_mut().set_authentication_known(false);
                    object.as_mut().set_status_message(QString::from(&error));
                }
            }
        }) {
            Ok(handle) => self.as_mut().rust_mut().snapshot.attach(handle),
            Err(error) => {
                self.as_mut().set_refreshing(false);
                self.as_mut().set_status_message(QString::from(&error));
            }
        }
    }

    fn mutate(mut self: Pin<&mut Self>, request: Request, success_message: Option<String>) {
        if self.busy {
            self.as_mut().set_status_message(QString::from(
                "another daemon operation is still in progress",
            ));
            return;
        }
        let signing_in = matches!(&request, Request::SignIn);
        let signing_out = matches!(&request, Request::SignOut);
        self.as_mut().rust_mut().snapshot.cancel();
        self.as_mut().set_refreshing(false);
        if signing_in || signing_out {
            self.as_mut().rust_mut().waiting_for_sign_in = signing_in;
            self.as_mut().rust_mut().sign_in_deadline.cancel();
        }
        if signing_in || !self.waiting_for_sign_in {
            self.as_mut().rust_mut().operation_message = None;
        }
        self.as_mut().set_busy(true);
        self.as_mut()
            .set_status_message(QString::from("Working..."));
        let generation = self.as_mut().rust_mut().mutation.begin();
        let authentication_revision = self.authentication_revision;
        match self.dispatch(request, move |mut object, result| {
            if !object.as_mut().rust_mut().mutation.finish(generation) {
                return;
            }
            object.as_mut().set_busy(false);
            let (message, waiting) = mutation_outcome(
                result,
                signing_in,
                object.authentication_revision != authentication_revision,
                object.waiting_for_sign_in,
                object.operation_message.clone(),
                success_message,
            );
            if let Some(message) = &message {
                object.as_mut().set_status_message(QString::from(message));
            }
            object.as_mut().rust_mut().waiting_for_sign_in = waiting;
            if !waiting {
                object.as_mut().rust_mut().sign_in_deadline.cancel();
            }
            object.as_mut().rust_mut().operation_message = message;
            object.refresh();
        }) {
            Ok(handle) => {
                self.as_mut().rust_mut().mutation.attach(handle);
                if signing_in {
                    self.as_mut().arm_sign_in_deadline();
                }
            }
            Err(error) => {
                if signing_in {
                    self.as_mut().rust_mut().waiting_for_sign_in = false;
                }
                self.as_mut().rust_mut().operation_message = Some(error.clone());
                self.as_mut().set_busy(false);
                self.as_mut().set_status_message(QString::from(&error));
            }
        }
    }

    fn fail_sign_in(mut self: Pin<&mut Self>, message: String) {
        if self.as_mut().rust_mut().fail_sign_in(&message) {
            self.set_status_message(QString::from(message));
        }
    }

    fn arm_sign_in_deadline(mut self: Pin<&mut Self>) {
        let generation = self.as_mut().rust_mut().sign_in_deadline.begin();
        let qt_thread = self.qt_thread();
        match dbus_client::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(10 * 60 + 10)).await;
            if let Err(error) = qt_thread.queue(move |mut object| {
                if object
                    .as_mut()
                    .rust_mut()
                    .sign_in_deadline
                    .finish(generation)
                {
                    object.fail_sign_in(
                        "Sign-in completion was not received. Please try again.".into(),
                    );
                }
            }) {
                tracing::debug!("could not deliver sign-in deadline to Qt: {error:?}");
            }
        }) {
            Ok(handle) => self.as_mut().rust_mut().sign_in_deadline.attach(handle),
            Err(error) => self.fail_sign_in(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_folder(
        self: Pin<&mut Self>,
        display_name: &QString,
        drive_folder_id: &QString,
        drive_folder_path: &QString,
        local_path: &QString,
        owner_user: &QString,
        owner_group: &QString,
        enabled: bool,
    ) {
        self.mutate(
            Request::AddFolder {
                display_name: display_name.to_string(),
                drive_folder_id: drive_folder_id.to_string(),
                drive_folder_path: drive_folder_path.to_string(),
                local_path: local_path.to_string(),
                owner_user: owner_user.to_string(),
                owner_group: owner_group.to_string(),
                enabled,
            },
            None,
        );
    }

    pub fn remove_folder(self: Pin<&mut Self>, id: &QString) {
        self.mutate(Request::RemoveFolder(id.to_string()), None);
    }

    pub fn set_folder_enabled(self: Pin<&mut Self>, id: &QString, enabled: bool) {
        self.mutate(Request::SetFolderEnabled(id.to_string(), enabled), None);
    }

    pub fn sign_in(self: Pin<&mut Self>) {
        if self.waiting_for_sign_in {
            self.set_status_message(QString::from(
                "Sign-in is already in progress. Complete the browser consent.",
            ));
            return;
        }
        if !self.authentication_ready {
            self.set_status_message(QString::from(
                "Connecting to authentication service. Please try again.",
            ));
            return;
        }
        self.mutate(
            Request::SignIn,
            Some("opened browser for Google sign-in; waiting for you to finish...".to_string()),
        );
    }

    pub fn sign_out(self: Pin<&mut Self>) {
        self.mutate(Request::SignOut, None);
    }

    pub fn list_drive_folders(mut self: Pin<&mut Self>, parent_id: &QString) {
        let generation = self.as_mut().rust_mut().browse.begin();
        self.as_mut().set_drive_folders_json(QString::from("[]"));
        self.as_mut().set_drive_folders_error(QString::default());
        self.as_mut().set_drive_folders_loading(true);
        match self.dispatch(
            Request::ListDriveFolders(parent_id.to_string()),
            move |mut object, result| {
                if !object.as_mut().rust_mut().browse.finish(generation) {
                    return;
                }
                let json = match result {
                    Ok(Response::DriveFolders(rows)) => {
                        let folders: Vec<DriveFolderView> = rows
                            .into_iter()
                            .map(|(id, name)| DriveFolderView { id, name })
                            .collect();
                        serde_json::to_string(&folders)
                            .map_err(|e| format!("could not encode Drive folders: {e}"))
                    }
                    Err(error) => Err(error),
                    _ => Err("unexpected response to Drive-folder request".to_string()),
                };
                match json {
                    Ok(json) => object.as_mut().set_drive_folders_json(QString::from(&json)),
                    Err(error) => object
                        .as_mut()
                        .set_drive_folders_error(QString::from(&error)),
                }
                object.as_mut().set_drive_folders_loading(false);
            },
        ) {
            Ok(handle) => self.as_mut().rust_mut().browse.attach(handle),
            Err(error) => {
                self.as_mut().set_drive_folders_error(QString::from(&error));
                self.as_mut().set_drive_folders_loading(false);
            }
        }
    }

    pub fn cancel_drive_folders(mut self: Pin<&mut Self>) {
        self.as_mut().rust_mut().browse.cancel();
        self.as_mut().set_drive_folders_loading(false);
    }

    pub fn refresh_logs(mut self: Pin<&mut Self>) {
        if self.logs_loading {
            return;
        }
        let generation = self.as_mut().rust_mut().logs.begin();
        self.as_mut().set_logs_loading(true);
        self.as_mut().set_logs_error(QString::default());
        let qt_thread = self.qt_thread();
        match dbus_client::spawn(async move {
            let result = crate::logs::read().await;
            if let Err(error) = qt_thread.queue(move |mut object| {
                if !object.as_mut().rust_mut().logs.finish(generation) {
                    return;
                }
                object.as_mut().set_logs_loading(false);
                match result {
                    Ok(text) => object.as_mut().set_logs_text(QString::from(text)),
                    Err(error) => {
                        tracing::warn!(%error, "daemon log read failed");
                        object
                            .as_mut()
                            .set_logs_error(QString::from(error.to_string()));
                    }
                }
            }) {
                tracing::debug!("could not deliver daemon logs to Qt: {error:?}");
            }
        }) {
            Ok(handle) => self.as_mut().rust_mut().logs.attach(handle),
            Err(error) => {
                self.as_mut().set_logs_loading(false);
                self.as_mut().set_logs_error(QString::from(error));
            }
        }
    }

    pub fn cancel_logs(mut self: Pin<&mut Self>) {
        self.as_mut().rust_mut().logs.cancel();
        self.as_mut().set_logs_loading(false);
    }

    pub fn create_local_folder(
        mut self: Pin<&mut Self>,
        parent_path: &QString,
        name: &QString,
    ) -> bool {
        let parent_path = parent_path.to_string();
        let name = name.to_string();

        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
        {
            self.as_mut().set_status_message(QString::from(
                "folder name must be non-empty and cannot be '.'/'..' or contain path separators",
            ));
            return false;
        }

        let full_path = std::path::Path::new(&parent_path).join(&name);
        match std::fs::create_dir(&full_path) {
            Ok(()) => true,
            Err(err) => {
                self.as_mut().set_status_message(QString::from(&format!(
                    "could not create {}: {err}",
                    full_path.display()
                )));
                false
            }
        }
    }

    pub fn pick_local_folder_native(mut self: Pin<&mut Self>, start_path: &QString) {
        let generation = self.as_mut().rust_mut().local_picker.begin();
        self.as_mut().set_local_picker_loading(true);
        let start_path = start_path.to_string();
        let qt_thread = self.qt_thread();
        match dbus_client::spawn(async move {
            let result = crate::local_picker::pick(&start_path).await;
            if let Err(error) = qt_thread.queue(move |mut object| {
                if !object.as_mut().rust_mut().local_picker.finish(generation) {
                    return;
                }
                object.as_mut().set_local_picker_loading(false);
                match result {
                    Ok(crate::local_picker::Selection::Path(path)) => {
                        object.as_mut().local_folder_picked(QString::from(path))
                    }
                    Ok(crate::local_picker::Selection::Unavailable) => {
                        tracing::debug!("native picker unavailable; using built-in folder browser");
                        object.as_mut().local_picker_unavailable();
                    }
                    Ok(crate::local_picker::Selection::Cancelled) => {}
                    Err(error) => {
                        tracing::warn!(%error, "local folder selection failed");
                        object
                            .as_mut()
                            .set_status_message(QString::from(error.to_string()));
                    }
                }
            }) {
                tracing::debug!("could not deliver local folder selection to Qt: {error:?}");
            }
        }) {
            Ok(handle) => self.as_mut().rust_mut().local_picker.attach(handle),
            Err(error) => {
                self.as_mut().set_local_picker_loading(false);
                self.as_mut().set_status_message(QString::from(error));
            }
        }
    }

    pub fn cancel_local_folder_picker(mut self: Pin<&mut Self>) {
        self.as_mut().rust_mut().local_picker.cancel();
        self.as_mut().set_local_picker_loading(false);
    }
}
