use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use regex::Regex;
use serde::{Deserialize, Serialize};

pub const EXAMPLE_CONFIG: &str = r#"# niri-side-panel
# All applications below are launched as Flatpaks.

[general]
hide_on_null_focus = true
hide_on_workspace_change = true

[panels.ticktick]
flatpak_id = "com.ticktick.TickTick"
app_id = "(?i)^(ticktick|com\\.ticktick\\.TickTick)$"
width = 0.70
height = 1.0
margin = 4
side = "right"
close_animation_ms = 260

[panels.obsidian]
flatpak_id = "md.obsidian.Obsidian"
app_id = "(?i)^(obsidian|md\\.obsidian\\.Obsidian)$"
width = 0.70
height = 1.0
margin = 4
side = "right"
close_animation_ms = 260

[panels.readest]
flatpak_id = "com.bilingify.readest"
app_id = "(?i)^(readest|com\\.bilingify\\.readest)$"
width = 0.70
height = 1.0
margin = 4
side = "right"
close_animation_ms = 260

[panels.discord]
flatpak_id = "com.discordapp.Discord"
app_id = "(?i)^(discord|com\\.discordapp\\.Discord)$"
terminate_on_close = true
width = 0.70
height = 1.0
margin = 4
side = "right"
close_animation_ms = 260
"#;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub general: GeneralConfig,
    pub panels: BTreeMap<String, PanelConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct GeneralConfig {
    /// Accepted only to migrate configurations from versions that used a
    /// dedicated named parking workspace.
    #[serde(default, rename = "stash_workspace")]
    pub legacy_stash_workspace: Option<String>,
    /// Accepted so configurations written by versions before 1.1 continue to
    /// load. Focus loss is event-driven and this value is ignored.
    #[serde(default, rename = "auto_hide_delay_ms", skip_serializing)]
    pub _legacy_auto_hide_delay_ms: Option<u64>,
    pub hide_on_null_focus: bool,
    pub hide_on_workspace_change: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            legacy_stash_workspace: None,
            _legacy_auto_hide_delay_ms: None,
            hide_on_null_focus: true,
            hide_on_workspace_change: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PanelConfig {
    pub flatpak_id: String,
    pub app_id: String,
    #[serde(default)]
    pub terminate_on_close: Option<bool>,
    #[serde(default = "default_width")]
    pub width: f64,
    #[serde(default = "default_height")]
    pub height: f64,
    #[serde(default = "default_margin")]
    pub margin: u32,
    #[serde(default)]
    pub side: Side,
    /// Accepted for backwards compatibility. Pinning is now runtime state
    /// owned by the application, so this value is ignored.
    #[serde(default, rename = "auto_hide", skip_serializing)]
    pub _legacy_auto_hide: Option<bool>,
    #[serde(default = "default_close_animation_ms")]
    pub close_animation_ms: u64,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    #[default]
    Right,
}

fn default_width() -> f64 {
    0.70
}

fn default_height() -> f64 {
    1.0
}

fn default_margin() -> u32 {
    4
}

fn default_close_animation_ms() -> u64 {
    260
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path).with_context(|| {
            format!(
                "could not read {}; copy config/config.toml to this path",
                path.display()
            )
        })?;
        let config: Self = toml::from_str(&contents)
            .with_context(|| format!("invalid TOML configuration at {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn load_or_create(path: &Path) -> Result<Self> {
        if !path.exists() {
            let parent = path
                .parent()
                .context("the configuration path has no parent directory")?;
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create directory {}", parent.display()))?;
            std::fs::write(path, EXAMPLE_CONFIG).with_context(|| {
                format!(
                    "could not create the initial configuration at {}",
                    path.display()
                )
            })?;
            tracing::info!(path = %path.display(), "initial configuration created");
        }
        Self::load(path)
    }

    pub fn validate(&self) -> Result<()> {
        if self
            .general
            .legacy_stash_workspace
            .as_ref()
            .is_some_and(|workspace| workspace.trim().is_empty())
        {
            bail!("general.stash_workspace cannot be empty");
        }
        if self.panels.is_empty() {
            bail!("configure at least one [panels.<name>] entry");
        }

        for (name, panel) in &self.panels {
            if name.trim().is_empty() {
                bail!("panel names cannot be empty");
            }
            if panel.flatpak_id.trim().is_empty() {
                bail!("panels.{name}.flatpak_id cannot be empty");
            }
            Regex::new(&panel.app_id).with_context(|| {
                format!("panels.{name}.app_id is not a valid regular expression")
            })?;
            if !(0.15..=0.80).contains(&panel.width) {
                bail!("panels.{name}.width must be between 0.15 and 0.80");
            }
            if !(0.30..=1.0).contains(&panel.height) {
                bail!("panels.{name}.height must be between 0.30 and 1.0");
            }
            if panel.margin > 200 {
                bail!("panels.{name}.margin must be between 0 and 200");
            }
            if panel.close_animation_ms > 1_000 {
                bail!("panels.{name}.close_animation_ms must be between 0 and 1000");
            }
        }
        Ok(())
    }

    pub fn panel_matches(&self, panel: &str, app_id: Option<&str>) -> bool {
        let Some(app_id) = app_id else {
            return false;
        };
        self.panels
            .get(panel)
            .and_then(|config| Regex::new(&config.app_id).ok())
            .is_some_and(|regex| regex.is_match(app_id))
    }
}

impl PanelConfig {
    pub fn should_terminate_on_close(&self) -> bool {
        self.terminate_on_close
            .unwrap_or_else(|| self.flatpak_id == "com.discordapp.Discord")
    }
}

pub fn default_config_path() -> Result<PathBuf> {
    if let Some(path) = env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(path)
            .join("niri-side-panel")
            .join("config.toml"));
    }
    let home = env::var_os("HOME")
        .context("neither XDG_CONFIG_HOME nor HOME is set; use --config <path>")?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("niri-side-panel")
        .join("config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_is_valid() {
        let config: Config = toml::from_str(EXAMPLE_CONFIG).unwrap();
        config.validate().unwrap();
        assert!(config.panel_matches("ticktick", Some("ticktick")));
        assert!(config.panel_matches("ticktick", Some("com.ticktick.TickTick")));
        assert!(config.panel_matches("obsidian", Some("Obsidian")));
        assert!(config.panel_matches("obsidian", Some("md.obsidian.Obsidian")));
        assert!(config.panel_matches("readest", Some("readest")));
        assert!(config.panel_matches("readest", Some("com.bilingify.readest")));
        assert!(config.panel_matches("discord", Some("discord")));
        assert!(config.panel_matches("discord", Some("com.discordapp.Discord")));
        assert_eq!(config.panels["discord"].terminate_on_close, Some(true));
        assert!(config.panels["discord"].should_terminate_on_close());
        assert!(!config.panel_matches("ticktick", Some("obsidian")));
    }

    #[test]
    fn rejects_bad_width() {
        let mut config: Config = toml::from_str(EXAMPLE_CONFIG).unwrap();
        config.panels.get_mut("ticktick").unwrap().width = 0.95;
        assert!(config.validate().is_err());
    }

    #[test]
    fn old_config_gets_floating_defaults() {
        let config: Config = toml::from_str(
            r#"
            [general]
            stash_workspace = "__sidepanel"

            [panels.notes]
            flatpak_id = "example.Notes"
            app_id = "^notes$"
            "#,
        )
        .unwrap();
        let panel = &config.panels["notes"];
        assert_eq!(panel.width, 0.70);
        assert_eq!(panel.height, 1.0);
        assert_eq!(panel.margin, 4);
        assert_eq!(panel.close_animation_ms, 260);
        assert_eq!(panel.terminate_on_close, None);
        assert!(!panel.should_terminate_on_close());
        assert_eq!(
            config.general.legacy_stash_workspace.as_deref(),
            Some("__sidepanel")
        );
    }

    #[test]
    fn pre_runtime_state_focus_settings_are_accepted_for_migration() {
        let config: Config = toml::from_str(
            r#"
            [general]
            auto_hide_delay_ms = 180

            [panels.notes]
            flatpak_id = "example.Notes"
            app_id = "^notes$"
            auto_hide = false
            "#,
        )
        .unwrap();

        assert_eq!(config.general._legacy_auto_hide_delay_ms, Some(180));
        assert_eq!(config.panels["notes"]._legacy_auto_hide, Some(false));
        config.validate().unwrap();
    }

    #[test]
    fn discord_termination_default_is_backward_compatible_and_overridable() {
        let mut config: Config = toml::from_str(EXAMPLE_CONFIG).unwrap();
        let discord = config.panels.get_mut("discord").unwrap();

        discord.terminate_on_close = None;
        assert!(discord.should_terminate_on_close());

        discord.terminate_on_close = Some(false);
        assert!(!discord.should_terminate_on_close());
    }

    #[test]
    fn rejects_bad_floating_geometry() {
        let mut config: Config = toml::from_str(EXAMPLE_CONFIG).unwrap();
        config.panels.get_mut("obsidian").unwrap().height = 0.20;
        assert!(config.validate().is_err());

        let mut config: Config = toml::from_str(EXAMPLE_CONFIG).unwrap();
        config.panels.get_mut("obsidian").unwrap().margin = 201;
        assert!(config.validate().is_err());

        let mut config: Config = toml::from_str(EXAMPLE_CONFIG).unwrap();
        config
            .panels
            .get_mut("obsidian")
            .unwrap()
            .close_animation_ms = 1_001;
        assert!(config.validate().is_err());
    }
}
