import QtQuick
import QtQuick.Controls
import QtTest
import "../../qml"

TestCase {
    id: testCase
    name: "LogsDialog"
    width: 720
    height: 480
    visible: true
    when: windowShown

    property var dialog: null
    readonly property var testBackend: backend
    property int heartbeats: 0

    Timer {
        interval: 10
        repeat: true
        running: true
        onTriggered: testCase.heartbeats++
    }

    QtObject {
        id: backend
        property string logsText: ""
        property string logsError: ""
        property bool logsLoading: false
        property int requests: 0
        property int cancellations: 0

        function refreshLogs() {
            requests++
            logsLoading = true
            logsError = ""
        }
        function cancelLogs() {
            cancellations++
            logsLoading = false
        }
    }

    Component {
        id: dialogComponent
        LogsDialog {
            backend: testCase.testBackend
            enter: Transition {}
            exit: Transition {}
        }
    }

    function init() {
        backend.logsText = ""
        backend.logsError = ""
        backend.logsLoading = false
        backend.requests = 0
        backend.cancellations = 0
        dialog = createTemporaryObject(dialogComponent, testCase)
        verify(dialog !== null)
        dialog.open()
        tryCompare(dialog, "opened", true)
        compare(backend.requests, 1)
    }

    function cleanup() {
        dialog.close()
    }

    function test_loading_is_responsive_and_close_cancels() {
        verify(!findChild(dialog, "refreshLogsButton").enabled)
        var before = heartbeats
        wait(80)
        verify(heartbeats > before + 2)
        dialog.standardButton(Dialog.Close).Accessible.pressAction()
        tryCompare(dialog, "visible", false, 500)
        compare(backend.cancellations, 1)
        compare(backend.logsLoading, false)
    }

    function test_plain_selectable_logs_empty_and_retry_errors() {
        backend.logsLoading = false
        var state = findChild(dialog, "logsReadState")
        verify(state.text.indexOf("No daemon journal entries") >= 0)
        backend.logsText = "<b>credentials not configured</b>\nsecond entry"
        var text = findChild(dialog, "logsTextArea")
        compare(text.text, backend.logsText)
        compare(text.textFormat, TextEdit.PlainText)
        verify(text.readOnly)
        text.selectAll()
        compare(text.selectedText, backend.logsText)
        backend.logsError = "Reading daemon logs timed out."
        compare(state.text, backend.logsError)
        state.selectAll()
        compare(state.selectedText, backend.logsError)
        compare(text.text, backend.logsText)
        findChild(dialog, "refreshLogsButton").Accessible.pressAction()
        compare(backend.requests, 2)
        verify(backend.logsLoading)
        verify(dialog.visible)
        compare(backend.logsError, "")
        backend.logsLoading = false
        backend.logsText = "recovered"
        compare(text.text, "recovered")
        verify(!state.visible)
    }

    function test_small_large_font_viewer_scrolls_and_keyboard_refreshes() {
        dialog.width = 456
        dialog.height = 296
        dialog.font.pointSize = 18
        backend.logsLoading = false
        backend.logsText = "Long journal entry ".repeat(100)
        var scroll = findChild(dialog, "logsScroll")
        var text = findChild(dialog, "logsTextArea")
        tryVerify(() => scroll.contentHeight > scroll.availableHeight)
        verify(text.font.pointSize >= 18)
        verify(text.width <= scroll.availableWidth)
        text.forceActiveFocus()
        text.cursorPosition = text.length
        tryVerify(() => scroll.contentItem.contentY > 0)
        keyClick(Qt.Key_R, Qt.ControlModifier)
        compare(backend.requests, 2)
        verify(backend.logsLoading)
        keyClick(Qt.Key_R, Qt.ControlModifier)
        compare(backend.requests, 2)
        var close = dialog.standardButton(Dialog.Close)
        verify(close.mapToItem(dialog.contentItem, 0, 0).y >= scroll.height)
        close.Accessible.pressAction()
        tryCompare(dialog, "visible", false)
    }
}
