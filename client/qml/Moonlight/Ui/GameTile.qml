import QtQuick
import QtQuick.Layouts

Button {
    id: game
    // The provider resolves a trusted, local cover. The title always remains available.
    property url cover
    readonly property bool coverReady: art.status === Image.Ready
    property string status
    implicitWidth: 156
    leftPadding: 8
    topPadding: 8
    Accessible.description: status
    contentItem: ColumnLayout {
        spacing: 8
        Item {
            Layout.fillWidth: true
            Layout.preferredHeight: Math.round(game.availableWidth * 1.39)
            Rectangle {
                anchors.fill: parent
                color: game.theme.canvas
                visible: art.status !== Image.Ready
                Label {
                    theme: game.theme
                    anchors.centerIn: parent
                    width: parent.width - 12
                    role: "title"
                    text: game.text
                    wrapMode: Text.Wrap
                    maximumLineCount: 3
                    elide: Text.ElideRight
                    horizontalAlignment: Text.AlignHCenter
                }
            }
            Image {
                id: art
                anchors.fill: parent
                source: game.cover
                asynchronous: true
                sourceSize.width: 480
                fillMode: Image.PreserveAspectCrop
                clip: true
                Accessible.ignored: true
            }
            Rectangle {
                visible: !!game.status
                anchors.bottom: parent.bottom
                width: parent.width
                height: statusText.implicitHeight + 10
                color: game.theme.canvas
                Label {
                    id: statusText
                    width: parent.width - 8
                    anchors.centerIn: parent
                    theme: game.theme
                    role: "caption"
                    text: game.status
                    color: theme.accent
                    horizontalAlignment: Text.AlignHCenter
                    elide: Text.ElideRight
                }
            }
        }
        Label {
            theme: game.theme
            color: game.ink
            font.weight: Font.DemiBold
            text: game.text
            Layout.fillWidth: true
            horizontalAlignment: Text.AlignHCenter
            elide: Text.ElideRight
        }
    }
}
