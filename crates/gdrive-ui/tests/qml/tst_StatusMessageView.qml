import QtQuick
import QtTest
import "../../qml"

TestCase {
    name: "StatusMessageView"
    width: 480
    height: 320
    visible: true
    when: windowShown

    Component {
        id: component
        StatusMessageView {}
    }

    function test_long_errors_are_bounded_scrollable_and_shrink_after_recovery_data() {
        return [
            {tag: "normal", width: 400, maximumHeight: 96, pointSize: 12},
            {tag: "narrow-large-font", width: 240, maximumHeight: 48, pointSize: 18}
        ]
    }

    function test_long_errors_are_bounded_scrollable_and_shrink_after_recovery(data) {
        const errors = "<b>folder error</b>: credentials not configured\n".repeat(40) + "Final failure"
        var view = createTemporaryObject(component, this, {
            width: data.width,
            maximumHeight: data.maximumHeight,
            text: errors
        })
        verify(view !== null)
        view.font.pointSize = data.pointSize
        tryVerify(() => view.contentHeight > view.availableHeight)
        compare(view.height, data.maximumHeight)
        const text = findChild(view, "statusMessageText")
        compare(text.text, errors)
        compare(text.textFormat, Text.PlainText)
        verify(text.width <= view.availableWidth)
        view.contentItem.contentY = view.contentHeight - view.availableHeight
        tryVerify(() => view.contentItem.contentY > 0
                  && view.contentItem.contentY + view.availableHeight >= view.contentHeight - 1)
        compare(view.height, data.maximumHeight)
        view.text = "Idle"
        tryVerify(() => view.height < data.maximumHeight)
        verify(view.height > 0)
    }
}
