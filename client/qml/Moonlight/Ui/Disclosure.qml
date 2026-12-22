import QtQuick
import QtQuick.Layouts

ColumnLayout {
    id: disclosure
    required property Theme theme
    required property string title
    property bool expanded: false
    default property alias body: details.data
    spacing: theme.gap

    // Explicit data keeps the header outside the collapsible content.
    data: [
        Button {
            id: header
            theme: disclosure.theme
            Layout.fillWidth: true
            text: disclosure.title
            displayText: (disclosure.expanded ? "−   " : "+   ") + text
            // The Windows Qt runtime predates the two expansion properties.
            // Keep the state audible there and use native semantics when present.
            Component.onCompleted: {
                const state = header.Accessible
                if ("expandable" in state && "expanded" in state) {
                    state["expandable"] = true
                    state["expanded"] = Qt.binding(() => disclosure.expanded)
                } else {
                    state.description = Qt.binding(() => disclosure.expanded ? qsTr("Expanded") : qsTr("Collapsed"))
                }
            }
            onClicked: disclosure.expanded = !disclosure.expanded
            Keys.onRightPressed: disclosure.expanded = true
            Keys.onLeftPressed: disclosure.expanded = false
        },
        ColumnLayout {
            id: details
            visible: disclosure.expanded
            Layout.fillWidth: true
            spacing: disclosure.theme.gap
        }
    ]
}
