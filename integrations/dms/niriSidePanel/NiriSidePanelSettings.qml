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
        description: "Anchor the floating application panel to this side."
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
        defaultValue: 70
        minimum: 20
        maximum: 70
        unit: "%"
        leftIcon: "check_circle"
    }

    SliderSetting {
        settingKey: "obsidianWidth"
        label: "Obsidian width"
        description: "Percentage of the niri work area used by Obsidian."
        defaultValue: 70
        minimum: 20
        maximum: 70
        unit: "%"
        leftIcon: "edit_note"
    }

    SliderSetting {
        settingKey: "readestWidth"
        label: "Readest width"
        description: "Percentage of the niri work area used by Readest."
        defaultValue: 70
        minimum: 20
        maximum: 70
        unit: "%"
        leftIcon: "menu_book"
    }

    SliderSetting {
        settingKey: "discordWidth"
        label: "Discord width"
        description: "Percentage of the niri work area used by Discord."
        defaultValue: 70
        minimum: 20
        maximum: 70
        unit: "%"
        leftIcon: "forum"
    }

    SliderSetting {
        settingKey: "panelHeight"
        label: "Panel height"
        description: "At 100%, match the active tiled window height and workspace gaps."
        defaultValue: 100
        minimum: 50
        maximum: 100
        unit: "%"
        leftIcon: "height"
    }

    SliderSetting {
        settingKey: "panelMargin"
        label: "Edge margin"
        description: "Distance from the workspace edges in logical pixels."
        defaultValue: 4
        minimum: 0
        maximum: 64
        unit: "px"
        leftIcon: "space_bar"
    }

    SliderSetting {
        settingKey: "closeAnimationMs"
        label: "Closing animation"
        description: "Time allowed for the panel to slide out before it is parked. Set to 0 to disable."
        defaultValue: 260
        minimum: 0
        maximum: 600
        unit: "ms"
        leftIcon: "animation"
    }

    ToggleSetting {
        settingKey: "showLabel"
        label: "Show label in DankBar"
        description: "Show the active panel name beside the sidebar icon."
        defaultValue: true
    }
}
