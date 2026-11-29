//! Error type for the sync engine crate.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum SyncError {
    #[error(transparent)]
    Common(#[from] gdrive_common::CommonError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("local filesystem watcher error: {0}")]
    Notify(#[from] notify::Error),

    #[error("local watch descriptor budget reached; unwatched directories use periodic scans")]
    WatchLimit(#[source] tokio::sync::TryAcquireError),

    #[error("local filenames must be valid UTF-8; the path was not changed or normalized")]
    LocalPathEncoding(#[from] std::str::Utf8Error),

    #[error("local path is outside the sync folder")]
    LocalPathPrefix(#[from] std::path::StripPrefixError),

    #[error("SQLite state store error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("SQLite schema migration to version {version} failed: {source}")]
    SchemaMigration {
        version: i64,
        #[source]
        source: rusqlite::Error,
    },

    #[error(
        "unsupported SQLite schema version {found}; this app supports versions 0..={supported}"
    )]
    UnsupportedSchemaVersion { found: i64, supported: i64 },

    #[error("Drive API request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("Drive response body transfer failed")]
    HttpBody(#[source] reqwest::Error),

    #[error("invalid Drive JSON response")]
    Json(#[from] serde_json::Error),

    #[error("Drive API returned an error: {0}")]
    Api(String),

    #[error("not authenticated with Google Drive yet")]
    NotAuthenticated,

    #[error("Google Drive credentials cannot be renewed. Sign in again.")]
    ReauthenticationRequired,

    #[error("timed out while {operation}")]
    Timeout {
        operation: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("OAuth token transport failed; check the connection and retry")]
    OAuthTransport(#[source] crate::auth::ReqwestOAuthError),

    #[error(
        "OAuth authorization exchange failed; retry sign-in or check the client configuration"
    )]
    OAuthExchange(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("invalid OAuth redirect request")]
    OAuthRedirect(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("invalid OAuth token cache data")]
    OAuthCache(#[source] serde_json::Error),

    #[error("Google authorization was declined or failed")]
    OAuthDeclined,

    #[error("OAuth2 error: {0}")]
    OAuth(String),
}
