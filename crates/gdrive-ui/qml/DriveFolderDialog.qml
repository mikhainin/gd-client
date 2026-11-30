import QtQuick
import QtQuick.Controls

Dialog {
    id: dialog
    objectName: "driveFolderDialog"
    title: qsTr("Select Drive folder")
    modal: true
    standardButtons: Dialog.Cancel
    footer: DialogButtonBox {
        Accessible.role: Accessible.Grouping
        Accessible.name: dialog.title
        delegate: AccessibleButton {}
    }
    padding: 12
    width: Math.min(480, parent.width - 24)
    height: Math.min(480, parent.height - 24)

    required property var backend
    property var pathStack: [{ id: "", name: qsTr("My Drive") }]
    readonly property var entries: JSON.parse(backend.driveFoldersJson)
    readonly property bool loading: backend.driveFoldersLoading
    readonly property string errorMessage: backend.driveFoldersError
    signal folderSelected(string folderId, string folderPath)

    function currentFolder() {
        return pathStack[pathStack.length - 1]
    }

    function load() {
        backend.listDriveFolders(currentFolder().id)
    }

    function enterFolder(id, name) {
        pathStack = pathStack.concat([{ id: id, name: name }])
        load()
    }

    function goTo(index) {
        pathStack = pathStack.slice(0, index + 1)
        load()
    }

    onAboutToShow: {
        pathStack = [{ id: "", name: qsTr("My Drive") }]
        load()
    }
    onAboutToHide: backend.cancelDriveFolders()

    Column {
        Accessible.role: Accessible.Dialog
        Accessible.name: dialog.title
        anchors.fill: parent
        spacing: 6

        Flickable {
            id: breadcrumbs
            objectName: "driveFolderBreadcrumbs"
            width: parent.width
            height: breadcrumbRow.implicitHeight
            contentWidth: breadcrumbRow.implicitWidth
            contentHeight: height
            clip: true
            flickableDirection: Flickable.HorizontalFlick
            boundsBehavior: Flickable.StopAtBounds
            function revealCurrentFolder() {
                breadcrumbRow.forceLayout()
                var button = breadcrumbButtons.itemAt(breadcrumbButtons.count - 1)
                if (button)
                    contentX = Math.max(originX, Math.min(button.x,
                        originX + Math.max(0, contentWidth - width)))
            }
            onContentWidthChanged: Qt.callLater(revealCurrentFolder)
            onWidthChanged: Qt.callLater(revealCurrentFolder)
            ScrollBar.horizontal: ScrollBar {}
            Row {
                id: breadcrumbRow
                spacing: 6
                Repeater {
                    id: breadcrumbButtons
                    objectName: "driveFolderBreadcrumbButtons"
                    model: dialog.pathStack
                    delegate: AccessibleToolButton {
                        width: Math.min(implicitWidth, breadcrumbs.width)
                        text: modelData.name
                        Accessible.name: qsTr("Browse %1").arg(modelData.name)
                        onActiveFocusChanged: {
                            if (activeFocus)
                                breadcrumbs.contentX = Math.max(0, Math.min(x,
                                    breadcrumbs.contentWidth - breadcrumbs.width))
                        }
                        onClicked: dialog.goTo(index)
                    }
                }
            }
        }

        Item {
            width: parent.width
            height: Math.max(0, parent.height - breadcrumbs.height - selectButton.height - 2 * parent.spacing)

            ListView {
                id: folderList
                objectName: "driveFolderList"
                anchors.fill: parent
                clip: true
                visible: !dialog.loading && !dialog.errorMessage
                model: dialog.entries
                ScrollBar.vertical: ScrollBar {}
                delegate: ItemDelegate {
                    width: ListView.view.width - (folderList.ScrollBar.vertical.visible ? folderList.ScrollBar.vertical.width : 0)
                    text: modelData.name
                    Accessible.name: qsTr("Open folder %1").arg(modelData.name)
                    Accessible.onPressAction: {
                        if (enabled)
                            clicked()
                    }
                    onClicked: dialog.enterFolder(modelData.id, modelData.name)
                }
            }

            Column {
                anchors.centerIn: parent
                visible: dialog.loading
                BusyIndicator {
                    anchors.horizontalCenter: parent.horizontalCenter
                    running: dialog.loading
                }
                Label {
                    objectName: "driveFoldersLoadingLabel"
                    text: qsTr("Loading Drive folders\u2026")
                }
            }

            Column {
                width: parent.width
                anchors.centerIn: parent
                spacing: 8
                visible: !dialog.loading && dialog.errorMessage.length > 0
                Label {
                    objectName: "driveFoldersErrorLabel"
                    width: parent.width
                    text: dialog.errorMessage
                    wrapMode: Text.WordWrap
                    Accessible.name: text
                }
                AccessibleButton {
                    objectName: "retryDriveFoldersButton"
                    text: qsTr("Retry")
                    onClicked: dialog.load()
                }
            }

            Label {
                objectName: "driveFoldersEmptyLabel"
                anchors.centerIn: parent
                visible: !dialog.loading && !dialog.errorMessage && dialog.entries.length === 0
                width: parent.width
                horizontalAlignment: Text.AlignHCenter
                wrapMode: Text.WordWrap
                text: qsTr("No subfolders here.")
            }
        }

        AccessibleButton {
            id: selectButton
            objectName: "selectDriveFolderButton"
            width: parent.width
            enabled: !dialog.loading && !dialog.errorMessage
            text: qsTr("Select Folder")
            Accessible.name: qsTr("Select this folder")
            Accessible.description: dialog.pathStack.map(entry => entry.name).join("/")
            onClicked: {
                dialog.folderSelected(
                    dialog.currentFolder().id,
                    dialog.pathStack.map(entry => entry.name).join("/"))
                dialog.close()
            }
        }
    }
}
