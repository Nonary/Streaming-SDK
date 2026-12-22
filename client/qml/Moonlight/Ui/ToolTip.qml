import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.ToolTip {
    id: tip
    required property Theme theme
    delay: 400
    padding: theme.gap
    width: Math.min(implicitWidth, 360, Math.max(1, (parent && parent.Window.window ? parent.Window.window.width : 400) - 24))
    x: parent ? (parent.width - width) / 2 : 0
    contentItem: Label {
        theme: tip.theme
        text: tip.text
        role: "caption"
        color: theme.text
        wrapMode: Text.Wrap
    }
    background: Rectangle {
        radius: tip.theme.radius
        color: tip.theme.raised
        border.color: tip.theme.line
    }
}
