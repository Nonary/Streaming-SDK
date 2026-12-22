pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Templates as T

T.Slider {
    id: slider
    required property Theme theme
    activeFocusOnTab: true
    hoverEnabled: true
    implicitWidth: horizontal ? 200 : theme.px(theme.controlHeight, Window.window)
    implicitHeight: horizontal ? theme.px(theme.controlHeight, Window.window) : 200
    padding: theme.px(3, Window.window)

    background: Decoration {
        control: slider
        width: slider.horizontal ? slider.availableWidth : slider.theme.px(8, slider.Window.window)
        height: slider.horizontal ? slider.theme.px(8, slider.Window.window) : slider.availableHeight
        x: slider.leftPadding + (slider.availableWidth - width) / 2
        y: slider.topPadding + (slider.availableHeight - height) / 2
        custom: slider.theme.sliderTrack
        fallback: Component {
            Rectangle {
                radius: Math.min(width, height) / 2
                color: slider.theme.line
                Rectangle {
                    x: slider.horizontal && slider.mirrored ? parent.width - width : 0
                    y: slider.horizontal ? 0 : parent.height - height
                    width: slider.horizontal ? slider.position * parent.width : parent.width
                    height: slider.horizontal ? parent.height : slider.position * parent.height
                    radius: parent.radius
                    color: slider.enabled ? slider.theme.accent : slider.theme.disabled
                }
            }
        }
    }
    handle: SliderThumb { slider: parent; node: parent }
}
