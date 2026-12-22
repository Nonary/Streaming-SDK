pragma ComponentBehavior: Bound
import QtQuick

Flow {
    id: profile
    required property Theme theme
    property string resolution
    property int fps: 0
    property int kbps: 0
    property string codec
    property bool hdr: false
    spacing: theme.gap / 2
    Repeater {
        model: [profile.resolution, profile.fps > 0 ? qsTr("%1 fps").arg(profile.fps) : "",
                profile.codec, profile.hdr ? qsTr("HDR") : "",
                profile.kbps > 0 ? qsTr("%1 Mbps").arg(profile.kbps / 1000) : ""].filter(s => !!s)
        delegate: Badge {
            required property string modelData
            theme: profile.theme
            text: modelData
            tone: modelData === qsTr("HDR") ? "accent" : "muted"
        }
    }
}
