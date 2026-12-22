pragma ComponentBehavior: Bound
import QtQuick

Decoration {
    id: frame
    required property var field
    control: field
    custom: field.theme.fieldBackground
    fallback: Rectangle {
        radius: frame.field.theme.radius
        color: frame.field.theme.canvas
        border.width: frame.field.activeFocus || frame.field.invalid ? 2 : 1
        border.color: frame.field.invalid ? frame.field.theme.error :
                      frame.field.activeFocus ? frame.field.theme.focus : frame.field.theme.line
    }
}
