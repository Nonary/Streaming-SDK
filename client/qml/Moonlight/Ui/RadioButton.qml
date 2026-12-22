import QtQuick
import QtQuick.Templates as T

T.RadioButton {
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
    indicator: Mark { option: control; radio: true }
}
