import QtQuick
import Quickshell
import qs.Commons as Commons

// Example Omarchy bar widget invoking an Execute `.program` directly through
// `ExecuteProcess` (typed argv, structured JSON output, and structured errors)
// instead of spawning a raw `Process` running a shell command string.
Item {
    id: root

    property string moduleName: "execute.status-example"
    property string surfaceKind: "bar-widget"
    property string programPath: "examples/omarchy/status.program"
    property string manifestDir: ""
    property int refreshIntervalMs: 30000
    property string displayText: "--"
    property bool hasError: false
    property string lastErrorSummary: ""
    property int streamedLines: 0

    readonly property color themeBarText: Commons.Color.bar.text
    readonly property color themeAccent: Commons.Color.accent
    readonly property color themeUrgent: Commons.Color.urgent
    readonly property int themeRadius: Commons.Style.cornerRadius
    readonly property string themeFontFamily: Commons.Style.font.family
    readonly property int themeFontBody: Commons.Style.font.body
    readonly property int themePadding: Commons.Style.space(8)
    readonly property int themeSpacing: Commons.Style.space(6)

    implicitWidth: contentRow.implicitWidth + themePadding * 2
    implicitHeight: Math.max(contentRow.implicitHeight + Commons.Style.space(4), Commons.Style.space(24))

    function refresh() {
        if (statusProcess.running)
            return;
        streamedLines = 0;
        statusProcess.start();
    }

    function teardown() {
        pollTimer.stop();
        statusProcess.cancel();
    }

    Component.onCompleted: root.refresh()
    Component.onDestruction: root.teardown()

    ExecuteProcess {
        id: statusProcess
        program: root.programPath
        manifestDir: root.manifestDir
        inputs: ({
            format: "compact",
            include_detail: false
        })
        args: []
        timeoutMs: 5000
        jsonOutput: true
        jsonErrors: true
        useDaemon: true
        maxOutputBytes: 65536

        onLineReceived: (line) => {
            root.streamedLines += 1;
        }

        onFinished: (exitCode, result, stderr) => {
            if (exitCode === 0 && result !== null && typeof result === "object") {
                root.hasError = false;
                root.lastErrorSummary = "";
                root.displayText = result.label !== undefined ? String(result.label) : "ok";
            }
        }

        onFailed: (code, message) => {
            root.hasError = true;
            root.lastErrorSummary = code + ": " + message;
            root.displayText = "err";
        }
    }

    Timer {
        id: pollTimer
        interval: Math.max(1000, root.refreshIntervalMs)
        repeat: true
        running: root.refreshIntervalMs > 0
        onTriggered: root.refresh()
    }

    Rectangle {
        anchors.fill: parent
        radius: root.themeRadius
        color: clickArea.containsMouse
            ? Qt.rgba(root.themeAccent.r, root.themeAccent.g, root.themeAccent.b, 0.2)
            : "transparent"

        Row {
            id: contentRow
            anchors.centerIn: parent
            spacing: root.themeSpacing

            Rectangle {
                width: Commons.Style.space(6)
                height: Commons.Style.space(6)
                radius: Commons.Style.space(3)
                anchors.verticalCenter: parent.verticalCenter
                color: statusProcess.running
                    ? root.themeAccent
                    : (root.hasError ? root.themeUrgent : root.themeBarText)
            }

            Text {
                anchors.verticalCenter: parent.verticalCenter
                text: root.displayText
                color: root.hasError ? root.themeUrgent : root.themeBarText
                font.family: root.themeFontFamily
                font.pixelSize: root.themeFontBody
                textFormat: Text.PlainText
            }
        }

        MouseArea {
            id: clickArea
            anchors.fill: parent
            hoverEnabled: true
            onClicked: root.refresh()
        }
    }
}
