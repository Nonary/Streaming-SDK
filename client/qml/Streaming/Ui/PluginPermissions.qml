pragma Singleton
import QtQuick

// Trusted UI only. Describe SDK contracts, never publisher-supplied prose.
QtObject {
    function access(contract) {
        switch (contract) {
        case "post-process/luma-lut/1":
            return qsTr("Access: changes picture brightness using a fixed table. No plugin code runs.");
        case "controller/face-map/1":
            return qsTr("Access: remaps the four controller face buttons using a fixed table. No plugin code runs.");
        case "sandbox/video-filter/1":
            return qsTr("Access: runs sandboxed code that can read and change decoded video frames and receive frame timing.");
        case "session-hooks/1":
            return qsTr("Access: runs during playback. Review the requested permissions before enabling it.");
        default:
            return qsTr("Access details unavailable. Check with the publisher before installing or enabling this plugin.");
        }
    }
    function playback(contract) {
        return contract === "session-hooks/1" ? qsTr("Eligible sandbox audio, video or timing effects run automatically during local playback. Access is decided here, when the plugin is installed or updated.") : "";
    }
    // The detail pane already displays access and has an explicit Install button.
    function installArgs(row) {
        const args = [row.repo, row.id];
        if (row.review) args.push(row.review.pin);
        return args;
    }
    function moduleNotice(report) {
        const held = (report.modules || []).find(m => m.configured && m.approval);
        if (!held) return "";
        return report.mode === "install"
            ? qsTr("Auto-update paused for %1 because its permissions changed.").arg(held.id)
            : qsTr("%1 requests new permissions.").arg(held.id);
    }
    function moduleWarning(selected, offered) {
        if (selected?.approval)
            return qsTr("This plugin requests new permissions, such as playback access or data sent to your paired PC. Your current version stays installed until you approve.");
        return !selected && offered.some(m => m.approval)
            ? qsTr("Choose an individual module to review new access. Update all skips changes awaiting approval.") : "";
    }
    function moduleAction(selected) {
        return selected?.approval ? qsTr("Approve and update") : selected ? qsTr("Update this module") : qsTr("Update all modules");
    }
    function updateModules(updater, selected, id) {
        if (selected?.approval) return updater.run("approve", selected.approval);
        return updater.run("update", id);
    }
}
