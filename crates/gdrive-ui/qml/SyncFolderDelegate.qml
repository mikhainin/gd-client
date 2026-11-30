import QtQuick
import QtQuick.Controls

Frame {
    id: control
    required property var modelData
    readonly property var folder: modelData
    required property var backend
    property var syncStatus: null
    padding: 12

    contentItem: Column {
        spacing: 6

        Label {
            objectName: "syncFolderName"
            width: parent.width
            text: control.folder.displayName
            textFormat: Text.PlainText
            font.bold: true
            wrapMode: Text.Wrap
        }
        Label {
            objectName: "syncFolderLocalPath"
            width: parent.width
            text: control.folder.localPath
            textFormat: Text.PlainText
            elide: Text.ElideMiddle
            Accessible.name: qsTr("Local folder: %1").arg(text)
            HoverHandler { id: localPathHover }
            ToolTip {
                visible: localPathHover.hovered
                delay: 500
                text: control.folder.localPath
                width: Math.min(implicitWidth, control.width)
                contentItem: Label {
                    text: control.folder.localPath
                    textFormat: Text.PlainText
                    wrapMode: Text.Wrap
                    color: palette.toolTipText
                }
            }
        }
        DriveFolderPath {
            objectName: "configuredDriveFolderPath"
            width: parent.width
            folderId: control.folder.driveFolderId
            folderPath: control.folder.driveFolderPath
        }
        Label {
            objectName: "syncFolderError"
            width: parent.width
            visible: folderStatus.errorText.length > 0
            text: folderStatus.errorText
            textFormat: Text.PlainText
            wrapMode: Text.WrapAnywhere
        }
        Flow {
            objectName: "syncFolderActions"
            width: parent.width
            spacing: 6

            FolderStatusLabel {
                id: folderStatus
                objectName: "syncFolderStatus"
                folderEnabled: control.folder.enabled
                workerRunning: control.folder.running
                connected: control.backend.connected
                authenticationKnown: control.backend.authenticationKnown
                authenticated: control.backend.authenticated
                syncState: control.backend.syncState
                snapshot: control.syncStatus
                width: Math.min(implicitWidth, parent.width)
                wrapMode: Text.Wrap
                height: Math.max(implicitHeight, syncSwitch.implicitHeight)
                verticalAlignment: Text.AlignVCenter
            }
            SyncFolderSwitch {
                id: syncSwitch
                objectName: "syncFolderSwitch"
                text: qsTr("Sync")
                enabled: !control.backend.busy
                Accessible.name: qsTr("Enable sync for %1").arg(control.folder.displayName)
                backendChecked: control.folder.enabled
                onChangeRequested: desired => control.backend.setFolderEnabled(control.folder.id, desired)
            }
            AccessibleButton {
                objectName: "removeSyncFolderButton"
                text: qsTr("Remove")
                Accessible.name: qsTr("Remove sync folder %1").arg(control.folder.displayName)
                enabled: !control.backend.busy
                onClicked: control.backend.removeFolder(control.folder.id)
                ToolTip.visible: hovered || visualFocus
                ToolTip.delay: 500
                ToolTip.text: qsTr("Stop syncing this folder. Local and Drive files are kept.")
            }
        }
    }
}
