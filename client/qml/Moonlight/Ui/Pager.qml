import QtQuick
import QtQuick.Layouts

RowLayout {
    id: pages
    required property Theme theme
    required property int count
    property int currentIndex: 0
    signal activated(int index)
    spacing: theme.gap
    onCountChanged: currentIndex = Math.max(0, Math.min(currentIndex, count - 1))
    function turn(delta) {
        if (currentIndex + delta < 0 || currentIndex + delta >= count) return
        currentIndex += delta
        activated(currentIndex)
    }
    Button {
        theme: pages.theme
        text: "‹"
        Accessible.name: qsTr("Previous page")
        enabled: pages.currentIndex > 0
        onClicked: pages.turn(-1)
    }
    Label {
        theme: pages.theme
        text: qsTr("%1 of %2").arg(pages.count ? pages.currentIndex + 1 : 0).arg(pages.count)
        horizontalAlignment: Text.AlignHCenter
        Layout.fillWidth: true
    }
    Button {
        theme: pages.theme
        text: "›"
        Accessible.name: qsTr("Next page")
        enabled: pages.currentIndex + 1 < pages.count
        onClicked: pages.turn(1)
    }
}
