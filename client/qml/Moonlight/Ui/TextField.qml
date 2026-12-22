import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.TextField {
    id: field
    required property Theme theme
    property bool invalid: false
    implicitWidth: 240
    implicitHeight: Math.max(contentHeight + 14, theme.px(theme.controlHeight, Window.window))
    leftPadding: theme.gap
    rightPadding: theme.gap
    selectByMouse: true
    font.family: theme.face
    font.pixelSize: theme.typeSize("body", Window.window)
    color: enabled ? theme.text : theme.disabled
    placeholderTextColor: theme.muted
    selectionColor: theme.accent
    selectedTextColor: theme.accentText
    background: FieldFrame { field: parent }
}
