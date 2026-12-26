import QtQuick

Rectangle {
    id: badge
    implicitWidth: 48
    implicitHeight: 24
    radius: 4
    color: "#313244"

    Text {
        anchors.centerIn: parent
        text: "v1"
        color: "#cdd6f4"
        font.pixelSize: 12
    }
}
