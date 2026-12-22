import QtQuick
import QtQuick.Templates as T

// The footer mirrors the shortcuts, but its labels are also mouse targets.
// Clicking one must not move focus off the control it acts on.
T.AbstractButton {
    required property Theme theme
    id: hint
    required property string keyLabel
    property bool gamepad: false
    property bool actionable: true
    focusPolicy: Qt.NoFocus
    hoverEnabled: actionable
    padding: 0
    implicitWidth: contentItem.implicitWidth
    implicitHeight: Math.max(theme.px(40, Window.window), contentItem.implicitHeight)
    Accessible.name: text
    background: null
    contentItem: Row {
        spacing: hint.theme.px(8, hint.Window.window)
        KeyGlyph {
            theme: hint.theme
            anchors.verticalCenter: parent.verticalCenter
            key: hint.keyLabel
            gamepad: hint.gamepad
        }
        Label {
            theme: hint.theme
            anchors.verticalCenter: parent.verticalCenter
            role: "secondary"; font.family: hint.theme.headingFace; font.pixelSize: hint.theme.typeSize("body", hint.Window.window)
            text: hint.text
            color: hint.hovered ? hint.theme.accent : hint.theme.muted
        }
    }
}
