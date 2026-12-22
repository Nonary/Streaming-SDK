import QtQuick

Rectangle {
    required property Theme theme
    property bool vertical: false
    implicitWidth: vertical ? 1 : 32
    implicitHeight: vertical ? 32 : 1
    color: theme.line
    Accessible.ignored: true
}
