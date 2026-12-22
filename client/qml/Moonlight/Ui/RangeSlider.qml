import QtQuick
import QtQuick.Templates as T

T.RangeSlider {
    id: range
    required property Theme theme
    activeFocusOnTab: true
    hoverEnabled: true
    implicitWidth: horizontal ? 220 : theme.px(theme.controlHeight, Window.window)
    implicitHeight: horizontal ? theme.px(theme.controlHeight, Window.window) : 220
    padding: theme.px(3, Window.window)
    first.handle: SliderThumb { slider: range; node: range.first }
    second.handle: SliderThumb { slider: range; node: range.second }
    background: Rectangle {
        id: rail
        width: range.horizontal ? range.availableWidth : range.theme.px(8, range.Window.window)
        height: range.horizontal ? range.theme.px(8, range.Window.window) : range.availableHeight
        x: range.leftPadding + (range.availableWidth - width) / 2
        y: range.topPadding + (range.availableHeight - height) / 2
        radius: Math.min(width, height) / 2
        color: range.theme.line
        readonly property real travel: Math.max(0, (range.horizontal ? width : height) - range.first.handle.width)
        readonly property real start: range.first.handle.width / 2 + travel * Math.min(range.first.visualPosition, range.second.visualPosition)
        readonly property real span: travel * Math.abs(range.first.visualPosition - range.second.visualPosition)
        Rectangle {
            x: range.horizontal ? rail.start : 0
            y: range.horizontal ? 0 : rail.start
            width: range.horizontal ? rail.span : rail.width
            height: range.horizontal ? rail.height : rail.span
            color: range.enabled ? range.theme.accent : range.theme.disabled
        }
    }
}
