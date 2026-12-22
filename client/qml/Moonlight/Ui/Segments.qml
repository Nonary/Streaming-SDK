pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Layouts

RowLayout {
    id: group
    required property Theme theme
    required property var choices
    property int currentIndex: 0
    signal activated(int index)
    spacing: 4
    uniformCellSizes: true

    function select(index) {
        if (!enabled || index < 0 || index >= buttons.count) return
        currentIndex = index
        buttons.itemAt(index).forceActiveFocus()
        activated(index)
    }
    Repeater {
        id: buttons
        model: group.choices
        delegate: Button {
            required property int index
            required property string modelData
            theme: group.theme
            Layout.fillWidth: true
            Layout.minimumWidth: 0
            leftPadding: theme.gap
            text: modelData
            selected: group.currentIndex === index
            Accessible.role: Accessible.RadioButton
            Accessible.checked: selected
            activeFocusOnTab: activeFocus || selected || group.currentIndex < 0 && index === 0
            onClicked: group.select(index)
            Keys.onLeftPressed: group.select(index + (mirrored ? 1 : -1))
            Keys.onRightPressed: group.select(index + (mirrored ? -1 : 1))
        }
    }
}
