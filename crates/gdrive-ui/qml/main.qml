// Qt6/QML UI for the g-client Google Drive sync suite: lists sync folders
// managed by gdrived, and lets the user add/remove/enable/disable them.
// All state comes from gdrived over D-Bus via the SyncManager QObject
// (see ../src/cxxqt_object.rs); this file only renders it.
//
// Deliberately avoids QtQuick.Layouts (not always packaged alongside the
// base QtQuick Controls modules on every distro) in favour of plain
// Row/Column/Flow with explicit widths.

import QtQuick
import QtQuick.Controls
import QtQuick.Window
import Qt.labs.folderlistmodel
import Qt.labs.platform as Platform

// This must match the uri specified in the qml_module in build.rs.
import org.gclient.gdrive_ui

ApplicationWindow {
    id: root
    width: 720
    height: 480
    minimumWidth: 480
    minimumHeight: 320
    visible: true
    title: qsTr("Sync Folders - g-client")
    color: palette.window
    LayoutMirroring.enabled: Qt.application.layoutDirection === Qt.RightToLeft
    LayoutMirroring.childrenInherit: true

    // Approximation of the Breeze Dark palette, applied via the Binding
    // below when SyncManager.darkMode (detected via the freedesktop desktop
    // portal's color-scheme setting, see ../src/dbus_client.rs) is true.
    // Every Fusion-styled control (see src/main.rs, which sets Fusion as
    // the fallback style) reads its colors from the window's `palette`
    // property, so this alone re-themes the whole UI.
    Palette {
        id: darkPalette
        window: "#31363b"
        windowText: "#eff0f1"
        base: "#232629"
        alternateBase: "#2a2e32"
        text: "#eff0f1"
        button: "#31363b"
        buttonText: "#eff0f1"
        light: "#3d4247"
        midlight: "#3a3f44"
        mid: "#232629"
        dark: "#1b1e21"
        highlight: "#3daee9"
        highlightedText: "#eff0f1"
        placeholderText: "#9099a0"
        toolTipBase: "#232629"
        toolTipText: "#eff0f1"
    }

    // Only overrides root.palette while darkMode is true; restores the
    // Fusion style's own default (light) palette otherwise, avoiding a
    // binding loop that a plain `darkMode ? darkPalette : palette`
    // conditional would create.
    Binding {
        target: root
        property: "palette"
        value: darkPalette
        when: syncManager.darkMode
        restoreMode: Binding.RestoreBindingOrValue
    }

    // Hide to tray instead of quitting when the window is closed; the
    // application only truly exits via the tray menu's "Quit" action.
    onClosing: close => {
        close.accepted = false
        root.hide()
    }

    SyncManager {
        id: syncManager
        Component.onCompleted: syncManager.initialize()
    }

    // Polls folder status and provides an authentication fallback for older
    // daemons; AuthenticationChanged normally updates sign-in state immediately.
    Timer {
        interval: 3000
        running: true
        repeat: true
        onTriggered: syncManager.refresh()
    }

    TrayPresentation {
        id: trayPresentation
        connected: syncManager.connected
        authenticated: syncManager.authenticated
        authenticationKnown: syncManager.authenticationKnown
        syncState: syncManager.syncState
        syncError: syncManager.syncError
    }

    Platform.SystemTrayIcon {
        id: trayIcon
        visible: true
        icon.source: trayPresentation.source
        tooltip: trayPresentation.tooltip

        onActivated: root.visible ? root.hide() : root.show()

        menu: Platform.Menu {
            Platform.MenuItem {
                text: root.visible ? qsTr("Hide") : qsTr("Show")
                onTriggered: root.visible ? root.hide() : root.show()
            }
            Platform.MenuItem {
                text: qsTr("View Logs")
                onTriggered: {
                    root.show()
                    logsDialog.open()
                }
            }
            Platform.MenuItem {
                text: qsTr("Quit")
                onTriggered: Qt.quit()
            }
        }
    }

    // Parsed once per foldersJson change rather than in every binding.
    property var folders: {
        try {
            return JSON.parse(syncManager.foldersJson)
        } catch (e) {
            return []
        }
    }

    property var folderStatuses: JSON.parse(syncManager.folderStatusJson)

    LogsDialog {
        id: logsDialog
        backend: syncManager
    }

    header: ToolBar {
        padding: 6
        contentItem: Flow {
            spacing: 6
            AccessibleToolButton {
                objectName: "addFolderButton"
                text: qsTr("Add Folder\u2026")
                icon.name: "folder-new"
                Accessible.name: qsTr("Add folder")
                enabled: !syncManager.busy
                onClicked: addDialog.open()
            }
            AccessibleToolButton {
                id: refreshButton
                text: qsTr("Refresh")
                icon.name: "view-refresh"
                enabled: !syncManager.busy && !syncManager.refreshing
                onClicked: syncManager.refresh()
            }
            AccessibleToolButton {
                text: qsTr("View Logs")
                icon.name: "view-log"
                onClicked: logsDialog.open()
            }
            AccessibleToolButton {
                text: !syncManager.authenticationKnown ? qsTr("Account status\u2026")
                    : syncManager.authenticated ? qsTr("Sign out") : qsTr("Sign in\u2026")
                enabled: syncManager.connected && syncManager.authenticationKnown && !syncManager.busy
                onClicked: syncManager.authenticated ? syncManager.signOut() : syncManager.signIn()
            }
        }
    }

    Shortcut {
        sequences: [StandardKey.New]
        enabled: !syncManager.busy && !addDialog.visible && !logsDialog.visible
        onActivated: addDialog.open()
    }
    Shortcut {
        sequences: [StandardKey.Refresh, "Ctrl+R"]
        enabled: refreshButton.enabled && !logsDialog.visible
        onActivated: syncManager.refresh()
    }

    Column {
        anchors.fill: parent
        anchors.margins: 12
        spacing: 12

        Label {
            text: qsTr("Sync folders")
            font.bold: true
        }
        StatusMessageView {
            objectName: "syncStatusMessage"
            text: trayPresentation.tooltip + (syncManager.statusMessage ? "\n" + syncManager.statusMessage : "")
            width: parent.width
            maximumHeight: parent.height / 3
        }

        ListView {
            id: folderList
            width: parent.width
            height: Math.max(0, parent.height - y)
            clip: true
            model: root.folders
            spacing: 6
            ScrollBar.vertical: ScrollBar {}

            delegate: SyncFolderDelegate {
                width: folderList.width - (folderList.ScrollBar.vertical.visible ? folderList.ScrollBar.vertical.width : 0)
                backend: syncManager
                syncStatus: root.folderStatuses.find(status => status.folder_id === modelData.id) || null
            }

            Label {
                anchors.centerIn: parent
                width: Math.min(parent.width - 24, 450)
                visible: folderList.count === 0
                text: qsTr("No sync folders configured.\nUse Add Folder to start syncing.")
                horizontalAlignment: Text.AlignHCenter
                wrapMode: Text.WordWrap
            }
        }
    }

    // Custom local folder browser (rather than QtQuick.Dialogs' FolderDialog)
    // so we can offer a "New folder" button, which Qt doesn't provide out of
    // the box for its Quick-based FolderDialog fallback. Backed by
    // Qt.labs.folderlistmodel (a lightweight live directory listing) and
    // SyncManager.createLocalFolder for folder creation.
    Dialog {
        id: localFolderDialog
        title: qsTr("Select local folder")
        modal: true
        standardButtons: Dialog.Cancel
        footer: DialogButtonBox {
            Accessible.role: Accessible.Grouping
            Accessible.name: localFolderDialog.title
            delegate: AccessibleButton {}
        }
        anchors.centerIn: parent
        padding: 12
        width: Math.min(480, root.width - 24)
        height: Math.min(480, root.height - 24)

        property string currentPath: Platform.StandardPaths.writableLocation(Platform.StandardPaths.HomeLocation)
            .toString().replace("file://", "")
        property bool showNewFolderRow: false

        function goUp() {
            var idx = currentPath.lastIndexOf("/")
            currentPath = idx > 0 ? currentPath.substring(0, idx) : "/"
        }

        function enterFolder(name) {
            currentPath = (currentPath === "/" ? "" : currentPath) + "/" + name
        }

        onOpened: {
            showNewFolderRow = false
            newFolderNameField.text = ""
        }

        FolderListModel {
            id: localFolderModel
            folder: "file://" + localFolderDialog.currentPath
            showFiles: false
            showDotAndDotDot: false
            sortField: FolderListModel.Name
        }

        Column {
            anchors.fill: parent
            spacing: 6

            Row {
                id: localNavigation
                width: parent.width
                spacing: 6

                AccessibleButton {
                    id: upButton
                    text: qsTr("Up")
                    icon.name: "go-up"
                    enabled: localFolderDialog.currentPath !== "/"
                    onClicked: localFolderDialog.goUp()
                }

                Label {
                    text: localFolderDialog.currentPath
                    textFormat: Text.PlainText
                    elide: Text.ElideMiddle
                    width: Math.max(0, parent.width - upButton.width - parent.spacing)
                    anchors.verticalCenter: parent.verticalCenter
                }
            }

            ListView {
                id: localFolderList
                width: parent.width
                height: Math.max(0, parent.height - localNavigation.height - localSelectButton.height
                    - (localFolderDialog.showNewFolderRow ? newFolderRow.height : newFolderButton.height)
                    - 3 * parent.spacing)
                clip: true
                model: localFolderModel
                ScrollBar.vertical: ScrollBar {}

                delegate: ItemDelegate {
                    width: ListView.view.width - (localFolderList.ScrollBar.vertical.visible ? localFolderList.ScrollBar.vertical.width : 0)
                    text: fileName
                    Accessible.name: qsTr("Open folder %1").arg(fileName)
                    Accessible.onPressAction: {
                        if (enabled)
                            clicked()
                    }
                    onClicked: localFolderDialog.enterFolder(fileName)
                }

                Label {
                    anchors.centerIn: parent
                    visible: localFolderModel.count === 0
                    width: parent.width
                    horizontalAlignment: Text.AlignHCenter
                    wrapMode: Text.WordWrap
                    text: qsTr("No subfolders here.")
                }
            }

            Row {
                id: newFolderRow
                width: parent.width
                visible: localFolderDialog.showNewFolderRow
                spacing: 6

                TextField {
                    id: newFolderNameField
                    width: Math.max(0, parent.width - createNewFolderButton.width - parent.spacing)
                    Accessible.name: qsTr("New folder name")
                    placeholderText: qsTr("New folder name")
                    onAccepted: {
                        if (createNewFolderButton.enabled)
                            createNewFolderButton.clicked()
                    }
                }
                AccessibleButton {
                    id: createNewFolderButton
                    text: qsTr("Create")
                    enabled: newFolderNameField.text.trim().length > 0
                        && newFolderNameField.text !== "." && newFolderNameField.text !== ".."
                        && !newFolderNameField.text.includes("/")
                        && !newFolderNameField.text.includes("\\")
                    onClicked: {
                        if (syncManager.createLocalFolder(localFolderDialog.currentPath, newFolderNameField.text)) {
                            localFolderDialog.enterFolder(newFolderNameField.text)
                            localFolderDialog.showNewFolderRow = false
                            newFolderNameField.text = ""
                        }
                    }
                }
            }

            AccessibleButton {
                id: newFolderButton
                width: parent.width
                text: qsTr("New folder\u2026")
                visible: !localFolderDialog.showNewFolderRow
                onClicked: {
                    localFolderDialog.showNewFolderRow = true
                    newFolderNameField.forceActiveFocus()
                }
            }

            AccessibleButton {
                id: localSelectButton
                width: parent.width
                text: qsTr("Select this folder")
                onClicked: {
                    addDialog.setLocalPath(localFolderDialog.currentPath)
                    localFolderDialog.close()
                }
            }
        }
    }

    AddSyncFolderDialog {
        id: addDialog
        backend: syncManager
        anchors.centerIn: parent
        onLocalBrowserRequested: localFolderDialog.open()
    }
}
