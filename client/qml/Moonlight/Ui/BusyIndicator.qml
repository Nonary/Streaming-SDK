pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Templates as T

T.BusyIndicator {
    id: indicator
    required property Theme theme
    implicitHeight: theme.px(30, Window.window)
    implicitWidth: implicitHeight
    Accessible.name: qsTr("Loading")
    contentItem: Item {
        visible: indicator.running
        Repeater {
            model: 8
            delegate: Item {
                required property int index
                anchors.fill: parent
                rotation: index * 45
                Rectangle {
                    anchors.horizontalCenter: parent.horizontalCenter
                    width: Math.max(2, parent.width * 0.13)
                    height: width; radius: width / 2
                    color: indicator.theme.accent
                    opacity: 0.2 + parent.index * 0.11
                }
            }
        }
        RotationAnimation on rotation {
            running: indicator.running && indicator.visible && !indicator.theme.reducedMotion
            from: 0; to: 360; duration: 1000
            loops: Animation.Infinite
        }
    }
}
