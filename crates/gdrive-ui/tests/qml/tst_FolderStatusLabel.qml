import QtQuick
import QtTest
import "../../qml"

TestCase {
    name: "FolderStatusLabel"

    FolderStatusLabel { id: status }

    function init() {
        status.folderEnabled = true
        status.workerRunning = true
        status.connected = true
        status.authenticationKnown = true
        status.authenticated = true
        status.syncState = "idle"
        status.snapshot = { syncing: false, errors: [] }
    }

    function test_running_worker_is_idle_unless_actually_syncing() {
        compare(status.text, "Idle")
        status.snapshot = { syncing: true, errors: [] }
        compare(status.text, "Syncing")
        status.snapshot = { syncing: true, errors: ["OAuth client credentials are not configured"] }
        compare(status.text, "Sync error")
        compare(status.errorText, "OAuth client credentials are not configured")
        compare(status.Accessible.description, status.errorText)
        status.snapshot = { syncing: false, errors: [] }
        compare(status.text, "Idle")
        compare(status.errorText, "")
    }

    function test_other_folders_error_does_not_override_this_folders_activity() {
        status.syncState = "error"
        compare(status.text, "Idle")
        status.snapshot = { syncing: true, errors: [] }
        compare(status.text, "Syncing")
    }

    function test_missing_status_never_claims_activity() {
        status.snapshot = null
        compare(status.text, "Status unavailable")
        status.workerRunning = false
        compare(status.text, "Starting\u2026")
        status.snapshot = { syncing: true, errors: [] }
        status.syncState = "unavailable"
        compare(status.text, "Status unavailable")
        status.syncState = "starting"
        compare(status.text, "Status unavailable")
    }

    function test_authentication_connection_and_pause_override_stale_errors() {
        status.snapshot = { syncing: false, errors: ["stale failure"] }
        status.authenticated = false
        compare(status.text, "Signed out")
        compare(status.errorText, "")
        status.authenticationKnown = false
        compare(status.text, "Status unavailable")
        status.connected = false
        compare(status.text, "Status unavailable")
        status.folderEnabled = false
        compare(status.text, "Paused")
    }
}
