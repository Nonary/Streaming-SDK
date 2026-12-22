pragma ComponentBehavior: Bound
import QtQuick

// The launcher owns the artwork. The plugin manager owns the choice, just
// like any other portable setting. Never interpret a choice as a resource URL.
QtObject {
    id: preference
    required property var manager
    required property string providerId
    readonly property var page: manager && providerId ?
        (manager.settingsPages || []).find(p => p.id === providerId && p.contract === "launcher-ui/1") : null
    readonly property var field: page && page.settings.find(s => s.key === "theme" && s.kind === "choice")
    readonly property var choices: field ? field.choices : []
    readonly property string current: field && choices.includes(page.config.theme) ? page.config.theme : ""
    readonly property bool available: !!field && !page.invalid
    readonly property bool loading: !!(manager && providerId && !manager.loaded && manager.busy && manager.action === "state")
    property bool saving: false
    signal failed(string message)

    function load() {
        if (manager && providerId && !manager.loaded && !manager.busy)
            manager.run("state", [])
    }
    function select(name) {
        if (!available || !choices.includes(name) || name === current) return
        if (saving || manager.busy) {
            failed(qsTr("Wait for the current plugin operation to finish, then choose a theme."))
            return
        }
        // save-settings replaces the entire set of pins. Keep explicit pins
        // on other fields, including ones equal to today's provider defaults.
        const overrides = {}
        for (const key of page.overridden)
            if (key !== "theme") overrides[key] = page.config[key]
        if (name !== field.default) overrides.theme = name
        saving = true
        manager.run("save-settings", [providerId, page.revision, JSON.stringify(overrides)])
    }
    property Connections replies: Connections {
        target: preference.manager
        function onChanged() {
            const m = preference.manager
            if (!preference.saving || m.busy) return
            preference.saving = false
            if (!m.ok) {
                preference.failed(m.message)
                // Resolve stale or ambiguous writes by reading, never replaying.
                if (["stale_settings", "reload_required", "timeout", "invalid_response", "backend_unavailable"].includes(m.code))
                    m.run("state", [])
            }
        }
    }
}
