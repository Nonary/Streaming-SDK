import QtQuick
import QtQuick.Layouts

ColumnLayout {
    id: metric
    required property Theme theme
    required property string label
    required property string value
    property string unit
    property string tone
    spacing: 2
    Label {
        theme: metric.theme
        text: metric.label
        role: "caption"
        wrapMode: Text.Wrap
        Layout.fillWidth: true
    }
    RowLayout {
        spacing: 6
        Label {
            theme: metric.theme
            role: "display"
            color: metric.tone ? theme.tone(metric.tone) : theme.text
            text: metric.value
            Layout.alignment: Qt.AlignBaseline
        }
        Label {
            theme: metric.theme
            text: metric.unit
            visible: !!text
            role: "secondary"
            Layout.alignment: Qt.AlignBaseline
        }
    }
}
