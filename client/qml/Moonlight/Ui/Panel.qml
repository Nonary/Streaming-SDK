pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Templates as T

// Use a layout as the single content child. The pane follows its implicit size.
T.Pane {
    id: panel
    required property Theme theme
    property bool raised: false
    padding: theme.px(theme.gap * 1.5, Window.window)
    implicitWidth: contentWidth + leftPadding + rightPadding
    implicitHeight: contentHeight + topPadding + bottomPadding
    background: Decoration {
        control: panel
        custom: panel.theme.panelBackground
        fallback: Rectangle {
            radius: panel.theme.radius
            color: panel.raised ? panel.theme.raised : panel.theme.surface
            border.color: panel.theme.line
        }
    }
}
