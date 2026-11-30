import QtQuick
import QtQuick.Controls

Dialog {
    id: dialog
    required property var backend
    title: qsTr("Daemon Logs")
    modal: true
    standardButtons: Dialog.Close
    anchors.centerIn: parent
    padding: 12
    width: Math.min(680, parent.width - 24)
    height: Math.min(440, parent.height - 24)

    onOpened: {
        backend.refreshLogs()
        logText.forceActiveFocus()
    }
    onClosed: backend.cancelLogs()

    Shortcut {
        sequences: [StandardKey.Refresh, "Ctrl+R"]
        enabled: dialog.visible && !dialog.backend.logsLoading
        onActivated: dialog.backend.refreshLogs()
    }

    footer: DialogButtonBox {
        Accessible.role: Accessible.Grouping
        Accessible.name: dialog.title
        delegate: AccessibleButton {}
        AccessibleButton {
            objectName: "refreshLogsButton"
            text: qsTr("Refresh")
            icon.name: "view-refresh"
            enabled: !dialog.backend.logsLoading
            DialogButtonBox.buttonRole: DialogButtonBox.ActionRole
            onClicked: dialog.backend.refreshLogs()
        }
    }

    contentItem: Column {
        Accessible.role: Accessible.Dialog
        Accessible.name: dialog.title
        spacing: 6
        Label {
            width: parent.width
            text: qsTr("Last 200 gdrived.service journal entries from this boot. Refresh to update. Source-run daemon output is not included.")
            wrapMode: Text.WordWrap
        }
        Label {
            objectName: "logsReadState"
            width: parent.width
            visible: text.length > 0
            text: dialog.backend.logsLoading ? qsTr("Loading logs\u2026")
                : dialog.backend.logsError ? dialog.backend.logsError
                : !dialog.backend.logsText ? qsTr("No daemon journal entries found for this boot.") : ""
            textFormat: Text.PlainText
            wrapMode: Text.WordWrap
        }
        ScrollView {
            width: parent.width
            height: Math.max(0, parent.height - y)
            clip: true
            contentWidth: availableWidth
            TextArea {
                id: logText
                objectName: "logsTextArea"
                text: dialog.backend.logsText
                readOnly: true
                selectByMouse: true
                textFormat: TextEdit.PlainText
                wrapMode: TextEdit.WrapAnywhere
                font.family: "monospace"
                Accessible.name: qsTr("Daemon log entries")
            }
        }
    }
}
