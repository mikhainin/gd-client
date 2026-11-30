import QtQuick
import QtQuick.Controls
import QtTest
import "../../qml"

TestCase {
    id: testCase
    name: "CopyableMessage"
    width: 480
    height: 320
    visible: true
    when: windowShown

    AccessibleButton {
        id: beforeMessage
        y: 160
        text: "Before message"
    }

    CopyableMessage {
        id: message
        width: 240
        text: "<b>OAuth credentials not configured</b>\nRetry after configuring the daemon."
    }

    TextEdit {
        id: pasteTarget
        y: 200
    }

    Component {
        id: statusComponent
        StatusMessageView {
            width: 240
            maximumHeight: 48
        }
    }

    function init() {
        pasteTarget.text = ""
    }

    function test_bounded_status_keeps_the_entire_error_copyable() {
        var view = createTemporaryObject(statusComponent, testCase, {
            text: "<b>folder error</b>: credentials not configured\n".repeat(40)
        })
        verify(view !== null)
        var text = findChild(view, "statusMessageText")
        text.forceActiveFocus()
        keyClick(Qt.Key_A, Qt.ControlModifier)
        keyClick(Qt.Key_C, Qt.ControlModifier)
        pasteTarget.paste()
        compare(pasteTarget.text, view.text)
        verify(view.height <= view.maximumHeight)
        tryVerify(() => view.contentItem.contentY > 0)
    }

    function test_mouse_selection_and_keyboard_copy_preserve_literal_multiline_error() {
        var start = message.positionToRectangle(0)
        var end = message.positionToRectangle(6)
        mousePress(message, start.x + 1, start.y + start.height / 2)
        mouseMove(message, end.x + 1, end.y + end.height / 2)
        mouseRelease(message, end.x + 1, end.y + end.height / 2)
        verify(message.selectedText.length > 0)
        beforeMessage.forceActiveFocus()
        keyClick(Qt.Key_Tab)
        verify(message.activeFocus)
        keyClick(Qt.Key_A, Qt.ControlModifier)
        compare(message.selectedText, message.text)
        keyClick(Qt.Key_C, Qt.ControlModifier)
        pasteTarget.paste()
        compare(pasteTarget.text, message.text)
        keyClick(Qt.Key_Delete)
        keyClick(Qt.Key_A)
        compare(message.text, pasteTarget.text)
    }
}
