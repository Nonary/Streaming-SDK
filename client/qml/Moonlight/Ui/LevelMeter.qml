pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Layouts

RowLayout {
    id: meter
    required property Theme theme
    property real level: 0
    property int bars: 24
    spacing: 3
    Accessible.role: Accessible.ProgressBar
    Accessible.description: Math.round(Math.min(1, Math.max(0, level)) * 100) + "%"
    Repeater {
        id: cells
        model: Math.max(1, Math.min(64, meter.bars))
        delegate: Rectangle {
            required property int index
            Layout.fillWidth: true
            Layout.fillHeight: true
            implicitWidth: 7
            implicitHeight: 22
            radius: Math.min(meter.theme.radius, 2)
            readonly property real start: index / cells.count
            color: meter.level <= start ? meter.theme.line :
                   start >= 0.9 ? meter.theme.error : start >= 0.72 ? meter.theme.warning : meter.theme.success
        }
    }
}
