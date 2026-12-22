import QtQuick

Label {
    required property var option
    theme: option.theme
    text: option.text
    color: option.enabled ? theme.text : theme.disabled
    visible: !!text
    leftPadding: !option.mirrored && text ? option.indicator.width + theme.gap : 0
    rightPadding: option.mirrored && text ? option.indicator.width + theme.gap : 0
    verticalAlignment: Text.AlignVCenter
    wrapMode: Text.Wrap
}
