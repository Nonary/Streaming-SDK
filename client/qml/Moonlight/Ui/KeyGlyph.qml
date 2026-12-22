pragma ComponentBehavior: Bound
import QtQuick

Item {
    id: glyph
    required property Theme theme
    property string key: ""
    property bool gamepad: false
    readonly property bool drawnShape: gamepad && ["×", "○", "□", "△"].includes(key)
    implicitHeight: theme.px(30, Window.window)
    implicitWidth: gamepad && key.length === 1 ? implicitHeight : Math.max(implicitHeight, label.implicitWidth + theme.px(16, Window.window))
    Decoration {
        anchors.fill: parent
        control: glyph
        custom: glyph.theme.keyBackground
        fallback: Component {
            Rectangle {
                radius: glyph.gamepad ? height / 2 : Math.min(glyph.theme.radius, 6)
                color: glyph.theme.raised
                border.color: glyph.theme.line
            }
        }
    }
    Canvas {
        id: shape
        anchors.fill: parent
        visible: glyph.drawnShape
        onWidthChanged: requestPaint()
        onVisibleChanged: if (visible) requestPaint()
        onHeightChanged: requestPaint()
        readonly property color ink: glyph.theme.accent
        onInkChanged: requestPaint()
        onPaint: {
            var c = getContext("2d"); c.reset(); c.strokeStyle = ink; c.lineWidth = Math.max(1.5, width / 14)
            var a = width * 0.27, b = width * 0.73, mid = width / 2
            c.beginPath()
            if (glyph.key === "×") { c.moveTo(a,a); c.lineTo(b,b); c.moveTo(b,a); c.lineTo(a,b) }
            else if (glyph.key === "□") c.rect(a,a,b-a,b-a)
            else if (glyph.key === "△") { c.moveTo(mid,a); c.lineTo(b,b); c.lineTo(a,b); c.closePath() }
            else c.arc(mid,mid,width * 0.25,0,Math.PI*2)
            c.stroke()
        }
        Connections { target: glyph; function onKeyChanged() { shape.requestPaint() } }
    }
    Label {
        theme: glyph.theme
        id: label; anchors.centerIn: parent; role: "caption"
        color: glyph.theme.accent; font.weight: Font.Bold; font.family: glyph.theme.headingFace; font.pixelSize: glyph.theme.typeSize("key", glyph.Window.window)
        text: glyph.drawnShape ? "" : glyph.key
    }
}
