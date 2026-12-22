pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Layouts

// Each segment carries a label, a nonnegative value and an optional tone.
ColumnLayout {
    id: chart
    required property Theme theme
    required property var segments
    property string unit
    readonly property var parts: (segments || []).filter(s => s && Number.isFinite(s.value) && s.value >= 0)
    readonly property real total: parts.reduce((sum, s) => sum + s.value, 0)
    spacing: theme.gap
    Rectangle {
        Layout.fillWidth: true
        implicitHeight: chart.theme.px(12, chart.Window.window)
        color: chart.theme.line
        Row {
            anchors.fill: parent
            Repeater {
                model: chart.parts
                delegate: Rectangle {
                    required property var modelData
                    height: parent.height
                    width: chart.total > 0 ? parent.width * modelData.value / chart.total : 0
                    color: chart.theme.tone(modelData.tone || "accent")
                    Accessible.ignored: true
                }
            }
        }
    }
    Repeater {
        model: chart.parts
        delegate: RowLayout {
            id: part
            required property var modelData
            Layout.fillWidth: true
            spacing: chart.theme.gap
            Rectangle {
                implicitWidth: 10; implicitHeight: 10; radius: 3
                color: chart.theme.tone(part.modelData.tone || "accent")
            }
            KeyValue {
                Layout.fillWidth: true
                theme: chart.theme
                label: part.modelData.label
                value: part.modelData.value + (chart.unit ? " " + chart.unit : "")
            }
        }
    }
}
