pragma ComponentBehavior: Bound
import QtQuick

Flow {
    id: path
    required property Theme theme
    required property var labels
    signal requested(int index)
    spacing: 2
    Repeater {
        model: path.labels
        delegate: Row {
            required property int index
            required property string modelData
            Button {
                theme: path.theme
                text: parent.modelData
                textOnly: true
                leftPadding: 8
                enabled: parent.index !== path.labels.length - 1
                onClicked: path.requested(parent.index)
            }
            Label {
                theme: path.theme
                text: "›"
                visible: parent.index !== path.labels.length - 1
                anchors.verticalCenter: parent.verticalCenter
                role: "secondary"
                Accessible.ignored: true
            }
        }
    }
}
