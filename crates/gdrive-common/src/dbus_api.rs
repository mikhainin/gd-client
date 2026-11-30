//! D-Bus interface contract shared between `gdrived` (which implements it as
//! a `zbus` service) and `gdrive-ui` (which consumes it as a `zbus` client
//! proxy). Keeping the bus name, object path and method signatures in one
//! place ensures both sides stay in sync.

/// Well-known session bus name `gdrived` registers.
pub const BUS_NAME: &str = "org.gclient.GDrive1";

/// Object path `gdrived` serves the [`GDrive1`] interface at.
pub const OBJECT_PATH: &str = "/org/gclient/GDrive1";

/// One row describing a configured sync folder, as returned by
/// [`GDrive1::list_sync_folders`]:
/// `(id, display_name, drive_folder_id, drive_folder_path, local_path, owner_user, owner_group, enabled, running)`.
/// An empty path means the non-root folder's display path is unknown.
pub type SyncFolderRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    bool,
    bool,
);

/// One row describing a Google Drive folder, as returned by
/// [`GDrive1::list_drive_folders`]: `(id, name)`.
pub type DriveFolderRow = (String, String);

/// Runtime status, independent of whether a background worker is merely running.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, zbus::Type)]
pub struct FolderSyncStatus {
    pub folder_id: String,
    pub syncing: bool,
    pub errors: Vec<String>,
}

/// Revisions are monotonic within a daemon lifetime, not across bus owners.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, zbus::Type)]
pub struct SyncStatus {
    pub revision: u64,
    pub folders: Vec<FolderSyncStatus>,
}

/// The `org.gclient.GDrive1` D-Bus interface exposed by `gdrived`, letting
/// clients (e.g. `gdrive-ui`) list, add, remove and toggle sync folders
/// without touching the configuration file or sync engine directly.
#[zbus::proxy(
    interface = "org.gclient.GDrive1",
    default_service = "org.gclient.GDrive1",
    default_path = "/org/gclient/GDrive1"
)]
pub trait GDrive1 {
    /// Lists all configured sync folders and whether each is currently active.
    fn list_sync_folders(&self) -> zbus::Result<Vec<SyncFolderRow>>;

    /// Authoritative activity and outstanding failures, including initial sync.
    fn sync_status(&self) -> zbus::Result<SyncStatus>;

    /// Invalidates the cached snapshot; clients re-read `SyncStatus`.
    #[zbus(signal)]
    fn sync_status_changed(&self, revision: u64) -> zbus::Result<()>;

    /// Adds a new sync folder and, if `enabled` is true, starts synchronising
    /// it immediately. Returns the new folder's generated id.
    /// A blank display name uses `remote / local`, or just `remote` for matching
    /// folder names. Non-root names are looked up on Drive before saving.
    #[allow(clippy::too_many_arguments)]
    fn add_sync_folder(
        &self,
        display_name: &str,
        drive_folder_id: &str,
        drive_folder_path: &str,
        local_path: &str,
        owner_user: &str,
        owner_group: &str,
        enabled: bool,
    ) -> zbus::Result<String>;

    /// Removes a sync folder, stopping synchronisation for it first.
    fn remove_sync_folder(&self, id: &str) -> zbus::Result<()>;

    /// Enables or disables a sync folder, starting/stopping its background
    /// synchronisation task accordingly.
    fn set_folder_enabled(&self, id: &str, enabled: bool) -> zbus::Result<()>;

    /// Reports a loaded session not known to require reauthentication.
    /// Offline/timeout failures do not sign out a renewable session.
    fn is_authenticated(&self) -> zbus::Result<bool>;

    /// Starts the interactive Google OAuth sign-in flow: opens the consent
    /// URL in the user's default browser and returns immediately (it does
    /// *not* wait for the flow to finish, since that can take an arbitrary
    /// amount of time). Successful completion emits
    /// [`Self::authentication_changed`]; asynchronous failure emits
    /// [`Self::sign_in_failed`]. Once signed in, the currently enabled
    /// sync folders are started.
    fn sign_in(&self) -> zbus::Result<()>;

    /// Forgets the cached OAuth token and stops all running sync folders.
    fn sign_out(&self) -> zbus::Result<()>;

    /// Authentication changed after sign-in, sign-out, or credential rejection.
    /// Fetch [`Self::is_authenticated`] for initial state and after reconnecting.
    #[zbus(signal)]
    fn authentication_changed(&self, authenticated: bool) -> zbus::Result<()>;

    /// A current asynchronous sign-in failed; the message contains no credentials.
    #[zbus(signal)]
    fn sign_in_failed(&self, message: &str) -> zbus::Result<()>;

    /// Lists the direct sub-folders of a Google Drive folder, for the
    /// "browse Drive folder" picker in the UI. Pass an empty string (or
    /// `"root"`) for the top level of "My Drive".
    fn list_drive_folders(&self, parent_id: &str) -> zbus::Result<Vec<DriveFolderRow>>;
}
