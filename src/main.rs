mod config;
mod daemon;
mod niri;
mod protocol;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use config::Side;
use protocol::{ControlCommand, ControlReply, StateChange};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "niri-side-panel",
    version,
    about = "Scratchpad-like side panels made from real niri windows"
)]
struct Cli {
    /// Configuration file (defaults to $XDG_CONFIG_HOME/niri-side-panel/config.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,

    /// Target a niri output by name (defaults to the focused output).
    #[arg(long, global = true)]
    output: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the background service.
    Daemon,
    /// Show a panel, or hide it when it is already visible.
    Toggle {
        panel: String,
        /// Override the configured width (fraction of the work area).
        #[arg(long)]
        width: Option<f64>,
        /// Override the configured height (fraction of the work area).
        #[arg(long)]
        height: Option<f64>,
        /// Override the configured side margin in logical pixels.
        #[arg(long)]
        margin: Option<u32>,
        /// Override the configured side.
        #[arg(long)]
        side: Option<Side>,
        /// Override the closing slide duration in milliseconds.
        #[arg(long)]
        close_animation_ms: Option<u64>,
    },
    /// Show and focus a panel.
    Show {
        panel: String,
        /// Override the configured width (fraction of the work area).
        #[arg(long)]
        width: Option<f64>,
        /// Override the configured height (fraction of the work area).
        #[arg(long)]
        height: Option<f64>,
        /// Override the configured side margin in logical pixels.
        #[arg(long)]
        margin: Option<u32>,
        /// Override the configured side.
        #[arg(long)]
        side: Option<Side>,
        /// Override the closing slide duration in milliseconds.
        #[arg(long)]
        close_animation_ms: Option<u64>,
    },
    /// Hide the visible panel.
    Hide,
    /// Close a panel application without focusing its window.
    Close { panel: String },
    /// Pin or unpin an application panel.
    Pin {
        panel: String,
        #[arg(value_enum, default_value_t = StateChange::Toggle)]
        change: StateChange,
    },
    /// Pin or unpin the panel associated with the selected output.
    PinActive {
        #[arg(value_enum, default_value_t = StateChange::Toggle)]
        change: StateChange,
    },
    /// Dock or undock an application panel as an adaptive floating right pane.
    Dock {
        panel: String,
        #[arg(value_enum, default_value_t = StateChange::Toggle)]
        change: StateChange,
    },
    /// Dock or undock the panel associated with the selected output.
    DockActive {
        #[arg(value_enum, default_value_t = StateChange::Toggle)]
        change: StateChange,
    },
    /// Set the preferred dock width between 0.30 and 0.50.
    DockWidth { panel: String, width: f64 },
    /// Expand an application panel to 95%, or restore its normal width.
    Expand {
        panel: String,
        #[arg(value_enum, default_value_t = StateChange::Toggle)]
        change: StateChange,
    },
    /// Expand or restore the panel associated with the selected output.
    ExpandActive {
        #[arg(value_enum, default_value_t = StateChange::Toggle)]
        change: StateChange,
    },
    /// Maximize the focused column without covering an active dock.
    MaximizeColumn,
    /// Show daemon and panel state.
    Status,
    /// Reload the daemon configuration.
    Reload,
    /// Validate the configuration without starting the daemon.
    ValidateConfig,
    /// Print the built-in configuration.
    PrintExampleConfig,
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let config_path = cli.config.unwrap_or(config::default_config_path()?);
    let output = cli.output;

    match cli.command {
        Command::Daemon => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| EnvFilter::new("niri_side_panel=info")),
                )
                .with_target(false)
                .init();
            daemon::run(config_path).await
        }
        Command::PrintExampleConfig => {
            print!("{}", config::EXAMPLE_CONFIG);
            Ok(())
        }
        Command::ValidateConfig => {
            let config = config::Config::load(&config_path)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "path": config_path,
                        "panels": config.panels.keys().collect::<Vec<_>>(),
                    })
                );
            } else {
                println!(
                    "Valid configuration: {} ({} panels)",
                    config_path.display(),
                    config.panels.len()
                );
            }
            Ok(())
        }
        command => {
            let command = match command {
                Command::Toggle {
                    panel,
                    width,
                    height,
                    margin,
                    side,
                    close_animation_ms,
                } => ControlCommand::Toggle {
                    panel,
                    output,
                    width,
                    height,
                    margin,
                    side,
                    close_animation_ms,
                },
                Command::Show {
                    panel,
                    width,
                    height,
                    margin,
                    side,
                    close_animation_ms,
                } => ControlCommand::Show {
                    panel,
                    output,
                    width,
                    height,
                    margin,
                    side,
                    close_animation_ms,
                },
                Command::Hide => ControlCommand::Hide { output },
                Command::Close { panel } => ControlCommand::Close { panel },
                Command::Pin { panel, change } => ControlCommand::Pin {
                    panel: Some(panel),
                    output: None,
                    change,
                },
                Command::PinActive { change } => ControlCommand::Pin {
                    panel: None,
                    output,
                    change,
                },
                Command::Dock { panel, change } => ControlCommand::Dock {
                    panel: Some(panel),
                    output: None,
                    change,
                },
                Command::DockActive { change } => ControlCommand::Dock {
                    panel: None,
                    output,
                    change,
                },
                Command::DockWidth { panel, width } => ControlCommand::DockWidth { panel, width },
                Command::Expand { panel, change } => ControlCommand::Expand {
                    panel: Some(panel),
                    output: None,
                    change,
                },
                Command::ExpandActive { change } => ControlCommand::Expand {
                    panel: None,
                    output,
                    change,
                },
                Command::MaximizeColumn => ControlCommand::MaximizeColumn,
                Command::Status => ControlCommand::Status { output },
                Command::Reload => ControlCommand::Reload,
                Command::Daemon | Command::ValidateConfig | Command::PrintExampleConfig => {
                    unreachable!()
                }
            };

            let reply = protocol::send(command).await.with_context(|| {
                "could not communicate with the daemon; start `niri-side-panel daemon` \
                 or enable the systemd user service"
            })?;
            print_reply(reply, cli.json)
        }
    }
}

fn print_reply(reply: ControlReply, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else if reply.ok {
        if let Some(message) = reply.message {
            println!("{message}");
        }
        if let Some(data) = reply.data {
            println!("{}", serde_json::to_string_pretty(&data)?);
        }
    } else {
        anyhow::bail!(
            "{}",
            reply
                .message
                .unwrap_or_else(|| "the daemon rejected the command".into())
        );
    }
    Ok(())
}
