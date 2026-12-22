pragma ComponentBehavior: Bound
pragma Translator: "PluginConfigPane"
import QtQuick
import QtQuick.Layouts

// One snapshot of a plugin-settings/1 page. The caller owns reads and commits.
// Changing the theme keeps the snapshot, the draft and the focused control.
ColumnLayout {
    id: form
    required property Theme theme
    property var px: size => theme.px(size, Window.window)
    property real choiceWidth: Math.max(96, width * 0.42)
    signal navigate(int direction)
    signal accepted()
    property var draft: ({})
    property var schema: []
    property var original: ({})
    property bool resetRequested: false
    readonly property bool dirty: resetRequested ||
        schema.some(s => draft[s.key] !== (original.config || {})[s.key])
    // Invalid overrides can be repaired by accepting defaults. They aren't
    // unsaved edits and must never trap the user on this page.
    readonly property bool canSave: schema.length > 0 && (dirty || original.invalid === true)
    readonly property Item firstControl: fields.count && fields.itemAt(0) ? (fields.itemAt(0) as Field).control : null
    spacing: px(14)

    function valid(s, value) {
        if (s.kind === "integer")
            return Number.isSafeInteger(s.min) && Number.isSafeInteger(s.max) &&
                   Number.isSafeInteger(value) && s.min <= value && value <= s.max;
        if (s.kind === "boolean") return typeof value === "boolean";
        return s.kind === "choice" && typeof value === "string" &&
               !!s.choices && typeof s.choices.every === "function" && s.choices.includes(value);
    }
    function supports(row) {
        // A native bridge can provide a QVariantList, a QML scene a JS array.
        const specs = row && row.settings;
        if (!specs || typeof specs.every !== "function" || row.configurable === false ||
            !specs.length || specs.length > 32) return false;
        const seen = new Set();
        for (const s of specs) {
            if (!s || typeof s.key !== "string" || !/^[a-z][a-z0-9_-]{0,63}$/.test(s.key) ||
                seen.has(s.key) || !valid(s, s.default)) return false;
            if (s.kind === "integer" && (s.min < -2147483648 || s.max > 2147483647)) return false;
            if (s.kind === "choice" && (s.choices.length > 32 ||
                !s.choices.every(v => typeof v === "string"))) return false;
            seen.add(s.key);
        }
        return true;
    }
    function controls() {
        const items = [];
        for (let i = 0; i < fields.count; ++i)
            if (fields.itemAt(i)) items.push((fields.itemAt(i) as Field).control);
        return items;
    }
    function load(row) {
        const specs = supports(row) ? row.settings : [];
        const next = {};
        for (const s of specs) {
            const value = (row.config || {})[s.key];
            next[s.key] = valid(s, value) ? value : s.default;
        }
        original = row || {};
        resetRequested = false;
        draft = next;
        schema = specs;
    }
    function edit(key, value) {
        const spec = schema.find(s => s.key === key);
        if (!spec || !valid(spec, value)) return;
        const next = Object.assign({}, draft);
        next[key] = value;
        draft = next;
    }
    function defaults() {
        if (!schema.length) return;
        const values = {};
        for (const s of schema) values[s.key] = s.default;
        resetRequested = true;
        draft = values;
    }
    function overrides() {
        const values = {};
        for (const s of schema) {
            const value = draft[s.key];
            const pinned = !resetRequested && (original.overridden || []).includes(s.key) && (original.config || {})[s.key] === value;
            if (pinned || value !== s.default) values[s.key] = value;
        }
        return values;
    }

    component Copy: Label {
        theme: form.theme
        Layout.fillWidth: true
        Layout.minimumWidth: 0
        wrapMode: Text.Wrap
    }
    Copy {
        visible: form.original.invalid === true
        role: "secondary"; color: form.theme.warning
        text: qsTr("Your saved values no longer match these settings. Review the defaults and save to repair them.")
    }
    Repeater {
        id: fields
        model: form.schema
        delegate: Field {}
    }
    component Field: ColumnLayout {
        id: field
        required property var modelData
        readonly property Item control: numeric ? slider : pick
        readonly property bool numeric: modelData.kind === "integer"
        readonly property bool toggle: modelData.kind === "boolean"
        readonly property string controlName: "plugin" + modelData.key.charAt(0).toUpperCase() + modelData.key.slice(1)
        readonly property var current: form.valid(modelData, form.draft[modelData.key]) ? form.draft[modelData.key] : modelData.default
        Layout.fillWidth: true
        spacing: form.px(6)
        RowLayout {
            Layout.fillWidth: true
            Copy { role: "heading"; text: field.modelData.label || qsTr("Value") }
            Label {
                theme: form.theme
                visible: field.numeric
                role: "heading"
                text: visible ? String(Math.round(slider.value)) : ""
            }
            Choice {
                id: pick
                theme: form.theme
                objectName: field.numeric ? "" : field.controlName
                visible: !field.numeric
                Layout.maximumWidth: form.choiceWidth
                Layout.minimumWidth: Math.min(form.choiceWidth, 82)
                binary: field.toggle
                choices: binary ? [qsTr("Off"), qsTr("On")] : field.modelData.choices || []
                // Defaults and reloads update the control even after an interactive step.
                Binding {
                    target: pick
                    property: "currentIndex"
                    value: field.toggle ? (field.current ? 1 : 0) : pick.choices.indexOf(field.current)
                }
                Accessible.name: field.modelData.label + "  " + text
                Accessible.description: field.modelData.help || ""
                onActivated: index => form.edit(field.modelData.key, binary ? index === 1 : choices[index])
                Keys.onUpPressed: form.navigate(-1)
                Keys.onDownPressed: form.navigate(1)
            }
        }
        Copy { role: "secondary"; text: field.modelData.help || ""; visible: !!text }
        Slider {
            id: slider
            theme: form.theme
            visible: field.numeric
            objectName: visible ? field.controlName : ""
            Accessible.name: field.modelData.label || qsTr("Value")
            Accessible.description: field.modelData.help || ""
            Layout.fillWidth: true
            from: field.numeric ? field.modelData.min : 0
            to: field.numeric ? field.modelData.max : 1
            value: field.numeric ? field.current : 0
            stepSize: 1; snapMode: Slider.SnapAlways
            leftPadding: form.px(12); rightPadding: leftPadding
            onMoved: form.edit(field.modelData.key, Math.round(value))
            function step(direction) {
                form.edit(field.modelData.key, Math.max(from, Math.min(to, Math.round(value) + direction)))
            }
            Keys.onLeftPressed: step(mirrored ? 1 : -1)
            Keys.onRightPressed: step(mirrored ? -1 : 1)
            Keys.onReturnPressed: form.accepted()
            Keys.onEnterPressed: form.accepted()
            Keys.onUpPressed: form.navigate(-1)
            Keys.onDownPressed: form.navigate(1)
        }
    }
    Copy {
        role: "caption"
        visible: !(form.original.contract === "launcher-ui/1" && form.schema.length === 1 &&
                   form.schema[0].key === "theme" && form.schema[0].kind === "choice")
        text: form.schema.length ? qsTr("Saved settings apply the next time this plugin runs.")
                                 : qsTr("This plugin has no settings this launcher can change.")
    }
}
