import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.Popup {
    id: toast
    required property Theme theme
    property string message
    property string tone: "accent"
    property int duration: 3000
    function show(text, kind = "accent") {
        message = text
        tone = kind
        open()
        if (duration > 0) timeout.restart()
    }
    focus: false
    modal: false
    padding: theme.gap
    width: Math.min(implicitWidth, parent ? Math.max(1, parent.width - 24) : 400)
    x: parent ? (parent.width - width) / 2 : 0
    y: parent ? Math.max(0, parent.height - height - 24) : 0
    onClosed: timeout.stop()
    Timer { id: timeout; interval: toast.duration; onTriggered: toast.close() }
    background: Rectangle {
        color: toast.theme.surface
        radius: toast.theme.radius
        border.color: toast.theme.tone(toast.tone)
    }
    contentItem: Label {
        theme: toast.theme
        text: toast.message
        wrapMode: Text.Wrap
    }
}
