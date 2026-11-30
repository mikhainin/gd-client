import QtQuick
import QtQuick.Controls

ToolButton {
    id: control
    Accessible.onPressAction: {
        if (control.enabled)
            control.clicked()
    }
    ToolTip.visible: hovered || visualFocus
    ToolTip.delay: 500
    ToolTip.text: text
}
