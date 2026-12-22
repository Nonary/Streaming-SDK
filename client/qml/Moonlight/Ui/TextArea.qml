import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.TextArea {
    id: area
    required property Theme theme
    property bool invalid: false
    implicitWidth: 280
    implicitHeight: Math.max(contentHeight + topPadding + bottomPadding, theme.px(104, Window.window))
    padding: theme.gap
    selectByMouse: true
    wrapMode: TextEdit.Wrap
    textFormat: TextEdit.PlainText
    font.family: theme.face
    font.pixelSize: theme.typeSize("body", Window.window)
    color: enabled ? theme.text : theme.disabled
    placeholderTextColor: theme.muted
    selectionColor: theme.accent
    selectedTextColor: theme.accentText
    background: FieldFrame { field: parent }
}
