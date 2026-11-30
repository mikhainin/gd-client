import QtQuick
import QtQuick.Controls

ScrollView {
    id: control
    property alias text: message.text
    property real maximumHeight: 120
    implicitHeight: Math.min(message.implicitHeight, Math.max(0, maximumHeight))
    contentWidth: availableWidth
    clip: true
    ScrollBar.horizontal.policy: ScrollBar.AlwaysOff

    Label {
        id: message
        objectName: "statusMessageText"
        width: control.availableWidth
        textFormat: Text.PlainText
        wrapMode: Text.Wrap
    }
}
