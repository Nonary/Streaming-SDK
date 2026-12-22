import QtQuick

// The decoration changes on a theme swap. The control and its focus stay put.
Loader {
    required property Item control
    property Component custom
    required property Component fallback
    sourceComponent: custom || fallback
    Accessible.ignored: true
}
