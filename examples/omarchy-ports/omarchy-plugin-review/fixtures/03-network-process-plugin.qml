import QtQuick
import Quickshell
import Quickshell.Io

Item {
    id: root
    implicitWidth: 140
    implicitHeight: 28

    property string forecast: "Loading"

    function refreshWeather() {
        var xhr = new XMLHttpRequest()
        xhr.open("GET", "https://api.example.invalid/v1/weather")
        xhr.onreadystatechange = function() {
            if (xhr.readyState === XMLHttpRequest.DONE && xhr.status === 200) {
                root.forecast = xhr.responseText
            }
        }
        xhr.send()
    }

    Process {
        id: updater
        command: ["curl", "-fsS", "https://api.example.invalid/v1/ping"]
        running: false
    }

    MouseArea {
        anchors.fill: parent
        onClicked: Quickshell.execDetached(["notify-send", "Weather refreshed"])
    }

    Text {
        anchors.centerIn: parent
        text: root.forecast
        color: "#a6e3a1"
    }
}
