//! Append-only schema history. Entry N upgrades schema N to N + 1.
//! Never change, reorder, or remove a released migration.

use std::fs::{File, TryLockError};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{Connection, TransactionBehavior};

use crate::error::SyncError;

type Migration = fn(&Connection) -> rusqlite::Result<()>;

const MIGRATIONS: [Migration; 5] = [
    initial_folder_state,
    pending_local_changes,
    pending_revisions,
    remote_mime_type,
    file_state_version,
];
const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

pub(super) fn initialize(
    conn: &mut Connection,
    path: &Path,
    lock_timeout: Duration,
) -> Result<(), SyncError> {
    // SQLite cannot switch journal mode inside the migration transaction.
    let _startup_lock = startup_lock(path, lock_timeout)?;
    check_version(conn)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    migrate(conn)
}

fn startup_lock(path: &Path, wait: Duration) -> Result<File, SyncError> {
    let mut lock_path = std::fs::canonicalize(path)?.into_os_string();
    lock_path.push(".startup-lock");
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(error)) => return Err(error.into()),
            Err(source @ TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(SyncError::Timeout {
                        operation: "waiting for the SQLite startup lock",
                        source: Box::new(source),
                    });
                }
                std::thread::sleep(remaining.min(Duration::from_millis(25)));
            }
        }
    }
}

fn check_version(conn: &Connection) -> Result<i64, SyncError> {
    let version = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if !(0..=SCHEMA_VERSION).contains(&version) {
        return Err(SyncError::UnsupportedSchemaVersion {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    Ok(version)
}

fn migrate(conn: &mut Connection) -> Result<(), SyncError> {
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = check_version(&transaction)?;
    for (version, migration) in (1_i64..).zip(MIGRATIONS) {
        if version <= current {
            continue;
        }
        migration(&transaction)
            .and_then(|()| transaction.pragma_update(None, "user_version", version))
            .map_err(|source| SyncError::SchemaMigration { version, source })?;
    }
    transaction.commit()?;
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        [table, column],
        |row| row.get(0),
    )
}

fn initial_folder_state(conn: &Connection) -> rusqlite::Result<()> {
    if has_column(conn, "file_state", "sync_pair_id")? {
        conn.execute(
            "ALTER TABLE file_state RENAME COLUMN sync_pair_id TO sync_folder_id",
            [],
        )?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sync_folder_state (
            sync_folder_id TEXT PRIMARY KEY,
            changes_page_token TEXT
         );
         CREATE TABLE IF NOT EXISTS file_state (
            sync_folder_id TEXT NOT NULL,
            local_rel_path TEXT NOT NULL,
            drive_file_id TEXT,
            is_folder INTEGER NOT NULL DEFAULT 0,
            local_mtime_secs INTEGER,
            drive_modified_time TEXT,
            md5_checksum TEXT,
            PRIMARY KEY (sync_folder_id, local_rel_path)
         );
         CREATE INDEX IF NOT EXISTS idx_file_state_drive_id
            ON file_state (sync_folder_id, drive_file_id);",
    )?;
    let has_pair_state: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sync_pair_state')",
        [],
        |row| row.get(0),
    )?;
    if has_pair_state {
        conn.execute_batch(
            "INSERT INTO sync_folder_state (sync_folder_id, changes_page_token)
             SELECT sync_pair_id, changes_page_token FROM sync_pair_state WHERE true
             ON CONFLICT(sync_folder_id) DO UPDATE SET changes_page_token =
                COALESCE(sync_folder_state.changes_page_token, excluded.changes_page_token);
             DROP TABLE sync_pair_state;",
        )?;
    }
    Ok(())
}

fn pending_local_changes(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pending_local_changes (
            sync_folder_id TEXT NOT NULL,
            local_rel_path TEXT NOT NULL,
            upload_json TEXT,
            PRIMARY KEY (sync_folder_id, local_rel_path)
         );",
    )
}

fn pending_revisions(conn: &Connection) -> rusqlite::Result<()> {
    if !has_column(conn, "pending_local_changes", "revision")? {
        conn.execute(
            "ALTER TABLE pending_local_changes ADD COLUMN revision INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    Ok(())
}

fn remote_mime_type(conn: &Connection) -> rusqlite::Result<()> {
    if !has_column(conn, "file_state", "remote_mime_type")? {
        conn.execute(
            "ALTER TABLE file_state ADD COLUMN remote_mime_type TEXT",
            [],
        )?;
    }
    Ok(())
}

fn file_state_version(conn: &Connection) -> rusqlite::Result<()> {
    if !has_column(conn, "file_state", "state_version")? {
        conn.execute(
            "ALTER TABLE file_state ADD COLUMN state_version TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_db::{PendingUpload, StateDb};
    use rusqlite::params;
    use uuid::Uuid;

    fn versioned_database(path: &Path, version: i64, id: Uuid) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sync_folder_state (
                sync_folder_id TEXT PRIMARY KEY, changes_page_token TEXT
             );
             CREATE TABLE file_state (
                sync_folder_id TEXT NOT NULL, local_rel_path TEXT NOT NULL,
                drive_file_id TEXT, is_folder INTEGER NOT NULL DEFAULT 0,
                local_mtime_secs INTEGER, drive_modified_time TEXT, md5_checksum TEXT,
                PRIMARY KEY (sync_folder_id, local_rel_path)
             );
             CREATE INDEX idx_file_state_drive_id ON file_state (sync_folder_id, drive_file_id);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_folder_state VALUES (?1, 'saved-token')",
            [id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_state VALUES (?1, 'notes.txt', 'saved-id', 0, 1700000000,
                '2024-01-01T00:00:00Z', 'saved-checksum')",
            [id.to_string()],
        )
        .unwrap();
        if version >= 2 {
            conn.execute_batch(
                "CREATE TABLE pending_local_changes (
                    sync_folder_id TEXT NOT NULL, local_rel_path TEXT NOT NULL,
                    upload_json TEXT, PRIMARY KEY (sync_folder_id, local_rel_path)
                 );",
            )
            .unwrap();
            let upload = PendingUpload {
                file_id: "staged-id".into(),
                previous_drive_id: Some("saved-id".into()),
                is_folder: false,
                uploaded: None,
            };
            conn.execute(
                "INSERT INTO pending_local_changes VALUES (?1, 'notes.txt', ?2)",
                params![id.to_string(), serde_json::to_string(&upload).unwrap()],
            )
            .unwrap();
        }
        if version >= 3 {
            conn.execute_batch(
                "ALTER TABLE pending_local_changes ADD COLUMN revision INTEGER NOT NULL DEFAULT 1;
                 UPDATE pending_local_changes SET revision = 7;",
            )
            .unwrap();
        }
        if version >= 4 {
            conn.execute_batch(
                "ALTER TABLE file_state ADD COLUMN remote_mime_type TEXT;
                 UPDATE file_state SET remote_mime_type = 'text/plain';",
            )
            .unwrap();
        }
        if version >= 5 {
            conn.execute_batch(
                "ALTER TABLE file_state ADD COLUMN state_version TEXT NOT NULL DEFAULT '';
                 UPDATE file_state SET state_version = 'saved-version';",
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", version).unwrap();
        conn
    }

    #[test]
    fn every_supported_version_preserves_sync_state_when_upgraded() {
        let root = std::env::temp_dir().join(format!("gdrive-schema-history-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        for version in 0..=SCHEMA_VERSION {
            let path = root.join(format!("{version}.sqlite"));
            let id = Uuid::new_v4();
            let fixture_version = if version == 0 {
                SCHEMA_VERSION
            } else {
                version
            };
            let conn = versioned_database(&path, fixture_version, id);
            conn.pragma_update(None, "user_version", version).unwrap();
            drop(conn);

            let db = StateDb::open(&path).unwrap();
            assert_eq!(
                check_version(&db.conn.lock().unwrap()).unwrap(),
                SCHEMA_VERSION
            );
            assert_eq!(
                db.get_page_token(id).unwrap().as_deref(),
                Some("saved-token")
            );
            let entries = db.file_states(id).unwrap();
            assert_eq!(entries.len(), 1);
            let entry = &entries[0];
            assert_eq!(entry.drive_file_id.as_deref(), Some("saved-id"));
            assert_eq!(entry.local_mtime_secs, Some(1700000000));
            assert_eq!(
                entry.drive_modified_time.as_deref(),
                Some("2024-01-01T00:00:00Z")
            );
            assert_eq!(entry.md5_checksum.as_deref(), Some("saved-checksum"));
            assert_eq!(
                entry.remote_mime_type.as_deref(),
                if fixture_version >= 4 {
                    Some("text/plain")
                } else {
                    None
                }
            );
            assert_eq!(
                db.file_state_version(id, "notes.txt").unwrap().as_deref(),
                Some(if fixture_version >= 5 {
                    "saved-version"
                } else {
                    ""
                })
            );
            if fixture_version >= 2 {
                let upload = db.pending_upload(id, "notes.txt").unwrap().unwrap();
                assert_eq!(upload.file_id, "staged-id");
                assert_eq!(upload.previous_drive_id.as_deref(), Some("saved-id"));
                let revision = db.pending_local_revision(id, "notes.txt").unwrap().unwrap();
                assert_eq!(revision, if fixture_version >= 3 { 7 } else { 1 });
                db.complete_local_revision(id, "notes.txt", revision)
                    .unwrap();
            }
            db.queue_local_change(id, "notes.txt").unwrap();
            db.upsert_file_state(entry).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn new_database_is_versioned_and_current_schema_is_not_replayed() {
        let root = std::env::temp_dir().join(format!("gdrive-schema-reopen-{}", Uuid::new_v4()));
        let path = root.join("state.sqlite");
        let db = StateDb::open(&path).unwrap();
        let id = Uuid::new_v4();
        db.set_page_token(id, "retained-token").unwrap();
        let schema_version: i64 = db
            .conn
            .lock()
            .unwrap()
            .pragma_query_value(None, "schema_version", |row| row.get(0))
            .unwrap();
        assert_eq!(
            check_version(&db.conn.lock().unwrap()).unwrap(),
            SCHEMA_VERSION
        );
        drop(db);

        let db = StateDb::open(&path).unwrap();
        let reopened_schema_version: i64 = db
            .conn
            .lock()
            .unwrap()
            .pragma_query_value(None, "schema_version", |row| row.get(0))
            .unwrap();
        assert_eq!(schema_version, reopened_schema_version);
        assert_eq!(
            db.get_page_token(id).unwrap().as_deref(),
            Some("retained-token")
        );
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_upgrade_rolls_back_all_schema_steps_and_version_then_retries() {
        let root = std::env::temp_dir().join(format!("gdrive-schema-rollback-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("state.sqlite");
        let id = Uuid::new_v4();
        let conn = versioned_database(&path, 2, id);
        conn.execute_batch(
            "ALTER TABLE file_state RENAME TO saved_file_state;
             CREATE VIEW file_state AS SELECT * FROM saved_file_state;",
        )
        .unwrap();
        drop(conn);

        let error = StateDb::open(&path).err().unwrap();
        assert!(matches!(
            error,
            SyncError::SchemaMigration { version: 4, .. }
        ));
        assert!(std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<rusqlite::Error>()
            .is_some());
        let conn = Connection::open(&path).unwrap();
        assert_eq!(check_version(&conn).unwrap(), 2);
        assert!(!has_column(&conn, "pending_local_changes", "revision").unwrap());
        conn.execute_batch(
            "DROP VIEW file_state;
             ALTER TABLE saved_file_state RENAME TO file_state;",
        )
        .unwrap();
        drop(conn);

        let db = StateDb::open(&path).unwrap();
        assert_eq!(
            check_version(&db.conn.lock().unwrap()).unwrap(),
            SCHEMA_VERSION
        );
        assert_eq!(
            db.pending_upload(id, "notes.txt").unwrap().unwrap().file_id,
            "staged-id"
        );
        assert_eq!(db.pending_local_revision(id, "notes.txt").unwrap(), Some(1));
        assert_eq!(db.file_states(id).unwrap().len(), 1);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unsupported_versions_are_rejected_before_modifying_the_database() {
        let root =
            std::env::temp_dir().join(format!("gdrive-schema-unsupported-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        for version in [-1, SCHEMA_VERSION + 1] {
            let path = root.join(format!("{version}.sqlite"));
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE future_state (value TEXT); INSERT INTO future_state VALUES ('retained');").unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
            drop(conn);

            let error = StateDb::open(&path).err().unwrap();
            assert!(
                matches!(error, SyncError::UnsupportedSchemaVersion { found, supported: SCHEMA_VERSION } if found == version)
            );
            let conn = Connection::open(&path).unwrap();
            let stored_version: i64 = conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            let journal_mode: String = conn
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .unwrap();
            assert_eq!(stored_version, version);
            assert_eq!(journal_mode, "delete");
            let retained: String = conn
                .query_row("SELECT value FROM future_state", [], |row| row.get(0))
                .unwrap();
            assert_eq!(retained, "retained");
            let table_count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(table_count, 1);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_upgrade_is_revalidated_before_changing_journal_mode() {
        let root = std::env::temp_dir().join(format!("gdrive-startup-race-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("state.sqlite");
        let mut older = versioned_database(&path, 5, Uuid::new_v4());
        assert_eq!(check_version(&older).unwrap(), SCHEMA_VERSION);
        let newer = Connection::open(&path).unwrap();
        let newer_lock = startup_lock(&path, Duration::ZERO).unwrap();

        let error = initialize(&mut older, &path, Duration::ZERO).unwrap_err();
        assert!(matches!(error, SyncError::Timeout { .. }));
        assert!(matches!(
            std::error::Error::source(&error)
                .unwrap()
                .downcast_ref::<TryLockError>(),
            Some(TryLockError::WouldBlock)
        ));
        let journal_mode: String = newer
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode, "delete");

        newer
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(newer_lock);
        let error = initialize(&mut older, &path, Duration::ZERO).unwrap_err();
        assert!(matches!(
            error,
            SyncError::UnsupportedSchemaVersion { found, .. } if found == SCHEMA_VERSION + 1
        ));
        let journal_mode: String = newer
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode, "delete");
        let stored_version: i64 = newer
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(stored_version, SCHEMA_VERSION + 1);
        drop(startup_lock(&path, Duration::ZERO).unwrap());
        drop(older);
        drop(newer);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_lock_is_shared_by_symlink_aliases_and_released_on_success() {
        let root = std::env::temp_dir().join(format!("gdrive-startup-alias-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("state.sqlite");
        let alias = root.join("alias.sqlite");
        let mut conn = versioned_database(&path, 5, Uuid::new_v4());
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        let lock = startup_lock(&path, Duration::ZERO).unwrap();
        assert!(matches!(
            initialize(&mut conn, &alias, Duration::ZERO),
            Err(SyncError::Timeout { .. })
        ));
        drop(lock);
        initialize(&mut conn, &alias, Duration::ZERO).unwrap();
        drop(startup_lock(&path, Duration::ZERO).unwrap());
        drop(conn);
        std::fs::remove_dir_all(root).unwrap();
    }
}
