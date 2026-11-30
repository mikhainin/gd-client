//! Application configuration: the set of synchronised folders and
//! global settings, persisted as TOML under the user's config directory.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::CommonError;
use crate::paths;

/// A single "what to sync" entry configured by the user through the UI.
///
/// Maps one Google Drive folder to one local directory, and records which
/// local user/group should own the synchronised files on disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncFolder {
    /// Stable identifier, generated once when the folder is added. Used to
    /// key persistent sync-state (see `gdrive-sync`'s SQLite store) so that
    /// renaming a folder doesn't lose sync history.
    pub id: Uuid,

    /// Human-readable name shown in the UI. AddSyncFolder generates blank names
    /// from the remote and local folder names.
    pub display_name: String,

    /// The Google Drive folder id (the `id` field from the Drive API), or
    /// `None` for "My Drive" root.
    pub drive_folder_id: Option<String>,

    /// Display-only path captured when selected, not updated after Drive moves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_folder_path: Option<String>,

    /// Local destination directory that this Drive folder is mirrored into.
    pub local_path: PathBuf,

    /// The local system user that should own synchronised files.
    /// Defaults to the current user running the service.
    pub owner_user: String,

    /// The local system group that should own synchronised files.
    /// Defaults to the current user's primary group.
    pub owner_group: String,

    /// Whether this folder is currently active (synced) or paused.
    pub enabled: bool,
}

impl SyncFolder {
    pub fn new(
        display_name: impl Into<String>,
        local_path: PathBuf,
        owner_user: impl Into<String>,
        owner_group: impl Into<String>,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            display_name: display_name.into(),
            drive_folder_id: None,
            drive_folder_path: None,
            local_path,
            owner_user: owner_user.into(),
            owner_group: owner_group.into(),
            enabled: true,
        }
    }
}

/// Top-level application configuration, persisted at
/// `$XDG_CONFIG_HOME/gdrive-client/config.toml` (see [`paths::config_file`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfig {
    /// All configured local<->Drive folder synchronisations.
    #[serde(default)]
    pub sync_folders: Vec<SyncFolder>,

    /// Polling interval (seconds) used to check Drive for remote changes.
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,
}

fn default_poll_interval_secs() -> u64 {
    60
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            sync_folders: Vec::new(),
            poll_interval_secs: default_poll_interval_secs(),
        }
    }
}

impl AppConfig {
    /// Validate enabled roots without creating directories or changing configuration.
    pub fn validate_local_roots(&self) -> Result<(), CommonError> {
        match crate::local_roots::errors(&self.sync_folders)
            .into_iter()
            .next()
        {
            Some((_, error)) => Err(error),
            None => Ok(()),
        }
    }

    /// Loads the configuration from the default location, returning a
    /// default (empty) configuration if the file does not exist yet.
    pub fn load() -> Result<Self, CommonError> {
        let path = paths::config_file()?;
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self, CommonError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default())
            }
            Err(error) => return Err(error.into()),
        };
        let config = toml::from_str(&text)?;
        Ok(config)
    }

    /// Persists the configuration to the default location, creating parent
    /// directories as needed.
    pub fn save(&self) -> Result<(), CommonError> {
        let path = paths::config_file()?;
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), CommonError> {
        let text = toml::to_string_pretty(self)?;
        atomic_save(path, |file| file.write_all(text.as_bytes()))
    }
}

fn atomic_save(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<(), CommonError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".gdrive-config-{}.tmp", Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        write(&mut file)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok::<(), std::io::Error>(())
    })();
    if result.is_err() {
        if let Err(error) = std::fs::remove_file(&temporary) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "could not remove incomplete configuration save");
            }
        }
    }
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_toml() {
        let mut cfg = AppConfig::default();
        cfg.sync_folders.push(SyncFolder::new(
            "My Photos",
            PathBuf::from("/home/user/GoogleDrive/Photos"),
            "user",
            "user",
        ));
        cfg.sync_folders[0].drive_folder_id = Some("photos-id".into());
        cfg.sync_folders[0].drive_folder_path = Some("My Drive/Photos".into());

        let dir = std::env::temp_dir().join(format!("gdrive-client-test-{}", Uuid::new_v4()));
        let path = dir.join("config.toml");
        cfg.save_to(&path).unwrap();
        let loaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(cfg, loaded);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn legacy_folder_without_path_keeps_its_drive_id() {
        let config: AppConfig = toml::from_str(
            r#"
            [[sync_folders]]
            id = "00000000-0000-0000-0000-000000000001"
            display_name = "Photos"
            drive_folder_id = "photos-id"
            local_path = "/fixture/photos"
            owner_user = ""
            owner_group = ""
            enabled = false
            "#,
        )
        .unwrap();
        assert_eq!(
            config.sync_folders[0].drive_folder_id.as_deref(),
            Some("photos-id")
        );
        assert_eq!(config.sync_folders[0].drive_folder_path, None);
    }

    #[test]
    fn missing_file_yields_default() {
        let loaded =
            AppConfig::load_from(Path::new("/nonexistent/gdrive-client/config.toml")).unwrap();
        assert_eq!(loaded, AppConfig::default());
        assert_eq!(loaded, toml::from_str::<AppConfig>("").unwrap());
    }

    #[test]
    fn failed_partial_write_preserves_previous_configuration_and_source() {
        let dir = std::env::temp_dir().join(format!("gdrive-config-test-{}", Uuid::new_v4()));
        let path = dir.join("config.toml");
        let original = AppConfig::default();
        original.save_to(&path).unwrap();
        let error = atomic_save(&path, |file| {
            file.write_all(b"poll_interval_secs = ")?;
            Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
        })
        .unwrap_err();
        assert!(matches!(error, CommonError::Io(ref source)
            if source.kind() == std::io::ErrorKind::StorageFull));
        assert!(std::error::Error::source(&error).is_some());
        assert_eq!(AppConfig::load_from(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_publication_cleans_temporary_file_without_touching_destination() {
        let dir = std::env::temp_dir().join(format!("gdrive-config-test-{}", Uuid::new_v4()));
        let path = dir.join("config.toml");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("sentinel"), b"keep").unwrap();
        assert!(AppConfig::default().save_to(&path).is_err());
        assert_eq!(std::fs::read(path.join("sentinel")).unwrap(), b"keep");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert!(AppConfig::load_from(&path).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
