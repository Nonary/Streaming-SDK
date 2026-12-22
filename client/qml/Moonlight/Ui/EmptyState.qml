import QtQuick
import QtQuick.Layouts

ColumnLayout {
    id: empty
    required property Theme theme
    required property string title
    property string description
    property string action
    signal requested()
    spacing: theme.gap
    Label {
        theme: empty.theme
        role: "heading"
        text: empty.title
        horizontalAlignment: Text.AlignHCenter
        Layout.fillWidth: true
        wrapMode: Text.Wrap
    }
    Label {
        theme: empty.theme
        role: "secondary"
        text: empty.description
        visible: !!text
        horizontalAlignment: Text.AlignHCenter
        Layout.fillWidth: true
        wrapMode: Text.Wrap
    }
    Button {
        theme: empty.theme
        text: empty.action
        visible: !!text
        Layout.alignment: Qt.AlignHCenter
        onClicked: empty.requested()
    }
}
