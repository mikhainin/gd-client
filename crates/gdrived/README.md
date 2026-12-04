# gdrived

For a disposable hidden integration run with this real daemon, the actual UI,
and a stateful localhost fake Drive, see
[Hidden full-application smoke](../gdrive-ui/README.md#hidden-full-application-smoke).
Its nondefault `test-support` feature must not be used for packaged builds;
normal binaries reject the runner's `--test-smoke` startup flag.
Feature builds require `GDRIVE_UI_TEST_BUS=1` and
`GDRIVE_TEST_DRIVE_ORIGIN` for that flag. The Drive-origin override itself is
feature-gated, not flag-gated; use the linked runner's isolated state and bus,
not a real account. See [gdrive-sync](../gdrive-sync/README.md) for the override's
loopback validation and network restrictions.

Background daemon binary. See [gdrive-sync](../gdrive-sync/README.md) for
sync, conflict, deletion and recovery behavior.

## Startup and local state

On startup it:

1. Loads the persisted configuration (`$XDG_CONFIG_HOME/gdrive-client/config.toml`,
   normally `~/.config/gdrive-client/config.toml`). A missing file means an
   empty configuration; unreadable or malformed configuration aborts startup.
2. Loads a cached OAuth2 access token, without starting an interactive flow.
   If none is available, it still starts the D-Bus service so `gdrive-ui`
   can request sign-in. An unreadable or malformed token cache is logged and
   treated as signed out.
3. Serves the `org.gclient.GDrive1` interface (defined in
   `gdrive_common::dbus_api`, implemented in `dbus_service.rs`) on the
   session D-Bus bus, exposing `ListSyncFolders`/`AddSyncFolder`/
   `RemoveSyncFolder`/`SetFolderEnabled`/`IsAuthenticated`/`SignIn`/
   `SignOut`/`ListDriveFolders`/`SyncStatus`. `SignIn` spawns a background task running
   `gdrive_sync::auth::authorize`'s PKCE flow via `xdg-open`, so the
   D-Bus call itself returns immediately rather than blocking on browser
   interaction; `SignOut` deletes the cached token and stops all running
   folders. Successful sign-in and sign-out emit `AuthenticationChanged(b)`;
   current-attempt failures emit `SignInFailed(s)`.
4. After claiming the bus name, inspects enabled local roots and starts the
   `gdrive_sync::SyncEngine` when a cached token is available. Overlapping or
   invalid bindings remain stopped with explicit status errors; unrelated
   bindings still start. Inspection is bounded and does not hold the service
   state lock, so stalled root metadata cannot prevent D-Bus access.

The daemon also opens `sync-state.sqlite3` under
`$XDG_DATA_HOME/gdrive-client` (normally `~/.local/share/gdrive-client`);
failure to open it aborts startup. The same directory holds `oauth-token.json`.
New token-cache writes use mode `0600` and atomic replacement. Treat this
directory as private account state.

Run a source build with `cargo run -p gdrived`, using the same user/session bus
as the UI. Stop an existing packaged daemon first to avoid competing for the
bus name. There are no normal configuration-path or OAuth CLI options:
configuration locations follow XDG, and OAuth uses the environment/defaults
below. Configuration is loaded once; use D-Bus folder mutations while running,
or restart after manual TOML edits. SIGINT and SIGTERM terminate the process.

## D-Bus control and status

The bus name and interface are `org.gclient.GDrive1`; the object path is
`/org/gclient/GDrive1`. The shared
[`dbus_api.rs`](../gdrive-common/src/dbus_api.rs) defines method signatures and
row layouts. Folder mutations save the candidate configuration before updating
in-memory configuration or workers; save failures preserve those in-memory
states; the on-disk file is either the complete previous or new configuration. See
[configuration persistence](../gdrive-common/README.md#configuration).
Adding or enabling an active binding rejects equal/nested local roots, including
symlink aliases, before saving or starting workers. Disabled bindings may overlap;
disabling or removing bindings remains possible when correcting an old conflict.
Casefolded or unverified filesystems are rejected, not treated as case-sensitive;
see the [supported filesystem baseline](../gdrive-common/README.md#configuration).
Read-only inspection runs outside the state lock with a three-second overall
deadline, including queueing and startup snapshot retries. Daemon validation has
one inspection slot; worker admission has a separate single slot with its own
three-second deadline. A timed-out blocking read retains its slot until it exits,
preventing repeated requests from accumulating blocked filesystem threads.
Add/enable rechecks the original configuration and authentication session before
committing; concurrent changes or sign-out require a retry rather than applying
a stale request. Remove/disable
commit and stop immediately, then inspect remaining root-blocked bindings
without holding the state lock. Reconciliation failures appear in per-folder
status and daemon logs; they do not misreport the committed mutation as failed.
Removing a sync folder,
disabling it, or signing out stops workers without deleting local or remote
files. Sign-out retains folder configuration and the sync-state database.

`AddSyncFolder` persists the display-only `drive_folder_path` argument alongside
the Drive ID, and `ListSyncFolders` returns both. Empty or `root` IDs are
normalized to My Drive; a non-root ID with an empty path keeps its path unknown.
Existing configurations without paths remain loadable. Paths describe the
selection at save time, not subsequent remote moves or renames; no extra
Drive lookup runs when listing configuration. The added path argument/row
field follows the Drive ID and changes the D-Bus wire signatures: upgrade
`gdrive-ui` and `gdrived` together and restart the daemon.

An empty or whitespace-only `display_name` in `AddSyncFolder` generates
`<remote name> / <local name>`, or just `<remote name>` when they match exactly.
My Drive uses `My Drive`; other IDs resolve their actual, non-trashed folder
name through Drive metadata with a 25-second whole-operation deadline,
including authentication. The local name is the final path component, ignoring
trailing separators (the filesystem root is `/`). Lookup failure rejects the
request without saving or starting a folder. The lookup runs outside the state
lock; configuration/session changes during it require a retry. Custom names
are preserved without a metadata lookup. Generated names are saved once, not
recomputed on listing or remote rename. Clients should allow 30 seconds for
automatic-name Add requests, including the subsequent local-root inspection.

`SyncStatus` returns the engine's authoritative in-memory per-folder activity
and outstanding failures, with a revision monotonic within one daemon lifetime.
Discard cached revisions when the bus owner changes. `SyncStatusChanged(t)`
notifies clients to re-read it. Subscribers are established before workers
start; snapshots remain available even if no UI was connected during a change.
Coalesced notifications do not lose the current state, and emission failures
are logged with a two-second bound. Clients can recover by reading a snapshot.
Startup bus connection/registration has a five-second overall bound.
The separate sync-event logging loop tolerates lag instead of terminating.
Idle background workers and empty polling are not active file sync. Errors
survive unrelated successes and clear only when affected work recovers or
the folder is explicitly stopped/restarted.

`IsAuthenticated` reads the engine's loaded session, not the presence of a
cache file. A missing/empty token, expired credentials without a refresh token,
Google's `invalid_grant`, or a second HTTP 401 after refresh reports signed out.
Confirmed rejection emits `AuthenticationChanged(false)` even if the private
cache is retained. An offline connection or timeout does not invalidate the
session or discard its refresh token. The method itself performs no network
or cache I/O; it does not proactively validate an otherwise untested token.
Startup cache read/parse failures remain signed out until a new sign-in.
Adding or enabling folders can start workers
even while signed out; this does not authenticate them.

The OAuth flow has a ten-minute overall deadline, and a duplicate `SignIn`
request is rejected while one is pending. Its tokens are saved only when the
current attempt completes. Completion saves the token and emits its signal
under the state lock, then inspects a live configuration snapshot outside the
lock. Applying the result rechecks both configuration and authentication
session revision under the lock, so a concurrent disable/remove or sign-out cannot
be undone by a stale startup/sign-in snapshot. This revision changes on successful
authentication and sign-out, independently of OAuth attempt generations; starting
an attempt that later fails does not invalidate authenticated startup.
`SignOut` cancels the pending attempt and invalidates late completions before
deleting tokens. It awaits cancellation for up to two seconds to release the
OAuth loopback listener before another sign-in can start. If cleanup exceeds
that deadline, sign-out reports a timeout and new sign-ins remain rejected
until the aborted task has actually finished. Signals are emitted in state-change order, with a two-second
emission deadline; delivery failures are logged. Clients can recover cached
authentication state by querying `IsAuthenticated`.

`SignIn` returning successfully only confirms that the background attempt was
started. Later browser, token-exchange or persistence failures are logged and
emit `SignInFailed(s)` with a credential-free retry message. Obsolete/cancelled
attempts emit nothing. Delivery is bounded but not durable; a disconnected
client cannot recover a missed failure by querying `IsAuthenticated`.

Cached OAuth expiry and refresh tokens are retained at startup and after sign-in.
The daemon renews credentials in a dedicated background task, including when
the UI is closed and no folders are enabled. It checks immediately, every
30 seconds, and after authentication changes; near-expiry tokens are renewed
30 seconds early. A renewable cache with unknown expiry is refreshed too.
Renewal uses the same serialized, bounded operation as Drive requests, not
the UI thread or a D-Bus status read.
Offline/timeout failures and temporary OAuth 429/5xx responses retain the
refresh token and retry without a time or attempt limit. On reconnect, a valid
refresh token can renew an access token that expired days earlier, also after
daemon restart. Initial sync retries temporary OAuth server failures rather
than permanently exiting; successful renewal/reconciliation clears its error.
All Drive calls renew expired credentials automatically, persist renewed tokens,
and retry an unauthorized request once. OAuth client credentials are needed for
refresh as well as initial sign-in, using the same runtime/build-time sources.
Revoked or missing refresh tokens return an actionable sign-in error and update
the UI's authentication state. A successful new sign-in replaces the rejected
session without needing a separate sign-out.
Such sessions need one fresh browser consent; token refresh cannot repair a
revoked grant. Interactive sign-in requests offline access for a renewable session.

`ListDriveFolders` browses direct, non-trashed Drive subfolders, fetching all
pages with a server-side folder filter. Its whole-operation timeout is
27 seconds (the underlying Drive browse deadline is 25 seconds), leaving
headroom for the UI's 30-second deadline. Missing authentication returns
`org.freedesktop.DBus.Error.AccessDenied`, timeouts return
`org.freedesktop.DBus.Error.Timeout`, and API/transport failures return
`org.freedesktop.DBus.Error.Failed` with diagnostic context. Only a successful
empty listing returns an empty folder list; failures never masquerade as one.
Expired/revoked credentials that cannot be renewed also return `AccessDenied`.

For diagnosis, set
`RUST_LOG=warn,gdrived=trace,gdrive_sync=trace,reqwest::connect=debug`.
Application diagnostics report cache expiry/configuration availability, listing
page/status/count, and refresh progress without tokens, OAuth response bodies,
or folder names. Avoid global HTTP trace logging, which can expose credentials.

## Tests

Authentication and configuration regressions use temporary state and tokens:

```sh
cargo test -p gdrived
dbus-run-session -- env GDRIVE_UI_TEST_BUS=1 cargo test -p gdrived -- --ignored
```

The private-bus case verifies Drive ID/path transport, status snapshots/signals, fatal sync failures,
explicit stop, sign-out/failure signals, token-save failure and cancellation without a real
Google account or the user's daemon.

## OAuth client configuration

Create a Google Cloud OAuth client of type **Desktop app** in a project
with the Google Drive API enabled. The app requests full Drive access
(`https://www.googleapis.com/auth/drive`).

Unless the binary includes a default OAuth client, set both
`GDRIVE_CLIENT_ID` and `GDRIVE_CLIENT_SECRET` in the environment beforehand.
They are needed for sign-in and token refresh. A complete runtime pair
overrides defaults compiled using `GDRIVE_BUILD_CLIENT_ID` and
`GDRIVE_BUILD_CLIENT_SECRET`; a partial pair does not.

For long-lived offline use, check the OAuth consent screen's publishing status.
Google issues seven-day refresh tokens to **external apps in Testing** when
requesting Drive scopes. Use the appropriate **Production** setup for a
long-lived session; Google's verification and access rules still apply.
Background renewal cannot extend Google's refresh-token lifetime or restore a
revoked grant. Other server-side expiration policies, including six months of
refresh-token inactivity, may also require sign-in. See
[Google's refresh-token expiration policy](https://developers.google.com/identity/protocols/oauth2#expiration).

Packagers must set both build-time variables before compilation, such as
`cargo build` or `make deb`. With `cargo deb --no-build`, credentials must
already be in the compiled binary. This uses installed-application OAuth
with PKCE: the embedded client secret is not confidential. Embedded
credentials remove per-user client setup, not browser sign-in and consent.

The daemon does not load an environment file itself; source runs use the
process environment, and packaged activation uses the systemd file below.
Starting the daemon does not open a browser: click **Sign in** in the UI
or call `SignIn` over D-Bus. The daemon opens the browser via `xdg-open` and
receives the redirect on `127.0.0.1:8734`.
That port must be available. Browser launch requires `xdg-open`; the consent
URL is also logged, with a manual-open instruction if spawning it fails.

## Packaged (systemd/D-Bus-activated) daemon

When installed from the `.deb`, `gdrived` is started via D-Bus activation
([`org.gclient.GDrive1.service`](../../packaging/org.gclient.GDrive1.service),
which has `SystemdService=gdrived.service`) or the
[systemd user unit](../../packaging/gdrived.service) directly.
The package installs these activation files; it does not enable the user unit
for login. D-Bus activation is normally sufficient. To start at login instead,
run `systemctl --user enable --now gdrived.service`. This is a per-user service,
not a system-wide/root daemon.
Activation normally does not inherit the invoking shell's exported
environment variables. If the binary has no embedded OAuth client, or to
override it, put both credentials in `~/.config/gdrived/env`. The unit
references this optional file via `EnvironmentFile=-%h/.config/gdrived/env`;
its location does not follow `XDG_CONFIG_HOME`.

Create the file and directory if needed, replacing the placeholders:

```sh
mkdir -p ~/.config/gdrived
cat > ~/.config/gdrived/env <<'EOF'
GDRIVE_CLIENT_ID=your-client-id
GDRIVE_CLIENT_SECRET=your-client-secret
EOF
chmod 600 ~/.config/gdrived/env
systemctl --user restart gdrived.service
```

Check startup and asynchronous sign-in failures with:

```sh
systemctl --user status gdrived.service
journalctl --user -u gdrived.service -b
```

Query it directly without the UI, e.g.:

```sh
busctl --user call org.gclient.GDrive1 /org/gclient/GDrive1 org.gclient.GDrive1 ListSyncFolders
```
