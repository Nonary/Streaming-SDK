import QtQuick

// A cyclic selector suited to a D-pad. A model update never emits an edit.
Button {
    id: choice
    required property var choices
    property int currentIndex: 0
    property bool binary: false
    signal activated(int index)
    readonly property int count: choices ? choices.length : 0
    enabled: count > 0
    text: currentIndex >= 0 && currentIndex < count ? String(choices[currentIndex]) : ""
    displayText: binary ? text : "‹  " + text + "  ›"
    selected: binary && currentIndex === 1
    wrapLabel: true
    Accessible.role: binary ? Accessible.CheckBox : Accessible.Button
    Accessible.checkable: binary
    Accessible.checked: selected

    function step(direction) {
        if (!enabled || count < 2) return
        currentIndex = (currentIndex + direction + count) % count
        activated(currentIndex)
    }
    onClicked: step(1)
    Keys.onLeftPressed: step(mirrored ? 1 : -1)
    Keys.onRightPressed: step(mirrored ? -1 : 1)
}
