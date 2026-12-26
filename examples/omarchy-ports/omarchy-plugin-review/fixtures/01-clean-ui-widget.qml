import QtQuick

Rectangle {
    id: root
    implicitWidth: 96
    implicitHeight: 28
    radius: 6
    color: "#1e1e2e"
    border.width: 1
    border.color: "#45475a"

    property string clockText: "12:00"

    Text {
        anchors.centerIn: parent
        text: root.clockText
        color: "#cdd6f4"
        font.family: "monospace"
        font.pixelSize: 13
    }

    Timer {
        interval: 30000
        running: true
        repeat: true
        onTriggered: {
            var now = new Date()
            var hh = String(now.getHours()).padStart(2, "0")
            var mm = String(now.getMinutes()).padStart(2, "0")
            root.clockText = hh + ":" + mm
        }
    }
}
