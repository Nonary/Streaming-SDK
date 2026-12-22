import QtQuick
import QtQuick.Layouts

RowLayout {
    id: pair
    required property Theme theme
    required property string label
    required property string value
    spacing: theme.gap
    Label {
        theme: pair.theme
        role: "secondary"
        text: pair.label
        Layout.fillWidth: true
        wrapMode: Text.Wrap
    }
    Label {
        theme: pair.theme
        text: pair.value
        font.weight: Font.DemiBold
        horizontalAlignment: Text.AlignRight
        Layout.maximumWidth: Math.max(80, pair.width * 0.6)
        wrapMode: Text.Wrap
    }
}
