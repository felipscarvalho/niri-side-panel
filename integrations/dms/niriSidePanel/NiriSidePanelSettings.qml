import QtQuick
import Quickshell
import qs.Common
import qs.Widgets
import qs.Modules.Plugins

PluginSettings {
    id: root
    pluginId: "niriSidePanel"

    StyledText {
        width: parent.width
        text: "Niri Side Panels"
        font.pixelSize: Theme.fontSizeLarge
        font.weight: Font.Bold
        color: Theme.surfaceText
    }

    StyledText {
        width: parent.width
        text: "These values override config.toml when a panel is opened from DankBar."
        font.pixelSize: Theme.fontSizeSmall
        color: Theme.surfaceVariantText
        wrapMode: Text.WordWrap
    }

    StringSetting {
        settingKey: "binaryPath"
        label: "Executable"
        description: "Command or full path for niri-side-panel."
        defaultValue: Quickshell.env("HOME") + "/.local/bin/niri-side-panel"
        placeholder: "/home/user/.local/bin/niri-side-panel"
    }

    SelectionSetting {
        settingKey: "side"
        label: "Panel side"
        description: "Place the application column on this side."
        options: [
            { label: "Right", value: "right" },
            { label: "Left", value: "left" }
        ]
        defaultValue: "right"
    }

    SliderSetting {
        settingKey: "ticktickWidth"
        label: "TickTick width"
        description: "Percentage of the niri work area used by TickTick."
        defaultValue: 34
        minimum: 20
        maximum: 70
        unit: "%"
        leftIcon: "check_circle"
    }

    SliderSetting {
        settingKey: "obsidianWidth"
        label: "Obsidian width"
        description: "Percentage of the niri work area used by Obsidian."
        defaultValue: 40
        minimum: 20
        maximum: 70
        unit: "%"
        leftIcon: "edit_note"
    }

    ToggleSetting {
        settingKey: "autoHide"
        label: "Hide on focus loss"
        description: "Park the visible application after clicking another window or the desktop."
        defaultValue: true
    }

    ToggleSetting {
        settingKey: "showLabel"
        label: "Show label in DankBar"
        description: "Show the active panel name beside the sidebar icon."
        defaultValue: true
    }
}
