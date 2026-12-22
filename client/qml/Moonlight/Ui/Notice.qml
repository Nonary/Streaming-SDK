import QtQuick
import QtQuick.Layouts

Panel {
    id: notice
    required property string message
    property string tone: "accent"
    property string action
    signal requested()
    padding: theme.gap
    background: Rectangle {
        radius: notice.theme.radius
        color: Qt.alpha(notice.theme.tone(notice.tone), 0.09)
        border.color: Qt.alpha(notice.theme.tone(notice.tone), 0.4)
    }
    contentItem: RowLayout {
        spacing: notice.theme.gap
        Label {
            theme: notice.theme
            role: "heading"
            font.bold: true
            color: theme.tone(notice.tone)
            text: notice.tone === "success" ? "✓" : notice.tone === "accent" ? "i" : "!"
            Accessible.ignored: true
        }
        Label {
            Layout.fillWidth: true
            theme: notice.theme
            text: notice.message
            wrapMode: Text.Wrap
        }
        Button {
            theme: notice.theme
            text: notice.action
            visible: !!text
            onClicked: notice.requested()
        }
    }
}
