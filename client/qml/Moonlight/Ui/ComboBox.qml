pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.ComboBox {
    id: picker
    required property Theme theme
    property bool invalid: false
    implicitWidth: Math.max(160, implicitContentWidth + leftPadding + rightPadding)
    implicitHeight: Math.max(theme.px(theme.controlHeight, Window.window), implicitContentHeight)
    hoverEnabled: true
    activeFocusOnTab: true
    leftPadding: mirrored ? theme.gap * 3 : theme.gap
    rightPadding: mirrored ? theme.gap : theme.gap * 3
    font.family: theme.face
    font.pixelSize: theme.typeSize("body", Window.window)
    palette.text: enabled ? theme.text : theme.disabled
    palette.buttonText: enabled ? theme.text : theme.disabled
    palette.window: theme.surface
    palette.mid: theme.line
    palette.highlight: theme.accent
    palette.highlightedText: theme.accentText
    background: FieldFrame { field: picker }
    indicator: Label {
        theme: picker.theme
        x: picker.mirrored ? theme.gap : picker.width - width - theme.gap
        y: (picker.height - height) / 2
        text: picker.popup.visible ? "▴" : "▾"
        color: theme.accent
        Accessible.ignored: true
    }
    delegate: Basic.ItemDelegate {
        id: option
        required property int index
        width: picker.popup.width
        implicitHeight: picker.theme.px(picker.theme.controlHeight, picker.Window.window)
        text: picker.textAt(index)
        hoverEnabled: true
        highlighted: picker.highlightedIndex === index
        contentItem: Label {
            theme: picker.theme
            text: option.text
            color: option.highlighted ? theme.accentText : theme.text
            elide: Text.ElideRight
            verticalAlignment: Text.AlignVCenter
        }
        background: Rectangle {
            color: option.highlighted ? picker.theme.accent : option.hovered ? picker.theme.hover : picker.theme.surface
        }
    }

    // One controller pulse can move focus during its press. Never let its
    // matching release commit a second selection or close the new popup.
    function confirmChoice() {
        if (!enabled || !count) return
        if (!popup.visible) { popup.open(); return }
        const choice = highlightedIndex
        popup.close()
        if (choice >= 0 && choice < count) {
            currentIndex = choice
            activated(choice)
        }
    }
    function confirmKey(event) {
        event.accepted = !editable
        if (event.accepted && !event.isAutoRepeat) confirmChoice()
    }
    Keys.onReturnPressed: event => confirmKey(event)
    Keys.onEnterPressed: event => confirmKey(event)
    Keys.onSpacePressed: event => confirmKey(event)
    Keys.onReleased: event => {
        event.accepted = !editable && [Qt.Key_Return, Qt.Key_Enter, Qt.Key_Space].includes(event.key)
    }
}
