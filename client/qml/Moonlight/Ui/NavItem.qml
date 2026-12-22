import QtQuick
import QtQuick.Layouts

Button {
    id: entry
    property string prefix
    property string detail
    textOnly: true
    leftPadding: theme.gap
    implicitWidth: 200
    Accessible.description: detail
    Accessible.selected: selected
    contentItem: RowLayout {
        spacing: entry.theme.gap
        Label {
            theme: entry.theme
            role: "caption"
            font.weight: Font.DemiBold
            visible: !!text
            text: entry.prefix
            color: entry.painted ? entry.ink : theme.muted
        }
        Label {
            theme: entry.theme
            text: entry.text
            color: entry.ink
            font.weight: Font.DemiBold
            elide: Text.ElideRight
            Layout.fillWidth: true
        }
        Label {
            theme: entry.theme
            text: entry.detail
            visible: !!text
            role: "caption"
            color: entry.painted ? entry.ink : theme.muted
        }
    }
}
