//! Minimal Google Drive REST v3 client built directly on `reqwest`.
//!
//! We talk to the REST API directly (rather than depending on a generated
//! `google-drive3`-style SDK) to keep the dependency tree small and
//! predictable. Only the subset of endpoints needed for folder sync is
//! implemented.

use std::{
    path::{Path, PathBuf},
    sync::RwLock,
    time::Duration,
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::auth::{self, OAuthConfig, StoredToken};
use crate::error::SyncError;

const API_BASE: &str = "https://www.googleapis.com/drive/v3";
const UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
// Transfers share this client, so the total request/body budget must allow
// substantially more time than the interactive folder picker.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const FOLDER_LIST_TIMEOUT: Duration = Duration::from_secs(25);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(20);
const AUTHENTICATION_INTERVAL: Duration = Duration::from_secs(30);
const METADATA_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Clone)]
struct TokenState {
    token: StoredToken,
    path: Option<PathBuf>,
    generation: u64,
    reauthentication_required: bool,
}

impl TokenState {
    fn new(access_token: String) -> Self {
        Self {
            token: StoredToken {
                access_token,
                refresh_token: None,
                expires_at: None,
            },
            path: None,
            generation: 0,
            reauthentication_required: false,
        }
    }

    fn replace(&mut self, token: StoredToken, path: Option<PathBuf>) {
        self.generation = self.generation.wrapping_add(1);
        self.token = token;
        self.path = path;
        self.reauthentication_required = false;
    }

    fn authenticated(&self) -> bool {
        !self.token.access_token.is_empty() && !self.reauthentication_required
    }
}

pub struct DriveClient {
    http: reqwest::Client,
    oauth_http: reqwest::Client,
    tokens: RwLock<TokenState>,
    authentication: tokio::sync::watch::Sender<bool>,
    refresh: tokio::sync::Mutex<()>,
    oauth_config: Option<OAuthConfig>,
    token_endpoint: String,
    api_base: String,
    upload_base: String,
    folder_list_timeout: Duration,
    metadata_timeout: Duration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveFile {
    pub id: String,
    pub name: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    #[serde(default)]
    pub parents: Vec<String>,
    #[serde(rename = "modifiedTime", default)]
    pub modified_time: Option<String>,
    #[serde(default)]
    pub trashed: bool,
    #[serde(rename = "md5Checksum", default)]
    pub md5_checksum: Option<String>,
    #[serde(default)]
    pub size: Option<String>,
}

pub const FOLDER_MIME_TYPE: &str = "application/vnd.google-apps.folder";

#[derive(Debug, Deserialize)]
struct FileListResponse<T> {
    files: Vec<T>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FolderEntry {
    id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct StartPageTokenResponse {
    #[serde(rename = "startPageToken")]
    start_page_token: String,
}

#[derive(Debug, Deserialize)]
struct ChangeListResponse {
    changes: Vec<Change>,
    #[serde(rename = "newStartPageToken")]
    new_start_page_token: Option<String>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Change {
    #[serde(rename = "fileId")]
    pub file_id: String,
    pub removed: bool,
    pub file: Option<DriveFile>,
}

impl DriveClient {
    pub fn new(access_token: impl Into<String>) -> Self {
        let tokens = TokenState::new(access_token.into());
        let (authentication, _) = tokio::sync::watch::channel(tokens.authenticated());
        let client = Self {
            http: http_client(CONNECT_TIMEOUT, REQUEST_TIMEOUT),
            oauth_http: auth::refresh_http_client().expect("failed to construct OAuth HTTP client"),
            tokens: RwLock::new(tokens),
            authentication,
            refresh: tokio::sync::Mutex::new(()),
            oauth_config: OAuthConfig::from_env(),
            token_endpoint: auth::GOOGLE_TOKEN_URL.into(),
            api_base: API_BASE.to_owned(),
            upload_base: UPLOAD_BASE.to_owned(),
            folder_list_timeout: FOLDER_LIST_TIMEOUT,
            metadata_timeout: METADATA_TIMEOUT,
        };
        #[cfg(feature = "test-support")]
        let client = client.with_smoke_origin();
        client
    }

    #[cfg(feature = "test-support")]
    fn with_smoke_origin(mut self) -> Self {
        if let Ok(origin) = std::env::var("GDRIVE_TEST_DRIVE_ORIGIN") {
            let origin = smoke_origin(&origin).expect("invalid smoke Drive origin");
            // Do not follow redirects, use ambient proxies, or refresh against
            // Google when the disposable integration-test endpoint is active.
            self.http = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(2))
                .timeout(Duration::from_secs(5))
                .build()
                .expect("smoke HTTP client");
            self.oauth_http = self.http.clone();
            self.oauth_config = None;
            self.token_endpoint = format!("{origin}/token");
            self.api_base = format!("{origin}/drive/v3");
            self.upload_base = format!("{origin}/upload/drive/v3");
        }
        self
    }

    /// Replaces a bare access token and discards refresh metadata. An empty
    /// token invalidates refreshes in flight; OAuth sessions use save/restore.
    pub fn set_access_token(&self, access_token: impl Into<String>) {
        let token = TokenState::new(access_token.into()).token;
        let mut state = self.tokens.write().unwrap();
        state.replace(token, None);
        self.publish_authentication(&state);
    }

    /// Restores refresh metadata from the existing cache without rewriting it.
    pub fn restore_token(&self, token: StoredToken, path: PathBuf) {
        let mut state = self.tokens.write().unwrap();
        state.replace(token, Some(path));
        self.publish_authentication(&state);
    }

    /// Persists and replaces a session atomically with respect to token refresh.
    pub fn save_token(&self, token: StoredToken, path: &Path) -> Result<(), SyncError> {
        let mut state = self.tokens.write().unwrap();
        auth::save_token(path, &token)?;
        state.replace(token, Some(path.to_owned()));
        self.publish_authentication(&state);
        Ok(())
    }

    pub fn is_authenticated(&self) -> bool {
        self.tokens.read().unwrap().authenticated()
    }

    pub fn subscribe_authentication(&self) -> tokio::sync::watch::Receiver<bool> {
        self.authentication.subscribe()
    }

    /// Renews the loaded session even when no sync folders or UI are active.
    /// Transient failures retain the cache and retry without an offline limit.
    pub async fn maintain_authentication(&self) {
        self.maintain_authentication_with_interval(AUTHENTICATION_INTERVAL)
            .await;
    }

    async fn maintain_authentication_with_interval(&self, interval: Duration) {
        let mut changes = self.subscribe_authentication();
        loop {
            let snapshot = self.tokens.read().unwrap().clone();
            if snapshot.authenticated() {
                let unknown_expiry = snapshot.token.expires_at.is_none()
                    && snapshot
                        .token
                        .refresh_token
                        .as_ref()
                        .is_some_and(|token| !token.is_empty());
                let result = self.access_token(unknown_expiry.then_some(&snapshot)).await;
                match result {
                    Ok(_) => {}
                    Err(SyncError::NotAuthenticated) => {
                        tracing::debug!("session changed during background OAuth renewal");
                    }
                    Err(error) => tracing::warn!(%error, "background OAuth renewal failed"),
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(interval) => {}
                result = changes.changed() => {
                    if result.is_err() {
                        return;
                    }
                }
            }
        }
    }

    fn publish_authentication(&self, state: &TokenState) {
        self.authentication.send_if_modified(|authenticated| {
            let next = state.authenticated();
            if *authenticated == next {
                return false;
            }
            *authenticated = next;
            true
        });
    }

    fn reject_token(&self, rejected: &TokenState) {
        let mut state = self.tokens.write().unwrap();
        // A response from an old request cannot invalidate a newer session/token.
        if state.generation == rejected.generation
            && state.token.access_token == rejected.token.access_token
        {
            state.reauthentication_required = true;
            self.publish_authentication(&state);
        }
    }

    async fn access_token(&self, rejected: Option<&TokenState>) -> Result<TokenState, SyncError> {
        tokio::time::timeout(REFRESH_TIMEOUT, self.refresh_if_needed(rejected))
            .await
            .map_err(|source| SyncError::Timeout {
                operation: "refreshing Google Drive credentials",
                source: Box::new(source),
            })?
    }

    async fn refresh_if_needed(
        &self,
        rejected: Option<&TokenState>,
    ) -> Result<TokenState, SyncError> {
        let needs_refresh = |state: &TokenState| -> Result<bool, SyncError> {
            if state.token.access_token.is_empty()
                || rejected.is_some_and(|old| old.generation != state.generation)
            {
                return Err(SyncError::NotAuthenticated);
            }
            if state.reauthentication_required {
                return Err(SyncError::ReauthenticationRequired);
            }
            Ok(state.token.needs_refresh()
                || rejected.is_some_and(|old| old.token.access_token == state.token.access_token))
        };
        let snapshot = self.tokens.read().unwrap().clone();
        if !needs_refresh(&snapshot)? {
            return Ok(snapshot);
        }
        let _refresh = self.refresh.lock().await;
        let snapshot = self.tokens.read().unwrap().clone();
        if !needs_refresh(&snapshot)? {
            return Ok(snapshot);
        }
        if snapshot
            .token
            .refresh_token
            .as_ref()
            .is_none_or(|token| token.is_empty())
        {
            self.reject_token(&snapshot);
            return Err(SyncError::ReauthenticationRequired);
        }
        let config = self.oauth_config.as_ref().ok_or_else(|| SyncError::OAuth(
            "OAuth client credentials are not configured; configure the daemon's OAuth client and retry".into()
        ))?;
        let path = snapshot.path.as_ref().ok_or_else(|| {
            SyncError::OAuth(
                "OAuth token cache path is unavailable; sign out and sign in again".into(),
            )
        })?;
        tracing::debug!("refreshing Google Drive access token");
        let token = auth::refresh_access_token(
            config,
            &snapshot.token,
            &self.token_endpoint,
            self.oauth_http.clone(),
        )
        .await
        .inspect_err(|error| {
            if matches!(error, SyncError::ReauthenticationRequired) {
                self.reject_token(&snapshot);
            }
        })?;
        let mut state = self.tokens.write().unwrap();
        // Sign-out or a newer sign-in must win over a refresh already in flight.
        if state.generation != snapshot.generation {
            return Err(SyncError::NotAuthenticated);
        }
        auth::save_token(path, &token)?;
        state.token = token;
        state.reauthentication_required = false;
        self.publish_authentication(&state);
        tracing::debug!("refreshed and persisted Google Drive access token");
        Ok(state.clone())
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response, SyncError> {
        let token = self.access_token(None).await?;
        let retry = request.try_clone();
        let response = request
            .bearer_auth(&token.token.access_token)
            .send()
            .await?;
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        drop(response);
        let retry = retry.ok_or_else(|| {
            SyncError::OAuth("Drive request cannot be replayed after authentication failed".into())
        })?;
        let refreshed = self.access_token(Some(&token)).await?;
        let response = retry
            .bearer_auth(&refreshed.token.access_token)
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.reject_token(&refreshed);
            return Err(SyncError::ReauthenticationRequired);
        }
        Ok(response)
    }

    /// Lists the direct (non-trashed) children of a Drive folder.
    /// Pass `folder_id = "root"` for the top level of "My Drive".
    pub async fn list_children(&self, folder_id: &str) -> Result<Vec<DriveFile>, SyncError> {
        let query = format!(
            "'{}' in parents and trashed = false",
            query_literal(folder_id)
        );
        self.list_files(
            &query,
            "nextPageToken, files(id, name, mimeType, parents, modifiedTime, trashed, md5Checksum, size)",
        )
        .await
    }

    async fn list_files<T: DeserializeOwned>(
        &self,
        query: &str,
        fields: &str,
    ) -> Result<Vec<T>, SyncError> {
        let mut files = Vec::new();
        let mut page_token: Option<String> = None;
        let started = std::time::Instant::now();
        let mut page = 0;

        loop {
            page += 1;
            tracing::debug!(page, "requesting Drive listing page");
            let mut request = self.http.get(format!("{}/files", self.api_base)).query(&[
                ("q", query),
                ("fields", fields),
                ("pageSize", "1000"),
            ]);
            if let Some(token) = &page_token {
                request = request.query(&[("pageToken", token.as_str())]);
            }

            let response = self.send(request).await.inspect_err(|_| {
                tracing::warn!(
                    page,
                    elapsed_ms = started.elapsed().as_millis(),
                    "Drive listing failed"
                );
            })?;
            tracing::debug!(
                page,
                status = response.status().as_u16(),
                elapsed_ms = started.elapsed().as_millis(),
                "received Drive listing response"
            );
            let response = check_status(response).await?;
            let parsed: FileListResponse<T> = response_json(response).await?;
            files.extend(parsed.files);
            tracing::debug!(
                page,
                count = files.len(),
                has_next_page = parsed.next_page_token.is_some(),
                "decoded Drive listing page"
            );

            page_token = parsed.next_page_token;
            if page_token.is_none() {
                break;
            }
        }

        Ok(files)
    }

    /// Lists the direct (non-trashed) sub-folders of a Drive folder, for
    /// the "browse Drive folder" picker in the UI. Pass `folder_id = "root"`
    /// for the top level of "My Drive". Only id/name are fetched; the MIME
    /// type is known from the query and other metadata stays at its default.
    /// The deadline covers every page, including response bodies.
    pub async fn list_child_folders(&self, folder_id: &str) -> Result<Vec<DriveFile>, SyncError> {
        let query = format!(
            "'{}' in parents and trashed = false and mimeType = '{FOLDER_MIME_TYPE}'",
            query_literal(folder_id)
        );
        let folders: Vec<FolderEntry> = tokio::time::timeout(
            self.folder_list_timeout,
            self.list_files(&query, "nextPageToken, files(id, name)"),
        )
        .await
        .map_err(|source| SyncError::Timeout {
            operation: "listing Drive folders",
            source: Box::new(source),
        })??;
        Ok(folders
            .into_iter()
            .map(|f| DriveFile {
                id: f.id,
                name: f.name,
                mime_type: FOLDER_MIME_TYPE.to_owned(),
                parents: Vec::new(),
                modified_time: None,
                trashed: false,
                md5_checksum: None,
                size: None,
            })
            .collect())
    }

    /// Fetches a starting page token for the Changes API, to be persisted
    /// and used with [`Self::list_changes`] on subsequent polls.
    pub async fn get_start_page_token(&self) -> Result<String, SyncError> {
        let request = self
            .http
            .get(format!("{}/changes/startPageToken", self.api_base));
        let response = self.send(request).await?;
        let response = check_status(response).await?;
        let parsed: StartPageTokenResponse = response_json(response).await?;
        Ok(parsed.start_page_token)
    }

    /// Lists remote changes since `page_token`, returning the changes and
    /// the new page token to persist for the next poll.
    pub async fn list_changes(&self, page_token: &str) -> Result<(Vec<Change>, String), SyncError> {
        let mut changes = Vec::new();
        let mut token = page_token.to_string();
        let mut new_start_token = None;

        loop {
            let request = self.http.get(format!("{}/changes", self.api_base)).query(&[
                ("pageToken", token.as_str()),
                ("fields", "nextPageToken, newStartPageToken, changes(fileId, removed, file(id, name, mimeType, parents, modifiedTime, trashed, md5Checksum, size))"),
            ]);
            let response = self.send(request).await?;
            let response = check_status(response).await?;
            let parsed: ChangeListResponse = response_json(response).await?;
            changes.extend(parsed.changes);

            if let Some(next) = parsed.next_page_token {
                token = next;
            } else {
                new_start_token = parsed.new_start_page_token;
                break;
            }
        }

        let new_start_token = new_start_token.unwrap_or(token);
        Ok((changes, new_start_token))
    }

    /// Creates a folder on Drive under `parent_id` (or `"root"`).
    pub async fn create_folder(
        &self,
        file_id: &str,
        name: &str,
        parent_id: &str,
    ) -> Result<DriveFile, SyncError> {
        let body = serde_json::json!({
            "id": file_id,
            "name": name,
            "mimeType": FOLDER_MIME_TYPE,
            "parents": [parent_id],
        });
        let request = self
            .http
            .post(format!("{}/files", self.api_base))
            .timeout(METADATA_TIMEOUT)
            .query(&[(
                "fields",
                "id, name, mimeType, parents, modifiedTime, trashed",
            )])
            .json(&body);
        let response = self.send(request).await?;
        let response = check_status(response).await?;
        response_json(response).await
    }

    /// Downloads a file's raw content.
    pub async fn download_file(&self, file_id: &str) -> Result<bytes::Bytes, SyncError> {
        let request = self
            .http
            .get(format!("{}/files/{file_id}", self.api_base))
            .query(&[("alt", "media")]);
        let response = self.send(request).await?;
        let response = check_status(response).await?;
        response_bytes(response).await
    }

    /// Creates a file with a pre-generated ID using a
    /// simple (non-resumable) upload. Suitable for small-to-medium files;
    /// large files should use the resumable upload protocol instead (not
    /// yet implemented here).
    pub async fn upload_file(
        &self,
        file_id: &str,
        name: &str,
        parent_id: &str,
        content: Vec<u8>,
    ) -> Result<DriveFile, SyncError> {
        let metadata = serde_json::json!({
            "id": file_id,
            "name": name,
            "parents": [parent_id],
        });
        let boundary = "gdrive_client_boundary";
        let mut body = Vec::new();
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(metadata.to_string().as_bytes());
        body.extend_from_slice(
            format!("\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(&content);
        body.extend_from_slice(format!("\r\n--{boundary}--").as_bytes());

        let request = self
            .http
            .post(format!("{}/files", self.upload_base))
            .query(&[
                ("uploadType", "multipart"),
                (
                    "fields",
                    "id,name,mimeType,parents,modifiedTime,md5Checksum,size,trashed",
                ),
            ])
            .header(
                "Content-Type",
                format!("multipart/related; boundary={boundary}"),
            )
            .body(body);
        let response = self.send(request).await?;
        let response = check_status(response).await?;
        response_json(response).await
    }

    pub async fn generate_file_id(&self) -> Result<String, SyncError> {
        #[derive(Deserialize)]
        struct Ids {
            ids: Vec<String>,
        }
        let request = self
            .http
            .get(format!("{}/files/generateIds", self.api_base))
            .timeout(METADATA_TIMEOUT)
            .query(&[("count", "1"), ("space", "drive"), ("type", "files")]);
        let response = check_status(self.send(request).await?).await?;
        let ids: Ids = response_json(response).await?;
        ids.ids
            .into_iter()
            .next()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| SyncError::Api("Drive returned no generated file ID".into()))
    }

    /// Recovers a create whose response was lost. Only a confirmed 404 means absent.
    pub async fn get_file(&self, file_id: &str) -> Result<Option<DriveFile>, SyncError> {
        let request = self
            .http
            .get(format!("{}/files/{file_id}", self.api_base))
            .timeout(self.metadata_timeout)
            .query(&[(
                "fields",
                "id,name,mimeType,parents,modifiedTime,md5Checksum,size,trashed",
            )]);
        let response = self.send(request).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        response_json(check_status(response).await?).await.map(Some)
    }

    /// Moves/renames a native document without replacing its cloud content.
    pub async fn move_document(
        &self,
        file: &DriveFile,
        name: &str,
        parent: &str,
    ) -> Result<DriveFile, SyncError> {
        let mut request = self
            .http
            .patch(format!("{}/files/{}", self.api_base, file.id))
            .timeout(self.metadata_timeout)
            .query(&[(
                "fields",
                "id,name,mimeType,parents,modifiedTime,md5Checksum,size,trashed",
            )])
            .json(&serde_json::json!({ "name": name }));
        if !file.parents.iter().any(|id| id == parent) {
            request = request.query(&[("addParents", parent)]);
            if !file.parents.is_empty() {
                request = request.query(&[("removeParents", file.parents.join(","))]);
            }
        }
        response_json(check_status(self.send(request).await?).await?).await
    }

    /// Changes only the name; concurrent content edits remain on the same live ID.
    pub async fn rename_file(&self, file_id: &str, name: &str) -> Result<(), SyncError> {
        let request = self
            .http
            .patch(format!("{}/files/{file_id}", self.api_base))
            .timeout(self.metadata_timeout)
            .json(&serde_json::json!({ "name": name }));
        check_status(self.send(request).await?).await?;
        Ok(())
    }

    /// Moves a file/folder to Trash; retrying an already-trashed item is safe.
    pub async fn trash_file(&self, file_id: &str) -> Result<(), SyncError> {
        let request = self
            .http
            .patch(format!("{}/files/{file_id}", self.api_base))
            .timeout(METADATA_TIMEOUT)
            .json(&serde_json::json!({ "trashed": true }));
        let response = self.send(request).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        check_status(response).await?;
        Ok(())
    }
}

#[cfg(feature = "test-support")]
fn smoke_origin(value: &str) -> anyhow::Result<String> {
    use anyhow::Context;
    let url = reqwest::Url::parse(value).context("expected an HTTP loopback origin")?;
    let loopback = url
        .host_str()
        .and_then(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .ok()
        })
        .is_some_and(|ip| ip.is_loopback());
    if url.scheme() != "http"
        || !loopback
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        anyhow::bail!("expected http://<loopback IP>:<port> without credentials or path");
    }
    Ok(value.trim_end_matches('/').to_owned())
}

#[cfg(all(test, feature = "test-support"))]
#[test]
fn smoke_endpoint_rejects_non_loopback_and_non_origins() {
    assert_eq!(
        smoke_origin("http://127.0.0.1:12345/").unwrap(),
        "http://127.0.0.1:12345"
    );
    assert!(smoke_origin("http://[::1]:12345").is_ok());
    for invalid in [
        "https://127.0.0.1:12345",
        "http://localhost:12345",
        "http://192.0.2.1:12345",
        "http://0.0.0.0:12345",
        "http://127.0.0.1.example.invalid:12345",
        "http://127.0.0.1",
        "http://user@127.0.0.1:12345",
        "http://127.0.0.1:12345/drive",
        "http://127.0.0.1:12345?redirect=example.com",
        "http://127.0.0.1:12345#fragment",
    ] {
        assert!(smoke_origin(invalid).is_err(), "accepted {invalid}");
    }
}

fn http_client(connect_timeout: Duration, request_timeout: Duration) -> reqwest::Client {
    let builder = reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout);
    #[cfg(test)]
    let builder = builder.no_proxy();
    builder
        .build()
        .expect("failed to construct Drive HTTP client")
}

async fn response_bytes(response: reqwest::Response) -> Result<bytes::Bytes, SyncError> {
    response.bytes().await.map_err(response_body_error)
}

fn response_body_error(error: reqwest::Error) -> SyncError {
    if error.is_timeout() {
        SyncError::Http(error)
    } else {
        SyncError::HttpBody(error.without_url())
    }
}

async fn response_json<T: DeserializeOwned>(response: reqwest::Response) -> Result<T, SyncError> {
    let body = response_bytes(response).await?;
    Ok(serde_json::from_slice(&body)?)
}

fn query_literal(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

async fn check_status(response: reqwest::Response) -> Result<reqwest::Response, SyncError> {
    if response.status().is_success() {
        Ok(response)
    } else if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        Err(SyncError::ReauthenticationRequired)
    } else {
        let status = response.status();
        let text = response.text().await.map_err(response_body_error)?;
        Err(SyncError::Api(format!("HTTP {status}: {text}")))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        collections::HashMap,
        io::{Read, Write},
        net::TcpListener,
        sync::mpsc,
        thread,
        time::Instant,
    };

    pub(crate) struct Reply {
        status: u16,
        body: String,
        pub(crate) header_delay: Duration,
        body_delay: Duration,
        completed: Option<mpsc::Sender<()>>,
        truncate_at: Option<usize>,
    }

    impl Reply {
        pub(crate) fn json(body: impl Into<String>) -> Self {
            Self {
                status: 200,
                body: body.into(),
                header_delay: Duration::ZERO,
                body_delay: Duration::ZERO,
                completed: None,
                truncate_at: None,
            }
        }

        pub(crate) fn truncated(body: &'static str) -> Self {
            Self {
                truncate_at: Some(body.len() / 2),
                ..Self::json(body)
            }
        }

        pub(crate) fn error(status: u16) -> Self {
            Self {
                status,
                ..Self::json("{}")
            }
        }
    }

    pub(crate) struct Server {
        pub(crate) base: String,
        pub(crate) requests: mpsc::Receiver<String>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl Server {
        pub(crate) fn start(replies: Vec<Reply>) -> Self {
            let count = replies.len();
            let mut replies = replies.into_iter();
            Self::start_with_handler(count, move |_| replies.next().unwrap())
        }

        pub(crate) fn start_with_handler(
            request_count: usize,
            mut reply_for: impl FnMut(&str) -> Reply + Send + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (sender, requests) = mpsc::channel();
            let worker = thread::spawn(move || {
                for _ in 0..request_count {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    let mut stream = loop {
                        match listener.accept() {
                            Ok((stream, _)) => break stream,
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                if Instant::now() >= deadline {
                                    return;
                                }
                                thread::sleep(Duration::from_millis(1));
                            }
                            Err(e) => panic!("accept failed: {e}"),
                        }
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut request = Vec::new();
                    let mut byte = [0];
                    while !request.ends_with(b"\r\n\r\n") {
                        if stream.read_exact(&mut byte).is_err() {
                            return;
                        }
                        request.push(byte[0]);
                    }
                    let length = String::from_utf8_lossy(&request)
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    if stream.read_exact(&mut body).is_err() {
                        return;
                    }
                    request.extend(body);
                    let request = String::from_utf8(request).unwrap();
                    let reply = reply_for(&request);
                    sender.send(request).unwrap();
                    thread::sleep(reply.header_delay);
                    let headers = format!(
                        "HTTP/1.1 {} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        reply.status,
                        reply.body.len()
                    );
                    if stream.write_all(headers.as_bytes()).is_err() {
                        continue;
                    }
                    thread::sleep(reply.body_delay);
                    let body = reply.body.as_bytes();
                    let _ = stream.write_all(&body[..reply.truncate_at.unwrap_or(body.len())]);
                    if let Some(completed) = reply.completed {
                        completed.send(()).unwrap();
                    }
                }
            });
            Self {
                base,
                requests,
                worker: Some(worker),
            }
        }

        pub(crate) fn client(
            &self,
            request_timeout: Duration,
            folder_timeout: Duration,
        ) -> DriveClient {
            DriveClient {
                http: http_client(Duration::from_secs(1), request_timeout),
                oauth_http: auth::refresh_http_client().unwrap(),
                tokens: RwLock::new(TokenState::new("test-token".into())),
                authentication: tokio::sync::watch::channel(true).0,
                refresh: tokio::sync::Mutex::new(()),
                oauth_config: Some(OAuthConfig {
                    client_id: "fixture-client".into(),
                    client_secret: "fixture-client-secret".into(),
                }),
                token_endpoint: format!("{}/token", self.base),
                api_base: self.base.clone(),
                upload_base: self.base.clone(),
                folder_list_timeout: folder_timeout,
                metadata_timeout: request_timeout.min(METADATA_TIMEOUT),
            }
        }

        fn normal_client(&self) -> DriveClient {
            self.client(Duration::from_secs(2), Duration::from_secs(2))
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.worker.take().unwrap().join().unwrap();
        }
    }

    #[tokio::test]
    async fn moving_native_document_has_a_bounded_deadline_and_preserves_timeout_classification() {
        let mut reply = Reply::json("{}");
        reply.header_delay = Duration::from_millis(150);
        let server = Server::start(vec![reply]);
        let client = server.client(Duration::from_millis(35), Duration::from_secs(2));
        let file: DriveFile = serde_json::from_str(
            r#"{"id":"doc-id","name":"Notes","mimeType":"application/vnd.google-apps.document","parents":["old-parent"]}"#,
        ).unwrap();
        let error = client
            .move_document(&file, "Renamed", "new-parent")
            .await
            .unwrap_err();
        assert!(matches!(error, SyncError::Http(error) if error.is_timeout()));
        let request = server
            .requests
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert!(request.contains("addParents=new-parent"));
        assert!(request.contains("removeParents=old-parent"));
    }

    fn params(request: &str) -> HashMap<String, String> {
        let target = request.split_whitespace().nth(1).unwrap();
        let url = reqwest::Url::parse(&format!("http://localhost{target}")).unwrap();
        assert_eq!(url.path(), "/files");
        url.query_pairs().into_owned().collect()
    }

    const REFRESH_REPLY: &str =
        r#"{"access_token":"fresh-token","token_type":"Bearer","expires_in":3600}"#;

    struct Cache(PathBuf);

    impl Cache {
        fn new(client: &DriveClient, expires_at: Option<i64>) -> Self {
            let path = std::env::temp_dir()
                .join(format!("gdrive-token-test-{}.json", uuid::Uuid::new_v4()));
            client
                .save_token(
                    StoredToken {
                        access_token: "stale-token".into(),
                        refresh_token: Some("fixture-refresh-token".into()),
                        expires_at,
                    },
                    &path,
                )
                .unwrap();
            Self(path)
        }
    }

    impl Drop for Cache {
        fn drop(&mut self) {
            match std::fs::remove_file(&self.0) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("failed to remove fixture token: {error}"),
            }
        }
    }

    #[tokio::test]
    async fn background_renewal_recovers_a_days_old_cache_after_transport_and_server_failures() {
        let server = Server::start(vec![
            Reply::truncated(REFRESH_REPLY),
            Reply::error(503),
            Reply::json(REFRESH_REPLY),
        ]);
        let client = server.normal_client();
        let cache = Cache::new(&client, Some(0));
        client.set_access_token("");
        client.restore_token(
            auth::load_token(&cache.0).unwrap().unwrap(),
            cache.0.clone(),
        );
        let verify = async {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    assert!(
                        client.is_authenticated(),
                        "transient failure signed out the session"
                    );
                    let token = auth::load_token(&cache.0).unwrap().unwrap();
                    assert_eq!(
                        token.refresh_token.as_deref(),
                        Some("fixture-refresh-token")
                    );
                    if token.access_token == "fresh-token" {
                        assert!(!token.needs_refresh());
                        break;
                    }
                    assert_eq!(token.access_token, "stale-token");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        };
        tokio::select! {
            _ = client.maintain_authentication_with_interval(Duration::from_millis(20)) =>
                panic!("background renewal exited"),
            _ = verify => {}
        }
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 3);
        assert!(requests
            .iter()
            .all(|request| request.starts_with("POST /token ")));
    }

    #[tokio::test]
    async fn background_renewal_is_early_and_shared_with_foreground_requests() {
        let server = Server::start(vec![
            Reply::json(REFRESH_REPLY),
            Reply::json(r#"{"files":[]}"#),
            Reply::json(r#"{"files":[]}"#),
        ]);
        let client = server.normal_client();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let cache = Cache::new(&client, Some(now + 20));
        let verify = async {
            let (browse, sync) = tokio::join!(
                client.list_child_folders("root"),
                client.list_children("root"),
            );
            assert!(browse.unwrap().is_empty());
            assert!(sync.unwrap().is_empty());
        };
        tokio::select! {
            biased;
            _ = client.maintain_authentication_with_interval(Duration::from_millis(20)) =>
                panic!("background renewal exited"),
            _ = verify => {}
        }
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.starts_with("POST /token "))
                .count(),
            1
        );
        assert_eq!(
            auth::load_token(&cache.0).unwrap().unwrap().access_token,
            "fresh-token"
        );
    }

    #[tokio::test]
    async fn background_renewal_waits_for_new_sign_in_after_revocation_and_stops_after_sign_out() {
        let server = Server::start(vec![
            Reply {
                status: 400,
                ..Reply::json(r#"{"error":"invalid_grant"}"#)
            },
            Reply::json(REFRESH_REPLY),
        ]);
        let client = server.normal_client();
        let cache = Cache::new(&client, None);
        let verify = async {
            tokio::time::timeout(Duration::from_secs(3), async {
                while client.is_authenticated() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
                assert_eq!(server.requests.try_iter().count(), 1);
                assert_eq!(
                    auth::load_token(&cache.0).unwrap().unwrap().access_token,
                    "stale-token"
                );
                client
                    .save_token(
                        StoredToken {
                            access_token: "new-sign-in".into(),
                            refresh_token: Some("new-refresh-token".into()),
                            expires_at: Some(0),
                        },
                        &cache.0,
                    )
                    .unwrap();
                while auth::load_token(&cache.0).unwrap().unwrap().access_token != "fresh-token" {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert!(client.is_authenticated());
                assert_eq!(server.requests.try_iter().count(), 1);
                client.set_access_token("");
                std::fs::remove_file(&cache.0).unwrap();
                tokio::time::sleep(Duration::from_millis(60)).await;
                assert!(server.requests.try_iter().next().is_none());
                assert!(!cache.0.exists());
            })
            .await
            .unwrap();
        };
        tokio::select! {
            _ = client.maintain_authentication_with_interval(Duration::from_millis(20)) =>
                panic!("background renewal exited"),
            _ = verify => {}
        }
    }

    #[tokio::test]
    async fn transient_oauth_statuses_preserve_source_and_do_not_expose_response_bodies() {
        for status in [429, 503] {
            let server = Server::start(vec![Reply {
                status,
                ..Reply::json(r#"{"error_description":"sensitive-response"}"#)
            }]);
            let client = server.normal_client();
            let _cache = Cache::new(&client, Some(0));
            let error = client
                .access_token(None)
                .await
                .err()
                .expect("refresh should fail");
            assert!(std::error::Error::source(&error).is_some());
            assert!(!error.to_string().contains("sensitive-response"));
            let SyncError::OAuthTransport(auth::ReqwestOAuthError::Unavailable(source)) = error
            else {
                panic!("transient OAuth status lost its classification");
            };
            assert_eq!(source.status().unwrap().as_u16(), status);
            assert!(source.url().is_none());
            assert!(client.is_authenticated());
        }
    }

    #[tokio::test]
    async fn expired_token_refresh_is_shared_by_browsing_and_sync_and_preserves_refresh_token() {
        let server = Server::start(vec![
            Reply::json(REFRESH_REPLY),
            Reply::json(r#"{"files":[]}"#),
            Reply::json(r#"{"files":[]}"#),
        ]);
        let client = server.normal_client();
        let cache = Cache::new(&client, Some(0));
        let (browse, sync) = tokio::join!(
            client.list_child_folders("root"),
            client.list_children("root")
        );
        assert!(browse.unwrap().is_empty());
        assert!(sync.unwrap().is_empty());
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].starts_with("POST /token "));
        assert!(requests[0].contains("grant_type=refresh_token"));
        assert!(requests[0].contains("refresh_token=fixture-refresh-token"));
        for request in &requests[1..] {
            assert!(request
                .to_ascii_lowercase()
                .contains("authorization: bearer fresh-token"));
        }
        let stored = auth::load_token(&cache.0).unwrap().unwrap();
        assert_eq!(stored.access_token, "fresh-token");
        assert_eq!(
            stored.refresh_token.as_deref(),
            Some("fixture-refresh-token")
        );
        assert!(!stored.needs_refresh());
    }

    #[tokio::test]
    async fn unauthorized_request_refreshes_unknown_expiry_and_retries_only_once() {
        let mut rejected = Reply::json(r#"{"error":{"message":"unauthorized"}}"#);
        rejected.status = 401;
        let mut rotation = Reply::json(
            r#"{"access_token":"fresh-token","token_type":"Bearer","expires_in":3600,"refresh_token":"rotated-refresh-token"}"#,
        );
        rotation.status = 200;
        let server = Server::start(vec![
            rejected,
            rotation,
            Reply {
                status: 401,
                ..Reply::json(r#"{"error":{"message":"still unauthorized"}}"#)
            },
        ]);
        let client = server.normal_client();
        let cache = Cache::new(&client, None);
        assert!(matches!(
            client.list_child_folders("root").await,
            Err(SyncError::ReauthenticationRequired)
        ));
        assert!(!client.is_authenticated());
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].starts_with("GET /files?"));
        assert!(requests[1].starts_with("POST /token "));
        assert!(requests[2]
            .to_ascii_lowercase()
            .contains("authorization: bearer fresh-token"));
        assert_eq!(
            auth::load_token(&cache.0)
                .unwrap()
                .unwrap()
                .refresh_token
                .as_deref(),
            Some("rotated-refresh-token")
        );
    }

    #[tokio::test]
    async fn missing_refresh_token_or_client_credentials_is_actionable_without_network_calls() {
        let server = Server::start(vec![]);
        let mut client = server.normal_client();
        let _cache = Cache::new(&client, Some(0));
        client.oauth_config = None;
        let error = client.list_child_folders("root").await.unwrap_err();
        assert!(error
            .to_string()
            .contains("OAuth client credentials are not configured"));
        client.tokens.write().unwrap().token.refresh_token = None;
        assert!(matches!(
            client.list_child_folders("root").await,
            Err(SyncError::ReauthenticationRequired)
        ));
        assert!(!client.is_authenticated());
        assert!(server.requests.try_iter().next().is_none());
    }

    #[tokio::test]
    async fn rejected_and_malformed_refreshes_do_not_overwrite_cache_or_expose_bodies() {
        for (status, body) in [
            (
                400,
                r#"{"error":"invalid_grant","error_description":"fixture-sensitive-body"}"#,
            ),
            (200, r#"{"unexpected":"fixture-sensitive-body"}"#),
        ] {
            let server = Server::start(vec![Reply {
                status,
                ..Reply::json(body)
            }]);
            let client = server.normal_client();
            let cache = Cache::new(&client, Some(0));
            let error = client.list_child_folders("root").await.unwrap_err();
            if status == 400 {
                assert!(matches!(error, SyncError::ReauthenticationRequired));
                assert!(!client.is_authenticated());
                assert!(matches!(
                    client.list_child_folders("root").await,
                    Err(SyncError::ReauthenticationRequired)
                ));
            } else {
                assert!(client.is_authenticated());
            }
            assert!(!error.to_string().contains("fixture-sensitive-body"));
            assert_eq!(
                auth::load_token(&cache.0).unwrap().unwrap().access_token,
                "stale-token"
            );
            assert_eq!(server.requests.try_iter().count(), 1);
        }
    }

    #[tokio::test]
    async fn late_credential_rejection_cannot_sign_out_a_new_session() {
        for reject_refresh in [true, false] {
            let replies = if reject_refresh {
                vec![Reply {
                    status: 400,
                    ..Reply::json(r#"{"error":"invalid_grant"}"#)
                }]
            } else {
                vec![
                    Reply::error(401),
                    Reply::json(REFRESH_REPLY),
                    Reply::error(401),
                ]
            };
            let request_count = replies.len();
            let (started, request_started) = tokio::sync::oneshot::channel();
            let (replacement_saved, wait_for_replacement) = mpsc::channel();
            let mut started = Some(started);
            let mut replies = replies.into_iter();
            let mut count = 0;
            let server = Server::start_with_handler(request_count, move |_| {
                count += 1;
                if count == request_count {
                    started.take().unwrap().send(()).unwrap();
                    wait_for_replacement
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap();
                }
                replies.next().unwrap()
            });
            let client = server.normal_client();
            let cache = Cache::new(&client, reject_refresh.then_some(0));
            let replace_session = async {
                tokio::time::timeout(Duration::from_secs(2), request_started)
                    .await
                    .unwrap()
                    .unwrap();
                client
                    .save_token(
                        StoredToken {
                            access_token: "new-session".into(),
                            refresh_token: Some("new-refresh".into()),
                            expires_at: Some(i64::MAX),
                        },
                        &cache.0,
                    )
                    .unwrap();
                replacement_saved.send(()).unwrap();
            };
            let (result, ()) = tokio::join!(client.list_child_folders("root"), replace_session);
            assert!(matches!(result, Err(SyncError::ReauthenticationRequired)));
            assert!(client.is_authenticated());
            assert_eq!(
                auth::load_token(&cache.0).unwrap().unwrap().access_token,
                "new-session"
            );
        }
    }

    #[tokio::test]
    async fn successful_refresh_recovers_from_an_overlapping_second_401() {
        let (retry_started, wait_for_retry) = tokio::sync::oneshot::channel();
        let (refresh_started, wait_for_refresh) = mpsc::channel();
        let (finish_refresh, wait_to_finish) = mpsc::channel();
        let mut refresh_count = 0;
        let token_server = Server::start_with_handler(2, move |_| {
            refresh_count += 1;
            if refresh_count == 1 {
                Reply::json(REFRESH_REPLY)
            } else {
                refresh_started.send(()).unwrap();
                wait_to_finish.recv_timeout(Duration::from_secs(2)).unwrap();
                Reply::json(
                    r#"{"access_token":"renewed-token","token_type":"Bearer","expires_in":3600}"#,
                )
            }
        });
        let mut retry_started = Some(retry_started);
        let mut drive_count = 0;
        let drive_server = Server::start_with_handler(3, move |request| {
            drive_count += 1;
            match drive_count {
                1 => Reply::error(401),
                2 => {
                    retry_started.take().unwrap().send(()).unwrap();
                    wait_for_refresh
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap();
                    Reply::error(401)
                }
                _ => {
                    assert!(request
                        .to_ascii_lowercase()
                        .contains("authorization: bearer renewed-token"));
                    Reply::json(r#"{"files":[]}"#)
                }
            }
        });
        let mut client = drive_server.normal_client();
        client.token_endpoint = format!("{}/token", token_server.base);
        let cache = Cache::new(&client, None);
        let mut authentication = client.subscribe_authentication();
        let refresh_again = async {
            wait_for_retry.await.unwrap();
            let snapshot = client.tokens.read().unwrap().clone();
            client.access_token(Some(&snapshot)).await
        };
        let observe_recovery = async {
            authentication.changed().await.unwrap();
            assert!(!*authentication.borrow_and_update());
            assert!(!client.is_authenticated());
            finish_refresh.send(()).unwrap();
            authentication.changed().await.unwrap();
            assert!(*authentication.borrow_and_update());
        };
        let (rejected, refreshed, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                client.list_child_folders("root"),
                refresh_again,
                observe_recovery
            )
        })
        .await
        .unwrap();
        assert!(matches!(rejected, Err(SyncError::ReauthenticationRequired)));
        assert_eq!(refreshed.unwrap().token.access_token, "renewed-token");
        assert!(client.is_authenticated());
        assert_eq!(
            auth::load_token(&cache.0).unwrap().unwrap().access_token,
            "renewed-token"
        );
        assert!(client.list_child_folders("root").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn refresh_transport_timeouts_preserve_classification_and_source() {
        use std::error::Error;

        for delay_body in [false, true] {
            let server = Server::start(vec![Reply {
                header_delay: if delay_body {
                    Duration::ZERO
                } else {
                    Duration::from_millis(250)
                },
                body_delay: if delay_body {
                    Duration::from_millis(250)
                } else {
                    Duration::ZERO
                },
                ..Reply::json(REFRESH_REPLY)
            }]);
            let mut client = server.normal_client();
            client.oauth_http = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_millis(50))
                .timeout(Duration::from_millis(100))
                .build()
                .unwrap();
            let cache = Cache::new(&client, Some(0));
            let error = client.list_child_folders("root").await.unwrap_err();
            assert!(matches!(error, SyncError::Timeout { .. }));
            let source = error
                .source()
                .unwrap()
                .downcast_ref::<reqwest::Error>()
                .unwrap();
            assert!(source.is_timeout());
            assert!(source.url().is_none());
            assert_eq!(
                auth::load_token(&cache.0).unwrap().unwrap().access_token,
                "stale-token"
            );
        }
    }

    #[test]
    fn history_renames_are_metadata_only_and_timeout_without_trashing() {
        let mut delayed = Reply::json("{}");
        delayed.header_delay = Duration::from_millis(150);
        let server = Server::start(vec![delayed]);
        let client = server.client(Duration::from_millis(35), Duration::from_secs(2));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime
            .block_on(client.rename_file("old-id", "file.txt.remote-history-old"))
            .unwrap_err();
        assert!(matches!(error, SyncError::Http(error) if error.is_timeout()));
        let request = server
            .requests
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert!(request.starts_with("PATCH /files/old-id "));
        let body: serde_json::Value =
            serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(
            body,
            serde_json::json!({ "name": "file.txt.remote-history-old" })
        );
    }

    #[test]
    fn concurrent_token_cache_readers_never_observe_partial_writes() {
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Barrier,
        };

        let server = Server::start(vec![]);
        let client = server.normal_client();
        let cache = Cache::new(&client, Some(0));
        let tokens: Vec<_> = ['a', 'b']
            .into_iter()
            .map(|value| StoredToken {
                access_token: value.to_string().repeat(256 * 1024),
                refresh_token: Some("fixture-refresh-token".into()),
                expires_at: Some(i64::MAX),
            })
            .collect();
        client.save_token(tokens[0].clone(), &cache.0).unwrap();
        let barrier = Barrier::new(3);
        let done = AtomicBool::new(false);
        let reads = AtomicUsize::new(0);
        thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    barrier.wait();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    loop {
                        assert!(
                            Instant::now() < deadline,
                            "token-cache writer did not finish"
                        );
                        let token = auth::load_token(&cache.0)
                            .unwrap()
                            .expect("cache disappeared");
                        assert!(tokens
                            .iter()
                            .any(|expected| token.access_token == expected.access_token));
                        reads.fetch_add(1, Ordering::Relaxed);
                        if done.load(Ordering::Acquire) {
                            break;
                        }
                    }
                });
            }
            barrier.wait();
            for index in 0..32 {
                client
                    .save_token(tokens[index % 2].clone(), &cache.0)
                    .unwrap();
            }
            done.store(true, Ordering::Release);
        });
        assert!(reads.load(Ordering::Relaxed) >= 2);
    }

    #[tokio::test]
    async fn browse_deadline_cancels_stalled_refresh_and_retry_can_recover() {
        let (completed, received) = mpsc::channel();
        let server = Server::start(vec![
            Reply {
                body_delay: Duration::from_millis(250),
                completed: Some(completed),
                ..Reply::json(REFRESH_REPLY)
            },
            Reply::json(REFRESH_REPLY),
            Reply::json(r#"{"files":[]}"#),
        ]);
        let mut client = server.client(Duration::from_secs(2), Duration::from_millis(100));
        let cache = Cache::new(&client, Some(0));
        let start = Instant::now();
        assert!(matches!(
            client.list_child_folders("root").await,
            Err(SyncError::Timeout { .. })
        ));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(
            auth::load_token(&cache.0).unwrap().unwrap().access_token,
            "stale-token"
        );
        received.recv_timeout(Duration::from_secs(2)).unwrap();
        client.folder_list_timeout = Duration::from_secs(2);
        assert!(client.list_child_folders("root").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn sign_out_and_new_sign_in_win_over_in_flight_refresh() {
        for sign_out in [true, false] {
            let server = Server::start(vec![Reply {
                body_delay: Duration::from_millis(150),
                ..Reply::json(REFRESH_REPLY)
            }]);
            let client = server.normal_client();
            let cache = Cache::new(&client, Some(0));
            let change_session = async {
                let deadline = Instant::now() + Duration::from_secs(1);
                while server.requests.try_recv().is_err() {
                    assert!(Instant::now() < deadline, "refresh never started");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                if sign_out {
                    client.set_access_token("");
                    std::fs::remove_file(&cache.0).unwrap();
                } else {
                    client
                        .save_token(
                            StoredToken {
                                access_token: "new-session".into(),
                                refresh_token: Some("new-refresh-token".into()),
                                expires_at: Some(i64::MAX),
                            },
                            &cache.0,
                        )
                        .unwrap();
                }
            };
            let (result, ()) = tokio::join!(client.access_token(None), change_session);
            assert!(matches!(result, Err(SyncError::NotAuthenticated)));
            if sign_out {
                assert!(!cache.0.exists());
            } else {
                assert_eq!(
                    auth::load_token(&cache.0).unwrap().unwrap().access_token,
                    "new-session"
                );
            }
        }
    }

    #[tokio::test]
    async fn refreshed_token_is_not_installed_if_cache_persistence_fails() {
        let server = Server::start(vec![Reply::json(REFRESH_REPLY)]);
        let client = server.normal_client();
        client.restore_token(
            StoredToken {
                access_token: "stale-token".into(),
                refresh_token: Some("fixture-refresh-token".into()),
                expires_at: Some(0),
            },
            std::env::temp_dir(),
        );
        assert!(matches!(
            client.access_token(None).await,
            Err(SyncError::Io(_))
        ));
        assert_eq!(
            client.tokens.read().unwrap().token.access_token,
            "stale-token"
        );
    }

    #[tokio::test]
    async fn folder_query_is_minimal_escaped_and_fully_paginated() {
        let server = Server::start(vec![
            Reply::json(r#"{"files":[{"id":"a","name":"First"}],"nextPageToken":"next + /"}"#),
            Reply::json(r#"{"files":[],"nextPageToken":"third"}"#),
            Reply::json(r#"{"files":[{"id":"b","name":"Second"}]}"#),
        ]);
        let folders = server
            .normal_client()
            .list_child_folders("a'\\b")
            .await
            .unwrap();
        assert_eq!(
            folders.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(folders[1].name, "Second");
        assert!(folders.iter().all(|f| f.mime_type == FOLDER_MIME_TYPE));
        let requests: Vec<_> = server.requests.try_iter().collect();
        assert_eq!(requests.len(), 3);
        for request in &requests {
            assert!(request
                .to_ascii_lowercase()
                .contains("authorization: bearer test-token"));
            let p = params(request);
            assert_eq!(p["q"], "'a\\'\\\\b' in parents and trashed = false and mimeType = 'application/vnd.google-apps.folder'");
            assert_eq!(p["fields"], "nextPageToken, files(id, name)");
            assert_eq!(p["pageSize"], "1000");
        }
        assert!(!params(&requests[0]).contains_key("pageToken"));
        assert_eq!(params(&requests[1])["pageToken"], "next + /");
        assert_eq!(params(&requests[2])["pageToken"], "third");
    }

    #[tokio::test]
    async fn sync_listing_keeps_files_metadata_and_pagination() {
        let server = Server::start(vec![
            Reply::json(
                r#"{"files":[{"id":"file","name":"File","mimeType":"text/plain","parents":["root"],"md5Checksum":"hash","size":"123","modifiedTime":"now"}],"nextPageToken":"more"}"#,
            ),
            Reply::json(
                r#"{"files":[{"id":"dir","name":"Folder","mimeType":"application/vnd.google-apps.folder"}]}"#,
            ),
        ]);
        let files = server.normal_client().list_children("a'\\b").await.unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].mime_type, "text/plain");
        assert_eq!(files[0].parents, ["root"]);
        assert_eq!(files[0].md5_checksum.as_deref(), Some("hash"));
        assert_eq!(files[0].size.as_deref(), Some("123"));
        assert_eq!(files[0].modified_time.as_deref(), Some("now"));
        for request in server.requests.try_iter() {
            let p = params(&request);
            assert_eq!(p["q"], "'a\\'\\\\b' in parents and trashed = false");
            assert_eq!(p["fields"], "nextPageToken, files(id, name, mimeType, parents, modifiedTime, trashed, md5Checksum, size)");
        }
    }

    #[tokio::test]
    async fn successful_empty_listing_is_empty() {
        let server = Server::start(vec![Reply::json(r#"{"files":[]}"#)]);
        assert!(server
            .normal_client()
            .list_child_folders("root")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn missing_authentication_is_an_error_without_a_request() {
        let server = Server::start(vec![]);
        let client = server.normal_client();
        client.set_access_token("");
        assert!(matches!(
            client.list_child_folders("root").await,
            Err(SyncError::NotAuthenticated)
        ));
        assert!(server.requests.try_iter().next().is_none());
    }

    #[tokio::test]
    async fn auth_and_api_errors_preserve_status_and_message() {
        for status in [401, 403, 500] {
            let mut reply = Reply::json(r#"{"error":{"message":"test rejection"}}"#);
            reply.status = status;
            let server = Server::start(vec![reply]);
            let error = server
                .normal_client()
                .list_child_folders("root")
                .await
                .unwrap_err();
            if status == 401 {
                assert!(matches!(error, SyncError::ReauthenticationRequired));
                continue;
            }
            assert!(matches!(error, SyncError::Api(_)));
            let message = error.to_string();
            assert!(message.contains(&status.to_string()));
            assert!(message.contains("test rejection"));
        }
    }

    #[tokio::test]
    async fn truncated_listing_is_a_transport_failure_and_can_recover() {
        use std::error::Error;

        let server = Server::start(vec![
            Reply::truncated(r#"{"files":[]}"#),
            Reply::json(r#"{"files":[]}"#),
        ]);
        let client = server.normal_client();
        let error = client.list_children("root").await.unwrap_err();
        assert!(matches!(error, SyncError::HttpBody(_)));
        assert!(error
            .source()
            .unwrap()
            .downcast_ref::<reqwest::Error>()
            .is_some());
        assert!(client.list_children("root").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn truncated_refresh_body_preserves_transport_source_and_can_recover() {
        use std::error::Error;

        let server = Server::start(vec![
            Reply::truncated(REFRESH_REPLY),
            Reply::json(REFRESH_REPLY),
            Reply::json(r#"{"files":[]}"#),
        ]);
        let client = server.normal_client();
        let cache = Cache::new(&client, Some(0));
        let error = client.list_children("root").await.unwrap_err();
        assert!(matches!(
            error,
            SyncError::OAuthTransport(auth::ReqwestOAuthError::Body(_))
        ));
        let source = error
            .source()
            .unwrap()
            .source()
            .unwrap()
            .downcast_ref::<reqwest::Error>()
            .unwrap();
        assert!(source.url().is_none());
        assert_eq!(
            auth::load_token(&cache.0).unwrap().unwrap().access_token,
            "stale-token"
        );
        assert!(client.list_children("root").await.unwrap().is_empty());
        assert_eq!(
            auth::load_token(&cache.0).unwrap().unwrap().access_token,
            "fresh-token"
        );
    }

    #[tokio::test]
    async fn malformed_response_is_not_an_empty_success() {
        let server = Server::start(vec![Reply::json(r#"{"unexpected":[]}"#)]);
        assert!(matches!(
            server.normal_client().list_child_folders("root").await,
            Err(SyncError::Json(_))
        ));
    }

    #[tokio::test]
    async fn later_page_error_never_returns_partial_success() {
        let mut rejected = Reply::json("unavailable");
        rejected.status = 503;
        let server = Server::start(vec![
            Reply::json(r#"{"files":[{"id":"a","name":"First"}],"nextPageToken":"next"}"#),
            rejected,
        ]);
        assert!(matches!(
            server.normal_client().list_child_folders("root").await,
            Err(SyncError::Api(_))
        ));
    }

    #[tokio::test]
    async fn http_timeout_covers_stalled_headers_and_success_or_error_bodies() {
        for (headers_stall, status) in [(true, 200), (false, 200), (false, 500)] {
            let mut reply = Reply::json(r#"{"files":[]}"#);
            reply.status = status;
            if headers_stall {
                reply.header_delay = Duration::from_millis(250);
            } else {
                reply.body_delay = Duration::from_millis(250);
            }
            let server = Server::start(vec![reply]);
            let client = server.client(Duration::from_millis(100), Duration::from_secs(2));
            let error = client.list_child_folders("root").await.unwrap_err();
            assert!(
                matches!(error, SyncError::Http(ref e) if e.is_timeout()),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn folder_deadline_covers_stalled_headers_and_bodies() {
        for headers_stall in [true, false] {
            let mut reply = Reply::json(r#"{"files":[]}"#);
            if headers_stall {
                reply.header_delay = Duration::from_millis(250);
            } else {
                reply.body_delay = Duration::from_millis(250);
            }
            let server = Server::start(vec![reply]);
            let client = server.client(Duration::from_secs(2), Duration::from_millis(100));
            assert!(matches!(
                client.list_child_folders("root").await,
                Err(SyncError::Timeout { .. })
            ));
        }
    }

    #[tokio::test]
    async fn folder_deadline_is_shared_across_pages() {
        let mut first = Reply::json(r#"{"files":[],"nextPageToken":"next"}"#);
        let mut second = Reply::json(r#"{"files":[{"id":"a","name":"Too late"}]}"#);
        first.body_delay = Duration::from_millis(200);
        second.body_delay = Duration::from_millis(200);
        let server = Server::start(vec![first, second]);
        let client = server.client(Duration::from_secs(2), Duration::from_millis(350));
        assert!(matches!(
            client.list_child_folders("root").await,
            Err(SyncError::Timeout { .. })
        ));
        assert_eq!(server.requests.try_iter().count(), 2);
    }
}
