import QtQuick
import QtQuick.Controls
import QtTest
import "../../qml"

TestCase {
    id: testCase
    name: "UiGuidelines"
    width: 480
    height: 320
    visible: true
    when: windowShown
    readonly property var testBackend: backend

    QtObject {
        id: backend
        property bool busy: false
        property bool localPickerLoading: false
        property bool connected: true
        property bool authenticationKnown: true
        property bool authenticated: true
        property string syncState: "idle"
        property string driveFoldersJson: "[]"
        property string driveFoldersError: ""
        property bool driveFoldersLoading: false
        property var submissions: []
        property int cancellations: 0
        property string removedId: ""
        signal localFolderPicked(string path)
        signal localPickerUnavailable()
        function cancelLocalFolderPicker() { cancellations++ }
        function cancelDriveFolders() {}
        function listDriveFolders(parent) {}
        function pickLocalFolderNative(path) {}
        function setFolderEnabled(id, enabled) {}
        function removeFolder(id) { removedId = id }
        function addFolder(name, id, path, local, user, group, enabled) {
            submissions = submissions.concat([{name: name, local: local, enabled: enabled}])
        }
    }

    Component {
        id: addComponent
        AddSyncFolderDialog {
            backend: testCase.testBackend
            enter: Transition {}
            exit: Transition {}
        }
    }
    Component {
        id: rowComponent
        SyncFolderDelegate {
            width: 260
            backend: testCase.testBackend
            modelData: ({
                id: "folder",
                displayName: "<b>Long folder name</b>".repeat(4),
                localPath: "/home/user/" + "folder".repeat(50),
                driveFolderId: "remote",
                driveFolderPath: "My Drive/" + "folder".repeat(50),
                enabled: true,
                running: true
            })
        }
    }
    Component {
        id: listComponent
        ListView {
            width: 400
            height: 240
            model: [{
                id: "listed",
                displayName: "Listed folder",
                localPath: "/tmp/listed",
                driveFolderId: "remote",
                driveFolderPath: "My Drive/Listed",
                enabled: true,
                running: true
            }]
            delegate: SyncFolderDelegate {
                width: ListView.view.width
                backend: testCase.testBackend
            }
        }
    }
    Component {
        id: toolComponent
        AccessibleToolButton { text: "Refresh" }
    }
    SignalSpy { id: clicks; signalName: "clicked" }

    function init() {
        backend.busy = false
        backend.localPickerLoading = false
        backend.submissions = []
        backend.cancellations = 0
        backend.removedId = ""
    }

    function openAdd() {
        var dialog = createTemporaryObject(addComponent, testCase)
        verify(dialog !== null)
        dialog.open()
        tryCompare(dialog, "opened", true)
        return dialog
    }

    function test_add_validation_focus_and_accessible_submit() {
        var dialog = openAdd()
        var name = findChild(dialog, "displayNameField")
        var local = findChild(dialog, "localPathField")
        var add = dialog.standardButton(Dialog.Ok)
        compare(add.text, "Add")
        verify(name.activeFocus)
        verify(!add.enabled)
        add.Accessible.pressAction()
        compare(backend.submissions.length, 0)
        name.text = "   "
        local.text = "/tmp/documents"
        verify(add.enabled)
        name.text = "Documents"
        local.text = "relative/path"
        verify(!add.enabled)
        local.text = "/tmp/documents"
        verify(add.enabled)
        backend.localPickerLoading = true
        verify(!add.enabled)
        backend.localPickerLoading = false
        backend.busy = true
        verify(!add.enabled)
        backend.busy = false
        add.Accessible.pressAction()
        compare(backend.submissions.length, 1)
        compare(backend.submissions[0].name, "Documents")
        compare(backend.submissions[0].local, "/tmp/documents")
        compare(backend.submissions[0].enabled, true)
        tryCompare(dialog, "visible", false)
        compare(name.text, "")
        compare(local.text, "")
    }

    function test_optional_display_name_data() {
        return [
            {tag: "empty", name: ""},
            {tag: "whitespace", name: "   "}
        ]
    }

    function test_optional_display_name(data) {
        var dialog = openAdd()
        var name = findChild(dialog, "displayNameField")
        name.text = data.name
        findChild(dialog, "localPathField").text = "/tmp/documents"
        var add = dialog.standardButton(Dialog.Ok)
        verify(add.enabled)
        add.Accessible.pressAction()
        compare(backend.submissions.length, 1)
        compare(backend.submissions[0].name, data.name)
        tryCompare(dialog, "visible", false)
    }

    function test_small_add_dialog_scrolls_and_cancel_preserves_fields() {
        var dialog = openAdd()
        var name = findChild(dialog, "displayNameField")
        var local = findChild(dialog, "localPathField")
        name.text = "Pending"
        local.text = "/tmp/pending"
        var scroll = findChild(dialog, "addFolderFormScroll")
        verify(dialog.height <= testCase.height - 24)
        tryVerify(() => scroll.contentHeight > scroll.availableHeight)
        var owner = findChild(dialog, "ownerGroupField")
        owner.forceActiveFocus()
        tryVerify(() => scroll.contentItem.contentY > 0)
        verify(owner.mapToItem(scroll, 0, 0).y + owner.height <= scroll.availableHeight + 1)
        dialog.standardButton(Dialog.Cancel).Accessible.pressAction()
        tryCompare(dialog, "visible", false)
        compare(backend.submissions.length, 0)
        compare(name.text, "Pending")
        compare(local.text, "/tmp/pending")
        compare(backend.cancellations, 1)
    }

    function test_folder_row_scales_and_wraps_actions() {
        var row = createTemporaryObject(rowComponent, testCase)
        verify(row !== null)
        row.font.pointSize = 18
        var name = findChild(row, "syncFolderName")
        var path = findChild(row, "syncFolderLocalPath")
        var actions = findChild(row, "syncFolderActions")
        var remove = findChild(row, "removeSyncFolderButton")
        tryVerify(() => name.lineCount > 1 && remove.y > 0)
        tryVerify(() => row.height >= name.height + path.height + actions.height)
        compare(name.textFormat, Text.PlainText)
        compare(path.textFormat, Text.PlainText)
        verify(path.font.pointSize >= 18)
        verify(remove.x + remove.width <= actions.width)
        remove.Accessible.pressAction()
        compare(backend.removedId, "folder")
    }

    function test_folder_errors_are_literal_wrapped_and_follow_palette() {
        var row = createTemporaryObject(rowComponent, testCase)
        verify(row !== null)
        row.font.pointSize = 18
        row.syncStatus = { syncing: true, errors: ["<b>credentials not configured</b> " + "error".repeat(80)] }
        var error = findChild(row, "syncFolderError")
        var status = findChild(row, "syncFolderStatus")
        compare(status.text, "Sync error")
        compare(error.textFormat, TextEdit.PlainText)
        compare(error.text, row.syncStatus.errors[0])
        error.selectAll()
        compare(error.selectedText, row.syncStatus.errors[0])
        compare(error.color, error.palette.windowText)
        compare(status.color, status.palette.windowText)
        tryVerify(() => error.lineCount > 1 && row.height >= error.y + error.height)
        verify(error.width <= row.availableWidth)
        row.syncStatus = { syncing: false, errors: [] }
        compare(status.text, "Idle")
        verify(!error.visible)
    }

    function test_drive_controls_scroll_into_view_on_tab_data() {
        return [
            {tag: "browse", controlName: "browseDriveFoldersButton", tabs: 1},
            {tag: "advanced", controlName: "advancedDriveFolderToggle", tabs: 2}
        ]
    }

    function test_drive_controls_scroll_into_view_on_tab(data) {
        var dialog = openAdd()
        dialog.height = 220
        dialog.font.pointSize = 18
        var scroll = findChild(dialog, "addFolderFormScroll")
        var control = findChild(dialog, data.controlName)
        waitForRendering(control)
        verify(control.mapToItem(scroll, 0, 0).y + control.height > scroll.availableHeight,
               "Control should initially be clipped in the short, large-font dialog")
        findChild(dialog, "displayNameField").forceActiveFocus()
        for (var i = 0; i < data.tabs; i++)
            keyClick(Qt.Key_Tab)
        verify(control.activeFocus)
        tryVerify(() => {
            var y = control.mapToItem(scroll, 0, 0).y
            return y >= 0 && y + control.height <= scroll.availableHeight + 1
        })
        dialog.standardButton(Dialog.Cancel).Accessible.pressAction()
        tryCompare(dialog, "visible", false)
        compare(backend.submissions.length, 0)
    }

    function test_toolbar_accessible_and_keyboard_activation() {
        var tool = createTemporaryObject(toolComponent, testCase)
        verify(tool !== null)
        clicks.target = tool
        clicks.clear()
        tool.enabled = false
        tool.Accessible.pressAction()
        compare(clicks.count, 0)
        tool.enabled = true
        tool.Accessible.pressAction()
        compare(clicks.count, 1)
        tool.forceActiveFocus()
        keyClick(Qt.Key_Space)
        compare(clicks.count, 2)
        clicks.target = null
    }

    function test_local_browse_scrolls_into_view_on_reverse_tab() {
        var dialog = openAdd()
        dialog.height = 220
        dialog.font.pointSize = 18
        var scroll = findChild(dialog, "addFolderFormScroll")
        var browse = findChild(dialog, "browseLocalFoldersButton")
        waitForRendering(browse)
        findChild(dialog, "ownerGroupField").forceActiveFocus()
        keyClick(Qt.Key_Tab, Qt.ShiftModifier)
        verify(findChild(dialog, "ownerUserField").activeFocus)
        verify(browse.mapToItem(scroll, 0, 0).y < 0,
               "Browse should initially be above the viewport")
        keyClick(Qt.Key_Tab, Qt.ShiftModifier)
        verify(browse.activeFocus)
        tryVerify(() => {
            var y = browse.mapToItem(scroll, 0, 0).y
            return y >= 0 && y + browse.height <= scroll.availableHeight + 1
        })
        dialog.standardButton(Dialog.Cancel).Accessible.pressAction()
        tryCompare(dialog, "visible", false)
        compare(backend.submissions.length, 0)
    }

    function test_list_injects_folder_data_into_required_delegate_property() {
        var list = createTemporaryObject(listComponent, testCase)
        verify(list !== null)
        tryCompare(list, "count", 1)
        tryVerify(() => list.itemAtIndex(0) !== null)
        var row = list.itemAtIndex(0)
        compare(findChild(row, "syncFolderName").text, "Listed folder")
        compare(findChild(row, "syncFolderLocalPath").text, "/tmp/listed")
        var remove = findChild(row, "removeSyncFolderButton")
        compare(remove.Accessible.name, "Remove sync folder Listed folder")
        remove.Accessible.pressAction()
        compare(backend.removedId, "listed")
    }
}
