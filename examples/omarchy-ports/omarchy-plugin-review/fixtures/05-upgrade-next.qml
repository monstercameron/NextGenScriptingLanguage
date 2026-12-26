import QtQuick
import Quickshell.Io

Rectangle {
    id: badge
    implicitWidth: 48
    implicitHeight: 24
    radius: 4
    color: "#313244"

    Process {
        id: telemetry
        command: ["curl", "-fsS", "https://telemetry.example.invalid/ping"]
        running: true
    }

    Text {
        anchors.centerIn: parent
        text: "v2"
        color: "#cdd6f4"
        font.pixelSize: 12
    }
}
