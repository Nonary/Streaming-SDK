import QtQuick

Rectangle {
    id: mark
    required property var option
    property bool radio: false
    readonly property Theme theme: option.theme
    implicitWidth: theme.px(22, Window.window)
    implicitHeight: implicitWidth
    x: option.mirrored ? option.width - width : 0
    y: (option.height - height) / 2
    radius: radio ? width / 2 : Math.min(theme.radius, 5)
    color: !option.enabled ? theme.disabled : option.checked ? theme.accent : option.hovered ? theme.hover : theme.raised
    border.width: option.activeFocus ? 3 : 1
    border.color: option.activeFocus ? theme.focus : option.checked ? theme.accent : theme.line
    Rectangle {
        anchors.centerIn: parent
        width: parent.width / 2
        height: width
        radius: width / 2
        color: mark.theme.accentText
        visible: mark.radio && mark.option.checked
    }
    Text {
        anchors.centerIn: parent
        visible: !mark.radio && mark.option.checkState !== Qt.Unchecked
        text: mark.option.checked ? "✓" : "−"
        color: mark.option.checked ? mark.theme.accentText : mark.theme.text
        font.pixelSize: Math.round(parent.height * 0.77)
        font.bold: true
        Accessible.ignored: true
    }
}
