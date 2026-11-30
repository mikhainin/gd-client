import QtQuick
import QtQuick.Controls

Dialog {
    id: dialog
    objectName: "addFolderDialog"
    required property var backend
    signal localBrowserRequested()
    readonly property bool validInput: localPathField.text.startsWith("/")
    title: qsTr("Add sync folder")
    modal: true
    padding: 12
    width: Math.min(480, parent.width - 24)
    height: Math.min(implicitHeight, parent.height - 24)
    standardButtons: Dialog.Ok | Dialog.Cancel
    onOpened: displayNameField.forceActiveFocus()
    onClosed: backend.cancelLocalFolderPicker()

    function setLocalPath(path) {
        localPathField.text = path
    }

    function revealField(field) {
        const position = field.mapToItem(form, 0, 0)
        const flickable = scroll.contentItem
        if (position.y < flickable.contentY)
            flickable.contentY = position.y
        else if (position.y + field.height > flickable.contentY + scroll.availableHeight)
            flickable.contentY = position.y + field.height - scroll.availableHeight
    }

    Connections {
        target: dialog.backend
        function onLocalFolderPicked(path) {
            if (dialog.visible)
                dialog.setLocalPath(path)
        }
        function onLocalPickerUnavailable() {
            if (dialog.visible)
                dialog.localBrowserRequested()
        }
    }

    footer: DialogButtonBox {
        Accessible.role: Accessible.Grouping
        Accessible.name: dialog.title
        delegate: AccessibleButton {
            text: DialogButtonBox.buttonRole === DialogButtonBox.AcceptRole ? qsTr("Add") : qsTr("Cancel")
            enabled: DialogButtonBox.buttonRole !== DialogButtonBox.AcceptRole
                || (dialog.validInput && !dialog.backend.busy && !dialog.backend.localPickerLoading)
        }
    }

    onAccepted: {
        backend.addFolder(
            displayNameField.text,
            driveFolderSelection.folderId,
            driveFolderSelection.folderPath,
            localPathField.text,
            ownerUserField.text,
            ownerGroupField.text,
            true)
        displayNameField.text = ""
        driveFolderSelection.reset()
        localPathField.text = ""
    }

    DriveFolderDialog {
        id: driveFolderDialog
        backend: dialog.backend
        parent: dialog.parent
        anchors.centerIn: parent
        onFolderSelected: (folderId, folderPath) => driveFolderSelection.selectFolder(folderId, folderPath)
    }

    contentItem: ScrollView {
        id: scroll
        objectName: "addFolderFormScroll"
        implicitHeight: form.implicitHeight
        contentWidth: availableWidth
        clip: true
        ScrollBar.horizontal.policy: ScrollBar.AlwaysOff

        Column {
            id: form
            Accessible.role: Accessible.Dialog
            Accessible.name: dialog.title
            width: scroll.availableWidth
            spacing: 6

            Label { text: qsTr("Display name (optional):") }
            TextField {
                id: displayNameField
                objectName: "displayNameField"
                width: parent.width
                Accessible.name: qsTr("Display name")
                placeholderText: qsTr("Automatic: remote / local")
                onActiveFocusChanged: {
                    if (activeFocus)
                        dialog.revealField(this)
                }
            }
            DriveFolderSelection {
                id: driveFolderSelection
                width: parent.width
                onBrowseRequested: driveFolderDialog.open()
                onFieldFocused: field => dialog.revealField(field)
            }
            Label { text: qsTr("Local folder:") }
            Row {
                width: parent.width
                spacing: 6
                TextField {
                    id: localPathField
                    objectName: "localPathField"
                    Accessible.name: qsTr("Local path")
                    width: Math.max(0, parent.width - localBrowseButton.width - parent.spacing)
                    placeholderText: qsTr("/home/user/GoogleDrive/Folder")
                    onActiveFocusChanged: {
                        if (activeFocus)
                            dialog.revealField(this)
                    }
                }
                AccessibleButton {
                    id: localBrowseButton
                    objectName: "browseLocalFoldersButton"
                    text: qsTr("Browse\u2026")
                    Accessible.name: qsTr("Browse local folders")
                    enabled: !dialog.backend.localPickerLoading
                    onClicked: dialog.backend.pickLocalFolderNative(localPathField.text)
                    onActiveFocusChanged: {
                        if (activeFocus)
                            dialog.revealField(this)
                    }
                }
            }
            Label {
                width: parent.width
                text: qsTr("Enter an absolute local folder path. Leave the display name blank to use remote / local, or just the remote name when both names match.")
                wrapMode: Text.WordWrap
            }
            Label { text: qsTr("Owner user (optional):") }
            TextField {
                id: ownerUserField
                objectName: "ownerUserField"
                width: parent.width
                Accessible.name: qsTr("Owner user")
                onActiveFocusChanged: {
                    if (activeFocus)
                        dialog.revealField(this)
                }
            }
            Label { text: qsTr("Owner group (optional):") }
            TextField {
                id: ownerGroupField
                objectName: "ownerGroupField"
                width: parent.width
                Accessible.name: qsTr("Owner group")
                onActiveFocusChanged: {
                    if (activeFocus)
                        dialog.revealField(this)
                }
            }
        }
    }
}
