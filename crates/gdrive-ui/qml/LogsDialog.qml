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

    function revealLogCursor() {
        const cursor = logText.mapToItem(logContent, 0, logText.cursorRectangle.y)
        const flickable = scroll.contentItem
        if (cursor.y < flickable.contentY)
            flickable.contentY = cursor.y
        else if (cursor.y + logText.cursorRectangle.height > flickable.contentY + scroll.availableHeight)
            flickable.contentY = cursor.y + logText.cursorRectangle.height - scroll.availableHeight
    }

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

    contentItem: ScrollView {
        id: scroll
        objectName: "logsScroll"
        contentWidth: availableWidth
        clip: true
        ScrollBar.horizontal.policy: ScrollBar.AlwaysOff

        Column {
            id: logContent
            Accessible.role: Accessible.Dialog
            Accessible.name: dialog.title
            width: scroll.availableWidth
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
                wrapMode: Text.WrapAnywhere
            }
            TextArea {
                id: logText
                objectName: "logsTextArea"
                width: parent.width
                text: dialog.backend.logsText
                readOnly: true
                selectByMouse: true
                textFormat: TextEdit.PlainText
                wrapMode: TextEdit.WrapAnywhere
                font.family: "monospace"
                Accessible.name: qsTr("Daemon log entries")
                onCursorRectangleChanged: {
                    if (activeFocus)
                        dialog.revealLogCursor()
                }
            }
        }
    }
}
