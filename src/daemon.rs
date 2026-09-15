use std::collections::HashMap;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use niri_ipc::{
    Action, Event, PositionChange, Request, Response, SizeChange, Window, Workspace,
    WorkspaceReferenceArg,
};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

use crate::config::{Config, PanelConfig, Side};
use crate::niri::{Client as NiriClient, EventStream};
use crate::protocol::{self, ControlCommand, ControlReply, StateChange};

const PARKING_GRACE: Duration = Duration::from_millis(800);
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(2);
const EXPANDED_WIDTH: f64 = 0.95;

fn ipc_percent(fraction: f64) -> f64 {
    fraction * 100.0
}

fn right_panel_x(output_width: f64, actual_width: f64, margin: u32) -> f64 {
    (output_width - actual_width - f64::from(margin)).max(0.0)
}

fn horizontal_position(side: Side, width: f64, margin: u32) -> PositionChange {
    match side {
        Side::Left => PositionChange::SetFixed(f64::from(margin)),
        Side::Right => PositionChange::SetProportion(ipc_percent(1.0 - width)),
    }
}

fn resize_actions(window_id: u64, side: Side, margin: u32, width: f64) -> Vec<Action> {
    let mut actions = vec![
        Action::SetWindowWidth {
            id: Some(window_id),
            change: SizeChange::SetProportion(ipc_percent(width)),
        },
        Action::MoveFloatingWindow {
            id: Some(window_id),
            x: horizontal_position(side, width, margin),
            y: PositionChange::AdjustFixed(0.0),
        },
    ];
    if side == Side::Right && margin > 0 {
        actions.push(Action::MoveFloatingWindow {
            id: Some(window_id),
            x: PositionChange::AdjustFixed(-f64::from(margin)),
            y: PositionChange::AdjustFixed(0.0),
        });
    }
    actions
}

#[derive(Clone, Copy)]
struct ParkFocus {
    target_id: Option<u64>,
    panel_had_focus: bool,
    tiling_before_park: bool,
    workspace_is_focused: bool,
}

fn park_actions(
    window_id: u64,
    source_workspace_id: Option<u64>,
    target_workspace_id: u64,
    rightward_moves: usize,
    focus: ParkFocus,
) -> Vec<Action> {
    let mut actions = Vec::new();

    if source_workspace_id != Some(target_workspace_id) {
        actions.push(Action::MoveWindowToWorkspace {
            window_id: Some(window_id),
            reference: WorkspaceReferenceArg::Id(target_workspace_id),
            focus: false,
        });
    }

    // A workspace activation is authoritative. Niri may still report the
    // panel as focused while this close is being processed, but restoring a
    // window from its old workspace would undo the user's workspace switch.
    if focus.workspace_is_focused {
        if focus.tiling_before_park {
            actions.push(Action::FocusTiling {});
        } else if focus.panel_had_focus {
            if let Some(id) = focus.target_id {
                actions.push(Action::FocusWindow { id });
            } else {
                actions.push(Action::FocusWindowPrevious {});
            }
        }
    }

    actions.push(Action::MoveWindowToTiling {
        id: Some(window_id),
    });

    // Moving a column to the end normally requires focusing it, which also
    // moves the workspace camera. For a window selected by ID, consuming it
    // into the next column and immediately expelling it advances it one column
    // without touching focus. Repeat until the panel reaches the right edge.
    for _ in 0..rightward_moves {
        actions.push(Action::ConsumeOrExpelWindowRight {
            id: Some(window_id),
        });
        actions.push(Action::ConsumeOrExpelWindowRight {
            id: Some(window_id),
        });
    }
    actions
}

fn show_actions(
    panel: &PanelConfig,
    window_id: u64,
    workspace_id: u64,
    workspace_height: Option<i32>,
) -> Vec<Action> {
    let horizontal_position = horizontal_position(panel.side, panel.width, panel.margin);
    let match_workspace_height = panel.height == 1.0 && workspace_height.is_some();
    let vertical_position = if match_workspace_height {
        PositionChange::SetFixed(f64::from(panel.margin))
    } else {
        PositionChange::SetProportion(ipc_percent((1.0 - panel.height) / 2.0))
    };
    let height_change = if let Some(height) = workspace_height.filter(|_| panel.height == 1.0) {
        SizeChange::SetFixed(height)
    } else {
        SizeChange::SetProportion(ipc_percent(panel.height))
    };

    let mut actions = vec![
        Action::MoveWindowToWorkspace {
            window_id: Some(window_id),
            reference: WorkspaceReferenceArg::Id(workspace_id),
            focus: false,
        },
        Action::MoveWindowToFloating {
            id: Some(window_id),
        },
        Action::SetWindowWidth {
            id: Some(window_id),
            change: SizeChange::SetProportion(ipc_percent(panel.width)),
        },
        Action::SetWindowHeight {
            id: Some(window_id),
            change: height_change,
        },
        Action::MoveFloatingWindow {
            id: Some(window_id),
            x: horizontal_position,
            y: vertical_position,
        },
    ];

    if panel.side == Side::Right && panel.margin > 0 {
        actions.push(Action::MoveFloatingWindow {
            id: Some(window_id),
            x: PositionChange::AdjustFixed(-f64::from(panel.margin)),
            y: PositionChange::AdjustFixed(0.0),
        });
    }

    actions.push(Action::FocusWindow { id: window_id });
    actions
}

fn close_slide_action(window_id: u64, side: Side) -> Action {
    let x = match side {
        Side::Left => PositionChange::SetFixed(-100_000.0),
        Side::Right => PositionChange::SetProportion(100.0),
    };
    Action::MoveFloatingWindow {
        id: Some(window_id),
        x,
        y: PositionChange::AdjustFixed(0.0),
    }
}

fn close_application_action(window_id: u64) -> Action {
    Action::CloseWindow {
        id: Some(window_id),
    }
}

#[derive(Debug, Clone)]
struct ActivePanel {
    name: String,
    output_name: String,
    window_id: u64,
    workspace_id: u64,
    restore_window_id: Option<u64>,
    close_animation_ms: u64,
    side: Side,
    margin: u32,
    phase: VisibilityPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisibilityPhase {
    Opening,
    Visible,
}

#[derive(Debug, Clone)]
struct PanelRuntimeState {
    fixed: bool,
    expanded: bool,
    normal_width: f64,
}

impl PanelRuntimeState {
    fn new(normal_width: f64) -> Self {
        Self {
            fixed: false,
            expanded: false,
            normal_width,
        }
    }

    fn current_width(&self) -> f64 {
        if self.expanded {
            EXPANDED_WIDTH
        } else {
            self.normal_width
        }
    }
}

#[derive(Debug, Clone)]
struct PendingPanel {
    name: String,
    output_name: String,
    config: PanelConfig,
    workspace_id: u64,
    workspace_height: Option<i32>,
    restore_window_id: Option<u64>,
    launched_at: Instant,
    show_when_ready: bool,
}

struct PanelOverrides {
    width: Option<f64>,
    height: Option<f64>,
    margin: Option<u32>,
    side: Option<Side>,
    close_animation_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HideTrigger {
    Explicit,
    FocusLost,
}

enum InternalEvent {
    Niri(Event),
    NiriDisconnected(String),
}

struct State {
    config: Config,
    config_path: PathBuf,
    windows: HashMap<u64, Window>,
    workspaces: HashMap<u64, Workspace>,
    active: HashMap<String, ActivePanel>,
    runtime_by_panel: HashMap<String, PanelRuntimeState>,
    pending: HashMap<String, PendingPanel>,
    parking_in_flight: HashMap<u64, Instant>,
    niri_connected: bool,
}

impl State {
    fn new(config: Config, config_path: PathBuf) -> Self {
        Self {
            config,
            config_path,
            windows: HashMap::new(),
            workspaces: HashMap::new(),
            active: HashMap::new(),
            runtime_by_panel: HashMap::new(),
            pending: HashMap::new(),
            parking_in_flight: HashMap::new(),
            niri_connected: false,
        }
    }

    async fn handle_command(&mut self, command: ControlCommand) -> ControlReply {
        let result = match command {
            ControlCommand::Toggle {
                panel,
                output,
                width,
                height,
                margin,
                side,
                close_animation_ms,
            } => {
                let overrides = PanelOverrides {
                    width,
                    height,
                    margin,
                    side,
                    close_animation_ms,
                };
                self.toggle(&panel, overrides, output.as_deref()).await
            }
            ControlCommand::Show {
                panel,
                output,
                width,
                height,
                margin,
                side,
                close_animation_ms,
            } => {
                let overrides = PanelOverrides {
                    width,
                    height,
                    margin,
                    side,
                    close_animation_ms,
                };
                self.show(&panel, overrides, output.as_deref()).await
            }
            ControlCommand::Hide { output } => {
                self.hide(output.as_deref(), HideTrigger::Explicit).await
            }
            ControlCommand::Close { panel } => self.close_application(&panel).await,
            ControlCommand::Pin {
                panel,
                output,
                change,
            } => {
                self.change_pin(panel.as_deref(), output.as_deref(), change)
                    .await
            }
            ControlCommand::Expand {
                panel,
                output,
                change,
            } => {
                self.change_expansion(panel.as_deref(), output.as_deref(), change)
                    .await
            }
            ControlCommand::Status { output } => return self.status(output.as_deref()),
            ControlCommand::Reload => self.reload().await,
        };

        match result {
            Ok(message) => ControlReply::ok(message),
            Err(error) => {
                tracing::warn!(%error, "command rejected");
                ControlReply::error(format!("{error:#}"))
            }
        }
    }

    async fn toggle(
        &mut self,
        panel: &str,
        overrides: PanelOverrides,
        requested_output: Option<&str>,
    ) -> Result<String> {
        self.ensure_ready()?;
        let output_name = self.target_output_name(requested_output)?;
        if self
            .active
            .get(&output_name)
            .is_some_and(|active| active.name == panel)
        {
            return self.hide_output(&output_name, HideTrigger::Explicit).await;
        }
        if let Some(pending) = self.pending.get_mut(panel)
            && pending.output_name == output_name
            && pending.show_when_ready
        {
            pending.show_when_ready = false;
            return Ok(format!(
                "{panel} launch canceled; the application will be parked on {}",
                pending.output_name
            ));
        }
        self.show(panel, overrides, Some(&output_name)).await
    }

    async fn show(
        &mut self,
        panel: &str,
        overrides: PanelOverrides,
        requested_output: Option<&str>,
    ) -> Result<String> {
        let mut panel_config = self
            .config
            .panels
            .get(panel)
            .cloned()
            .with_context(|| format!("unknown panel: {panel}"))?;
        if let Some(width) = overrides.width {
            if !(0.15..=0.80).contains(&width) {
                bail!("--width must be between 0.15 and 0.80");
            }
            panel_config.width = width;
        }
        if let Some(height) = overrides.height {
            if !(0.30..=1.0).contains(&height) {
                bail!("--height must be between 0.30 and 1.0");
            }
            panel_config.height = height;
        }
        if let Some(margin) = overrides.margin {
            if margin > 200 {
                bail!("--margin must be between 0 and 200");
            }
            panel_config.margin = margin;
        }
        if let Some(side) = overrides.side {
            panel_config.side = side;
        }
        if let Some(close_animation_ms) = overrides.close_animation_ms {
            if close_animation_ms > 1_000 {
                bail!("--close-animation-ms must be between 0 and 1000");
            }
            panel_config.close_animation_ms = close_animation_ms;
        }
        self.ensure_ready()?;

        let target_workspace = self
            .target_workspace(requested_output)
            .context("niri did not report an active workspace for the requested output")?;
        let workspace_id = target_workspace.id;
        let output_name = target_workspace
            .output
            .clone()
            .context("the target workspace has no output")?;

        if let Some(active) = self.active.get(&output_name)
            && active.name == panel
        {
            let window_id = active.window_id;
            let mut niri = NiriClient::connect().await?;
            niri.action(Action::FocusWindow { id: window_id }).await?;
            return Ok(format!("panel {panel} was already open"));
        }

        let workspace_height = self.workspace_tiled_height(workspace_id);
        let restore_window_id = self.regular_tiled_window_id(
            workspace_id,
            self.active.get(&output_name).map(|active| active.window_id),
        );

        for pending in self
            .pending
            .values_mut()
            .filter(|pending| pending.output_name == output_name && pending.name != panel)
        {
            pending.show_when_ready = false;
        }

        if self.active.contains_key(&output_name) {
            self.hide_output(&output_name, HideTrigger::Explicit)
                .await?;
        }
        if let Some(previous_output) = self.active.iter().find_map(|(output, active)| {
            (active.name == panel && output != &output_name).then(|| output.clone())
        }) {
            self.hide_output(&previous_output, HideTrigger::Explicit)
                .await?;
        }

        if let Some(window) = self.find_panel_window(panel).cloned() {
            self.pending.remove(panel);
            self.place_panel(
                panel,
                &panel_config,
                window.id,
                workspace_id,
                workspace_height,
                restore_window_id,
            )
            .await?;
            return Ok(format!("panel {panel} opened"));
        }

        if let Some(pending) = self.pending.get_mut(panel) {
            pending.config = panel_config;
            pending.workspace_id = workspace_id;
            pending.output_name = output_name;
            pending.workspace_height = workspace_height;
            pending.restore_window_id = restore_window_id;
            pending.show_when_ready = true;
        } else {
            self.launch_flatpak(panel, &panel_config).await?;
            self.pending.insert(
                panel.into(),
                PendingPanel {
                    name: panel.into(),
                    output_name,
                    config: panel_config,
                    workspace_id,
                    workspace_height,
                    restore_window_id,
                    launched_at: Instant::now(),
                    show_when_ready: true,
                },
            );
        }
        Ok(format!(
            "{panel} is starting; the panel will open as soon as its window appears"
        ))
    }

    async fn place_panel(
        &mut self,
        name: &str,
        panel: &PanelConfig,
        window_id: u64,
        workspace_id: u64,
        workspace_height: Option<i32>,
        restore_window_id: Option<u64>,
    ) -> Result<()> {
        let output_name = self
            .workspaces
            .get(&workspace_id)
            .context("the target workspace no longer exists")?
            .output
            .clone()
            .context("the target workspace has no output")?;

        let expanded = {
            let runtime = self
                .runtime_by_panel
                .entry(name.into())
                .or_insert_with(|| PanelRuntimeState::new(panel.width));
            runtime.normal_width = panel.width;
            runtime.expanded
        };
        let mut effective_panel = panel.clone();
        if expanded {
            effective_panel.width = EXPANDED_WIDTH;
        }

        let mut niri = NiriClient::connect().await?;
        for action in show_actions(&effective_panel, window_id, workspace_id, workspace_height) {
            niri.action(action).await?;
        }

        self.active.insert(
            output_name.clone(),
            ActivePanel {
                name: name.into(),
                output_name: output_name.clone(),
                window_id,
                workspace_id,
                restore_window_id,
                close_animation_ms: panel.close_animation_ms,
                side: panel.side,
                margin: panel.margin,
                phase: VisibilityPhase::Opening,
            },
        );
        self.parking_in_flight.remove(&window_id);
        self.pending.remove(name);
        tracing::info!(
            panel = name,
            output = output_name,
            window_id,
            workspace_id,
            "panel opened"
        );
        Ok(())
    }

    fn panel_name_for_runtime_command(
        &self,
        requested_panel: Option<&str>,
        requested_output: Option<&str>,
    ) -> Result<String> {
        if let Some(panel) = requested_panel {
            if !self.config.panels.contains_key(panel) {
                bail!("unknown panel: {panel}");
            }
            return Ok(panel.to_owned());
        }

        let output_name = self.target_output_name(requested_output)?;
        self.active
            .get(&output_name)
            .map(|active| active.name.clone())
            .with_context(|| format!("no panel is associated with {output_name}"))
    }

    async fn change_pin(
        &mut self,
        requested_panel: Option<&str>,
        requested_output: Option<&str>,
        change: StateChange,
    ) -> Result<String> {
        self.ensure_ready()?;
        let panel = self.panel_name_for_runtime_command(requested_panel, requested_output)?;
        if self.find_panel_window(&panel).is_none() {
            bail!("{panel} is not running");
        }
        let normal_width = self.config.panels[&panel].width;
        let fixed = {
            let runtime = self
                .runtime_by_panel
                .entry(panel.clone())
                .or_insert_with(|| PanelRuntimeState::new(normal_width));
            runtime.fixed = change.apply(runtime.fixed);
            runtime.fixed
        };

        let output_to_hide = if fixed {
            None
        } else {
            self.active.iter().find_map(|(output, active)| {
                (active.name == panel
                    && active.phase == VisibilityPhase::Visible
                    && !self
                        .windows
                        .get(&active.window_id)
                        .is_some_and(|window| window.is_focused))
                .then(|| output.clone())
            })
        };
        if let Some(output) = output_to_hide {
            self.hide_output(&output, HideTrigger::FocusLost).await?;
        }

        tracing::info!(panel, fixed, "panel pin state changed");
        Ok(format!(
            "panel {panel} {}",
            if fixed { "pinned" } else { "unpinned" }
        ))
    }

    async fn change_expansion(
        &mut self,
        requested_panel: Option<&str>,
        requested_output: Option<&str>,
        change: StateChange,
    ) -> Result<String> {
        self.ensure_ready()?;
        let panel = self.panel_name_for_runtime_command(requested_panel, requested_output)?;
        if self.find_panel_window(&panel).is_none() {
            bail!("{panel} is not running");
        }
        let normal_width = self.config.panels[&panel].width;
        let (expanded, width) = {
            let runtime = self
                .runtime_by_panel
                .entry(panel.clone())
                .or_insert_with(|| PanelRuntimeState::new(normal_width));
            runtime.expanded = change.apply(runtime.expanded);
            (runtime.expanded, runtime.current_width())
        };

        if let Some(active) = self
            .active
            .values()
            .find(|active| active.name == panel)
            .cloned()
        {
            let mut niri = NiriClient::connect().await?;
            for action in resize_actions(active.window_id, active.side, active.margin, width) {
                niri.action(action).await?;
            }
        }

        tracing::info!(panel, expanded, width, "panel expansion state changed");
        Ok(format!(
            "panel {panel} {}",
            if expanded {
                "expanded to 95%"
            } else {
                "restored to its normal width"
            }
        ))
    }

    async fn hide(
        &mut self,
        requested_output: Option<&str>,
        trigger: HideTrigger,
    ) -> Result<String> {
        let output_name = self.target_output_name(requested_output)?;
        self.hide_output(&output_name, trigger).await
    }

    async fn hide_output(&mut self, output_name: &str, trigger: HideTrigger) -> Result<String> {
        let Some(active) = self.active.remove(output_name) else {
            if let Some(pending) = self
                .pending
                .values_mut()
                .find(|pending| pending.output_name == output_name && pending.show_when_ready)
            {
                pending.show_when_ready = false;
                return Ok(format!("{} launch canceled", pending.name));
            }
            return Ok(format!("no panel is open on {output_name}"));
        };

        let result = self.hide_inner(&active, trigger).await;
        if let Err(error) = result {
            self.active.insert(output_name.into(), active);
            return Err(error);
        }

        tracing::info!(
            panel = active.name,
            output = output_name,
            window_id = active.window_id,
            "panel closed"
        );
        Ok(format!("panel {} closed", active.name))
    }

    async fn close_application(&mut self, panel: &str) -> Result<String> {
        self.ensure_ready()?;
        let panel_config = self
            .config
            .panels
            .get(panel)
            .cloned()
            .with_context(|| format!("unknown panel: {panel}"))?;
        let terminate_on_close = panel_config.should_terminate_on_close();

        let window = self
            .find_panel_window(panel)
            .cloned()
            .with_context(|| format!("{panel} is not running"))?;
        let active = self
            .active
            .values()
            .find(|active| active.window_id == window.id)
            .cloned();

        if let Some(active) = &active
            && self.panel_close_should_animate(active, &window, active.workspace_id)
            && let Err(error) = self.animate_panel_close(active).await
        {
            tracing::warn!(
                panel,
                window_id = window.id,
                %error,
                "could not animate application closing"
            );
        }

        if terminate_on_close {
            self.terminate_flatpak(panel, &panel_config.flatpak_id)
                .await?;
        } else {
            let mut niri = NiriClient::connect().await?;
            niri.action(close_application_action(window.id)).await?;
        }

        let outputs = self
            .active
            .iter()
            .filter(|(_, active)| active.window_id == window.id)
            .map(|(output, _)| output.clone())
            .collect::<Vec<_>>();
        for output in outputs {
            self.active.remove(&output);
        }
        self.pending.remove(panel);
        self.parking_in_flight.remove(&window.id);
        self.runtime_by_panel.remove(panel);

        if terminate_on_close {
            tracing::info!(
                panel,
                flatpak_id = panel_config.flatpak_id,
                "Flatpak application terminated"
            );
            Ok(format!("application {panel} terminated"))
        } else {
            tracing::info!(panel, window_id = window.id, "application close requested");
            Ok(format!("application {panel} close requested"))
        }
    }

    async fn hide_inner(&self, active: &ActivePanel, trigger: HideTrigger) -> Result<()> {
        let window = self
            .windows
            .get(&active.window_id)
            .context("the active panel window no longer exists")?;
        let source_workspace_id = window.workspace_id;
        let target_workspace_id = self
            .workspaces
            .contains_key(&active.workspace_id)
            .then_some(active.workspace_id)
            .or(source_workspace_id)
            .context("the active panel is not attached to a workspace")?;
        let panel_had_focus = window.is_focused;
        let focus_target_id = self
            .windows
            .values()
            .find(|window| window.is_focused && window.id != active.window_id)
            .map(|window| window.id)
            .or_else(|| {
                active
                    .restore_window_id
                    .filter(|id| self.is_regular_tiled_window_on(*id, target_workspace_id))
            })
            .or_else(|| self.regular_tiled_window_id(target_workspace_id, Some(active.window_id)));
        let no_other_window_is_focused = !self
            .windows
            .values()
            .any(|window| window.is_focused && window.id != active.window_id);
        let focus_tiling_before_park = trigger == HideTrigger::Explicit
            && (panel_had_focus || no_other_window_is_focused)
            && self
                .workspaces
                .get(&target_workspace_id)
                .is_some_and(|workspace| workspace.is_focused);

        let animate_close = self.panel_close_should_animate(active, window, target_workspace_id);
        if animate_close && let Err(error) = self.animate_panel_close(active).await {
            tracing::warn!(
                panel = active.name,
                window_id = active.window_id,
                %error,
                "could not animate panel closing; parking it immediately"
            );
        }

        self.park_window(
            active.window_id,
            source_workspace_id,
            target_workspace_id,
            focus_target_id,
            panel_had_focus,
            focus_tiling_before_park,
        )
        .await
    }

    fn panel_close_should_animate(
        &self,
        active: &ActivePanel,
        window: &Window,
        target_workspace_id: u64,
    ) -> bool {
        active.close_animation_ms > 0
            && window.is_floating
            && window.workspace_id == Some(target_workspace_id)
            // A panel remains visible when its output loses global focus.
            // Animate it as long as its workspace is still active on that
            // output, including when the panel is moving to another screen.
            && self
                .workspaces
                .get(&target_workspace_id)
                .is_some_and(|workspace| workspace.is_active)
    }

    async fn animate_panel_close(&self, active: &ActivePanel) -> Result<()> {
        let mut niri = NiriClient::connect().await?;
        niri.action(close_slide_action(active.window_id, active.side))
            .await?;
        sleep(Duration::from_millis(active.close_animation_ms)).await;
        Ok(())
    }

    async fn park_window(
        &self,
        window_id: u64,
        source_workspace_id: Option<u64>,
        target_workspace_id: u64,
        focus_target_id: Option<u64>,
        panel_had_focus: bool,
        focus_tiling_before_park: bool,
    ) -> Result<()> {
        let target_is_focused = self
            .workspaces
            .get(&target_workspace_id)
            .is_some_and(|workspace| workspace.is_focused);
        let rightward_moves = if target_is_focused {
            let insertion_target_id =
                self.regular_tiled_window_id(target_workspace_id, Some(window_id));
            self.rightward_parking_moves(target_workspace_id, insertion_target_id, Some(window_id))
        } else {
            0
        };
        let mut niri = NiriClient::connect().await?;
        for action in park_actions(
            window_id,
            source_workspace_id,
            target_workspace_id,
            rightward_moves,
            ParkFocus {
                target_id: focus_target_id,
                panel_had_focus,
                tiling_before_park: focus_tiling_before_park,
                workspace_is_focused: target_is_focused,
            },
        ) {
            niri.action(action).await?;
        }
        tracing::debug!(
            window_id,
            target_workspace_id,
            rightward_moves,
            focus_target_id,
            focus_tiling_before_park,
            target_is_focused,
            "panel parked as the rightmost unfocused tiled column"
        );
        Ok(())
    }

    async fn launch_flatpak(&self, name: &str, panel: &PanelConfig) -> Result<()> {
        tracing::info!(
            panel = name,
            flatpak_id = panel.flatpak_id,
            "starting Flatpak"
        );
        let mut child = Command::new("flatpak")
            .arg("run")
            .arg(&panel.flatpak_id)
            // GUI launchers sometimes leak their private library path into child
            // processes. Host flatpak must never load those libraries.
            .env_remove("LD_LIBRARY_PATH")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("could not execute `flatpak run {}`", panel.flatpak_id))?;
        let panel_name = name.to_owned();
        tokio::spawn(async move {
            match child.wait().await {
                Ok(status) if status.code() == Some(137) => {
                    tracing::debug!(panel = panel_name, "Flatpak process was terminated");
                }
                Ok(status) if !status.success() => {
                    tracing::warn!(panel = panel_name, %status, "Flatpak process failed");
                }
                Err(error) => {
                    tracing::warn!(panel = panel_name, %error, "could not wait for the Flatpak process");
                }
                _ => {}
            }
        });
        Ok(())
    }

    async fn terminate_flatpak(&self, name: &str, flatpak_id: &str) -> Result<()> {
        let output = Command::new("flatpak")
            .arg("kill")
            .arg(flatpak_id)
            .env_remove("LD_LIBRARY_PATH")
            .stdin(Stdio::null())
            .output()
            .await
            .with_context(|| format!("could not execute `flatpak kill {flatpak_id}`"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            if detail.is_empty() {
                bail!(
                    "could not terminate {name}: flatpak exited with {}",
                    output.status
                );
            }
            bail!("could not terminate {name}: {detail}");
        }
        Ok(())
    }

    async fn reload(&mut self) -> Result<String> {
        let new_config = Config::load(&self.config_path)?;
        let removed_outputs = self
            .active
            .iter()
            .filter(|(_, active)| !new_config.panels.contains_key(&active.name))
            .map(|(output, _)| output.clone())
            .collect::<Vec<_>>();
        for output in removed_outputs {
            self.hide_output(&output, HideTrigger::Explicit).await?;
        }
        self.pending.clear();
        self.config = new_config;
        self.runtime_by_panel
            .retain(|name, _| self.config.panels.contains_key(name));
        Ok(format!(
            "configuration reloaded ({} panels)",
            self.config.panels.len()
        ))
    }

    fn status(&self, requested_output: Option<&str>) -> ControlReply {
        let selected_output = requested_output.map(str::to_owned).or_else(|| {
            self.focused_workspace()
                .and_then(|workspace| workspace.output.clone())
        });
        let active_by_output = self
            .active
            .iter()
            .map(|(output, active)| (output.clone(), active.name.clone()))
            .collect::<HashMap<_, _>>();
        let panels = self
            .config
            .panels
            .keys()
            .map(|name| {
                let window = self.find_panel_window(name);
                let active = self.active.values().find(|active| active.name == *name);
                let runtime = self.runtime_by_panel.get(name);
                let normal_width = runtime
                    .map(|runtime| runtime.normal_width)
                    .unwrap_or(self.config.panels[name].width);
                let expanded = runtime.is_some_and(|runtime| runtime.expanded);
                json!({
                    "name": name,
                    "flatpak_id": self.config.panels[name].flatpak_id,
                    "running": window.is_some(),
                    "window_id": window.map(|window| window.id),
                    "workspace_id": window.and_then(|window| window.workspace_id),
                    "is_floating": window.map(|window| window.is_floating),
                    "parked": window.is_some()
                        && !self.pending.contains_key(name)
                        && active.is_none(),
                    "visible": active.is_some(),
                    "output": active.map(|active| &active.output_name),
                    "fixed": runtime.is_some_and(|runtime| runtime.fixed),
                    "expanded": expanded,
                    "normal_width": normal_width,
                    "current_width": if expanded { EXPANDED_WIDTH } else { normal_width },
                })
            })
            .collect::<Vec<_>>();

        ControlReply::data(json!({
            "daemon_pid": std::process::id(),
            "niri_connected": self.niri_connected,
            "storage_mode": "last_workspace_tiled",
            "output": selected_output,
            "active": selected_output
                .as_ref()
                .and_then(|output| self.active.get(output))
                .map(|active| &active.name),
            "active_by_output": active_by_output,
            "pending": self.pending.values().map(|pending| json!({
                "name": pending.name,
                "output": pending.output_name,
                "waiting_ms": pending.launched_at.elapsed().as_millis(),
                "show_when_ready": pending.show_when_ready,
            })).collect::<Vec<_>>(),
            "panels": panels,
        }))
    }

    fn ensure_ready(&self) -> Result<()> {
        if !self.niri_connected || self.workspaces.is_empty() {
            bail!("niri state is not available yet; try again in a moment");
        }
        Ok(())
    }

    fn focused_workspace(&self) -> Option<&Workspace> {
        self.workspaces
            .values()
            .find(|workspace| workspace.is_focused)
    }

    fn target_workspace(&self, requested_output: Option<&str>) -> Option<&Workspace> {
        match requested_output {
            Some(output) => self.workspaces.values().find(|workspace| {
                workspace.output.as_deref() == Some(output) && workspace.is_active
            }),
            None => self.focused_workspace(),
        }
    }

    fn target_output_name(&self, requested_output: Option<&str>) -> Result<String> {
        if let Some(output) = requested_output {
            if self
                .workspaces
                .values()
                .any(|workspace| workspace.output.as_deref() == Some(output))
            {
                return Ok(output.to_owned());
            }
            bail!("niri did not report an output named {output}");
        }

        self.focused_workspace()
            .and_then(|workspace| workspace.output.clone())
            .context("niri did not report a focused output")
    }

    fn find_panel_window(&self, panel: &str) -> Option<&Window> {
        self.windows
            .values()
            .filter(|window| self.config.panel_matches(panel, window.app_id.as_deref()))
            .max_by_key(|window| {
                let timestamp = window.focus_timestamp;
                (
                    window.is_focused,
                    timestamp.map_or(0, |value| value.secs),
                    timestamp.map_or(0, |value| value.nanos),
                )
            })
    }

    fn workspace_tiled_height(&self, workspace_id: u64) -> Option<i32> {
        let active_window_id = self
            .workspaces
            .get(&workspace_id)
            .and_then(|workspace| workspace.active_window_id);

        self.windows
            .values()
            .filter(|window| {
                window.workspace_id == Some(workspace_id)
                    && !window.is_floating
                    && !self.is_configured_panel_window(window)
            })
            .max_by_key(|window| {
                (
                    Some(window.id) == active_window_id,
                    window.is_focused,
                    window.layout.tile_size.1.round() as i64,
                )
            })
            .map(|window| window.layout.tile_size.1.round() as i32)
            .filter(|height| *height > 0)
    }

    fn is_configured_panel_window(&self, window: &Window) -> bool {
        self.config
            .panels
            .keys()
            .any(|panel| self.config.panel_matches(panel, window.app_id.as_deref()))
    }

    fn panel_name_for_window(&self, window: &Window) -> Option<&str> {
        self.config.panels.keys().find_map(|name| {
            self.config
                .panel_matches(name, window.app_id.as_deref())
                .then_some(name.as_str())
        })
    }

    fn is_regular_tiled_window_on(&self, window_id: u64, workspace_id: u64) -> bool {
        self.windows.get(&window_id).is_some_and(|window| {
            window.workspace_id == Some(workspace_id)
                && !window.is_floating
                && !self.is_configured_panel_window(window)
        })
    }

    fn regular_tiled_window_id(
        &self,
        workspace_id: u64,
        except_window_id: Option<u64>,
    ) -> Option<u64> {
        let active_window_id = self
            .workspaces
            .get(&workspace_id)
            .and_then(|workspace| workspace.active_window_id);

        self.windows
            .values()
            .filter(|window| {
                Some(window.id) != except_window_id
                    && window.workspace_id == Some(workspace_id)
                    && !window.is_floating
                    && !self.is_configured_panel_window(window)
            })
            .max_by_key(|window| {
                let timestamp = window.focus_timestamp;
                (
                    Some(window.id) == active_window_id,
                    window.is_focused,
                    timestamp.map_or(0, |value| value.secs),
                    timestamp.map_or(0, |value| value.nanos),
                )
            })
            .map(|window| window.id)
    }

    fn rightward_parking_moves(
        &self,
        workspace_id: u64,
        insertion_target_id: Option<u64>,
        except_window_id: Option<u64>,
    ) -> usize {
        let Some(insertion_column_idx) = insertion_target_id
            .and_then(|id| self.windows.get(&id))
            .and_then(|window| window.layout.pos_in_scrolling_layout)
            .map(|(column_idx, _)| column_idx)
        else {
            return 0;
        };
        let rightmost_column_idx = self
            .windows
            .values()
            .filter(|window| {
                Some(window.id) != except_window_id
                    && window.workspace_id == Some(workspace_id)
                    && !window.is_floating
            })
            .filter_map(|window| {
                window
                    .layout
                    .pos_in_scrolling_layout
                    .map(|(column_idx, _)| column_idx)
            })
            .max()
            .unwrap_or(insertion_column_idx);

        rightmost_column_idx.saturating_sub(insertion_column_idx)
    }

    fn legacy_stash_name(&self) -> &str {
        self.config
            .general
            .legacy_stash_workspace
            .as_deref()
            .unwrap_or("__sidepanel")
    }

    fn workspace_has_only_panel_windows(&self, workspace_id: u64) -> bool {
        let mut windows = self
            .windows
            .values()
            .filter(|window| window.workspace_id == Some(workspace_id));
        let Some(first) = windows.next() else {
            return false;
        };
        self.is_configured_panel_window(first)
            && windows.all(|window| self.is_configured_panel_window(window))
    }

    fn parking_target_workspace_id(&self, source_workspace_id: Option<u64>) -> Option<u64> {
        let source_is_legacy_stash = source_workspace_id
            .and_then(|id| self.workspaces.get(&id))
            .is_some_and(|workspace| workspace.name.as_deref() == Some(self.legacy_stash_name()));
        let source_has_only_panels =
            source_workspace_id.is_some_and(|id| self.workspace_has_only_panel_windows(id));

        if !source_is_legacy_stash
            && !source_has_only_panels
            && let Some(id) = source_workspace_id
            && self.workspaces.contains_key(&id)
        {
            return Some(id);
        }

        self.focused_workspace()
            .filter(|workspace| {
                Some(workspace.id) != source_workspace_id
                    && workspace.name.as_deref() != Some(self.legacy_stash_name())
                    && self.regular_tiled_window_id(workspace.id, None).is_some()
            })
            .or_else(|| {
                self.workspaces.values().find(|workspace| {
                    Some(workspace.id) != source_workspace_id
                        && workspace.is_active
                        && self.regular_tiled_window_id(workspace.id, None).is_some()
                        && workspace.name.as_deref() != Some(self.legacy_stash_name())
                })
            })
            .or_else(|| {
                self.workspaces.values().find(|workspace| {
                    Some(workspace.id) != source_workspace_id
                        && workspace.name.as_deref() != Some(self.legacy_stash_name())
                        && self.regular_tiled_window_id(workspace.id, None).is_some()
                })
            })
            .map(|workspace| workspace.id)
    }

    async fn park_untracked_panel_windows(&mut self) -> Result<()> {
        self.parking_in_flight
            .retain(|_, started| started.elapsed() < PARKING_GRACE);
        let candidates = self
            .windows
            .values()
            .filter_map(|window| {
                let name = self.panel_name_for_window(window)?;
                let is_active = self
                    .active
                    .values()
                    .any(|active| active.window_id == window.id);
                let is_pending = self.pending.contains_key(name);
                let is_already_parking = self.parking_in_flight.contains_key(&window.id);
                let is_in_legacy_stash = window
                    .workspace_id
                    .and_then(|id| self.workspaces.get(&id))
                    .is_some_and(|workspace| {
                        workspace.name.as_deref() == Some(self.legacy_stash_name())
                    });
                let is_in_panel_only_workspace = window
                    .workspace_id
                    .is_some_and(|id| self.workspace_has_only_panel_windows(id));

                (!is_active
                    && !is_pending
                    && !is_already_parking
                    && (window.is_floating || is_in_legacy_stash || is_in_panel_only_workspace))
                    .then_some((
                        name.to_owned(),
                        window.id,
                        window.workspace_id,
                        window.is_focused,
                    ))
            })
            .collect::<Vec<_>>();

        for (name, window_id, source_workspace_id, panel_had_focus) in candidates {
            let target_workspace_id = self
                .parking_target_workspace_id(source_workspace_id)
                .context("no regular workspace is available to park a panel")?;
            let focus_target_id =
                self.regular_tiled_window_id(target_workspace_id, Some(window_id));
            self.parking_in_flight.insert(window_id, Instant::now());
            if let Err(error) = self
                .park_window(
                    window_id,
                    source_workspace_id,
                    target_workspace_id,
                    focus_target_id,
                    panel_had_focus,
                    false,
                )
                .await
            {
                self.parking_in_flight.remove(&window_id);
                return Err(error);
            }
            tracing::info!(
                panel = name,
                window_id,
                target_workspace_id,
                "untracked panel parked on a regular workspace"
            );
        }
        Ok(())
    }

    async fn deflect_hidden_panel_focus(&self, focused_id: Option<u64>) -> Result<bool> {
        let Some(focused_id) = focused_id else {
            return Ok(false);
        };
        let Some(window) = self.windows.get(&focused_id) else {
            return Ok(false);
        };
        if window.is_floating
            || !self.is_configured_panel_window(window)
            || self
                .active
                .values()
                .any(|active| active.window_id == focused_id)
        {
            return Ok(false);
        }

        let Some(workspace_id) = window.workspace_id else {
            return Ok(false);
        };
        let mut niri = NiriClient::connect().await?;
        if let Some(id) = self.regular_tiled_window_id(workspace_id, Some(focused_id)) {
            niri.action(Action::FocusWindow { id }).await?;
        } else {
            niri.action(Action::FocusWindowPrevious {}).await?;
        }
        tracing::debug!(
            window_id = focused_id,
            workspace_id,
            "deflected focus from a parked panel"
        );
        Ok(true)
    }

    fn panel_is_fixed(&self, panel: &str) -> bool {
        self.runtime_by_panel
            .get(panel)
            .is_some_and(|runtime| runtime.fixed)
    }

    fn mark_focused_panel_visible(&mut self, focused_id: Option<u64>) {
        let Some(focused_id) = focused_id else {
            return;
        };
        if let Some(active) = self
            .active
            .values_mut()
            .find(|active| active.window_id == focused_id)
        {
            active.phase = VisibilityPhase::Visible;
        }
    }

    fn focused_output_name(&self, focused_id: Option<u64>) -> Option<String> {
        focused_id
            .and_then(|id| {
                self.windows
                    .get(&id)
                    .and_then(|window| window.workspace_id)
                    .and_then(|workspace_id| self.workspaces.get(&workspace_id))
                    .and_then(|workspace| workspace.output.clone())
            })
            .or_else(|| {
                self.focused_workspace()
                    .and_then(|workspace| workspace.output.clone())
            })
    }

    fn output_to_close_after_focus_change(&self, focused_id: Option<u64>) -> Option<String> {
        if focused_id.is_none() && !self.config.general.hide_on_null_focus {
            return None;
        }
        let output_name = self.focused_output_name(focused_id)?;
        let active = self.active.get(&output_name)?;
        (active.phase == VisibilityPhase::Visible
            && focused_id != Some(active.window_id)
            && !self.panel_is_fixed(&active.name))
        .then_some(output_name)
    }

    fn output_to_close_after_workspace_change(&self, workspace_id: u64) -> Option<String> {
        if !self.config.general.hide_on_workspace_change {
            return None;
        }
        let output_name = self.workspaces.get(&workspace_id)?.output.clone()?;
        let active = self.active.get(&output_name)?;
        (active.phase == VisibilityPhase::Visible
            && active.workspace_id != workspace_id
            && !self.panel_is_fixed(&active.name))
        .then_some(output_name)
    }

    fn active_outputs_to_clear(&self, closed_window: Option<u64>) -> Vec<String> {
        self.active
            .iter()
            .filter_map(|(output, active)| {
                if closed_window == Some(active.window_id) {
                    return Some(output.clone());
                }
                if active.phase == VisibilityPhase::Opening {
                    return None;
                }
                (!self
                    .windows
                    .get(&active.window_id)
                    .is_some_and(|window| window.workspace_id == Some(active.workspace_id)))
                .then(|| output.clone())
            })
            .collect()
    }

    async fn correct_active_panel_position(&self, changed_window: Option<u64>) -> Result<()> {
        let Some(active) = self
            .active
            .values()
            .find(|active| Some(active.window_id) == changed_window)
        else {
            return Ok(());
        };
        if active.side != Side::Right {
            return Ok(());
        }
        let Some(window) = self.windows.get(&active.window_id) else {
            return Ok(());
        };
        if !window.is_floating {
            return Ok(());
        }
        let Some((current_x, _)) = window.layout.tile_pos_in_workspace_view else {
            return Ok(());
        };
        let output_name = self
            .workspaces
            .get(&active.workspace_id)
            .and_then(|workspace| workspace.output.as_deref())
            .context("the visible panel workspace has no output")?;

        let mut niri = NiriClient::connect().await?;
        let Response::Outputs(outputs) = niri.request(Request::Outputs).await? else {
            bail!("niri returned an unexpected response while reading outputs");
        };
        let output_width = outputs
            .get(output_name)
            .and_then(|output| output.logical)
            .map(|logical| f64::from(logical.width))
            .with_context(|| format!("niri did not report logical geometry for {output_name}"))?;
        let target_x = right_panel_x(output_width, window.layout.tile_size.0, active.margin);

        if (current_x - target_x).abs() <= 1.0 {
            return Ok(());
        }

        niri.action(Action::MoveFloatingWindow {
            id: Some(active.window_id),
            x: PositionChange::SetFixed(target_x),
            y: PositionChange::AdjustFixed(0.0),
        })
        .await?;
        tracing::debug!(
            panel = active.name,
            current_x,
            target_x,
            "corrected floating panel position for its actual width"
        );
        Ok(())
    }

    async fn handle_internal(&mut self, event: InternalEvent) {
        match event {
            InternalEvent::Niri(event) => {
                self.niri_connected = true;
                self.handle_niri_event(event).await;
            }
            InternalEvent::NiriDisconnected(error) => {
                if self.niri_connected {
                    tracing::warn!(%error, "niri event stream disconnected; reconnecting");
                }
                self.niri_connected = false;
            }
        }
    }

    async fn handle_niri_event(&mut self, event: Event) {
        let reconcile_panel_storage = matches!(
            &event,
            Event::WorkspacesChanged { .. }
                | Event::WindowsChanged { .. }
                | Event::WindowOpenedOrChanged { .. }
                | Event::WindowClosed { .. }
        );
        let focus_change = match &event {
            Event::WindowFocusChanged { id } => Some(*id),
            _ => None,
        };
        let workspace_change = match &event {
            Event::WorkspaceActivated { id, .. } => Some(*id),
            _ => None,
        };
        let closed_window = match &event {
            Event::WindowClosed { id } => Some(*id),
            _ => None,
        };
        let closed_panel = closed_window.and_then(|id| {
            self.windows
                .get(&id)
                .and_then(|window| self.panel_name_for_window(window))
                .map(str::to_owned)
        });
        let geometry_changed_windows = match &event {
            Event::WindowOpenedOrChanged { window } => vec![window.id],
            Event::WindowLayoutsChanged { changes } => changes
                .iter()
                .filter_map(|(id, _)| {
                    self.active
                        .values()
                        .any(|active| active.window_id == *id)
                        .then_some(*id)
                })
                .collect(),
            _ => Vec::new(),
        };

        self.apply_niri_event(event);

        let focused_panel_id = self
            .windows
            .values()
            .find(|window| window.is_focused)
            .map(|window| window.id);
        self.mark_focused_panel_visible(focused_panel_id);

        if let Some(panel) = closed_panel {
            self.runtime_by_panel.remove(&panel);
        }

        for output in self.active_outputs_to_clear(closed_window) {
            if let Some(active) = self.active.remove(&output) {
                tracing::info!(
                    panel = active.name,
                    output,
                    "panel window was closed or moved"
                );
            }
        }

        if reconcile_panel_storage && let Err(error) = self.park_untracked_panel_windows().await {
            tracing::warn!(%error, "failed to park an untracked panel window");
        }

        if !self.pending.is_empty()
            && let Err(error) = self.try_place_pending().await
        {
            tracing::warn!(%error, "failed to open panel waiting for its window");
        }

        for window_id in geometry_changed_windows {
            if let Err(error) = self.correct_active_panel_position(Some(window_id)).await {
                tracing::warn!(%error, "failed to correct floating panel position");
            }
        }

        if let Some(focused_id) = focus_change {
            self.mark_focused_panel_visible(focused_id);
            if let Err(error) = self.deflect_hidden_panel_focus(focused_id).await {
                tracing::warn!(%error, "failed to deflect focus from a parked panel");
            }
            if let Some(output_name) = self.output_to_close_after_focus_change(focused_id)
                && let Err(error) = self.hide_output(&output_name, HideTrigger::FocusLost).await
            {
                tracing::warn!(%error, "failed to close panel after focus loss");
            }
        }

        if let Some(workspace_id) = workspace_change
            && let Some(output_name) = self.output_to_close_after_workspace_change(workspace_id)
            && let Err(error) = self.hide_output(&output_name, HideTrigger::FocusLost).await
        {
            tracing::warn!(%error, "failed to close panel after workspace focus loss");
        }
    }

    async fn try_place_pending(&mut self) -> Result<()> {
        let ready = self.pending.iter().find_map(|(name, pending)| {
            self.find_panel_window(name)
                .map(|window| (name.clone(), pending.clone(), window.id))
        });
        let Some((name, pending, window_id)) = ready else {
            return Ok(());
        };
        if pending.show_when_ready {
            if self.active.contains_key(&pending.output_name) {
                self.hide_output(&pending.output_name, HideTrigger::Explicit)
                    .await?;
            }
            self.place_panel(
                &pending.name,
                &pending.config,
                window_id,
                pending.workspace_id,
                pending.workspace_height,
                pending.restore_window_id,
            )
            .await
        } else {
            let window = self
                .windows
                .get(&window_id)
                .context("the panel window disappeared while it was starting")?;
            let source_workspace_id = window.workspace_id;
            let target_workspace_id = self
                .workspaces
                .contains_key(&pending.workspace_id)
                .then_some(pending.workspace_id)
                .or_else(|| self.parking_target_workspace_id(source_workspace_id))
                .context("no workspace is available to park the canceled panel")?;
            let focus_target_id = pending
                .restore_window_id
                .filter(|id| self.is_regular_tiled_window_on(*id, target_workspace_id))
                .or_else(|| self.regular_tiled_window_id(target_workspace_id, Some(window_id)));
            self.park_window(
                window_id,
                source_workspace_id,
                target_workspace_id,
                focus_target_id,
                window.is_focused,
                false,
            )
            .await?;
            self.pending.remove(&name);
            Ok(())
        }
    }

    fn apply_niri_event(&mut self, event: Event) {
        match event {
            Event::WorkspacesChanged { workspaces } => {
                self.workspaces = workspaces
                    .into_iter()
                    .map(|workspace| (workspace.id, workspace))
                    .collect();
            }
            Event::WorkspaceUrgencyChanged { id, urgent } => {
                if let Some(workspace) = self.workspaces.get_mut(&id) {
                    workspace.is_urgent = urgent;
                }
            }
            Event::WorkspaceActivated { id, focused } => {
                let output = self
                    .workspaces
                    .get(&id)
                    .and_then(|workspace| workspace.output.clone());
                for workspace in self.workspaces.values_mut() {
                    if focused {
                        workspace.is_focused = false;
                    }
                    if workspace.output == output {
                        workspace.is_active = false;
                    }
                }
                if let Some(workspace) = self.workspaces.get_mut(&id) {
                    workspace.is_active = true;
                    if focused {
                        workspace.is_focused = true;
                    }
                }
            }
            Event::WorkspaceActiveWindowChanged {
                workspace_id,
                active_window_id,
            } => {
                if let Some(workspace) = self.workspaces.get_mut(&workspace_id) {
                    workspace.active_window_id = active_window_id;
                }
            }
            Event::WindowsChanged { windows } => {
                self.windows = windows
                    .into_iter()
                    .map(|window| (window.id, window))
                    .collect();
            }
            Event::WindowOpenedOrChanged { window } => {
                if window.is_focused {
                    for other in self.windows.values_mut() {
                        other.is_focused = false;
                    }
                }
                self.windows.insert(window.id, window);
            }
            Event::WindowClosed { id } => {
                self.windows.remove(&id);
                self.parking_in_flight.remove(&id);
            }
            Event::WindowFocusChanged { id } => {
                for window in self.windows.values_mut() {
                    window.is_focused = Some(window.id) == id;
                }
            }
            Event::WindowFocusTimestampChanged {
                id,
                focus_timestamp,
            } => {
                if let Some(window) = self.windows.get_mut(&id) {
                    window.focus_timestamp = focus_timestamp;
                }
            }
            Event::WindowUrgencyChanged { id, urgent } => {
                if let Some(window) = self.windows.get_mut(&id) {
                    window.is_urgent = urgent;
                }
            }
            Event::WindowLayoutsChanged { changes } => {
                for (id, layout) in changes {
                    if let Some(window) = self.windows.get_mut(&id) {
                        window.layout = layout;
                    }
                }
            }
            _ => {}
        }
    }
}

pub async fn run(config_path: PathBuf) -> Result<()> {
    let config = Config::load_or_create(&config_path)?;
    let socket_path = protocol::socket_path()?;
    let listener = bind_control_socket(&socket_path).await?;
    let _socket_guard = SocketGuard(socket_path.clone());

    let (internal_tx, mut internal_rx) = mpsc::channel(128);
    spawn_niri_event_source(internal_tx.clone());
    let mut state = State::new(config, config_path);

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    tracing::info!(socket = %socket_path.display(), "daemon ready");
    loop {
        tokio::select! {
            accept = listener.accept() => {
                match accept {
                    Ok((stream, _)) => serve_client(stream, &mut state).await,
                    Err(error) => tracing::warn!(%error, "failed to accept client"),
                }
            }
            Some(event) = internal_rx.recv() => state.handle_internal(event).await,
            result = tokio::signal::ctrl_c() => {
                result?;
                break;
            }
            _ = terminate.recv() => break,
        }
    }
    tracing::info!("daemon stopped");
    Ok(())
}

async fn bind_control_socket(path: &Path) -> Result<UnixListener> {
    if path.exists() {
        if UnixStream::connect(path).await.is_ok() {
            bail!("a daemon is already using {}", path.display());
        }
        std::fs::remove_file(path)
            .with_context(|| format!("could not remove stale socket {}", path.display()))?;
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("could not create {}", path.display()))?;
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(listener)
}

async fn serve_client(stream: UnixStream, state: &mut State) {
    if let Err(error) = serve_client_inner(stream, state).await {
        tracing::warn!(%error, "invalid control request");
    }
}

async fn serve_client_inner(stream: UnixStream, state: &mut State) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    let count = timeout(CLIENT_READ_TIMEOUT, reader.read_line(&mut line))
        .await
        .context("timed out while reading from client")??;
    if count == 0 {
        bail!("client closed the connection without sending a command");
    }
    let command: ControlCommand = serde_json::from_str(&line).context("invalid JSON command")?;
    let reply = state.handle_command(command).await;
    let mut payload = serde_json::to_vec(&reply)?;
    payload.push(b'\n');
    writer.write_all(&payload).await?;
    Ok(())
}

fn spawn_niri_event_source(tx: mpsc::Sender<InternalEvent>) {
    tokio::spawn(async move {
        loop {
            match EventStream::connect().await {
                Ok(mut stream) => loop {
                    match stream.next().await {
                        Ok(Some(event)) => {
                            if tx.send(InternalEvent::Niri(event)).await.is_err() {
                                return;
                            }
                        }
                        Ok(None) => {
                            let _ = tx
                                .send(InternalEvent::NiriDisconnected(
                                    "niri closed the event stream".into(),
                                ))
                                .await;
                            break;
                        }
                        Err(error) => {
                            let _ = tx
                                .send(InternalEvent::NiriDisconnected(format!("{error:#}")))
                                .await;
                            break;
                        }
                    }
                },
                Err(error) => {
                    if tx
                        .send(InternalEvent::NiriDisconnected(format!("{error:#}")))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
            sleep(Duration::from_secs(2)).await;
        }
    });
}

struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use niri_ipc::WindowLayout;

    use super::*;
    use crate::config::EXAMPLE_CONFIG;

    fn test_state() -> State {
        let config: Config = toml::from_str(EXAMPLE_CONFIG).unwrap();
        State::new(config, PathBuf::new())
    }

    fn workspace(id: u64, idx: u8, name: Option<&str>, active: bool) -> Workspace {
        workspace_on(id, idx, name, "DP-1", active, active)
    }

    fn workspace_on(
        id: u64,
        idx: u8,
        name: Option<&str>,
        output: &str,
        active: bool,
        focused: bool,
    ) -> Workspace {
        Workspace {
            id,
            idx,
            name: name.map(str::to_owned),
            output: Some(output.into()),
            is_urgent: false,
            is_active: active,
            is_focused: focused,
            active_window_id: None,
        }
    }

    fn window(id: u64, app_id: Option<&str>, workspace_id: u64) -> Window {
        Window {
            id,
            title: None,
            app_id: app_id.map(str::to_owned),
            pid: None,
            workspace_id: Some(workspace_id),
            is_focused: false,
            is_floating: false,
            is_urgent: false,
            layout: WindowLayout {
                pos_in_scrolling_layout: None,
                tile_size: (100.0, 100.0),
                window_size: (100, 100),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: None,
        }
    }

    #[test]
    fn parking_moves_right_by_id_without_temporarily_focusing_the_panel() {
        let actions = park_actions(
            42,
            Some(7),
            7,
            3,
            ParkFocus {
                target_id: Some(11),
                panel_had_focus: true,
                tiling_before_park: true,
                workspace_is_focused: true,
            },
        );

        assert!(matches!(actions[0], Action::FocusTiling {}));
        assert!(matches!(
            actions[1],
            Action::MoveWindowToTiling { id: Some(42) }
        ));
        assert!(
            actions[2..]
                .iter()
                .all(|action| matches!(action, Action::ConsumeOrExpelWindowRight { id: Some(42) }))
        );
        assert_eq!(actions.len(), 8);
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, Action::FocusWindow { id: 42 }))
        );
    }

    #[test]
    fn parking_without_rightward_moves_only_restores_focus_and_tiles() {
        let actions = park_actions(
            42,
            Some(7),
            7,
            0,
            ParkFocus {
                target_id: Some(11),
                panel_had_focus: true,
                tiling_before_park: false,
                workspace_is_focused: true,
            },
        );

        assert!(matches!(
            actions.as_slice(),
            [
                Action::FocusWindow { id: 11 },
                Action::MoveWindowToTiling { id: Some(42) }
            ]
        ));
    }

    #[test]
    fn legacy_workspace_migration_never_follows_the_panel() {
        let actions = park_actions(
            42,
            Some(10),
            7,
            0,
            ParkFocus {
                target_id: Some(11),
                panel_had_focus: false,
                tiling_before_park: false,
                workspace_is_focused: true,
            },
        );

        assert!(matches!(
            actions[0],
            Action::MoveWindowToWorkspace {
                window_id: Some(42),
                reference: WorkspaceReferenceArg::Id(7),
                focus: false,
            }
        ));
        assert!(matches!(
            actions[1],
            Action::MoveWindowToTiling { id: Some(42) }
        ));
        assert_eq!(actions.len(), 2);
    }

    #[test]
    fn explicit_layer_shell_close_activates_tiling_before_parking() {
        let actions = park_actions(
            42,
            Some(7),
            7,
            0,
            ParkFocus {
                target_id: Some(11),
                panel_had_focus: false,
                tiling_before_park: true,
                workspace_is_focused: true,
            },
        );

        assert!(matches!(
            actions.as_slice(),
            [
                Action::FocusTiling {},
                Action::MoveWindowToTiling { id: Some(42) }
            ]
        ));
    }

    #[test]
    fn parking_on_an_inactive_workspace_never_steals_focus_back() {
        let actions = park_actions(
            42,
            Some(7),
            7,
            0,
            ParkFocus {
                target_id: Some(11),
                panel_had_focus: true,
                tiling_before_park: false,
                workspace_is_focused: false,
            },
        );

        assert!(matches!(
            actions.as_slice(),
            [Action::MoveWindowToTiling { id: Some(42) }]
        ));
        assert!(!actions.iter().any(|action| matches!(
            action,
            Action::FocusWindow { .. } | Action::FocusWindowPrevious {} | Action::FocusTiling {}
        )));
    }

    #[test]
    fn floating_actions_use_ipc_percentages_and_never_tile_or_maximize() {
        let state = test_state();
        let panel = &state.config.panels["obsidian"];
        let actions = show_actions(panel, 42, 7, Some(1033));

        assert!(matches!(
            actions[0],
            Action::MoveWindowToWorkspace {
                window_id: Some(42),
                reference: WorkspaceReferenceArg::Id(7),
                focus: false,
            }
        ));
        assert!(matches!(
            actions[1],
            Action::MoveWindowToFloating { id: Some(42) }
        ));
        assert!(matches!(
            actions[2],
            Action::SetWindowWidth {
                id: Some(42),
                change: SizeChange::SetProportion(value),
            } if value == 70.0
        ));
        assert!(matches!(
            actions[3],
            Action::SetWindowHeight {
                id: Some(42),
                change: SizeChange::SetFixed(1033),
            }
        ));
        assert!(matches!(
            actions[4],
            Action::MoveFloatingWindow {
                id: Some(42),
                x: PositionChange::SetProportion(value),
                y: PositionChange::SetFixed(4.0),
            } if (value - 30.0).abs() < 0.000_001
        ));
        assert!(matches!(
            actions.last(),
            Some(Action::FocusWindow { id: 42 })
        ));
        assert!(!actions.iter().any(|action| matches!(
            action,
            Action::MoveWindowToTiling { .. }
                | Action::ToggleWindowFloating { .. }
                | Action::FullscreenWindow { .. }
                | Action::MaximizeColumn {}
                | Action::MaximizeWindowToEdges { .. }
                | Action::ExpandColumnToAvailableWidth {}
                | Action::CenterVisibleColumns {}
        )));
    }

    #[test]
    fn closing_slide_moves_the_panel_out_through_its_configured_edge() {
        assert!(matches!(
            close_slide_action(42, Side::Right),
            Action::MoveFloatingWindow {
                id: Some(42),
                x: PositionChange::SetProportion(100.0),
                y: PositionChange::AdjustFixed(0.0),
            }
        ));
        assert!(matches!(
            close_slide_action(42, Side::Left),
            Action::MoveFloatingWindow {
                id: Some(42),
                x: PositionChange::SetFixed(-100_000.0),
                y: PositionChange::AdjustFixed(0.0),
            }
        ));
    }

    #[test]
    fn closing_an_application_targets_its_window_without_focusing_it() {
        assert!(matches!(
            close_application_action(42),
            Action::CloseWindow { id: Some(42) }
        ));
    }

    #[test]
    fn closing_animation_runs_on_an_active_but_unfocused_output() {
        let mut state = test_state();
        state
            .workspaces
            .insert(7, workspace_on(7, 1, None, "eDP-1", true, false));
        let mut panel_window = window(42, Some("obsidian"), 7);
        panel_window.is_floating = true;
        let active = ActivePanel {
            name: "obsidian".into(),
            output_name: "eDP-1".into(),
            window_id: 42,
            workspace_id: 7,
            restore_window_id: None,
            close_animation_ms: 260,
            side: Side::Right,
            margin: 4,
            phase: VisibilityPhase::Visible,
        };

        assert!(state.panel_close_should_animate(&active, &panel_window, 7));

        state.workspaces.get_mut(&7).unwrap().is_active = false;
        assert!(!state.panel_close_should_animate(&active, &panel_window, 7));
    }

    #[test]
    fn left_panel_uses_a_fixed_edge_margin() {
        let mut state = test_state();
        let panel = state.config.panels.get_mut("ticktick").unwrap();
        panel.side = Side::Left;
        panel.margin = 24;

        let actions = show_actions(panel, 42, 7, Some(1033));
        assert!(matches!(
            actions[4],
            Action::MoveFloatingWindow {
                x: PositionChange::SetFixed(value),
                ..
            } if value == 24.0
        ));
        assert_eq!(actions.len(), 6);
    }

    #[test]
    fn right_position_uses_the_actual_client_constrained_width() {
        assert_eq!(right_panel_x(1920.0, 921.0, 16), 983.0);
        assert_eq!(right_panel_x(800.0, 900.0, 16), 0.0);
    }

    #[test]
    fn full_height_matches_the_active_tiled_window() {
        let mut state = test_state();
        let mut workspace = workspace(7, 1, None, true);
        workspace.active_window_id = Some(20);
        state.workspaces.insert(7, workspace);

        let mut normal = window(20, Some("browser"), 7);
        normal.layout.tile_size.1 = 1033.0;
        state.windows.insert(20, normal);

        let mut floating = window(21, Some("dialog"), 7);
        floating.is_floating = true;
        floating.layout.tile_size.1 = 700.0;
        state.windows.insert(21, floating);

        assert_eq!(state.workspace_tiled_height(7), Some(1033));
    }

    #[test]
    fn full_height_falls_back_to_the_work_area_without_a_tiled_window() {
        let state = test_state();
        let panel = &state.config.panels["obsidian"];
        let actions = show_actions(panel, 42, 7, None);

        assert!(matches!(
            actions[3],
            Action::SetWindowHeight {
                change: SizeChange::SetProportion(100.0),
                ..
            }
        ));
        assert!(matches!(
            actions[4],
            Action::MoveFloatingWindow {
                y: PositionChange::SetProportion(0.0),
                ..
            }
        ));
    }

    #[test]
    fn regular_focus_target_ignores_panels_and_floating_windows() {
        let mut state = test_state();
        let mut current = workspace(7, 1, None, true);
        current.active_window_id = Some(42);
        state.workspaces.insert(7, current);

        state.windows.insert(11, window(11, Some("browser"), 7));
        state.windows.insert(42, window(42, Some("ticktick"), 7));
        let mut floating = window(50, Some("dialog"), 7);
        floating.is_floating = true;
        state.windows.insert(50, floating);

        assert_eq!(state.regular_tiled_window_id(7, Some(42)), Some(11));
        assert!(state.is_regular_tiled_window_on(11, 7));
        assert!(!state.is_regular_tiled_window_on(42, 7));
    }

    #[test]
    fn parking_counts_columns_to_the_right_of_the_insertion_target() {
        let mut state = test_state();
        state.workspaces.insert(7, workspace(7, 1, None, true));

        let mut first = window(11, Some("browser"), 7);
        first.layout.pos_in_scrolling_layout = Some((1, 1));
        state.windows.insert(11, first);

        let mut last = window(19, Some("terminal"), 7);
        last.layout.pos_in_scrolling_layout = Some((4, 1));
        state.windows.insert(19, last);

        let mut floating_panel = window(42, Some("ticktick"), 7);
        floating_panel.is_floating = true;
        state.windows.insert(42, floating_panel);

        assert_eq!(state.rightward_parking_moves(7, Some(11), Some(42)), 3);
        assert_eq!(state.rightward_parking_moves(7, Some(19), Some(42)), 0);
    }

    #[test]
    fn panel_only_workspace_is_redirected_to_the_focused_workspace() {
        let mut state = test_state();
        state.workspaces.insert(10, workspace(10, 3, None, false));
        state.workspaces.insert(7, workspace(7, 1, None, true));
        state.windows.insert(11, window(11, Some("browser"), 7));
        state.windows.insert(42, window(42, Some("ticktick"), 10));

        assert_eq!(state.parking_target_workspace_id(Some(10)), Some(7));
        assert_eq!(state.parking_target_workspace_id(Some(7)), Some(7));
        assert!(state.workspace_has_only_panel_windows(10));
        assert!(!state.workspace_has_only_panel_windows(7));
    }

    #[test]
    fn opening_events_cannot_clear_the_visible_panel_state() {
        let mut state = test_state();
        state.active.insert(
            "DP-1".into(),
            ActivePanel {
                name: "obsidian".into(),
                output_name: "DP-1".into(),
                window_id: 5,
                workspace_id: 10,
                restore_window_id: None,
                close_animation_ms: 260,
                side: Side::Right,
                margin: 16,
                phase: VisibilityPhase::Opening,
            },
        );
        state.windows.insert(5, window(5, Some("obsidian"), 99));

        assert!(state.active_outputs_to_clear(None).is_empty());

        state.active.get_mut("DP-1").unwrap().phase = VisibilityPhase::Visible;
        assert_eq!(state.active_outputs_to_clear(None), vec!["DP-1"]);
        assert_eq!(state.active_outputs_to_clear(Some(5)), vec!["DP-1"]);
    }

    #[test]
    fn explicit_output_selects_its_active_workspace() {
        let mut state = test_state();
        state
            .workspaces
            .insert(7, workspace_on(7, 1, None, "DP-1", true, true));
        state
            .workspaces
            .insert(20, workspace_on(20, 1, None, "HDMI-A-1", true, false));

        assert_eq!(
            state.target_workspace(None).map(|workspace| workspace.id),
            Some(7)
        );
        assert_eq!(
            state
                .target_workspace(Some("HDMI-A-1"))
                .map(|workspace| workspace.id),
            Some(20)
        );
    }

    #[test]
    fn focus_loss_closes_only_the_panel_on_the_same_output() {
        let mut state = test_state();
        state
            .workspaces
            .insert(7, workspace_on(7, 1, None, "DP-1", true, true));
        state
            .workspaces
            .insert(20, workspace_on(20, 1, None, "HDMI-A-1", true, false));
        state.windows.insert(11, window(11, Some("terminal"), 7));
        state.windows.insert(42, window(42, Some("ticktick"), 7));
        state.windows.insert(50, window(50, Some("obsidian"), 20));
        state.windows.insert(51, window(51, Some("browser"), 20));
        state.active.insert(
            "DP-1".into(),
            ActivePanel {
                name: "ticktick".into(),
                output_name: "DP-1".into(),
                window_id: 42,
                workspace_id: 7,
                restore_window_id: Some(11),
                close_animation_ms: 260,
                side: Side::Right,
                margin: 4,
                phase: VisibilityPhase::Visible,
            },
        );
        state.active.insert(
            "HDMI-A-1".into(),
            ActivePanel {
                name: "obsidian".into(),
                output_name: "HDMI-A-1".into(),
                window_id: 50,
                workspace_id: 20,
                restore_window_id: None,
                close_animation_ms: 260,
                side: Side::Right,
                margin: 4,
                phase: VisibilityPhase::Visible,
            },
        );

        assert_eq!(
            state.output_to_close_after_focus_change(Some(11)),
            Some("DP-1".into())
        );
        assert_eq!(state.output_to_close_after_focus_change(Some(50)), None);
        assert_eq!(
            state.output_to_close_after_focus_change(Some(51)),
            Some("HDMI-A-1".into())
        );
    }

    #[test]
    fn fixed_application_ignores_focus_loss_on_its_output() {
        let mut state = test_state();
        state
            .workspaces
            .insert(7, workspace_on(7, 1, None, "DP-1", true, true));
        state.windows.insert(11, window(11, Some("terminal"), 7));
        state.windows.insert(42, window(42, Some("ticktick"), 7));
        state.active.insert(
            "DP-1".into(),
            ActivePanel {
                name: "ticktick".into(),
                output_name: "DP-1".into(),
                window_id: 42,
                workspace_id: 7,
                restore_window_id: Some(11),
                close_animation_ms: 260,
                side: Side::Right,
                margin: 4,
                phase: VisibilityPhase::Visible,
            },
        );
        state.runtime_by_panel.insert(
            "ticktick".into(),
            PanelRuntimeState {
                fixed: true,
                expanded: false,
                normal_width: 0.60,
            },
        );

        assert_eq!(state.output_to_close_after_focus_change(Some(11)), None);
    }

    #[test]
    fn null_focus_on_another_output_does_not_close_the_panel() {
        let mut state = test_state();
        state
            .workspaces
            .insert(7, workspace_on(7, 1, None, "eDP-1", true, false));
        state
            .workspaces
            .insert(20, workspace_on(20, 1, None, "HDMI-A-1", true, true));
        state.windows.insert(42, window(42, Some("obsidian"), 7));
        state.active.insert(
            "eDP-1".into(),
            ActivePanel {
                name: "obsidian".into(),
                output_name: "eDP-1".into(),
                window_id: 42,
                workspace_id: 7,
                restore_window_id: None,
                close_animation_ms: 260,
                side: Side::Right,
                margin: 4,
                phase: VisibilityPhase::Visible,
            },
        );
        assert_eq!(state.output_to_close_after_focus_change(None), None);
    }

    #[test]
    fn fixed_application_remains_on_its_original_workspace() {
        let mut state = test_state();
        state
            .workspaces
            .insert(7, workspace_on(7, 1, None, "DP-1", false, false));
        state
            .workspaces
            .insert(8, workspace_on(8, 2, None, "DP-1", true, true));
        state.windows.insert(42, window(42, Some("ticktick"), 7));
        state.active.insert(
            "DP-1".into(),
            ActivePanel {
                name: "ticktick".into(),
                output_name: "DP-1".into(),
                window_id: 42,
                workspace_id: 7,
                restore_window_id: None,
                close_animation_ms: 260,
                side: Side::Right,
                margin: 4,
                phase: VisibilityPhase::Visible,
            },
        );

        assert_eq!(
            state.output_to_close_after_workspace_change(8),
            Some("DP-1".into())
        );
        state.runtime_by_panel.insert(
            "ticktick".into(),
            PanelRuntimeState {
                fixed: true,
                expanded: false,
                normal_width: 0.60,
            },
        );
        assert_eq!(state.output_to_close_after_workspace_change(8), None);
    }

    #[test]
    fn resize_actions_expand_and_restore_without_focusing_the_panel() {
        let expanded = resize_actions(42, Side::Right, 4, EXPANDED_WIDTH);
        assert!(matches!(
            expanded[0],
            Action::SetWindowWidth {
                id: Some(42),
                change: SizeChange::SetProportion(value),
            } if value == 95.0
        ));
        assert!(matches!(
            expanded[1],
            Action::MoveFloatingWindow {
                id: Some(42),
                x: PositionChange::SetProportion(value),
                ..
            } if (value - 5.0).abs() < 0.000_001
        ));
        assert!(
            !expanded
                .iter()
                .any(|action| matches!(action, Action::FocusWindow { .. }))
        );

        let restored = resize_actions(42, Side::Left, 16, 0.60);
        assert!(matches!(
            restored[0],
            Action::SetWindowWidth {
                change: SizeChange::SetProportion(value),
                ..
            } if value == 60.0
        ));
        assert!(matches!(
            restored[1],
            Action::MoveFloatingWindow {
                x: PositionChange::SetFixed(16.0),
                ..
            }
        ));
    }

    #[test]
    fn runtime_state_is_owned_by_the_application() {
        let mut state = test_state();
        state.runtime_by_panel.insert(
            "obsidian".into(),
            PanelRuntimeState {
                fixed: true,
                expanded: true,
                normal_width: 0.55,
            },
        );

        let runtime = &state.runtime_by_panel["obsidian"];
        assert!(runtime.fixed);
        assert!(runtime.expanded);
        assert_eq!(runtime.current_width(), EXPANDED_WIDTH);
        assert!(!state.runtime_by_panel.contains_key("DP-1"));
    }

    #[test]
    fn status_reports_runtime_state_on_the_application() {
        let mut state = test_state();
        state.runtime_by_panel.insert(
            "obsidian".into(),
            PanelRuntimeState {
                fixed: true,
                expanded: true,
                normal_width: 0.55,
            },
        );

        let reply = state.status(None);
        let panel = reply.data.unwrap()["panels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|panel| panel["name"] == "obsidian")
            .unwrap()
            .clone();
        assert_eq!(panel["fixed"], true);
        assert_eq!(panel["expanded"], true);
        assert_eq!(panel["normal_width"], 0.55);
        assert_eq!(panel["current_width"], EXPANDED_WIDTH);
        assert!(panel.get("output").is_some());
    }
}
