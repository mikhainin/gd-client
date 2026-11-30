import QtQuick
import QtQuick.Controls

TextArea {
    readOnly: true
    selectByMouse: true
    activeFocusOnTab: true
    textFormat: TextEdit.PlainText
    wrapMode: TextEdit.Wrap
    color: palette.windowText
    Accessible.name: text
    padding: 0
    background: null
}
