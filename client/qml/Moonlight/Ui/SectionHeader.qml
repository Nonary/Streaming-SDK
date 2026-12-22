import QtQuick
import QtQuick.Layouts

ColumnLayout {
    id: header
    required property Theme theme
    required property string title
    property string subtitle
    spacing: Math.round(theme.gap / 3)
    Label {
        theme: header.theme
        role: "title"
        text: header.title
        Layout.fillWidth: true
        wrapMode: Text.Wrap
    }
    Label {
        theme: header.theme
        role: "secondary"
        text: header.subtitle
        visible: !!text
        Layout.fillWidth: true
        wrapMode: Text.Wrap
    }
}
