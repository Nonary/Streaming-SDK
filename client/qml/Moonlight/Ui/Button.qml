pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Templates as T

T.Button {
    id: button
    required property Theme theme
    property bool primary: false
    property bool selected: false
    property bool textOnly: false
    property bool wrapLabel: false
    property string displayText: text
    property bool focusVisible: activeFocus
    readonly property bool painted: primary || selected || checked
    readonly property bool bare: textOnly && !painted && !focusVisible && !hovered
    property color ink: !enabled ? theme.disabled : painted ? theme.accentText : bare ? theme.muted : theme.text

    activeFocusOnTab: true
    hoverEnabled: true
    Accessible.name: text
    font.family: theme.headingFace
    font.pixelSize: theme.typeSize("body", Window.window)
    font.weight: Font.DemiBold
    leftPadding: theme.px(16, Window.window)
    rightPadding: leftPadding
    topPadding: theme.px(6, Window.window)
    bottomPadding: topPadding
    implicitWidth: implicitContentWidth + leftPadding + rightPadding
    implicitHeight: Math.max(theme.px(theme.controlHeight, Window.window),
                             implicitContentHeight + topPadding + bottomPadding)
    contentItem: Text {
        text: button.displayText
        renderType: button.theme.textRenderType
        textFormat: Text.PlainText
        font: button.font
        color: button.ink
        horizontalAlignment: Text.AlignHCenter
        verticalAlignment: Text.AlignVCenter
        wrapMode: button.wrapLabel ? Text.Wrap : Text.NoWrap
        elide: button.wrapLabel ? Text.ElideNone : Text.ElideRight
    }
    background: Decoration {
        control: button
        visible: !button.bare
        custom: button.theme.buttonBackground
        fallback: Component {
            Rectangle {
                radius: button.theme.radius
                color: !button.enabled ? button.theme.raised :
                       button.painted ? button.theme.accent : button.hovered ? button.theme.hover : button.theme.raised
                opacity: button.down ? 0.72 : 1
                border.color: button.activeFocus ? button.theme.focus : button.painted ? button.theme.accent : button.theme.line
                border.width: button.activeFocus ? 2 : 1
            }
        }
    }
    function activateFromKey() { click() }
    Keys.onReturnPressed: event => { if (!event.isAutoRepeat) activateFromKey() }
    Keys.onEnterPressed: event => { if (!event.isAutoRepeat) activateFromKey() }
}
