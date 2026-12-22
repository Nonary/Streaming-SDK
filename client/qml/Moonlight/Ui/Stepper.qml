pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Templates as T

T.SpinBox {
    id: stepper
    required property Theme theme
    property string suffix
    activeFocusOnTab: true
    hoverEnabled: true
    implicitWidth: implicitContentWidth + leftPadding + rightPadding
    implicitHeight: Math.max(theme.px(theme.controlHeight, Window.window), implicitContentHeight + 8)
    leftPadding: implicitHeight
    rightPadding: implicitHeight
    function step(forward) {
        const previous = value
        if ("increase" in stepper) {
            if (forward) stepper.increase()
            else stepper.decrease()
        } else {
            // Qt 6.11's SpinBox does not expose increase/decrease to QML.
            const low = Math.min(from, to), high = Math.max(from, to)
            const next = value + (forward === (to >= from) ? stepSize : -stepSize)
            value = next > high ? (wrap ? low : high) : next < low ? (wrap ? high : low) : next
        }
        if (value !== previous) valueModified()
    }
    Keys.onLeftPressed: step(mirrored)
    Keys.onRightPressed: step(!mirrored)
    contentItem: Label {
        theme: stepper.theme
        text: stepper.displayText + stepper.suffix
        horizontalAlignment: Text.AlignHCenter
        verticalAlignment: Text.AlignVCenter
        leftPadding: 8
        rightPadding: 8
        elide: Text.ElideRight
    }
    component Step: Rectangle {
        required property bool plus
        width: stepper.implicitHeight; height: stepper.height
        x: plus !== stepper.mirrored ? stepper.width - width : 0
        color: (plus ? stepper.up.hovered : stepper.down.hovered) ? stepper.theme.hover : stepper.theme.raised
        radius: stepper.theme.radius
        opacity: (plus ? stepper.up.pressed : stepper.down.pressed) ? 0.65 : 1
        Label {
            anchors.centerIn: parent
            theme: stepper.theme
            role: "heading"
            color: enabled ? theme.text : theme.disabled
            text: parent.plus ? "+" : "−"
            Accessible.ignored: true
        }
    }
    up.indicator: Step { plus: true }
    down.indicator: Step { plus: false }
    background: Rectangle {
        color: stepper.theme.canvas
        radius: stepper.theme.radius
        border.color: stepper.activeFocus ? stepper.theme.focus : stepper.theme.line
        border.width: stepper.activeFocus ? 2 : 1
    }
}
