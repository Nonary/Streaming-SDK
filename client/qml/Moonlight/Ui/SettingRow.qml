import QtQuick
import QtQuick.Layouts

// Place one editor beside the copy, or below it on compact screens.
GridLayout {
    id: row
    required property Theme theme
    required property string title
    property string description
    property bool stacked: width < 340
    columns: stacked ? 1 : 2
    columnSpacing: theme.gap
    rowSpacing: theme.gap / 2
    ColumnLayout {
        Layout.fillWidth: true
        Layout.minimumWidth: 0
        spacing: 3
        Label {
            theme: row.theme
            text: row.title
            Layout.fillWidth: true
            wrapMode: Text.Wrap
        }
        Label {
            theme: row.theme
            text: row.description
            visible: !!text
            role: "caption"
            Layout.fillWidth: true
            wrapMode: Text.Wrap
        }
    }
}
