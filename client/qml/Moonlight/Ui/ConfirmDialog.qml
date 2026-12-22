import QtQuick
import QtQuick.Layouts
import QtQuick.Controls.Basic as Basic

Basic.Dialog {
    id: dialog
    required property Theme theme
    required property string message
    property string confirmText: qsTr("Confirm")
    property string cancelText: qsTr("Cancel")
    modal: true
    focus: true
    anchors.centerIn: parent
    width: Math.min(430, parent ? Math.max(1, parent.width - 32) : 430)
    padding: theme.gap * 2
    closePolicy: Basic.Popup.CloseOnEscape
    onOpened: cancel.forceActiveFocus()
    header: null
    footer: null
    background: Rectangle {
        color: dialog.theme.surface
        radius: dialog.theme.radius
        border.color: dialog.theme.line
    }
    contentItem: ColumnLayout {
        spacing: dialog.theme.gap
        SectionHeader {
            theme: dialog.theme
            Layout.fillWidth: true
            title: dialog.title
            subtitle: dialog.message
        }
        RowLayout {
            Layout.alignment: Qt.AlignRight
            Button {
                id: cancel
                theme: dialog.theme
                text: dialog.cancelText
                KeyNavigation.right: confirm
                onClicked: dialog.reject()
            }
            Button {
                id: confirm
                theme: dialog.theme
                primary: true
                text: dialog.confirmText
                onClicked: dialog.accept()
            }
        }
    }
}
