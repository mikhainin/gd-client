import QtQuick
import QtQuick.Controls

Column {
    id: control
    property string folderId: ""
    property string folderPath: ""
    signal browseRequested()
    signal fieldFocused(Item field)
    spacing: 6

    onFolderIdChanged: folderPath = ""

    function selectFolder(id, path) {
        folderId = id
        folderPath = path
        advanced.checked = false
    }

    function reset() {
        folderId = ""
        folderPath = ""
        advanced.checked = false
    }

    Label { text: qsTr("Drive folder:") }
    Row {
        width: parent.width
        spacing: 6
        DriveFolderPath {
            objectName: "driveFolderPathField"
            width: Math.max(0, parent.width - browseButton.width - parent.spacing)
            anchors.verticalCenter: parent.verticalCenter
            folderId: control.folderId
            folderPath: control.folderPath
        }
        AccessibleButton {
            id: browseButton
            objectName: "browseDriveFoldersButton"
            text: qsTr("Browse\u2026")
            Accessible.name: qsTr("Browse Drive folders")
            onClicked: control.browseRequested()
            onActiveFocusChanged: {
                if (activeFocus)
                    control.fieldFocused(browseButton)
            }
        }
    }
    CheckBox {
        id: advanced
        objectName: "advancedDriveFolderToggle"
        width: parent.width
        text: qsTr("Advanced: enter Drive folder ID")
        onActiveFocusChanged: {
            if (activeFocus)
                control.fieldFocused(advanced)
        }
        contentItem: Label {
            text: advanced.text
            leftPadding: advanced.mirrored ? 0 : advanced.indicator.width + advanced.spacing
            rightPadding: advanced.mirrored ? advanced.indicator.width + advanced.spacing : 0
            verticalAlignment: Text.AlignVCenter
            wrapMode: Text.WordWrap
        }
        Accessible.onPressAction: {
            if (enabled)
                toggle()
        }
    }
    Column {
        width: parent.width
        visible: advanced.checked
        spacing: 6
        Label {
            width: parent.width
            text: qsTr("Drive folder ID (empty for My Drive)")
            wrapMode: Text.WordWrap
        }
        TextField {
            id: folderIdField
            objectName: "driveFolderIdField"
            width: parent.width
            Accessible.name: qsTr("Drive folder id")
            text: control.folderId
            onTextEdited: control.folderId = text
            onActiveFocusChanged: {
                if (activeFocus)
                    control.fieldFocused(folderIdField)
            }
        }
    }
}
