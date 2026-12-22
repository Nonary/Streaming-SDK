import QtQuick
import QtQuick.Layouts

// Presentation only. Pairing, reachability and actions are decided by the scene.
Button {
    id: host
    required property string status
    property string detail
    property string tone: "muted"
    implicitWidth: 280
    topPadding: theme.gap
    Accessible.description: status + (detail ? ", " + detail : "")
    contentItem: RowLayout {
        spacing: host.theme.gap
        Rectangle {
            implicitWidth: 11; implicitHeight: 11; radius: 6
            color: host.painted ? host.ink : host.theme.tone(host.tone)
            Accessible.ignored: true
        }
        ColumnLayout {
            Layout.fillWidth: true
            spacing: 4
            Label {
                theme: host.theme
                text: host.text
                role: "heading"
                color: host.ink
                Layout.fillWidth: true
                elide: Text.ElideRight
            }
            Label {
                theme: host.theme
                text: host.detail
                visible: !!text
                role: "caption"
                color: host.painted ? host.ink : theme.muted
                Layout.fillWidth: true
                elide: Text.ElideRight
            }
        }
        Label {
            theme: host.theme
            role: "caption"
            text: host.status
            color: host.painted ? host.ink : host.theme.tone(host.tone)
        }
    }
}
