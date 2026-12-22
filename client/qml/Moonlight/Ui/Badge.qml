import QtQuick

Rectangle {
    id: badge
    required property Theme theme
    required property string text
    property string tone: "accent"
    readonly property color ink: theme.tone(tone)
    implicitWidth: caption.implicitWidth + 20
    implicitHeight: caption.implicitHeight + 8
    color: Qt.alpha(ink, 0.12)
    radius: Math.min(height / 2, theme.radius)
    Label {
        id: caption
        anchors.centerIn: parent
        width: Math.max(0, parent.width - 16)
        theme: badge.theme
        role: "caption"
        font.weight: Font.DemiBold
        text: badge.text
        color: badge.ink
        horizontalAlignment: Text.AlignHCenter
        elide: Text.ElideRight
    }
}
