pragma ComponentBehavior: Bound
import QtQuick

// node is the slider itself or one end of a RangeSlider.
Decoration {
    id: thumb
    required property var slider
    required property var node
    control: slider
    width: slider.theme.px(slider.theme.thumbSize, Window.window)
    height: width
    x: slider.leftPadding + (slider.horizontal ? node.visualPosition : 0.5) * (slider.availableWidth - width)
    y: slider.topPadding + (slider.horizontal ? 0.5 : node.visualPosition) * (slider.availableHeight - height)
    custom: slider.theme.sliderThumb
    fallback: Rectangle {
        radius: width / 2
        color: !thumb.enabled ? thumb.slider.theme.disabled :
               thumb.node.pressed ? thumb.slider.theme.accent : thumb.slider.theme.text
        readonly property bool focused: thumb.activeFocus || (thumb.node === thumb.slider && thumb.slider.activeFocus)
        border.color: focused ? thumb.slider.theme.focus : thumb.slider.theme.canvas
        border.width: focused ? 3 : 1
    }
}
