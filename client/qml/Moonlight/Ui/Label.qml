import QtQuick
import QtQuick.Templates as T

T.Label {
    required property Theme theme
    property string role: "body"
    renderType: theme.textRenderType
    textFormat: Text.PlainText
    font.family: role === "title" || role === "heading" || role === "display" ? theme.headingFace : theme.face
    font.pixelSize: theme.typeSize(role, Window.window)
    font.weight: role === "display" || role === "title" ? Font.DemiBold : role === "heading" ? Font.Medium : Font.Normal
    color: !enabled ? theme.disabled : role === "secondary" ? theme.muted : role === "caption" ? theme.caption : theme.text
}
