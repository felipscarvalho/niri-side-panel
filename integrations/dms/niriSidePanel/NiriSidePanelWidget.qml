import QtQuick
import Quickshell
import qs.Common
import qs.Services
import qs.Widgets
import qs.Modules.Plugins

PluginComponent {
    id: root

    property string activePanel: ""
    property bool activeFixed: false
    property bool activeDocked: false
    property bool activeExpanded: false
    property var runningPanels: ({})
    property bool daemonOnline: false
    property bool busy: false
    property string errorText: ""
    property int commandSerial: 0

    readonly property string outputName: root.parentScreen?.name || ""
    readonly property string defaultBinaryPath: Quickshell.env("HOME") + "/.local/bin/niri-side-panel"
    readonly property string configuredBinaryPath: pluginData.binaryPath || ""
    readonly property string binaryPath: configuredBinaryPath === "" || configuredBinaryPath === "niri-side-panel"
        ? defaultBinaryPath
        : configuredBinaryPath
    readonly property string panelSide: pluginData.side || "right"
    readonly property real ticktickWidth: (pluginData.ticktickWidth ?? 70) / 100
    readonly property real obsidianWidth: (pluginData.obsidianWidth ?? 70) / 100
    readonly property real readestWidth: (pluginData.readestWidth ?? 70) / 100
    readonly property real discordWidth: (pluginData.discordWidth ?? 70) / 100
    readonly property real panelHeight: (pluginData.panelHeight ?? 100) / 100
    readonly property int panelMargin: pluginData.panelMargin ?? 4
    readonly property int closeAnimationMs: pluginData.closeAnimationMs ?? 260
    readonly property bool showLabel: pluginData.showLabel ?? true

    popoutWidth: 360
    popoutHeight: 480

    Timer {
        interval: 2000
        repeat: true
        running: true
        triggeredOnStart: true
        onTriggered: root.refreshStatus()
    }

    function run(arguments, callback, timeoutMs) {
        commandSerial += 1;
        const command = [binaryPath].concat(arguments);
        Proc.runCommand(
            "niriSidePanel." + outputName.replace(/[^a-zA-Z0-9]/g, "_") + "." + commandSerial,
            command,
            callback,
            0,
            timeoutMs || 5000
        );
    }

    function scoped(arguments) {
        const result = arguments.slice();
        if (outputName !== "")
            result.push("--output", outputName);
        return result;
    }

    function refreshStatus() {
        run(scoped(["--json", "status"]), (stdout, exitCode) => {
            daemonOnline = exitCode === 0;
            if (exitCode !== 0) {
                activePanel = "";
                activeFixed = false;
                activeDocked = false;
                activeExpanded = false;
                runningPanels = ({});
                return;
            }
            try {
                const reply = JSON.parse(stdout);
                const nextActivePanel = reply.data?.active || "";
                let nextActiveFixed = false;
                let nextActiveDocked = false;
                let nextActiveExpanded = false;
                const nextRunningPanels = {};
                for (const panel of reply.data?.panels || []) {
                    nextRunningPanels[panel.name] = panel.running === true;
                    if (panel.name === nextActivePanel) {
                        nextActiveFixed = panel.fixed === true;
                        nextActiveDocked = panel.docked === true;
                        nextActiveExpanded = panel.expanded === true;
                    }
                }
                activePanel = nextActivePanel;
                activeFixed = nextActiveFixed;
                activeDocked = nextActiveDocked;
                activeExpanded = nextActiveExpanded;
                runningPanels = nextRunningPanels;
                errorText = "";
            } catch (error) {
                daemonOnline = false;
                activePanel = "";
                activeFixed = false;
                activeDocked = false;
                activeExpanded = false;
                runningPanels = ({});
            }
        }, 3000);
    }

    function panelIsRunning(panel) {
        return runningPanels[panel] === true;
    }

    function togglePanel(panel, width) {
        busy = true;
        errorText = "";
        run(scoped([
            "--json",
            "toggle",
            panel,
            "--width", String(width),
            "--height", String(panelHeight),
            "--margin", String(panelMargin),
            "--side", panelSide,
            "--close-animation-ms", String(closeAnimationMs)
        ]), (stdout, exitCode) => {
            busy = false;
            if (exitCode !== 0) {
                errorText = stdout.trim() || "Could not reach niri-side-panel";
                ToastService.showError(errorText);
            }
            refreshStatus();
        }, 15000);
    }

    function changeRuntimeState(command) {
        if (activePanel === "")
            return;
        busy = true;
        errorText = "";
        run(["--json", command, activePanel, "toggle"], (stdout, exitCode) => {
            busy = false;
            if (exitCode !== 0) {
                errorText = stdout.trim() || "Could not update " + activePanel;
                ToastService.showError(errorText);
            }
            refreshStatus();
        }, 5000);
    }

    function hidePanel() {
        busy = true;
        run(scoped(["--json", "hide"]), (stdout, exitCode) => {
            busy = false;
            if (exitCode !== 0)
                ToastService.showError(stdout.trim() || "Could not hide the panel");
            refreshStatus();
        }, 5000);
    }

    function closeApplication(panel) {
        busy = true;
        errorText = "";
        run(["--json", "close", panel], (stdout, exitCode) => {
            busy = false;
            if (exitCode !== 0) {
                errorText = stdout.trim() || "Could not close " + panel;
                ToastService.showError(errorText);
            }
            refreshStatus();
        }, 10000);
    }

    component PanelButton: Rectangle {
        id: button
        required property string panelName
        required property string label
        required property string iconName
        required property real panelWidth

        width: parent.width
        height: 58
        radius: Theme.cornerRadius
        color: root.activePanel === panelName
            ? Theme.primary
            : (mouse.containsMouse ? Theme.surfaceContainerHighest : Theme.surfaceContainerHigh)

        DankIcon {
            id: buttonIcon
            name: button.iconName
            size: 24
            color: root.activePanel === button.panelName ? Theme.primaryText : Theme.primary
            anchors.left: parent.left
            anchors.leftMargin: Theme.spacingL
            anchors.verticalCenter: parent.verticalCenter
        }

        Column {
            anchors.left: buttonIcon.right
            anchors.leftMargin: Theme.spacingM
            anchors.right: stateIcon.left
            anchors.rightMargin: Theme.spacingM
            anchors.verticalCenter: parent.verticalCenter
            spacing: 2

            StyledText {
                text: button.label
                font.pixelSize: Theme.fontSizeMedium
                font.weight: Font.Bold
                color: root.activePanel === button.panelName
                    ? Theme.primaryText : Theme.surfaceText
            }

            StyledText {
                text: root.activePanel === button.panelName ? "Visible — click to hide" : "Open side panel"
                font.pixelSize: Theme.fontSizeSmall
                color: root.activePanel === button.panelName
                    ? Theme.withAlpha(Theme.primaryText, 0.76) : Theme.surfaceVariantText
            }
        }

        DankIcon {
            id: stateIcon
            name: root.activePanel === button.panelName ? "close" : "chevron_right"
            size: 20
            color: root.activePanel === button.panelName ? Theme.primaryText : Theme.surfaceVariantText
            anchors.right: closeApplicationButton.visible ? closeApplicationButton.left : parent.right
            anchors.rightMargin: closeApplicationButton.visible ? Theme.spacingS : Theme.spacingL
            anchors.verticalCenter: parent.verticalCenter
        }

        MouseArea {
            id: mouse
            anchors.left: parent.left
            anchors.top: parent.top
            anchors.bottom: parent.bottom
            anchors.right: closeApplicationButton.visible ? closeApplicationButton.left : parent.right
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            enabled: !root.busy
            onClicked: root.togglePanel(button.panelName, button.panelWidth)
        }

        Rectangle {
            id: closeApplicationButton

            visible: root.panelIsRunning(button.panelName)
            width: 36
            height: 36
            radius: Theme.cornerRadius
            color: closeApplicationMouse.containsMouse
                ? Theme.withAlpha(Theme.error, 0.24)
                : Theme.withAlpha(Theme.error, 0.10)
            border.width: 1
            border.color: Theme.withAlpha(Theme.error, 0.40)
            anchors.right: parent.right
            anchors.rightMargin: Theme.spacingM
            anchors.verticalCenter: parent.verticalCenter

            DankIcon {
                name: "power_settings_new"
                size: 19
                color: Theme.error
                anchors.centerIn: parent
            }

            MouseArea {
                id: closeApplicationMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                enabled: !root.busy
                onClicked: root.closeApplication(button.panelName)
            }
        }
    }

    component RuntimeActionButton: Rectangle {
        id: actionButton
        required property string label
        required property string iconName
        required property bool selected
        signal triggered()

        height: 44
        radius: Theme.cornerRadius
        color: selected
            ? Theme.primary
            : (actionMouse.containsMouse ? Theme.surfaceContainerHighest : Theme.surfaceContainerHigh)
        border.width: selected ? 0 : 1
        border.color: Theme.outlineLight
        opacity: enabled ? 1 : 0.45

        Row {
            anchors.centerIn: parent
            spacing: Theme.spacingS

            DankIcon {
                name: actionButton.iconName
                size: 19
                color: actionButton.selected ? Theme.primaryText : Theme.primary
                anchors.verticalCenter: parent.verticalCenter
            }

            StyledText {
                text: actionButton.label
                font.pixelSize: Theme.fontSizeSmall
                font.weight: Font.Bold
                color: actionButton.selected ? Theme.primaryText : Theme.surfaceText
                anchors.verticalCenter: parent.verticalCenter
            }
        }

        MouseArea {
            id: actionMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            enabled: actionButton.enabled && !root.busy
            onClicked: actionButton.triggered()
        }
    }

    horizontalBarPill: Component {
        Row {
            spacing: Theme.spacingS

            DankIcon {
                name: root.daemonOnline ? "view_sidebar" : "sync_problem"
                size: root.iconSize
                color: root.daemonOnline ? Theme.primary : Theme.error
                anchors.verticalCenter: parent.verticalCenter
            }

            StyledText {
                visible: root.showLabel
                text: root.activePanel
                    ? root.activePanel.charAt(0).toUpperCase() + root.activePanel.slice(1)
                    : "Panels"
                font.pixelSize: Theme.barTextSize(root.barThickness, root.barConfig?.fontScale)
                color: Theme.widgetTextColor || Theme.surfaceText
                anchors.verticalCenter: parent.verticalCenter
            }
        }
    }

    verticalBarPill: Component {
        DankIcon {
            name: root.daemonOnline ? "view_sidebar" : "sync_problem"
            size: root.iconSize
            color: root.daemonOnline ? Theme.primary : Theme.error
        }
    }

    popoutContent: Component {
        PopoutComponent {
            headerText: "Side panels"
            detailsText: root.daemonOnline
                ? "Application panels on " + (root.outputName || "the focused output")
                : "Daemon offline — start niri-side-panel daemon"
            showCloseButton: true

            Column {
                width: parent.width
                spacing: Theme.spacingM

                Column {
                    width: parent.width
                    height: visible ? 100 : 0
                    visible: root.activePanel !== ""
                    spacing: Theme.spacingM

                    Row {
                        width: parent.width
                        height: 44
                        spacing: Theme.spacingM

                        RuntimeActionButton {
                            width: (parent.width - parent.spacing) / 2
                            label: root.activeFixed ? "Pinned" : "Pin"
                            iconName: root.activeFixed ? "keep_off" : "push_pin"
                            selected: root.activeFixed
                            onTriggered: root.changeRuntimeState("pin")
                        }

                        RuntimeActionButton {
                            width: (parent.width - parent.spacing) / 2
                            label: root.activeDocked ? "Docked" : "Dock 30%"
                            iconName: root.activeDocked ? "view_sidebar" : "dock_to_right"
                            selected: root.activeDocked
                            onTriggered: root.changeRuntimeState("dock")
                        }
                    }

                    RuntimeActionButton {
                        width: parent.width
                        label: root.activeExpanded ? "Restore" : "Expand to 95%"
                        iconName: root.activeExpanded ? "close_fullscreen" : "open_in_full"
                        selected: root.activeExpanded
                        enabled: !root.activeDocked
                        onTriggered: root.changeRuntimeState("expand")
                    }
                }

                PanelButton {
                    panelName: "ticktick"
                    label: "TickTick"
                    iconName: "check_circle"
                    panelWidth: root.ticktickWidth
                }

                PanelButton {
                    panelName: "obsidian"
                    label: "Obsidian"
                    iconName: "edit_note"
                    panelWidth: root.obsidianWidth
                }

                PanelButton {
                    panelName: "readest"
                    label: "Readest"
                    iconName: "menu_book"
                    panelWidth: root.readestWidth
                }

                PanelButton {
                    panelName: "discord"
                    label: "Discord"
                    iconName: "forum"
                    panelWidth: root.discordWidth
                }

                StyledText {
                    width: parent.width
                    visible: root.errorText !== ""
                    text: root.errorText
                    color: Theme.error
                    font.pixelSize: Theme.fontSizeSmall
                    wrapMode: Text.WordWrap
                }
            }
        }
    }
}
