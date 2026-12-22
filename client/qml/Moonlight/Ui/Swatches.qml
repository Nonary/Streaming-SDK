pragma ComponentBehavior: Bound
import QtQuick

Flow {
    id: swatches
    required property Theme theme
    required property var colors
    property int currentIndex: 0
    readonly property color currentColor: (colors && colors[currentIndex]) || "transparent"
    signal activated(int index, color value)
    spacing: theme.gap / 2
    Repeater {
        model: swatches.colors
        delegate: Button {
            id: sample
            required property int index
            required property string modelData
            theme: swatches.theme
            selected: swatches.currentIndex === index
            width: height
            leftPadding: 0
            Accessible.name: modelData
            Accessible.role: Accessible.RadioButton
            Accessible.checked: selected
            background: Rectangle {
                color: "transparent"
                radius: sample.theme.radius
                border.width: 2
                border.color: sample.activeFocus ? sample.theme.focus : sample.selected ? sample.theme.text :
                              sample.hovered ? sample.theme.muted : "transparent"
                Rectangle {
                    anchors.fill: parent
                    anchors.margins: 5
                    color: sample.modelData
                    radius: Math.max(0, parent.radius - 3)
                }
            }
            onClicked: {
                swatches.currentIndex = index
                swatches.activated(index, swatches.currentColor)
            }
        }
    }
}
