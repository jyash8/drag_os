import QtQuick
import QtQuick.Layouts
import Quickshell
import Quickshell.Io
import Quickshell.Wayland

ShellRoot {
    id: root

    // Material 3 dark tokens (synced dynamically from compositor via `config.get`)
    property color colSurface: "#141218"
    property color colSurfaceContainer: "#211F26"
    property color colSurfaceContainerHigh: "#2B2930"
    property color colSurfaceContainerHighest: "#36343B"
    property color colPrimary: "#D0BCFF"
    property color colOnPrimary: "#381E72"
    property color colPrimaryContainer: "#4F378B"
    property color colOnPrimaryContainer: "#EADDFF"
    property color colOnSurface: "#E6E0E9"
    property color colOnSurfaceVariant: "#CAC4D0"
    property color colOutlineVariant: "#49454F"
    property color colError: "#D32F2F"

    property var workspaces: []
    property int activeWorkspace: 0
    property string layoutMode: "tiling"
    property var windows: []
    property var activeWindow: null

    property bool quickSettingsOpen: false
    property bool calendarOpen: false
    property real volumePercent: 65
    property bool muted: false
    property real brightnessPercent: 80

    property int nextRpcId: 1
    property var pendingCallbacks: ({})
    property string currentTimeStr: Qt.formatDateTime(new Date(), "hh:mm AP · ddd, MMM d")

    function sendRpc(method, params, cb) {
        if (!ipcSocket.connected) return;
        const id = root.nextRpcId++;
        if (cb) root.pendingCallbacks[id] = cb;
        const payload = JSON.stringify({
            jsonrpc: "2.0",
            id: id,
            method: method,
            params: params || {}
        }) + "\n";
        ipcSocket.write(payload);
        ipcSocket.flush();
    }

    function refreshAll() {
        sendRpc("config.get", {}, function(cfg) {
            if (cfg && cfg.theme) {
                if (cfg.theme.surface) root.colSurface = cfg.theme.surface;
                if (cfg.theme.surface_container) root.colSurfaceContainer = cfg.theme.surface_container;
                if (cfg.theme.surface_container_high) root.colSurfaceContainerHigh = cfg.theme.surface_container_high;
                if (cfg.theme.surface_container_highest) root.colSurfaceContainerHighest = cfg.theme.surface_container_highest;
                if (cfg.theme.primary) root.colPrimary = cfg.theme.primary;
                if (cfg.theme.primary_container) root.colPrimaryContainer = cfg.theme.primary_container;
                if (cfg.theme.on_primary_container) root.colOnPrimaryContainer = cfg.theme.on_primary_container;
                if (cfg.theme.outline_variant) root.colOutlineVariant = cfg.theme.outline_variant;
                if (cfg.theme.error) root.colError = cfg.theme.error;
            }
        });
        refreshWorkspaces();
        refreshWindows();
    }

    function refreshWorkspaces() {
        sendRpc("workspace.list", {}, function(list) {
            if (Array.isArray(list)) {
                root.workspaces = list;
                for (let i = 0; i < list.length; i++) {
                    if (list[i].active) {
                        root.activeWorkspace = list[i].index;
                        root.layoutMode = list[i].mode || "tiling";
                    }
                }
            }
        });
    }

    function refreshWindows() {
        sendRpc("window.list", {}, function(list) {
            if (Array.isArray(list)) {
                root.windows = list;
                let found = null;
                for (let i = 0; i < list.length; i++) {
                    if (list[i].focused) {
                        found = list[i];
                        break;
                    }
                }
                root.activeWindow = found;
            }
        });
    }

    function handleIpcLine(line) {
        const trimmed = line.trim();
        if (!trimmed) return;
        let msg;
        try {
            msg = JSON.parse(trimmed);
        } catch (e) {
            return;
        }
        if (msg.id !== undefined && msg.id !== null) {
            const cb = root.pendingCallbacks[msg.id];
            if (cb) {
                delete root.pendingCallbacks[msg.id];
                if (msg.result !== undefined) cb(msg.result);
            }
            return;
        }
        if (msg.method) {
            switch (msg.method) {
                case "workspace.changed":
                    if (msg.params && msg.params.workspace !== undefined) {
                        root.activeWorkspace = msg.params.workspace;
                    }
                    if (msg.params && msg.params.mode) {
                        root.layoutMode = msg.params.mode;
                    }
                    refreshWorkspaces();
                    refreshWindows();
                    break;
                case "workspace.mode_changed":
                    if (msg.params && msg.params.workspace === root.activeWorkspace && msg.params.mode) {
                        root.layoutMode = msg.params.mode;
                    }
                    refreshWorkspaces();
                    break;
                case "window.opened":
                case "window.closed":
                case "window.focused":
                case "window.title":
                case "window.minimized":
                    refreshWorkspaces();
                    refreshWindows();
                    break;
                case "config.reloaded":
                    refreshAll();
                    break;
            }
        }
    }

    Socket {
        id: ipcSocket
        path: Quickshell.env("MYWIMA_SOCKET") || ""
        connected: path.length > 0
        parser: SplitParser {
            splitMarker: "\n"
            onRead: line => root.handleIpcLine(line)
        }
        onConnectionStateChanged: {
            if (connected) {
                root.refreshAll();
                root.sendRpc("subscribe", { events: ["workspace", "window", "mode", "config"] });
            }
        }
    }

    Timer {
        interval: 1000
        running: true
        repeat: true
        onTriggered: {
            root.currentTimeStr = Qt.formatDateTime(new Date(), "hh:mm AP · ddd, MMM d");
        }
    }

    Timer {
        id: reconnectTimer
        interval: 1500
        running: !ipcSocket.connected && (Quickshell.env("MYWIMA_SOCKET") || "").length > 0
        repeat: true
        onTriggered: {
            ipcSocket.connected = false;
            ipcSocket.connected = true;
        }
    }

    // =========================================================================
    // 1. GNOME-STYLE MATERIAL 3 TOP BAR
    // =========================================================================
    PanelWindow {
        id: topBar
        WlrLayershell.namespace: "mywima-topbar"
        WlrLayershell.layer: WlrLayer.Top
        anchors {
            top: true
            left: true
            right: true
        }
        exclusiveZone: 36
        implicitHeight: 36
        color: "transparent"

        Rectangle {
            anchors.fill: parent
            color: Qt.rgba(root.colSurface.r, root.colSurface.g, root.colSurface.b, 0.92)
            border.width: 0

            Rectangle {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.bottom: parent.bottom
                height: 1
                color: Qt.rgba(root.colOutlineVariant.r, root.colOutlineVariant.g, root.colOutlineVariant.b, 0.55)
            }

            // Left: Workspace M3 pill chips + active window title
            RowLayout {
                anchors.left: parent.left
                anchors.leftMargin: 10
                anchors.verticalCenter: parent.verticalCenter
                spacing: 6

                Rectangle {
                    radius: 14
                    color: root.colSurfaceContainer
                    border.width: 1
                    border.color: root.colOutlineVariant
                    implicitHeight: 26
                    implicitWidth: wsRow.implicitWidth + 12

                    Row {
                        id: wsRow
                        anchors.centerIn: parent
                        spacing: 4

                        Repeater {
                            model: 4
                            delegate: Rectangle {
                                readonly property int wsIdx: index
                                readonly property bool isActive: root.activeWorkspace === wsIdx
                                readonly property int winCount: (root.workspaces[wsIdx] && root.workspaces[wsIdx].window_count) ? root.workspaces[wsIdx].window_count : 0
                                width: isActive ? 28 : 20
                                height: 18
                                radius: 9
                                color: isActive ? root.colPrimary : (winCount > 0 ? root.colSurfaceContainerHighest : "transparent")

                                Behavior on width { NumberAnimation { duration: 140; easing.type: Easing.OutCubic } }

                                Text {
                                    anchors.centerIn: parent
                                    text: (wsIdx + 1).toString()
                                    font.pixelSize: 11
                                    font.weight: isActive ? Font.Bold : Font.Medium
                                    color: isActive ? root.colOnPrimary : root.colOnSurfaceVariant
                                }

                                MouseArea {
                                    anchors.fill: parent
                                    cursorShape: Qt.PointingHandCursor
                                    onClicked: root.sendRpc("workspace.switch", { workspace: wsIdx })
                                }
                            }
                        }
                    }
                }

                // Active app title capsule
                Rectangle {
                    visible: root.activeWindow !== null
                    radius: 14
                    color: root.colSurfaceContainer
                    implicitHeight: 26
                    implicitWidth: Math.min(260, activeTitleText.implicitWidth + 20)

                    Text {
                        id: activeTitleText
                        anchors.centerIn: parent
                        width: parent.width - 16
                        elide: Text.ElideRight
                        horizontalAlignment: Text.AlignHCenter
                        text: root.activeWindow ? (root.activeWindow.title || root.activeWindow.app_id || "Window") : ""
                        font.pixelSize: 12
                        font.weight: Font.Medium
                        color: root.colOnSurface
                    }
                }
            }

            // Center: Clock & Date pill -> opens Calendar PopupWindow
            Rectangle {
                id: clockPill
                anchors.centerIn: parent
                radius: 14
                height: 26
                width: clockLabel.implicitWidth + 22
                color: root.calendarOpen ? root.colPrimaryContainer : root.colSurfaceContainer
                border.width: 1
                border.color: root.calendarOpen ? root.colPrimary : root.colOutlineVariant

                Text {
                    id: clockLabel
                    anchors.centerIn: parent
                    text: root.currentTimeStr
                    font.pixelSize: 12
                    font.weight: Font.DemiBold
                    color: root.calendarOpen ? root.colOnPrimaryContainer : root.colOnSurface
                }

                MouseArea {
                    anchors.fill: parent
                    cursorShape: Qt.PointingHandCursor
                    onClicked: {
                        root.quickSettingsOpen = false;
                        root.calendarOpen = !root.calendarOpen;
                    }
                }
            }

            // Right: Mode chip + Quick Settings capsule
            RowLayout {
                anchors.right: parent.right
                anchors.rightMargin: 10
                anchors.verticalCenter: parent.verticalCenter
                spacing: 6

                Rectangle {
                    id: modeChip
                    radius: 14
                    implicitHeight: 26
                    implicitWidth: modeChipText.implicitWidth + 18
                    color: root.layoutMode === "tiling" ? root.colPrimaryContainer : root.colSurfaceContainerHigh
                    border.width: 1
                    border.color: root.layoutMode === "tiling" ? root.colPrimary : root.colOutlineVariant

                    Text {
                        id: modeChipText
                        anchors.centerIn: parent
                        text: root.layoutMode === "tiling" ? "Tiling" : "Floating"
                        font.pixelSize: 11
                        font.weight: Font.DemiBold
                        color: root.layoutMode === "tiling" ? root.colOnPrimaryContainer : root.colOnSurface
                    }

                    MouseArea {
                        anchors.fill: parent
                        cursorShape: Qt.PointingHandCursor
                        onClicked: root.sendRpc("workspace.toggle_mode", {})
                    }
                }

                Rectangle {
                    id: quickSettingsPill
                    radius: 14
                    implicitHeight: 26
                    implicitWidth: qsPillRow.implicitWidth + 18
                    color: root.quickSettingsOpen ? root.colPrimaryContainer : root.colSurfaceContainerHigh
                    border.width: 1
                    border.color: root.quickSettingsOpen ? root.colPrimary : root.colOutlineVariant

                    Row {
                        id: qsPillRow
                        anchors.centerIn: parent
                        spacing: 6

                        Text {
                            text: "Quick Settings"
                            font.pixelSize: 11
                            font.weight: Font.DemiBold
                            color: root.quickSettingsOpen ? root.colOnPrimaryContainer : root.colOnSurface
                        }

                        Text {
                            text: root.quickSettingsOpen ? "▲" : "▼"
                            font.pixelSize: 9
                            anchors.verticalCenter: parent.verticalCenter
                            color: root.quickSettingsOpen ? root.colOnPrimaryContainer : root.colOnSurfaceVariant
                        }
                    }

                    MouseArea {
                        anchors.fill: parent
                        cursorShape: Qt.PointingHandCursor
                        onClicked: {
                            root.calendarOpen = false;
                            root.quickSettingsOpen = !root.quickSettingsOpen;
                        }
                    }
                }
            }
        }

        // Calendar Popover
        PopupWindow {
            id: calendarPopup
            visible: root.calendarOpen
            anchor {
                item: clockPill
                edges: Edges.Bottom
                gravity: Edges.Bottom
                adjustment: PopupAdjustment.SlideX
            }
            implicitWidth: 250
            implicitHeight: 150
            color: "transparent"

            Rectangle {
                anchors.fill: parent
                anchors.topMargin: 6
                radius: 22
                color: root.colSurfaceContainer
                border.width: 1
                border.color: root.colOutlineVariant

                ColumnLayout {
                    anchors.fill: parent
                    anchors.margins: 16
                    spacing: 8

                    Text {
                        text: Qt.formatDateTime(new Date(), "dddd")
                        font.pixelSize: 13
                        font.weight: Font.Medium
                        color: root.colPrimary
                    }
                    Text {
                        text: Qt.formatDateTime(new Date(), "MMMM d, yyyy")
                        font.pixelSize: 20
                        font.weight: Font.Bold
                        color: root.colOnSurface
                    }
                    Text {
                        text: Qt.formatDateTime(new Date(), "hh:mm:ss AP")
                        font.pixelSize: 14
                        color: root.colOnSurfaceVariant
                    }
                }
            }
        }

        // Collapsible Material 3 Quick Settings Card
        PopupWindow {
            id: quickSettingsPopup
            visible: root.quickSettingsOpen
            anchor {
                item: quickSettingsPill
                edges: Edges.Bottom
                gravity: Edges.Bottom
                adjustment: PopupAdjustment.SlideX
            }
            implicitWidth: 332
            implicitHeight: 318
            color: "transparent"

            Rectangle {
                anchors.fill: parent
                anchors.topMargin: 6
                radius: 24
                color: root.colSurfaceContainer
                border.width: 1
                border.color: root.colOutlineVariant

                ColumnLayout {
                    anchors.fill: parent
                    anchors.margins: 16
                    spacing: 12

                    RowLayout {
                        Layout.fillWidth: true
                        Text {
                            text: "System & Layout"
                            font.pixelSize: 14
                            font.weight: Font.Bold
                            color: root.colOnSurface
                            Layout.fillWidth: true
                        }
                        Rectangle {
                            radius: 12
                            width: 24
                            height: 24
                            color: root.colSurfaceContainerHigh
                            Text {
                                anchors.centerIn: parent
                                text: "✕"
                                font.pixelSize: 11
                                color: root.colOnSurfaceVariant
                            }
                            MouseArea {
                                anchors.fill: parent
                                cursorShape: Qt.PointingHandCursor
                                onClicked: root.quickSettingsOpen = false
                            }
                        }
                    }

                    // 2-Column Material 3 Toggle Tiles
                    GridLayout {
                        columns: 2
                        columnSpacing: 10
                        rowSpacing: 10
                        Layout.fillWidth: true

                        // Tile 1: Workspace Tiling / Floating Toggle
                        Rectangle {
                            Layout.fillWidth: true
                            height: 58
                            radius: 18
                            color: root.layoutMode === "tiling" ? root.colPrimary : root.colPrimaryContainer
                            Column {
                                anchors.verticalCenter: parent.verticalCenter
                                anchors.left: parent.left
                                anchors.leftMargin: 14
                                spacing: 2
                                Text {
                                    text: root.layoutMode === "tiling" ? "Mode: Tiling" : "Mode: Floating"
                                    font.pixelSize: 12
                                    font.weight: Font.Bold
                                    color: root.layoutMode === "tiling" ? root.colOnPrimary : root.colOnPrimaryContainer
                                }
                                Text {
                                    text: root.layoutMode === "tiling" ? "Dwindle grid active" : "Free drag & snap"
                                    font.pixelSize: 10
                                    color: root.layoutMode === "tiling" ? root.colOnPrimary : root.colOnPrimaryContainer
                                    opacity: 0.85
                                }
                            }
                            MouseArea {
                                anchors.fill: parent
                                cursorShape: Qt.PointingHandCursor
                                onClicked: root.sendRpc("workspace.toggle_mode", {})
                            }
                        }

                        // Tile 2: Toggle Active Window Float
                        Rectangle {
                            Layout.fillWidth: true
                            height: 58
                            radius: 18
                            color: (root.activeWindow && root.activeWindow.floating) ? root.colPrimaryContainer : root.colSurfaceContainerHigh
                            border.width: 1
                            border.color: root.colOutlineVariant
                            Column {
                                anchors.verticalCenter: parent.verticalCenter
                                anchors.left: parent.left
                                anchors.leftMargin: 14
                                spacing: 2
                                Text {
                                    text: "Window Float"
                                    font.pixelSize: 12
                                    font.weight: Font.Bold
                                    color: (root.activeWindow && root.activeWindow.floating) ? root.colOnPrimaryContainer : root.colOnSurface
                                }
                                Text {
                                    text: root.activeWindow ? (root.activeWindow.floating ? "Floating" : "Tiled") : "No active window"
                                    font.pixelSize: 10
                                    color: root.colOnSurfaceVariant
                                }
                            }
                            MouseArea {
                                anchors.fill: parent
                                cursorShape: Qt.PointingHandCursor
                                onClicked: root.sendRpc("window.toggle_float", {})
                            }
                        }

                        // Tile 3: Snap Maximize Active Window
                        Rectangle {
                            Layout.fillWidth: true
                            height: 52
                            radius: 16
                            color: root.colSurfaceContainerHigh
                            border.width: 1
                            border.color: root.colOutlineVariant
                            Column {
                                anchors.verticalCenter: parent.verticalCenter
                                anchors.left: parent.left
                                anchors.leftMargin: 14
                                spacing: 2
                                Text {
                                    text: "Snap Maximize"
                                    font.pixelSize: 12
                                    font.weight: Font.DemiBold
                                    color: root.colOnSurface
                                }
                                Text {
                                    text: "Fill usable area"
                                    font.pixelSize: 10
                                    color: root.colOnSurfaceVariant
                                }
                            }
                            MouseArea {
                                anchors.fill: parent
                                cursorShape: Qt.PointingHandCursor
                                onClicked: root.sendRpc("window.snap", { zone: "maximize" })
                            }
                        }

                        // Tile 4: Reload Config
                        Rectangle {
                            Layout.fillWidth: true
                            height: 52
                            radius: 16
                            color: root.colSurfaceContainerHigh
                            border.width: 1
                            border.color: root.colOutlineVariant
                            Column {
                                anchors.verticalCenter: parent.verticalCenter
                                anchors.left: parent.left
                                anchors.leftMargin: 14
                                spacing: 2
                                Text {
                                    text: "Reload Config"
                                    font.pixelSize: 12
                                    font.weight: Font.DemiBold
                                    color: root.colOnSurface
                                }
                                Text {
                                    text: "Apply config.toml"
                                    font.pixelSize: 10
                                    color: root.colOnSurfaceVariant
                                }
                            }
                            MouseArea {
                                anchors.fill: parent
                                cursorShape: Qt.PointingHandCursor
                                onClicked: root.sendRpc("config.reload", {})
                            }
                        }
                    }

                    // M3 Thick-Track Volume Slider
                    ColumnLayout {
                        Layout.fillWidth: true
                        spacing: 4
                        RowLayout {
                            Layout.fillWidth: true
                            Text {
                                text: "Volume"
                                font.pixelSize: 11
                                font.weight: Font.Medium
                                color: root.colOnSurfaceVariant
                                Layout.fillWidth: true
                            }
                            Text {
                                text: Math.round(root.volumePercent) + "%"
                                font.pixelSize: 11
                                font.weight: Font.Bold
                                color: root.colPrimary
                            }
                        }
                        Rectangle {
                            Layout.fillWidth: true
                            height: 22
                            radius: 11
                            color: root.colSurfaceContainerHighest
                            Rectangle {
                                width: Math.max(22, parent.width * (root.volumePercent / 100.0))
                                height: parent.height
                                radius: 11
                                color: root.colPrimary
                            }
                            MouseArea {
                                anchors.fill: parent
                                cursorShape: Qt.PointingHandCursor
                                onClicked: mouse => {
                                    root.volumePercent = Math.max(0, Math.min(100, (mouse.x / width) * 100));
                                }
                                onPositionChanged: mouse => {
                                    if (pressed) root.volumePercent = Math.max(0, Math.min(100, (mouse.x / width) * 100));
                                }
                            }
                        }
                    }

                    // M3 Thick-Track Brightness Slider
                    ColumnLayout {
                        Layout.fillWidth: true
                        spacing: 4
                        RowLayout {
                            Layout.fillWidth: true
                            Text {
                                text: "Brightness"
                                font.pixelSize: 11
                                font.weight: Font.Medium
                                color: root.colOnSurfaceVariant
                                Layout.fillWidth: true
                            }
                            Text {
                                text: Math.round(root.brightnessPercent) + "%"
                                font.pixelSize: 11
                                font.weight: Font.Bold
                                color: root.colPrimary
                            }
                        }
                        Rectangle {
                            Layout.fillWidth: true
                            height: 22
                            radius: 11
                            color: root.colSurfaceContainerHighest
                            Rectangle {
                                width: Math.max(22, parent.width * (root.brightnessPercent / 100.0))
                                height: parent.height
                                radius: 11
                                color: root.colPrimary
                            }
                            MouseArea {
                                anchors.fill: parent
                                cursorShape: Qt.PointingHandCursor
                                onClicked: mouse => {
                                    root.brightnessPercent = Math.max(5, Math.min(100, (mouse.x / width) * 100));
                                }
                                onPositionChanged: mouse => {
                                    if (pressed) root.brightnessPercent = Math.max(5, Math.min(100, (mouse.x / width) * 100));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // =========================================================================
    // 2. FLOATING MATERIAL 3 PILL BOTTOM DOCK
    // =========================================================================
    PanelWindow {
        id: bottomDock
        WlrLayershell.namespace: "mywima-dock"
        WlrLayershell.layer: WlrLayer.Top
        anchors {
            bottom: true
        }
        margins.bottom: 8
        exclusiveZone: 58
        implicitHeight: 54
        implicitWidth: Math.max(220, dockRow.implicitWidth + 24)
        color: "transparent"

        Rectangle {
            anchors.fill: parent
            radius: 22
            color: Qt.rgba(root.colSurfaceContainer.r, root.colSurfaceContainer.g, root.colSurfaceContainer.b, 0.94)
            border.width: 1
            border.color: root.colOutlineVariant

            Row {
                id: dockRow
                anchors.centerIn: parent
                spacing: 8

                // App Launcher Pill
                Rectangle {
                    width: 40
                    height: 38
                    radius: 14
                    color: root.colPrimaryContainer
                    Text {
                        anchors.centerIn: parent
                        text: ">_"
                        font.pixelSize: 13
                        font.weight: Font.Bold
                        color: root.colOnPrimaryContainer
                    }
                    MouseArea {
                        anchors.fill: parent
                        cursorShape: Qt.PointingHandCursor
                        onClicked: root.sendRpc("action.dispatch", { action: "kitty" })
                    }
                }

                Rectangle {
                    visible: root.windows.length > 0
                    width: 1
                    height: 26
                    anchors.verticalCenter: parent.verticalCenter
                    color: root.colOutlineVariant
                }

                Repeater {
                    model: root.windows
                    delegate: Rectangle {
                        readonly property var winData: modelData
                        readonly property string labelStr: (winData.app_id && winData.app_id.length > 0) ? winData.app_id : (winData.title || "App")
                        width: Math.max(46, Math.min(140, appTxt.implicitWidth + 20))
                        height: 38
                        radius: 14
                        color: winData.focused ? root.colPrimaryContainer : (winData.minimized ? root.colSurface : root.colSurfaceContainerHigh)
                        border.width: winData.focused ? 1 : 0
                        border.color: root.colPrimary
                        opacity: winData.minimized ? 0.68 : 1.0

                        Text {
                            id: appTxt
                            anchors.centerIn: parent
                            anchors.verticalCenterOffset: -2
                            width: parent.width - 14
                            elide: Text.ElideRight
                            horizontalAlignment: Text.AlignHCenter
                            text: labelStr
                            font.pixelSize: 11
                            font.weight: winData.focused ? Font.Bold : Font.Medium
                            color: winData.focused ? root.colOnPrimaryContainer : root.colOnSurface
                        }

                        // Material 3 active / running / minimized indicator pill
                        Rectangle {
                            anchors.horizontalCenter: parent.horizontalCenter
                            anchors.bottom: parent.bottom
                            anchors.bottomMargin: 3
                            height: 3
                            radius: 1.5
                            width: winData.focused ? 18 : (winData.minimized ? 5 : 9)
                            color: winData.focused ? root.colPrimary : root.colOnSurfaceVariant
                        }

                        MouseArea {
                            anchors.fill: parent
                            cursorShape: Qt.PointingHandCursor
                            onClicked: {
                                if (winData.minimized) {
                                    root.sendRpc("window.unminimize", { id: winData.id });
                                } else {
                                    root.sendRpc("window.focus", { id: winData.id });
                                }
                            }
                        }
                    }
                }

                // Restore minimized quick button when no windows shown or minimized exists
                Rectangle {
                    width: 36
                    height: 38
                    radius: 14
                    color: root.colSurfaceContainerHigh
                    border.width: 1
                    border.color: root.colOutlineVariant
                    Text {
                        anchors.centerIn: parent
                        text: root.layoutMode === "tiling" ? "⊞" : "❐"
                        font.pixelSize: 14
                        color: root.colPrimary
                    }
                    MouseArea {
                        anchors.fill: parent
                        cursorShape: Qt.PointingHandCursor
                        onClicked: root.sendRpc("workspace.toggle_mode", {})
                    }
                }
            }
        }
    }
}
