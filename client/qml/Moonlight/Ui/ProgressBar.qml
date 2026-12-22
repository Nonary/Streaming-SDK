import QtQuick
import QtQuick.Templates as T

T.ProgressBar {
    id: progress
    required property Theme theme
    property string tone: "accent"
    implicitWidth: 180
    implicitHeight: theme.px(10, Window.window)
    background: Rectangle {
        color: progress.theme.line
        radius: Math.min(progress.theme.radius, height / 2)
    }
    contentItem: Item {
        clip: true
        Rectangle {
            id: bar
            height: parent.height
            width: (progress.indeterminate ? 0.35 : progress.position) * parent.width
            radius: Math.min(progress.theme.radius, height / 2)
            color: progress.enabled ? progress.theme.tone(progress.tone) : progress.theme.disabled
            property real phase: 0.5
            x: progress.indeterminate ? (parent.width - width) * phase :
               progress.mirrored ? parent.width - width : 0
            SequentialAnimation on phase {
                running: progress.indeterminate && progress.visible && !progress.theme.reducedMotion
                loops: Animation.Infinite
                NumberAnimation { from: 0; to: 1; duration: 750; easing.type: Easing.InOutQuad }
                NumberAnimation { from: 1; to: 0; duration: 750; easing.type: Easing.InOutQuad }
            }
        }
    }
}
