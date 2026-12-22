import QtQuick
import QtQuick.Templates as T

T.Switch {
    id: control
    required property Theme theme
    hoverEnabled: true
    activeFocusOnTab: true
    Accessible.name: text
    implicitWidth: Math.max(implicitIndicatorWidth, implicitContentWidth)
    implicitHeight: Math.max(theme.px(theme.controlHeight, Window.window), implicitContentHeight, implicitIndicatorHeight)
    Keys.onReturnPressed: event => { if (!event.isAutoRepeat) click() }
    Keys.onEnterPressed: event => { if (!event.isAutoRepeat) click() }
    contentItem: OptionLabel { option: control }
    indicator: Rectangle {
        implicitWidth: control.theme.px(48, control.Window.window)
        implicitHeight: control.theme.px(26, control.Window.window)
        x: control.mirrored ? control.width - width : 0
        y: (control.height - height) / 2
        radius: control.theme.radius ? height / 2 : 0
        color: !control.enabled ? control.theme.disabled : control.checked ? control.theme.accent :
               control.hovered ? control.theme.hover : control.theme.raised
        border.width: control.activeFocus ? 2 : 1
        border.color: control.activeFocus ? control.theme.focus : control.checked ? control.theme.accent : control.theme.line
        Rectangle {
            width: parent.height - 8
            height: width
            x: 4 + (parent.width - width - 8) * control.visualPosition
            y: 4
            radius: parent.radius
            color: control.checked ? control.theme.accentText : control.theme.text
            Behavior on x {
                enabled: !control.down && !control.theme.reducedMotion
                NumberAnimation { duration: 110; easing.type: Easing.OutCubic }
            }
        }
    }
}
