import QtQuick

// A scene owns its theme. Nothing here reads launcher state or modifies Qt's style.
QtObject {
    property color canvas: "#0e1622"
    property color surface: "#172333"
    property color raised: "#223247"
    property color hover: "#30455d"
    property color line: "#41546b"
    property color text: "#f1f6ff"
    property color muted: "#b0c1d6"
    property color caption: muted
    property color disabled: "#8391a4"
    property color accent: "#66e2c5"
    property color accentText: "#062b28"
    property color focus: "#ffc175"
    property color success: "#72e6ad"
    property color warning: "#ffcb80"
    property color error: "#ff969a"

    property string face: ""
    property int textRenderType: Text.QtRendering
    property string headingFace: face
    property int radius: 10
    property int gap: 12
    property int controlHeight: 44
    property int bodySize: 16
    property int thumbSize: 22
    property bool reducedMotion: false
    property var scaleFor: window => 1
    function typeSize(role, window) {
        const sizes = { display: 2, title: 1.5, heading: 1.125, secondary: 0.94, caption: 0.875, key: 0.875 }
        return Math.round(bodySize * (sizes[role] || 1))
    }

    function px(size, window) { return Math.round(size * scaleFor(window)) }
    function tone(name) {
        switch (name) {
        case "success": return success
        case "warning": return warning
        case "error": return error
        case "muted": return muted
        default: return accent
        }
    }

    // Optional visual delegates. Their parent exposes the live control.
    property Component panelBackground
    property Component fieldBackground
    property Component keyBackground
    property Component buttonBackground
    property Component sliderTrack
    property Component sliderThumb
}
