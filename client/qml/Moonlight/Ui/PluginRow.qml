import QtQuick
import QtQuick.Layouts

// A scene supplies the one action it wants to expose for this row.
RowLayout {
    id: plugin
    required property Theme theme
    required property string name
    property string version
    property string description
    property string action
    property bool actionEnabled: true
    signal requested()
    spacing: theme.gap
    ColumnLayout {
        Layout.fillWidth: true
        spacing: 4
        Label {
            theme: plugin.theme
            text: plugin.version ? qsTr("%1  ·  %2").arg(plugin.name).arg(plugin.version) : plugin.name
            role: "heading"
            Layout.fillWidth: true
            wrapMode: Text.Wrap
        }
        Label {
            theme: plugin.theme
            text: plugin.description
            role: "caption"
            visible: !!text
            Layout.fillWidth: true
            wrapMode: Text.Wrap
        }
    }
    Button {
        theme: plugin.theme
        text: plugin.action
        visible: !!text
        enabled: plugin.actionEnabled
        Accessible.name: text + " " + plugin.name
        onClicked: plugin.requested()
    }
}
