import QtQuick
import QtQuick.Controls
import Quickshell
import Quickshell.Io
import Quickshell.Wayland
import qs.Commons as Commons

// Omarchy shell bridge plugin (`execute.bridge`) for Execute's generic desktop
// renderer protocol (v1 and v2). Application data, formatting, workflow
// decisions, and action execution stay in `.program` applets. This plugin
// renders widgets inside Omarchy's existing Quickshell process, binds to
// `qs.Commons.Color` / `qs.Commons.Style`, enforces bounded NDJSON/JSON IPC
// framing, tracks session/generation/revision state, and forwards typed events.
Item {
    id: root

    property string moduleName: "execute.bridge"
    property string surfaceKind: "service"
    property var bar: null
    property bool popupOpen: false

    // IPC target inside the shared Omarchy shell process. Distinct from the
    // standalone `shell.qml` target placeholder (`__EXECUTE_RENDERER_IPC_TARGET__`).
    property string ipcTarget: "execute.bridge"
    readonly property string bridgeId: "execute.bridge"

    property string sessionId: ""
    property int generation: 0
    property int revision: 0
    property var widgets: ({})
    property var eventQueue: []
    property int nextEventCursor: 1
    property bool eventOverflow: false
    property int maxQueuedEvents: 256
    property int maxWidgets: 256
    property int maxFrameBytes: 1048576
    property int maxBatchLines: 128
    property int negotiatedVersion: 0
    property int protocolMinimum: 1
    property int protocolMaximum: 2
    property string ndjsonBuffer: ""
    property var activeRequest: null
    property bool tornDown: false

    // Reactive Omarchy theme & style token bindings. Updating the shell theme
    // refreshes every mounted widget without re-negotiating or restarting.
    readonly property color themeBarBg: Commons.Color.bar.background
    readonly property color themeBarText: Commons.Color.bar.text
    readonly property color themeBarActive: Commons.Color.bar.active
    readonly property color themePopupBg: Commons.Color.popups.background
    readonly property color themePopupText: Commons.Color.popups.text
    readonly property color themePopupBorder: Commons.Color.popups.border
    readonly property color themeBg: Commons.Color.background
    readonly property color themeFg: Commons.Color.foreground
    readonly property color themeAccent: Commons.Color.accent
    readonly property color themeUrgent: Commons.Color.urgent
    readonly property color themeMuted: Commons.Color.muted
    readonly property int themeRadius: Commons.Style.cornerRadius
    readonly property string themeFontFamily: Commons.Style.font.family
    readonly property int themeFontBody: Commons.Style.font.body
    readonly property int themeFontCaption: Commons.Style.font.caption
    readonly property int themeSpacing: Commons.Style.space(6)
    readonly property int themePadding: Commons.Style.space(8)

    implicitWidth: surfaceKind === "bar-widget"
        ? barRow.implicitWidth
        : (surfaceKind === "panel" || surfaceKind === "overlay")
            ? panelFrame.implicitWidth
            : 0
    implicitHeight: surfaceKind === "bar-widget"
        ? barRow.implicitHeight
        : (surfaceKind === "panel" || surfaceKind === "overlay")
            ? panelFrame.implicitHeight
            : 0

    function close() {
        popupOpen = false;
    }

    function teardown() {
        if (tornDown)
            return;
        tornDown = true;
        ndjsonBuffer = "";
        activeRequest = null;
        widgets = ({});
        widgetModel.clear();
        surfaceModel.clear();
        barModel.clear();
        eventQueue = [];
        nextEventCursor = 1;
        eventOverflow = false;
        sessionId = "";
        generation = 0;
        revision = 0;
        negotiatedVersion = 0;
    }

    Component.onDestruction: root.teardown()

    ListModel {
        id: widgetModel
        dynamicRoles: true
    }

    ListModel {
        id: surfaceModel
        dynamicRoles: true
    }

    ListModel {
        id: barModel
        dynamicRoles: true
    }

    IpcHandler {
        target: root.ipcTarget

        // Single JSON frame request/response matching `src/desktop.rs`.
        function request(frame: string): string {
            return root.handleLine(frame);
        }

        // Newline-delimited JSON batch request/response with per-line and batch bounds.
        function requestStream(ndjson: string): string {
            return root.handleNdjson(ndjson);
        }

        // Explicit clean session reset without destroying the long-lived plugin.
        function reset(): string {
            if (root.tornDown) {
                return root.encodeError("bridge_torn_down", "bridge plugin has been torn down");
            }
            root.resetSessionState("", 0);
            root.negotiatedVersion = 0;
            return JSON.stringify({
                protocol: "execute.renderer",
                bridge: root.bridgeId,
                ok: true,
                reset: true
            });
        }

        // Read-only diagnostic snapshot of bridge state.
        function status(): string {
            return JSON.stringify({
                protocol: "execute.renderer",
                bridge: root.bridgeId,
                surfaceKind: root.surfaceKind,
                sessionId: root.sessionId,
                generation: root.generation,
                revision: root.revision,
                negotiatedVersion: root.negotiatedVersion,
                widgetCount: Object.keys(root.widgets).length,
                surfaceCount: surfaceModel.count,
                barWidgetCount: barModel.count,
                queuedEvents: root.eventQueue.length,
                eventOverflow: root.eventOverflow,
                maxFrameBytes: root.maxFrameBytes,
                maxWidgets: root.maxWidgets,
                maxQueuedEvents: root.maxQueuedEvents,
                tornDown: root.tornDown
            });
        }
    }

    // Compact horizontal widget strip when mounted with `surfaceKind === "bar-widget"`.
    Row {
        id: barRow
        visible: root.surfaceKind === "bar-widget"
        spacing: root.themeSpacing

        Repeater {
            model: barModel

            delegate: Item {
                id: barDelegate
                required property string widgetKey
                required property string appletId
                required property string widgetId
                required property string componentName
                required property string nodeJson
                required property int sourceRevision

                anchors.verticalCenter: barRow.verticalCenter
                implicitWidth: barLoader.implicitWidth
                implicitHeight: barLoader.implicitHeight

                BridgeNodeLoader {
                    id: barLoader
                    node: root.parseNodeJson(barDelegate.nodeJson)
                    fallbackComponentName: barDelegate.componentName
                    widgetKey: barDelegate.widgetKey
                    appletId: barDelegate.appletId
                    widgetId: barDelegate.widgetId
                    sourceRevision: barDelegate.sourceRevision
                    compactBar: true
                }
            }
        }
    }

    // Embedded panel/overlay card when mounted with `surfaceKind === "panel"` or `"overlay"`.
    Rectangle {
        id: panelFrame
        visible: root.surfaceKind === "panel" || root.surfaceKind === "overlay"
        color: root.themePopupBg
        border.color: root.themePopupBorder
        border.width: 1
        radius: root.themeRadius
        implicitWidth: Math.max(Commons.Style.space(220), panelColumn.implicitWidth + root.themePadding * 2)
        implicitHeight: panelColumn.implicitHeight + root.themePadding * 2
        opacity: visible ? 1 : 0

        Behavior on opacity {
            NumberAnimation {
                duration: Commons.Style.duration(180)
                easing.type: Easing.OutCubic
            }
        }

        Column {
            id: panelColumn
            anchors.fill: parent
            anchors.margins: root.themePadding
            spacing: root.themeSpacing

            Repeater {
                model: widgetModel

                delegate: Item {
                    id: panelDelegate
                    required property string widgetKey
                    required property string appletId
                    required property string widgetId
                    required property string componentName
                    required property string nodeJson
                    required property int sourceRevision

                    width: panelColumn.width
                    implicitHeight: panelLoader.implicitHeight

                    BridgeNodeLoader {
                        id: panelLoader
                        width: panelDelegate.width
                        node: root.parseNodeJson(panelDelegate.nodeJson)
                        fallbackComponentName: panelDelegate.componentName
                        widgetKey: panelDelegate.widgetKey
                        appletId: panelDelegate.appletId
                        widgetId: panelDelegate.widgetId
                        sourceRevision: panelDelegate.sourceRevision
                        compactBar: false
                    }
                }
            }
        }
    }

    // Layer-shell PanelWindow host for protocol v2 `surface` components.
    Variants {
        model: surfaceModel

        delegate: PanelWindow {
            id: layerSurface
            required property var modelData
            readonly property var spec: root.parseNodeJson(modelData.nodeJson)
            readonly property var anchorSpec: (spec && spec.anchors) ? spec.anchors : ({})
            readonly property var marginSpec: (spec && spec.margins) ? spec.margins : ({})

            screen: root.resolveScreen(spec ? spec.monitor : "")
            visible: !root.tornDown && (spec && spec.visible !== undefined ? Boolean(spec.visible) : true)
            color: (spec && typeof spec.color === "string" && spec.color.length > 0) ? spec.color : root.themePopupBg
            implicitWidth: (spec && spec.width) ? spec.width : Commons.Style.space(360)
            implicitHeight: (spec && spec.height) ? spec.height : Commons.Style.space(120)
            exclusiveZone: (spec && spec.exclusive_zone !== undefined) ? spec.exclusive_zone : 0

            anchors {
                top: Boolean(anchorSpec.top)
                bottom: Boolean(anchorSpec.bottom)
                left: Boolean(anchorSpec.left)
                right: Boolean(anchorSpec.right)
            }

            margins {
                top: Number(marginSpec.top || 0)
                bottom: Number(marginSpec.bottom || 0)
                left: Number(marginSpec.left || 0)
                right: Number(marginSpec.right || 0)
            }

            WlrLayershell.layer: root.resolveLayer(spec ? spec.layer : "top")
            WlrLayershell.keyboardFocus: root.resolveKeyboardFocus(spec ? spec.keyboard_interactivity : "none")
            WlrLayershell.namespace: (spec && spec.namespace) ? spec.namespace : "execute-bridge-surface"

            Timer {
                id: autoHideTimer
                interval: (layerSurface.spec && layerSurface.spec.auto_hide_ms) ? layerSurface.spec.auto_hide_ms : 0
                repeat: false
                running: layerSurface.visible && interval > 0
                onTriggered: {
                    layerSurface.visible = false;
                }
            }

            BridgeNodeLoader {
                anchors.fill: parent
                node: (layerSurface.spec && layerSurface.spec.child) ? layerSurface.spec.child : null
                widgetKey: layerSurface.modelData.widgetKey
                appletId: layerSurface.modelData.appletId
                widgetId: layerSurface.modelData.widgetId
                sourceRevision: layerSurface.modelData.sourceRevision
                compactBar: false
            }

            Column {
                anchors.fill: parent
                visible: Boolean(layerSurface.spec && Array.isArray(layerSurface.spec.children) && layerSurface.spec.children.length > 0)
                spacing: root.themeSpacing

                Repeater {
                    model: (layerSurface.spec && Array.isArray(layerSurface.spec.children)) ? layerSurface.spec.children : []

                    delegate: BridgeNodeLoader {
                        required property var modelData
                        width: parent.width
                        node: modelData
                        widgetKey: layerSurface.modelData.widgetKey
                        appletId: layerSurface.modelData.appletId
                        widgetId: layerSurface.modelData.widgetId
                        sourceRevision: layerSurface.modelData.sourceRevision
                        compactBar: false
                    }
                }
            }
        }
    }

    component BridgeNodeLoader: Loader {
        id: nodeLoader
        property var node: null
        property string fallbackComponentName: ""
        property string widgetKey: ""
        property string appletId: ""
        property string widgetId: ""
        property int sourceRevision: 0
        property bool compactBar: false

        readonly property string componentName: (node && typeof node.component === "string")
            ? node.component
            : fallbackComponentName

        visible: Boolean(node) && node.visible !== false
        sourceComponent: root.componentFor(componentName)

        function applyNode() {
            if (item === null || !nodeLoader.node)
                return;
            root.configureItem(
                item,
                nodeLoader.componentName,
                nodeLoader.node,
                typeof nodeLoader.node.text === "string" ? nodeLoader.node.text : "",
                nodeLoader.node.enabled !== undefined ? Boolean(nodeLoader.node.enabled) : true,
                nodeLoader.widgetKey,
                nodeLoader.appletId,
                nodeLoader.widgetId,
                nodeLoader.sourceRevision,
                nodeLoader.compactBar
            );
        }

        onLoaded: applyNode()
        onNodeChanged: applyNode()

        Connections {
            target: nodeLoader.item
            enabled: nodeLoader.componentName === "button"

            function onActivated() {
                root.queueSignal(
                    nodeLoader.widgetKey,
                    nodeLoader.appletId,
                    nodeLoader.widgetId,
                    "clicked",
                    nodeLoader.sourceRevision,
                    {}
                );
            }
        }

        Connections {
            target: nodeLoader.item
            enabled: nodeLoader.componentName === "slider"

            function onValueCommitted(newValue) {
                root.queueSignal(
                    nodeLoader.widgetKey,
                    nodeLoader.appletId,
                    nodeLoader.widgetId,
                    "changed",
                    nodeLoader.sourceRevision,
                    {value: newValue}
                );
            }
        }

        Connections {
            target: nodeLoader.item
            enabled: nodeLoader.componentName === "list"

            function onItemActivated(index, itemId, label) {
                root.queueSignal(
                    nodeLoader.widgetKey,
                    nodeLoader.appletId,
                    nodeLoader.widgetId,
                    "activated",
                    nodeLoader.sourceRevision,
                    {index: index, id: itemId, label: label}
                );
            }

            function onSelectionChanged(index, itemId) {
                root.queueSignal(
                    nodeLoader.widgetKey,
                    nodeLoader.appletId,
                    nodeLoader.widgetId,
                    "selection_changed",
                    nodeLoader.sourceRevision,
                    {index: index, id: itemId}
                );
            }
        }

        Connections {
            target: nodeLoader.item
            enabled: nodeLoader.componentName === "toggle"

            function onToggledState(checked) {
                root.queueSignal(
                    nodeLoader.widgetKey,
                    nodeLoader.appletId,
                    nodeLoader.widgetId,
                    "toggled",
                    nodeLoader.sourceRevision,
                    {checked: checked}
                );
            }
        }
    }

    component TextComponent: Rectangle {
        id: textRoot
        property string text: ""
        property bool compactBar: false
        radius: root.themeRadius
        color: compactBar ? "transparent" : root.themeBg
        implicitWidth: labelText.implicitWidth + (compactBar ? Commons.Style.space(8) : Commons.Style.space(20))
        implicitHeight: labelText.implicitHeight + (compactBar ? Commons.Style.space(4) : Commons.Style.space(12))

        Text {
            id: labelText
            anchors.centerIn: parent
            color: textRoot.compactBar ? root.themeBarText : root.themePopupText
            font.family: root.themeFontFamily
            font.pixelSize: root.themeFontBody
            textFormat: Text.PlainText
            text: textRoot.text
        }
    }

    component ButtonComponent: Button {
        id: btnRoot
        property string textLabel: ""
        property bool compactBar: false
        signal activated()

        text: textLabel
        font.family: root.themeFontFamily
        font.pixelSize: root.themeFontBody
        onClicked: activated()

        contentItem: Text {
            text: btnRoot.textLabel
            textFormat: Text.PlainText
            font: btnRoot.font
            color: btnRoot.compactBar ? root.themeBarText : root.themePopupText
            horizontalAlignment: Text.AlignHCenter
            verticalAlignment: Text.AlignVCenter
        }

        background: Rectangle {
            radius: root.themeRadius
            color: btnRoot.down
                ? root.themeAccent
                : btnRoot.hovered
                    ? Qt.rgba(root.themeAccent.r, root.themeAccent.g, root.themeAccent.b, 0.25)
                    : (btnRoot.compactBar ? "transparent" : Qt.rgba(root.themeFg.r, root.themeFg.g, root.themeFg.b, 0.08))
            border.color: btnRoot.compactBar ? "transparent" : root.themePopupBorder
            border.width: btnRoot.compactBar ? 0 : 1
        }
    }

    component SurfaceFallbackComponent: Rectangle {
        id: fallbackRoot
        property var childrenNodes: []
        property string widgetKey: ""
        property string appletId: ""
        property string widgetId: ""
        property int sourceRevision: 0
        radius: root.themeRadius
        color: root.themePopupBg
        border.color: root.themePopupBorder
        border.width: 1
        implicitHeight: fallbackColumn.implicitHeight + root.themePadding * 2

        Column {
            id: fallbackColumn
            anchors.fill: parent
            anchors.margins: root.themePadding
            spacing: root.themeSpacing

            Repeater {
                model: fallbackRoot.childrenNodes
                delegate: BridgeNodeLoader {
                    required property var modelData
                    width: fallbackColumn.width
                    node: modelData
                    widgetKey: fallbackRoot.widgetKey
                    appletId: fallbackRoot.appletId
                    widgetId: fallbackRoot.widgetId
                    sourceRevision: fallbackRoot.sourceRevision
                }
            }
        }
    }

    component RowComponent: Item {
        id: rowRoot
        property var childrenNodes: []
        property int spacing: root.themeSpacing
        property int padding: 0
        property string alignment: "start"
        property string widgetKey: ""
        property string appletId: ""
        property string widgetId: ""
        property int sourceRevision: 0

        implicitWidth: innerRow.implicitWidth + padding * 2
        implicitHeight: innerRow.implicitHeight + padding * 2

        Row {
            id: innerRow
            anchors.fill: parent
            anchors.margins: rowRoot.padding
            spacing: rowRoot.spacing

            Repeater {
                model: rowRoot.childrenNodes
                delegate: BridgeNodeLoader {
                    required property var modelData
                    node: modelData
                    widgetKey: rowRoot.widgetKey
                    appletId: rowRoot.appletId
                    widgetId: rowRoot.widgetId
                    sourceRevision: rowRoot.sourceRevision
                }
            }
        }
    }

    component ColumnComponent: Item {
        id: columnRoot
        property var childrenNodes: []
        property int spacing: root.themeSpacing
        property int padding: 0
        property string alignment: "start"
        property string widgetKey: ""
        property string appletId: ""
        property string widgetId: ""
        property int sourceRevision: 0

        implicitWidth: innerColumn.implicitWidth + padding * 2
        implicitHeight: innerColumn.implicitHeight + padding * 2

        Column {
            id: innerColumn
            anchors.fill: parent
            anchors.margins: columnRoot.padding
            spacing: columnRoot.spacing

            Repeater {
                model: columnRoot.childrenNodes
                delegate: BridgeNodeLoader {
                    required property var modelData
                    width: innerColumn.width
                    node: modelData
                    widgetKey: columnRoot.widgetKey
                    appletId: columnRoot.appletId
                    widgetId: columnRoot.widgetId
                    sourceRevision: columnRoot.sourceRevision
                }
            }
        }
    }

    component LabelComponent: Row {
        id: labelRoot
        property string text: ""
        property string iconName: ""
        property color textColor: root.themeFg
        property int fontSize: root.themeFontBody
        property bool bold: false
        property string elideMode: "right"

        spacing: root.themeSpacing

        IconComponent {
            visible: labelRoot.iconName.length > 0
            name: labelRoot.iconName
            size: Math.max(14, labelRoot.fontSize + 2)
            iconColor: labelRoot.textColor
            anchors.verticalCenter: parent.verticalCenter
        }

        Text {
            text: labelRoot.text
            color: labelRoot.textColor
            font.family: root.themeFontFamily
            font.pixelSize: labelRoot.fontSize
            font.bold: labelRoot.bold
            textFormat: Text.PlainText
            elide: labelRoot.elideMode === "left" ? Text.ElideLeft
                : labelRoot.elideMode === "middle" ? Text.ElideMiddle
                : labelRoot.elideMode === "none" ? Text.ElideNone
                : Text.ElideRight
            anchors.verticalCenter: parent.verticalCenter
        }
    }

    component IconComponent: Item {
        id: iconRoot
        property string name: ""
        property int size: 18
        property color iconColor: root.themeFg

        implicitWidth: size
        implicitHeight: size

        Image {
            id: iconImage
            anchors.fill: parent
            source: root.isSafeIconName(iconRoot.name) ? ("image://icon/" + iconRoot.name) : ""
            sourceSize.width: iconRoot.size
            sourceSize.height: iconRoot.size
            fillMode: Image.PreserveAspectFit
            visible: status === Image.Ready
        }

        Text {
            anchors.centerIn: parent
            visible: iconRoot.name.length > 0 && iconImage.status !== Image.Ready
            text: iconRoot.name.slice(0, 1).toUpperCase()
            color: iconRoot.iconColor
            font.family: root.themeFontFamily
            font.pixelSize: Math.max(10, Math.floor(iconRoot.size * 0.7))
            textFormat: Text.PlainText
        }
    }

    component ImageComponent: Image {
        property string imagePath: ""
        property int maxWidth: 0
        property int maxHeight: 0
        property string fillModeName: "preserve_aspect_fit"

        // Only allow local file paths or image:// providers; refuse remote URLs.
        source: root.isSafeImagePath(imagePath)
            ? (imagePath.indexOf("://") >= 0 ? imagePath : ("file://" + imagePath))
            : ""
        asynchronous: true
        cache: false
        fillMode: fillModeName === "stretch" ? Image.Stretch
            : fillModeName === "preserve_aspect_crop" ? Image.PreserveAspectCrop
            : Image.PreserveAspectFit
        sourceSize.width: maxWidth > 0 ? maxWidth : implicitWidth
        sourceSize.height: maxHeight > 0 ? maxHeight : implicitHeight
    }

    component ProgressComponent: Column {
        id: progressRoot
        property real value: 0
        property real minimum: 0
        property real maximum: 100
        property bool indeterminate: false
        property string label: ""

        spacing: Commons.Style.space(4)
        width: Commons.Style.space(220)

        Text {
            visible: progressRoot.label.length > 0
            text: progressRoot.label
            color: root.themeMuted
            font.family: root.themeFontFamily
            font.pixelSize: root.themeFontCaption
            textFormat: Text.PlainText
        }

        ProgressBar {
            width: parent.width
            from: progressRoot.minimum
            to: progressRoot.maximum
            value: progressRoot.value
            indeterminate: progressRoot.indeterminate
        }
    }

    component SliderComponent: Slider {
        id: sliderControl
        property int debounceMs: 50
        property real pendingValue: 0
        signal valueCommitted(real newValue)

        from: 0
        to: 100
        stepSize: 1
        implicitWidth: Commons.Style.space(220)

        Timer {
            id: debounceTimer
            interval: Math.max(0, sliderControl.debounceMs)
            repeat: false
            onTriggered: sliderControl.valueCommitted(sliderControl.pendingValue)
        }

        onMoved: {
            pendingValue = value;
            if (debounceMs <= 0) {
                valueCommitted(value);
            } else {
                debounceTimer.restart();
            }
        }
    }

    component ListComponent: Rectangle {
        id: listRoot
        property var items: []
        property int selectedIndex: -1
        property int maxHeight: Commons.Style.space(280)
        property bool keyboardNavigation: true
        signal itemActivated(int index, string itemId, string label)
        signal selectionChanged(int index, var itemId)

        color: root.themeBg
        border.color: root.themePopupBorder
        border.width: 1
        radius: root.themeRadius
        focus: keyboardNavigation
        implicitWidth: Commons.Style.space(320)
        implicitHeight: Math.min(maxHeight, Math.max(Commons.Style.space(40), listView.contentHeight + root.themePadding))

        Keys.onUpPressed: {
            if (!keyboardNavigation || items.length === 0)
                return;
            const next = selectedIndex <= 0 ? 0 : selectedIndex - 1;
            selectedIndex = next;
            selectionChanged(next, items[next] ? items[next].id : null);
        }

        Keys.onDownPressed: {
            if (!keyboardNavigation || items.length === 0)
                return;
            const next = selectedIndex < 0 ? 0 : Math.min(items.length - 1, selectedIndex + 1);
            selectedIndex = next;
            selectionChanged(next, items[next] ? items[next].id : null);
        }

        Keys.onReturnPressed: {
            if (!keyboardNavigation || selectedIndex < 0 || selectedIndex >= items.length)
                return;
            const entry = items[selectedIndex];
            if (entry && entry.enabled !== false)
                itemActivated(selectedIndex, entry.id, entry.label);
        }

        Keys.onEnterPressed: {
            if (!keyboardNavigation || selectedIndex < 0 || selectedIndex >= items.length)
                return;
            const entry = items[selectedIndex];
            if (entry && entry.enabled !== false)
                itemActivated(selectedIndex, entry.id, entry.label);
        }

        ListView {
            id: listView
            anchors.fill: parent
            anchors.margins: Commons.Style.space(4)
            clip: true
            model: listRoot.items
            currentIndex: listRoot.selectedIndex

            delegate: Rectangle {
                id: rowDelegate
                required property var modelData
                required property int index

                width: listView.width
                height: modelData.subtitle ? Commons.Style.space(48) : Commons.Style.space(34)
                radius: root.themeRadius
                color: index === listRoot.selectedIndex
                    ? Qt.rgba(root.themeAccent.r, root.themeAccent.g, root.themeAccent.b, 0.22)
                    : "transparent"
                opacity: modelData.enabled === false ? 0.5 : 1.0

                Row {
                    anchors.fill: parent
                    anchors.leftMargin: root.themePadding
                    anchors.rightMargin: root.themePadding
                    spacing: root.themeSpacing

                    IconComponent {
                        visible: Boolean(rowDelegate.modelData.icon)
                        name: rowDelegate.modelData.icon || ""
                        size: 16
                        anchors.verticalCenter: parent.verticalCenter
                    }

                    Column {
                        anchors.verticalCenter: parent.verticalCenter
                        spacing: 2

                        Text {
                            text: rowDelegate.modelData.label || ""
                            color: root.themePopupText
                            font.family: root.themeFontFamily
                            font.pixelSize: root.themeFontBody
                            textFormat: Text.PlainText
                        }

                        Text {
                            visible: Boolean(rowDelegate.modelData.subtitle)
                            text: rowDelegate.modelData.subtitle || ""
                            color: root.themeMuted
                            font.family: root.themeFontFamily
                            font.pixelSize: root.themeFontCaption
                            textFormat: Text.PlainText
                        }
                    }
                }

                MouseArea {
                    anchors.fill: parent
                    enabled: rowDelegate.modelData.enabled !== false
                    onClicked: {
                        listRoot.selectedIndex = rowDelegate.index;
                        listRoot.selectionChanged(rowDelegate.index, rowDelegate.modelData.id);
                        listRoot.itemActivated(rowDelegate.index, rowDelegate.modelData.id, rowDelegate.modelData.label);
                    }
                }
            }
        }
    }

    component ToggleComponent: Switch {
        id: toggleRoot
        property string textLabel: ""
        signal toggledState(bool checked)
        text: textLabel
        onToggled: toggledState(checked)

        contentItem: Text {
            text: toggleRoot.textLabel
            textFormat: Text.PlainText
            font.family: root.themeFontFamily
            font.pixelSize: root.themeFontBody
            color: root.themePopupText
            verticalAlignment: Text.AlignVCenter
            leftPadding: toggleRoot.indicator.width + toggleRoot.spacing
        }
    }

    Component { id: textComponent; TextComponent {} }
    Component { id: buttonComponent; ButtonComponent {} }
    Component { id: surfaceFallbackComponent; SurfaceFallbackComponent {} }
    Component { id: rowComponent; RowComponent {} }
    Component { id: columnComponent; ColumnComponent {} }
    Component { id: labelComponent; LabelComponent {} }
    Component { id: iconComponent; IconComponent {} }
    Component { id: imageComponent; ImageComponent {} }
    Component { id: progressComponent; ProgressComponent {} }
    Component { id: sliderComponent; SliderComponent {} }
    Component { id: listComponent; ListComponent {} }
    Component { id: toggleComponent; ToggleComponent {} }

    function componentFor(name: string): Component {
        switch (name) {
        case "text": return textComponent;
        case "button": return buttonComponent;
        case "surface": return surfaceFallbackComponent;
        case "row": return rowComponent;
        case "column": return columnComponent;
        case "label": return labelComponent;
        case "icon": return iconComponent;
        case "image": return imageComponent;
        case "progress": return progressComponent;
        case "slider": return sliderComponent;
        case "list": return listComponent;
        case "toggle": return toggleComponent;
        default: return textComponent;
        }
    }

    function isBarEligible(name: string): bool {
        return name === "text" || name === "button" || name === "label"
            || name === "icon" || name === "progress" || name === "toggle";
    }

    function configureItem(item, name, data, textValue, enabledValue, key, appletId, widgetId, sourceRevision, compactBar) {
        if (!item)
            return;
        const props = data || ({});
        switch (name) {
        case "text":
            item.text = props.text !== undefined ? String(props.text) : String(textValue);
            item.compactBar = Boolean(compactBar);
            break;
        case "button":
            item.textLabel = props.text !== undefined ? String(props.text) : String(textValue);
            item.enabled = props.enabled !== undefined ? Boolean(props.enabled) : Boolean(enabledValue);
            item.compactBar = Boolean(compactBar);
            break;
        case "surface":
            item.childrenNodes = Array.isArray(props.children) ? props.children : (props.child ? [props.child] : []);
            item.widgetKey = key;
            item.appletId = appletId;
            item.widgetId = widgetId;
            item.sourceRevision = sourceRevision;
            break;
        case "row":
        case "column":
            item.childrenNodes = Array.isArray(props.children) ? props.children : [];
            if (props.spacing !== undefined) item.spacing = props.spacing;
            if (props.padding !== undefined) item.padding = props.padding;
            if (props.alignment !== undefined) item.alignment = props.alignment;
            item.widgetKey = key;
            item.appletId = appletId;
            item.widgetId = widgetId;
            item.sourceRevision = sourceRevision;
            break;
        case "label":
            item.text = props.text !== undefined ? String(props.text) : "";
            item.iconName = props.icon || "";
            item.textColor = props.color !== undefined ? props.color : (compactBar ? root.themeBarText : root.themeFg);
            if (props.font_size !== undefined) item.fontSize = props.font_size;
            if (props.bold !== undefined) item.bold = Boolean(props.bold);
            if (props.elide !== undefined) item.elideMode = props.elide;
            break;
        case "icon":
            item.name = props.name || "";
            if (props.size !== undefined) item.size = props.size;
            item.iconColor = props.color !== undefined ? props.color : (compactBar ? root.themeBarText : root.themeFg);
            break;
        case "image":
            item.imagePath = props.path || "";
            if (props.width !== undefined) item.width = props.width;
            if (props.height !== undefined) item.height = props.height;
            if (props.max_width !== undefined) item.maxWidth = props.max_width;
            if (props.max_height !== undefined) item.maxHeight = props.max_height;
            if (props.fill_mode !== undefined) item.fillModeName = props.fill_mode;
            break;
        case "progress":
            if (props.minimum !== undefined) item.minimum = props.minimum;
            if (props.maximum !== undefined) item.maximum = props.maximum;
            if (props.value !== undefined) item.value = props.value;
            if (props.indeterminate !== undefined) item.indeterminate = Boolean(props.indeterminate);
            if (props.label !== undefined) item.label = String(props.label);
            break;
        case "slider":
            if (props.minimum !== undefined) item.from = props.minimum;
            if (props.maximum !== undefined) item.to = props.maximum;
            if (props.step !== undefined) item.stepSize = props.step;
            if (props.value !== undefined) item.value = props.value;
            if (props.enabled !== undefined) item.enabled = Boolean(props.enabled);
            if (props.debounce_ms !== undefined) item.debounceMs = props.debounce_ms;
            break;
        case "list":
            item.items = Array.isArray(props.items) ? props.items : [];
            if (props.selected_index !== undefined && props.selected_index !== null)
                item.selectedIndex = props.selected_index;
            else
                item.selectedIndex = -1;
            if (props.max_height !== undefined) item.maxHeight = props.max_height;
            if (props.keyboard_navigation !== undefined) item.keyboardNavigation = Boolean(props.keyboard_navigation);
            break;
        case "toggle":
            item.checked = Boolean(props.checked);
            if (props.text !== undefined) item.textLabel = String(props.text);
            if (props.enabled !== undefined) item.enabled = Boolean(props.enabled);
            break;
        }
    }

    function resolveLayer(layerName) {
        switch (layerName) {
        case "background": return WlrLayer.Background;
        case "bottom": return WlrLayer.Bottom;
        case "overlay": return WlrLayer.Overlay;
        default: return WlrLayer.Top;
        }
    }

    function resolveKeyboardFocus(mode) {
        switch (mode) {
        case "exclusive": return WlrKeyboardFocus.Exclusive;
        case "on_demand": return WlrKeyboardFocus.OnDemand;
        default: return WlrKeyboardFocus.None;
        }
    }

    function resolveScreen(monitorName) {
        const screens = Quickshell.screens;
        if (!screens || screens.length === 0)
            return null;
        if (!monitorName || monitorName === "focused")
            return screens[0];
        for (let i = 0; i < screens.length; i++) {
            if (screens[i].name === monitorName)
                return screens[i];
        }
        return screens[0];
    }

    function parseNodeJson(raw) {
        if (!raw || typeof raw !== "string")
            return ({});
        try {
            return JSON.parse(raw);
        } catch (error) {
            return ({});
        }
    }

    function utf8ByteLength(text): int {
        if (typeof text !== "string")
            return 0;
        let bytes = 0;
        for (let i = 0; i < text.length; i++) {
            const code = text.charCodeAt(i);
            if (code < 0x80) {
                bytes += 1;
            } else if (code < 0x800) {
                bytes += 2;
            } else if (code >= 0xD800 && code <= 0xDBFF && i + 1 < text.length) {
                const next = text.charCodeAt(i + 1);
                if (next >= 0xDC00 && next <= 0xDFFF) {
                    bytes += 4;
                    i += 1;
                } else {
                    bytes += 3;
                }
            } else {
                bytes += 3;
            }
        }
        return bytes;
    }

    function isSafeImagePath(path): bool {
        if (typeof path !== "string" || path.length === 0 || path.length > 4096)
            return false;
        if (/[\x00-\x1f]/.test(path))
            return false;
        if (path.indexOf("://") >= 0) {
            return path.startsWith("file://") || path.startsWith("image://");
        }
        if (path.startsWith("/"))
            return true;
        return false;
    }

    function isSafeIconName(name): bool {
        return typeof name === "string" && name.length > 0 && name.length <= 128
            && /^[A-Za-z0-9._-]+$/.test(name);
    }

    // Handle one newline-delimited JSON line (trailing CR/LF trimmed).
    function handleLine(rawLine: string): string {
        if (tornDown)
            return encodeError("bridge_torn_down", "bridge plugin has been torn down");
        if (typeof rawLine !== "string")
            return encodeError("invalid_request", "request frame must be a string");
        const line = rawLine.replace(/\r?\n$/, "");
        if (utf8ByteLength(line) > maxFrameBytes)
            return encodeError("frame_too_large", "request frame exceeds negotiated byte limit");
        return dispatch(line);
    }

    // Handle a chunk containing zero or more newline-delimited JSON frames.
    // Partial trailing lines remain buffered up to `maxFrameBytes`.
    function handleNdjson(chunk: string): string {
        if (tornDown)
            return encodeError("bridge_torn_down", "bridge plugin has been torn down");
        if (typeof chunk !== "string")
            return encodeError("invalid_request", "stream chunk must be a string");
        const combined = ndjsonBuffer + chunk;
        if (utf8ByteLength(combined) > maxFrameBytes * 2) {
            ndjsonBuffer = "";
            return encodeError("frame_too_large", "NDJSON stream chunk exceeds buffer limit");
        }
        const parts = combined.split("\n");
        const trailing = parts.pop();
        if (parts.length > maxBatchLines) {
            ndjsonBuffer = "";
            return encodeError("batch_too_large", "NDJSON batch exceeds maximum line count");
        }
        const responses = [];
        for (let i = 0; i < parts.length; i++) {
            const line = parts[i].replace(/\r$/, "");
            if (line.length === 0)
                continue;
            responses.push(handleLine(line));
        }
        if (trailing.length > 0) {
            if (utf8ByteLength(trailing) > maxFrameBytes) {
                ndjsonBuffer = "";
                responses.push(encodeError("frame_too_large", "unterminated NDJSON frame exceeds byte limit"));
            } else {
                ndjsonBuffer = trailing;
            }
        } else {
            ndjsonBuffer = "";
        }
        return responses.join("\n");
    }

    function resetSessionState(nextSession: string, nextGeneration: int) {
        widgets = ({});
        widgetModel.clear();
        surfaceModel.clear();
        barModel.clear();
        eventQueue = [];
        nextEventCursor = 1;
        eventOverflow = false;
        revision = 0;
        ndjsonBuffer = "";
        activeRequest = null;
        sessionId = nextSession;
        generation = nextGeneration;
    }

    function dispatch(frameText: string): string {
        let request;
        if (utf8ByteLength(frameText) > maxFrameBytes)
            return encodeError("frame_too_large", "request frame exceeds negotiated limit");
        try {
            request = JSON.parse(frameText);
        } catch (error) {
            activeRequest = null;
            return encodeError("invalid_json", "request frame is not valid JSON");
        }
        activeRequest = request;

        if (request === null || Array.isArray(request) || typeof request !== "object"
                || request.body === null || typeof request.body !== "object"
                || typeof request.body.kind !== "string")
            return encodeError("invalid_request", "request frame must contain a command body");
        if (request.protocol !== "execute.renderer")
            return encodeError("protocol_mismatch", "unsupported renderer protocol");

        if (request.body.kind === "negotiate")
            return negotiate(request);

        if (negotiatedVersion === 0 || request.version !== negotiatedVersion)
            return encodeError("version_mismatch", "renderer protocol was not negotiated");
        if (request.session_id !== sessionId || request.generation !== generation)
            return encodeError("stale_session", "request belongs to another renderer generation");
        if (!Number.isInteger(request.revision) || request.revision < 0)
            return encodeError("invalid_revision", "request revision must be a nonnegative integer");
        if ((request.body.kind === "poll_events" || request.body.kind === "ack_events")
                && request.revision !== revision)
            return encodeError("stale_revision", "event operation uses a stale renderer revision");

        switch (request.body.kind) {
        case "instantiate":
            return instantiate(request);
        case "patch":
            return patch(request);
        case "destroy":
            return destroy(request);
        case "poll_events":
            return pollEvents(request);
        case "ack_events":
            return ackEvents(request);
        default:
            return encodeError("unknown_command", "unsupported renderer command");
        }
    }

    function negotiate(request): string {
        const offered = request.body.supported;
        if (!offered || !Number.isInteger(offered.minimum) || !Number.isInteger(offered.maximum)
                || offered.minimum < 1 || offered.maximum < offered.minimum)
            return encodeError("invalid_version_range", "invalid renderer version range");

        const selected = Math.min(offered.maximum, protocolMaximum);
        if (selected < Math.max(offered.minimum, protocolMinimum))
            return encodeError("no_common_version", "renderer protocol ranges do not overlap");

        if (!Number.isInteger(request.body.max_frame_bytes) || request.body.max_frame_bytes < 256
                || !Number.isInteger(request.body.max_widgets) || request.body.max_widgets < 1
                || !Number.isInteger(request.body.max_queued_events) || request.body.max_queued_events < 1)
            return encodeError("invalid_limits", "negotiated renderer limits are invalid");

        const nextSession = request.session_id;
        const nextGeneration = request.generation;
        if (typeof nextSession !== "string" || nextSession.length === 0 || !validIdentity(nextSession)
                || !Number.isInteger(nextGeneration) || nextGeneration < 1)
            return encodeError("invalid_session", "negotiation requires a valid session id and generation");

        if (sessionId === nextSession && nextGeneration < generation)
            return encodeError("stale_generation", "cannot roll back to an older generation in the same session");

        if (sessionId !== nextSession || generation !== nextGeneration) {
            resetSessionState(nextSession, nextGeneration);
        }
        negotiatedVersion = selected;
        maxFrameBytes = Math.min(maxFrameBytes, request.body.max_frame_bytes);
        maxWidgets = Math.min(maxWidgets, request.body.max_widgets);
        maxQueuedEvents = Math.min(maxQueuedEvents, request.body.max_queued_events);

        return JSON.stringify({
            protocol: "execute.renderer",
            version: selected,
            request_id: request.request_id,
            session_id: sessionId,
            generation: generation,
            revision: request.revision,
            body: {
                kind: "negotiated",
                renderer: "quickshell-qml",
                supported: {minimum: protocolMinimum, maximum: protocolMaximum},
                max_frame_bytes: maxFrameBytes,
                max_widgets: maxWidgets,
                max_queued_events: maxQueuedEvents
            }
        });
    }

    function instantiate(request): string {
        const body = request.body;
        const key = widgetKey(body.applet_id, body.widget_id);
        if (!validIdentity(body.applet_id) || !validIdentity(body.widget_id))
            return encodeError("invalid_widget_identity", "applet and widget ids must be simple identifiers");
        if (widgets[key] !== undefined)
            return encodeError("duplicate_widget", "widget is already active");
        if (Object.keys(widgets).length >= maxWidgets)
            return encodeError("widget_limit", "renderer widget limit has been reached");
        if (!body.contract || !validComponentContract(body.contract))
            return encodeError("invalid_widget_contract", "component contract is unsupported");
        if (negotiatedVersion === 1 && !validateRecord(body.contract.properties.schema, body.properties, true))
            return encodeError("invalid_properties", "initial properties do not match the declared schema");
        if (negotiatedVersion >= 2 && !validateV2Properties(body.contract.component, body.properties))
            return encodeError("invalid_properties", "initial properties do not match the v2 component schema");
        if (request.revision <= revision)
            return encodeError("stale_revision", "renderer revision must increase");

        const props = copyObject(body.properties);
        const isSurface = body.contract.component === "surface";
        widgets[key] = {
            appletId: body.applet_id,
            widgetId: body.widget_id,
            component: body.contract.component,
            contract: body.contract,
            properties: props,
            isSurface: isSurface,
            revision: request.revision
        };
        const entry = {
            widgetKey: key,
            appletId: body.applet_id,
            widgetId: body.widget_id,
            componentName: body.contract.component,
            text: typeof props.text === "string" ? props.text : "",
            enabled: props.enabled !== undefined ? Boolean(props.enabled) : true,
            nodeJson: JSON.stringify(props),
            sourceRevision: request.revision
        };
        if (isSurface) {
            surfaceModel.append(entry);
        } else {
            widgetModel.append(entry);
            if (isBarEligible(body.contract.component)) {
                barModel.append(entry);
            }
        }
        revision = request.revision;
        return applied(request);
    }

    function patch(request): string {
        const body = request.body;
        const key = widgetKey(body.applet_id, body.widget_id);
        const widget = widgets[key];
        if (widget === undefined)
            return encodeError("unknown_widget", "cannot patch a widget that is not active");
        if (negotiatedVersion === 1 && !validateRecord(widget.contract.properties.schema, body.properties, false))
            return encodeError("invalid_properties", "property patch does not match the declared schema");
        if (negotiatedVersion >= 2 && (body.properties === null || Array.isArray(body.properties) || typeof body.properties !== "object"))
            return encodeError("invalid_properties", "property patch must be an object");
        if (request.revision <= revision)
            return encodeError("stale_revision", "renderer revision must increase");

        const merged = copyObject(widget.properties);
        for (const name in body.properties)
            merged[name] = body.properties[name];
        if (negotiatedVersion >= 2 && !validateV2Properties(widget.component, merged))
            return encodeError("invalid_properties", "patched properties do not match the v2 component schema");

        widget.properties = merged;
        widget.revision = request.revision;
        const serialized = JSON.stringify(merged);
        const model = widget.isSurface ? surfaceModel : widgetModel;
        const index = findModelIndexIn(model, key);
        if (index < 0)
            return encodeError("missing_model_item", "widget model item disappeared");
        updateModelEntry(model, index, merged, serialized, request.revision);
        if (!widget.isSurface) {
            const barIndex = findModelIndexIn(barModel, key);
            if (barIndex >= 0) {
                updateModelEntry(barModel, barIndex, merged, serialized, request.revision);
            }
        }
        revision = request.revision;
        return applied(request);
    }

    function updateModelEntry(model, index: int, merged, serialized: string, nextRevision: int) {
        if (typeof merged.text === "string")
            model.setProperty(index, "text", merged.text);
        if (merged.enabled !== undefined)
            model.setProperty(index, "enabled", Boolean(merged.enabled));
        model.setProperty(index, "nodeJson", serialized);
        model.setProperty(index, "sourceRevision", nextRevision);
    }

    function destroy(request): string {
        const body = request.body;
        const key = widgetKey(body.applet_id, body.widget_id);
        const widget = widgets[key];
        if (widget === undefined)
            return encodeError("unknown_widget", "cannot destroy a widget that is not active");
        if (request.revision <= revision)
            return encodeError("stale_revision", "renderer revision must increase");
        const model = widget.isSurface ? surfaceModel : widgetModel;
        const index = findModelIndexIn(model, key);
        if (index >= 0)
            model.remove(index);
        if (!widget.isSurface) {
            const barIndex = findModelIndexIn(barModel, key);
            if (barIndex >= 0)
                barModel.remove(barIndex);
        }
        delete widgets[key];
        revision = request.revision;
        return applied(request);
    }

    function pollEvents(request): string {
        const body = request.body;
        if (!Number.isInteger(body.after_cursor) || body.after_cursor < 0
                || !Number.isInteger(body.limit) || body.limit < 1 || body.limit > maxQueuedEvents)
            return encodeError("invalid_event_cursor", "event poll cursor or limit is invalid");
        const oldest = eventQueue.length > 0 ? eventQueue[0].cursor : nextEventCursor;
        if (eventOverflow || body.after_cursor + 1 < oldest)
            return JSON.stringify(eventBatch(request, [], Math.max(body.after_cursor, oldest - 1), oldest, true));
        const events = eventQueue.filter((event) => event.cursor > body.after_cursor).slice(0, body.limit);
        const next = events.length > 0 ? events[events.length - 1].cursor : body.after_cursor;
        return JSON.stringify(eventBatch(request, events, next, oldest, false));
    }

    function ackEvents(request): string {
        const through = request.body.through_cursor;
        if (!Number.isInteger(through) || through < 0 || through >= nextEventCursor)
            return encodeError("invalid_event_ack", "event acknowledgement is outside the emitted cursor range");
        eventQueue = eventQueue.filter((event) => event.cursor > through);
        return applied(request);
    }

    function queueSignal(key: string, appletId: string, widgetId: string, name: string, sourceRevision: int, payload) {
        if (tornDown)
            return;
        if (eventQueue.length >= maxQueuedEvents) {
            eventOverflow = true;
            return;
        }
        const widget = widgets[key];
        if (widget === undefined || widget.revision !== sourceRevision || generation < 1)
            return;
        eventQueue.push({
            cursor: nextEventCursor++,
            applet_id: appletId,
            widget_id: widgetId,
            signal: name,
            generation: generation,
            source_revision: sourceRevision,
            payload: payload === undefined ? ({}) : payload
        });
    }

    function eventBatch(request, events, nextCursor: int, oldestCursor: int, overflow: bool) {
        return {
            protocol: "execute.renderer",
            version: negotiatedVersion,
            request_id: request.request_id,
            session_id: sessionId,
            generation: generation,
            revision: request.revision,
            body: {
                kind: "event_batch",
                events: events,
                next_cursor: nextCursor,
                oldest_cursor: oldestCursor,
                overflow: overflow
            }
        };
    }

    function applied(request): string {
        return JSON.stringify({
            protocol: "execute.renderer",
            version: negotiatedVersion,
            request_id: request.request_id,
            session_id: sessionId,
            generation: generation,
            revision: request.revision,
            body: {kind: "applied"}
        });
    }

    function encodeError(code: string, message: string): string {
        const request = activeRequest || ({});
        return JSON.stringify({
            protocol: "execute.renderer",
            version: request.version || 0,
            request_id: request.request_id || 0,
            session_id: request.session_id || sessionId,
            generation: Number.isInteger(request.generation) ? request.generation : generation,
            revision: Number.isInteger(request.revision) ? request.revision : revision,
            body: {kind: "error", code: code, message: message}
        });
    }

    function validComponentContract(contract): bool {
        if (negotiatedVersion === 1)
            return validV1Contract(contract);
        return validV2Contract(contract);
    }

    function validV1Contract(contract): bool {
        if (contract.component !== "text" && contract.component !== "button")
            return false;
        const props = contract.properties;
        if (!props || props.delivery !== "single" || !props.schema || props.schema.type !== "record")
            return false;
        const required = props.schema.required || [];
        const signals = contract.signals || ({});
        if (contract.component === "text" && (!props.schema.fields || !props.schema.fields.text || props.schema.fields.text.type !== "text"
                    || props.schema.fields.text.nullable === true || !required.includes("text")
                    || Object.keys(props.schema.fields).some((key) => key !== "text")
                    || Object.keys(signals).length !== 0))
            return false;
        if (contract.component === "button") {
            if (!props.schema.fields || !props.schema.fields.text || props.schema.fields.text.type !== "text"
                    || props.schema.fields.text.nullable === true
                    || !props.schema.fields.enabled || props.schema.fields.enabled.type !== "boolean"
                    || props.schema.fields.enabled.nullable === true
                    || !required.includes("text") || !required.includes("enabled")
                    || Object.keys(props.schema.fields).some((key) => key !== "text" && key !== "enabled")
                    || Object.keys(signals).length !== 1 || signals.clicked === undefined)
                return false;
            const clicked = signals.clicked;
            if (!clicked || clicked.delivery !== "events" || !clicked.schema || clicked.schema.type !== "record"
                    || Object.keys(clicked.schema.fields || {}).length !== 0
                    || (clicked.schema.required || []).length !== 0)
                return false;
        }
        return true;
    }

    function isV2ComponentName(name): bool {
        return name === "text" || name === "button" || name === "surface"
            || name === "row" || name === "column" || name === "label"
            || name === "icon" || name === "image" || name === "progress"
            || name === "slider" || name === "list" || name === "toggle";
    }

    function validV2Contract(contract): bool {
        if (!isV2ComponentName(contract.component))
            return false;
        if (contract.component === "text" || contract.component === "button")
            return validV1Contract(contract);
        const props = contract.properties;
        if (!props || props.delivery !== "single" || !props.schema || typeof props.schema !== "object")
            return false;
        const signals = contract.signals || ({});
        if (typeof signals !== "object" || Array.isArray(signals))
            return false;
        for (const sigName in signals) {
            const sig = signals[sigName];
            if (!sig || sig.delivery !== "events" || !sig.schema || typeof sig.schema !== "object")
                return false;
        }
        return true;
    }

    function validateV2Properties(componentName, value): bool {
        if (value === null || Array.isArray(value) || typeof value !== "object")
            return false;
        switch (componentName) {
        case "text":
            return typeof value.text === "string";
        case "button":
            return typeof value.text === "string" && typeof value.enabled === "boolean";
        case "surface": {
            const layers = ["background", "bottom", "top", "overlay"];
            if (layers.indexOf(value.layer) < 0)
                return false;
            if (value.keyboard_interactivity !== undefined
                    && ["none", "exclusive", "on_demand"].indexOf(value.keyboard_interactivity) < 0)
                return false;
            if (value.exclusive_zone !== undefined && (!Number.isInteger(value.exclusive_zone) || value.exclusive_zone < -1))
                return false;
            if (value.auto_hide_ms !== undefined && (!Number.isInteger(value.auto_hide_ms) || value.auto_hide_ms < 0))
                return false;
            if (value.child !== undefined && !validateV2Node(value.child))
                return false;
            if (value.children !== undefined && (!Array.isArray(value.children) || !value.children.every(validateV2Node)))
                return false;
            return true;
        }
        case "row":
        case "column":
            return Array.isArray(value.children) && value.children.every(validateV2Node);
        case "label":
            return typeof value.text === "string" && (value.icon === undefined || isSafeIconName(value.icon));
        case "icon":
            return isSafeIconName(value.name);
        case "image":
            return isSafeImagePath(value.path);
        case "progress":
            return typeof value.value === "number" && isFinite(value.value);
        case "slider":
            return typeof value.value === "number" && isFinite(value.value)
                && (value.step === undefined || (typeof value.step === "number" && value.step > 0))
                && (value.debounce_ms === undefined || (Number.isInteger(value.debounce_ms) && value.debounce_ms >= 0));
        case "list":
            return Array.isArray(value.items) && value.items.every((item) =>
                item !== null && !Array.isArray(item) && typeof item === "object"
                && typeof item.id === "string" && item.id.length > 0
                && typeof item.label === "string"
            );
        case "toggle":
            return typeof value.checked === "boolean";
        default:
            return false;
        }
    }

    function validateV2Node(node): bool {
        if (node === null || Array.isArray(node) || typeof node !== "object")
            return false;
        if (!isV2ComponentName(node.component))
            return false;
        return validateV2Properties(node.component, node);
    }

    function validateRecord(schema, value, complete: bool): bool {
        if (!schema || schema.type !== "record" || value === null || Array.isArray(value)
                || typeof value !== "object")
            return false;
        const declared = schema.fields || ({});
        for (const key in value) {
            if (declared[key] === undefined || !matchesSchema(declared[key], value[key]))
                return false;
        }
        if (complete) {
            const required = schema.required || [];
            for (let index = 0; index < required.length; index++) {
                if (value[required[index]] === undefined)
                    return false;
            }
        }
        return true;
    }

    function matchesSchema(schema, value): bool {
        if (!schema)
            return false;
        switch (schema.type) {
        case "text":
        case "path":
            return typeof value === "string";
        case "integer":
            return typeof value === "number" && Number.isInteger(value);
        case "number":
            return typeof value === "number" && isFinite(value);
        case "boolean":
            return typeof value === "boolean";
        case "record":
            return validateRecord(schema, value, true);
        case "list":
            if (!Array.isArray(value))
                return false;
            return value.every((item) => matchesSchema(schema.items, item));
        case "json":
            return true;
        default:
            return false;
        }
    }

    function copyObject(value) {
        return JSON.parse(JSON.stringify(value));
    }

    function findModelIndexIn(model, key: string): int {
        for (let index = 0; index < model.count; index++) {
            if (model.get(index).widgetKey === key)
                return index;
        }
        return -1;
    }

    function widgetKey(appletId: string, widgetId: string): string {
        return appletId + "::" + widgetId;
    }

    function validIdentity(value): bool {
        return typeof value === "string" && value.length > 0 && value.length <= 128
                && /^[A-Za-z0-9._-]+$/.test(value);
    }
}
