import QtQuick
import QtQuick.Controls
import QtTest
import "../../qml"

TestCase {
    id: testCase
    name: "DriveFolderDialog"
    width: 720
    height: 480
    visible: true
    when: windowShown

    property var dialog: null
    readonly property var testBackend: backend
    property int heartbeats: 0

    DriveFolderSelection {
        id: selectedFolder
        width: parent.width
    }

    Connections {
        target: testCase.dialog
        function onFolderSelected(folderId, folderPath) {
            selectedFolder.selectFolder(folderId, folderPath)
        }
    }

    Component {
        id: configuredPathComponent
        DriveFolderPath { width: 160 }
    }

    Timer {
        interval: 10
        repeat: true
        running: true
        onTriggered: testCase.heartbeats++
    }

    QtObject {
        id: backend
        property string driveFoldersJson: "[]"
        property string driveFoldersError: ""
        property bool driveFoldersLoading: false
        property int generation: 0
        property int requests: 0
        property string parentId: ""

        function listDriveFolders(parent) {
            generation++
            requests++
            parentId = parent
            driveFoldersJson = "[]"
            driveFoldersError = ""
            driveFoldersLoading = true
        }

        function cancelDriveFolders() {
            generation++
            driveFoldersLoading = false
        }

        function complete(requestGeneration, rows, error) {
            if (requestGeneration !== generation)
                return
            driveFoldersJson = JSON.stringify(rows)
            driveFoldersError = error || ""
            driveFoldersLoading = false
        }
    }

    Component {
        id: dialogComponent
        DriveFolderDialog {
            backend: testCase.testBackend
            enter: Transition {}
            exit: Transition {}
        }
    }

    SignalSpy {
        id: selection
        signalName: "folderSelected"
    }

    SignalSpy {
        id: acceptance
        signalName: "accepted"
    }

    function init() {
        selectedFolder.reset()
        backend.driveFoldersJson = "[]"
        backend.driveFoldersError = ""
        backend.driveFoldersLoading = false
        backend.requests = 0
        dialog = createTemporaryObject(dialogComponent, testCase)
        verify(dialog !== null)
        selection.target = dialog
        selection.clear()
        acceptance.target = dialog
        acceptance.clear()
        dialog.open()
        tryCompare(dialog, "opened", true)
        compare(backend.requests, 1)
    }

    function cleanup() {
        if (dialog)
            dialog.close()
        selection.target = null
        acceptance.target = null
    }

    function test_loading_keeps_event_loop_and_cancel_responsive() {
        compare(dialog.loading, true)
        verify(findChild(dialog, "driveFoldersLoadingLabel").visible)
        verify(!findChild(dialog, "driveFoldersEmptyLabel").visible)
        verify(!findChild(dialog, "selectDriveFolderButton").enabled)
        var before = heartbeats
        wait(80)
        verify(heartbeats > before + 2, "GUI heartbeat stopped during pending request")
        var start = Date.now()
        mouseClick(dialog.standardButton(Dialog.Cancel))
        tryCompare(dialog, "visible", false, 500)
        verify(Date.now() - start < 500, "Cancel did not respond promptly")
        compare(backend.driveFoldersLoading, false)
    }

    function test_error_is_not_empty_and_retry_recovers() {
        backend.complete(backend.generation, [], "Drive request timed out")
        verify(findChild(dialog, "driveFoldersErrorLabel").visible)
        compare(findChild(dialog, "driveFoldersErrorLabel").text, "Drive request timed out")
        var error = findChild(dialog, "driveFoldersErrorLabel")
        error.selectAll()
        compare(error.selectedText, "Drive request timed out")
        verify(!findChild(dialog, "driveFoldersEmptyLabel").visible)
        verify(!findChild(dialog, "selectDriveFolderButton").enabled)
        var retry = findChild(dialog, "retryDriveFoldersButton")
        waitForRendering(retry)
        mouseClick(retry)
        compare(backend.requests, 2)
        compare(dialog.loading, true)
        compare(dialog.errorMessage, "")
        backend.complete(backend.generation, [], "")
        verify(findChild(dialog, "driveFoldersEmptyLabel").visible)
        verify(findChild(dialog, "selectDriveFolderButton").enabled)
    }

    function test_accessible_press_respects_enabled_and_selects_once() {
        var select = findChild(dialog, "selectDriveFolderButton")
        select.Accessible.pressAction()
        compare(selection.count, 0)
        backend.complete(backend.generation, [], "")
        select.Accessible.pressAction()
        compare(selection.count, 1)
        compare(selection.signalArguments[0][0], "")
    }

    function test_accessible_cancel_during_loading() {
        dialog.standardButton(Dialog.Cancel).Accessible.pressAction()
        tryCompare(dialog, "visible", false, 500)
        compare(backend.driveFoldersLoading, false)
    }

    function test_standard_accept_emits_once_from_accessibility() {
        dialog.standardButtons = Dialog.Ok | Dialog.Cancel
        var button = dialog.standardButton(Dialog.Ok)
        verify(button !== null)
        button.Accessible.pressAction()
        compare(acceptance.count, 1)
        tryCompare(dialog, "visible", false)
    }

    function test_root_and_nested_selection_values() {
        backend.complete(backend.generation, [], "")
        var select = findChild(dialog, "selectDriveFolderButton")
        waitForRendering(select)
        mouseClick(select)
        compare(selection.count, 1)
        compare(selection.signalArguments[0][0], "")
        compare(selection.signalArguments[0][1], "My Drive")
        compare(findChild(selectedFolder, "driveFolderPathField").text, "My Drive")
        compare(selectedFolder.folderId, "")
        dialog.open()
        tryCompare(dialog, "opened", true)
        backend.complete(backend.generation, [{id: "child", name: "Projects"}], "")
        var list = findChild(dialog, "driveFolderList")
        tryCompare(list, "count", 1)
        var delegate = list.itemAtIndex(0)
        verify(delegate !== null)
        verify(delegate.visible)
        verify(delegate.width > 0 && delegate.height > 0)
        waitForRendering(delegate)
        mouseClick(delegate)
        compare(backend.parentId, "child")
        compare(dialog.pathStack.length, 2)
        backend.complete(backend.generation, [], "")
        mouseClick(findChild(dialog, "selectDriveFolderButton"))
        compare(selection.count, 2)
        compare(selection.signalArguments[1][0], "child")
        compare(selection.signalArguments[1][1], "My Drive/Projects")
        compare(findChild(selectedFolder, "driveFolderPathField").text, "My Drive/Projects")
        compare(selectedFolder.folderId, "child")
        verify(!findChild(selectedFolder, "driveFolderIdField").visible)
    }

    function test_manual_id_invalidates_path_and_reselection_restores_it() {
        dialog.close()
        tryCompare(dialog, "visible", false)
        selectedFolder.selectFolder("child", "My Drive/Projects")
        var advanced = findChild(selectedFolder, "advancedDriveFolderToggle")
        advanced.Accessible.pressAction()
        var idField = findChild(selectedFolder, "driveFolderIdField")
        verify(idField.visible)
        compare(idField.text, "child")
        idField.forceActiveFocus()
        keySequence("Ctrl+A")
        keyClick(Qt.Key_X)
        compare(selectedFolder.folderId, "x")
        compare(selectedFolder.folderPath, "")
        compare(findChild(selectedFolder, "driveFolderPathField").text,
                "Drive path unavailable; reselect folder")
        keySequence("Ctrl+A")
        keyClick(Qt.Key_Backspace)
        compare(selectedFolder.folderId, "")
        compare(findChild(selectedFolder, "driveFolderPathField").text, "My Drive")
        selectedFolder.selectFolder("other", "My Drive/Other")
        compare(idField.text, "other")
        verify(!idField.visible)
        compare(findChild(selectedFolder, "driveFolderPathField").text, "My Drive/Other")
        selectedFolder.reset()
        compare(selectedFolder.folderPath, "")
        compare(idField.text, "")
        compare(findChild(selectedFolder, "driveFolderPathField").text, "My Drive")
    }

    function test_cancel_browsing_preserves_previous_selection() {
        selectedFolder.selectFolder("saved", "My Drive/Saved")
        dialog.enterFolder("unsaved", "Unsaved")
        dialog.standardButton(Dialog.Cancel).Accessible.pressAction()
        tryCompare(dialog, "visible", false)
        compare(selectedFolder.folderId, "saved")
        compare(selectedFolder.folderPath, "My Drive/Saved")
    }

    function test_configured_path_display_data() {
        return [
            {tag: "legacy root", id: "", path: "", expected: "My Drive"},
            {tag: "explicit root", id: "root", path: "Old root name", expected: "My Drive"},
            {tag: "legacy non-root", id: "opaque-id", path: "",
                expected: "Drive path unavailable; reselect folder"},
            {tag: "saved", id: "opaque-id", path: "My Drive/Parent/Selected",
                expected: "My Drive/Parent/Selected"},
            {tag: "literal names", id: "opaque-id", path: "My Drive/<b>Photos & files</b>",
                expected: "My Drive/<b>Photos & files</b>"}
        ]
    }

    function test_configured_path_display(data) {
        var label = createTemporaryObject(configuredPathComponent, testCase,
            {folderId: data.id, folderPath: data.path})
        verify(label !== null)
        compare(label.text, data.expected)
        compare(label.Accessible.name, data.expected)
        compare(label.textFormat, Text.PlainText)
    }

    function test_long_path_tooltip_wraps_within_window() {
        dialog.close()
        tryCompare(dialog, "visible", false)
        var path = "My Drive/" + "LongFolderName".repeat(40) + "/Photos"
        var label = createTemporaryObject(configuredPathComponent, testCase,
            {folderId: "opaque-id", folderPath: path, y: selectedFolder.height + 20})
        verify(label !== null)
        mouseMove(label, label.width / 2, label.height / 2)
        var tooltip = findChild(label, "driveFolderPathToolTip")
        verify(tooltip !== null)
        tryCompare(tooltip, "visible", true)
        tryCompare(tooltip, "opened", true)
        verify(tooltip.width <= testCase.width - 24)
        compare(tooltip.contentItem.text, path)
        compare(tooltip.contentItem.wrapMode, Text.Wrap)
        compare(tooltip.contentItem.textFormat, Text.PlainText)
        tryVerify(() => tooltip.contentItem.lineCount > 1)
        verify(!tooltip.contentItem.truncated)
    }

    function test_breadcrumb_navigation_discards_superseded_reply() {
        var old = backend.generation
        dialog.enterFolder("child", "Projects")
        var childRequest = backend.generation
        dialog.goTo(0)
        compare(backend.parentId, "")
        backend.complete(old, [{id: "obsolete", name: "Old"}], "")
        backend.complete(childRequest, [], "obsolete error")
        compare(dialog.loading, true)
        compare(dialog.errorMessage, "")
        backend.complete(backend.generation, [], "")
        compare(dialog.entries.length, 0)
        compare(dialog.currentFolder().id, "")
    }

    function test_long_breadcrumbs_scroll_without_overlapping_folder_list() {
        for (var i = 0; i < 5; i++)
            dialog.enterFolder("child" + i, "Long folder name " + i)
        backend.complete(backend.generation, [], "")
        var breadcrumbs = findChild(dialog, "driveFolderBreadcrumbs")
        var list = findChild(dialog, "driveFolderList")
        var select = findChild(dialog, "selectDriveFolderButton")
        tryVerify(() => breadcrumbs.contentWidth > breadcrumbs.width)
        compare(breadcrumbs.clip, true)
        verify(list.height > 0)
        verify(select.y >= breadcrumbs.y + breadcrumbs.height)
        compare(select.text, "Select Folder")
        select.forceActiveFocus()
        keyClick(Qt.Key_Space)
        compare(selection.count, 1)
        compare(selection.signalArguments[0][0], "child4")
    }

    function test_close_and_reopen_rejects_late_results() {
        var old = backend.generation
        dialog.close()
        tryCompare(dialog, "visible", false)
        dialog.open()
        tryCompare(dialog, "opened", true)
        backend.complete(old, [{id: "stale", name: "Stale"}], "")
        compare(dialog.loading, true)
        compare(dialog.entries.length, 0)
        backend.complete(backend.generation, [{id: "new", name: "New"}], "")
        compare(dialog.entries[0].id, "new")
    }

    function test_pointer_navigation_reveals_current_breadcrumb() {
        var breadcrumbs = findChild(dialog, "driveFolderBreadcrumbs")
        var list = findChild(dialog, "driveFolderList")
        var buttons = findChild(dialog, "driveFolderBreadcrumbButtons")
        for (var i = 0; i < 5; i++) {
            var name = "Nested folder " + i
            backend.complete(backend.generation, [{id: "child" + i, name: name}], "")
            tryCompare(list, "count", 1)
            var entry = list.itemAtIndex(0)
            verify(entry !== null)
            waitForRendering(entry)
            mouseClick(entry)
            compare(dialog.currentFolder().name, name)
            tryVerify(() => {
                var current = buttons.itemAt(buttons.count - 1)
                if (!current)
                    return false
                if (current.text !== name)
                    return false
                if (current.x <= 0)
                    return false
                var x = current.mapToItem(breadcrumbs, 0, 0).x
                return x >= -1 && x + current.width <= breadcrumbs.width + 1
            })
        }
        verify(breadcrumbs.contentWidth > breadcrumbs.width)
        verify(breadcrumbs.contentX > breadcrumbs.originX)
        dialog.goTo(0)
        tryVerify(() => Math.abs(breadcrumbs.contentX - breadcrumbs.originX) < 1)
    }
}
