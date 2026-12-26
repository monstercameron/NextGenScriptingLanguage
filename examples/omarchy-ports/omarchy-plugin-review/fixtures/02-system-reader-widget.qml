import QtQuick
import Quickshell.Io

Item {
    id: root
    implicitWidth: 120
    implicitHeight: 28

    property string currentUser: Quickshell.env("USER")
    property string memSummary: "--"

    FileView {
        id: meminfo
        path: "/proc/meminfo"
        onLoaded: {
            var lines = text().split("\n")
            if (lines.length > 0) {
                root.memSummary = lines[0]
            }
        }
    }

    // Read desktop session status via DBus property query.
    property string busService: "DBus:org.freedesktop.login1"

    Text {
        anchors.centerIn: parent
        text: root.currentUser + " " + root.memSummary
        color: "#cdd6f4"
    }
}
