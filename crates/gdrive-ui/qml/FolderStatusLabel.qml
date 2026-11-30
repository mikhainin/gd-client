import QtQuick
import QtQuick.Controls

Label {
    id: control
    property bool folderEnabled: true
    property bool workerRunning: false
    property bool connected: false
    property bool authenticationKnown: false
    property bool authenticated: false
    property string syncState: "starting"
    property var snapshot: null

    readonly property string state: !folderEnabled ? "paused"
        : !connected || !authenticationKnown ? "unavailable"
        : !authenticated ? "signed-out"
        : syncState === "starting" || syncState === "unavailable" ? "unavailable"
        : snapshot && snapshot.errors.length > 0 ? "error"
        : snapshot ? (snapshot.syncing ? "syncing" : "idle")
        : workerRunning ? "unavailable" : "starting"
    readonly property string errorText: state === "error" ? snapshot.errors.join("\n") : ""

    text: state === "paused" ? qsTr("Paused")
        : state === "signed-out" ? qsTr("Signed out")
        : state === "unavailable" ? qsTr("Status unavailable")
        : state === "error" ? qsTr("Sync error")
        : state === "syncing" ? qsTr("Syncing")
        : state === "idle" ? qsTr("Idle") : qsTr("Starting\u2026")
    Accessible.description: errorText
}
