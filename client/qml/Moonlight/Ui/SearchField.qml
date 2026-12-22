pragma Translator: "LauncherSearch"
import QtQuick

TextField {
    id: search
    readonly property bool mirrored: LayoutMirroring.enabled
    property bool clearOnEscape: true
    signal resetRequested()
    placeholderText: qsTr("Search")
    Accessible.name: placeholderText
    leftPadding: mirrored ? height : theme.gap
    rightPadding: mirrored ? theme.gap : height
    function reset() { clear(); forceActiveFocus(); resetRequested() }
    Keys.onEscapePressed: event => {
        event.accepted = clearOnEscape && !!length && !readOnly
        if (event.accepted) reset()
    }
    Button {
        objectName: search.objectName + "Clear"
        focusPolicy: Qt.NoFocus
        height: parent.height
        width: height
        x: search.mirrored ? 0 : search.width - width
        visible: search.length > 0 && !search.readOnly
        theme: search.theme
        text: "×"
        Accessible.name: qsTr("Clear search")
        textOnly: true
        leftPadding: 0
        onClicked: search.reset()
    }
}
