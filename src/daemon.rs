use std::collections::HashMap;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use niri_ipc::{
    Action, Event, LayerSurface, LayerSurfaceKeyboardInteractivity, PositionChange, Request,
    Response, SizeChange, Window, Workspace, WorkspaceReferenceArg,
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
const DOCK_SETTLE_DELAY: Duration = Duration::from_millis(200);
const DOCK_VIEWPORT_REFLOW_GRACE: Duration = Duration::from_millis(800);
const AUXILIARY_SETTLE_DELAY: Duration = Duration::from_millis(100);
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(2);
const EXPANDED_WIDTH: f64 = 0.95;
const DOCKED_WIDTH: f64 = 0.30;
const MAX_DOCKED_WIDTH: f64 = 0.50;
const AUXILIARY_WIDTH: f64 = 0.60;
const AUXILIARY_HEIGHT: f64 = 0.70;

fn ipc_percent(fraction: f64) -> f64 {
    fraction * 100.0
}

fn actual_dock_width(output_width: f64, actual_width: f64) -> f64 {
    if output_width <= 0.0 {
        return DOCKED_WIDTH;
    }
    (actual_width / output_width).clamp(DOCKED_WIDTH, 1.0)
}

fn dock_width_is_constrained(output_width: f64, requested_width: f64, actual_width: f64) -> bool {
    (actual_width - requested_width) * output_width > 1.0
}

fn dock_content_width(output_width: f64, panel_width: f64, margin: u32) -> f64 {
    let remaining_width = (1.0 - panel_width).max(0.0);
    if output_width <= 0.0 {
        return remaining_width;
    }
    (remaining_width - f64::from(margin) / output_width).max(0.0)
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
struct DockActionContext {
    source_workspace_id: Option<u64>,
    target_workspace_id: u64,
    workspace_height: Option<i32>,
    margin: u32,
    focus_window_id: Option<u64>,
}

fn dock_actions(
    window_id: u64,
    context: DockActionContext,
    placement: &DockPlacement,
) -> Vec<Action> {
    let mut actions = Vec::new();

    if context.source_workspace_id != Some(context.target_workspace_id) {
        actions.push(Action::MoveWindowToWorkspace {
            window_id: Some(window_id),
            reference: WorkspaceReferenceArg::Id(context.target_workspace_id),
            focus: false,
        });
    }

    let height_change = context
        .workspace_height
        .map_or_else(|| SizeChange::SetProportion(100.0), SizeChange::SetFixed);
    actions.extend([
        Action::MoveWindowToFloating {
            id: Some(window_id),
        },
        Action::SetWindowWidth {
            id: Some(window_id),
            change: SizeChange::SetProportion(ipc_percent(placement.panel_width)),
        },
        Action::SetWindowHeight {
            id: Some(window_id),
            change: height_change,
        },
        Action::MoveFloatingWindow {
            id: Some(window_id),
            x: PositionChange::SetProportion(ipc_percent(1.0 - placement.panel_width)),
            y: PositionChange::SetFixed(f64::from(context.margin)),
        },
    ]);
    if context.margin > 0 {
        actions.push(Action::MoveFloatingWindow {
            id: Some(window_id),
            x: PositionChange::AdjustFixed(-f64::from(context.margin)),
            y: PositionChange::AdjustFixed(0.0),
        });
    }

    actions.extend(anchored_resize_dock_content_actions(
        placement,
        context.focus_window_id,
    ));
    actions
}

fn dock_workspace_follow_actions(
    window_id: u64,
    source_workspace_id: Option<u64>,
    target_workspace_id: u64,
    placement: &DockPlacement,
    focus_window_id: Option<u64>,
) -> Vec<Action> {
    let mut actions = Vec::new();
    if source_workspace_id != Some(target_workspace_id) {
        actions.push(Action::MoveWindowToWorkspace {
            window_id: Some(window_id),
            reference: WorkspaceReferenceArg::Id(target_workspace_id),
            focus: false,
        });
    }
    actions.extend(anchored_resize_dock_content_actions(
        placement,
        focus_window_id,
    ));
    actions
}

fn dock_width_actions(
    window_id: u64,
    margin: u32,
    placement: &DockPlacement,
    restore_window_id: Option<u64>,
) -> Vec<Action> {
    let mut actions = vec![
        Action::SetWindowWidth {
            id: Some(window_id),
            change: SizeChange::SetProportion(ipc_percent(placement.panel_width)),
        },
        Action::MoveFloatingWindow {
            id: Some(window_id),
            x: PositionChange::SetProportion(ipc_percent(1.0 - placement.panel_width)),
            y: PositionChange::AdjustFixed(0.0),
        },
    ];
    if margin > 0 {
        actions.push(Action::MoveFloatingWindow {
            id: Some(window_id),
            x: PositionChange::AdjustFixed(-f64::from(margin)),
            y: PositionChange::AdjustFixed(0.0),
        });
    }
    actions.extend(anchored_resize_dock_content_actions(
        placement,
        restore_window_id,
    ));
    actions
}

fn anchored_resize_dock_content_actions(
    placement: &DockPlacement,
    restore_window_id: Option<u64>,
) -> Vec<Action> {
    let mut actions = Vec::new();
    let anchor_window_id = restore_window_id
        .is_some()
        .then(|| dock_viewport_anchor_id(placement))
        .flatten();
    if let Some(anchor_window_id) = anchor_window_id {
        actions.push(Action::FocusWindow {
            id: anchor_window_id,
        });
    }
    actions.extend(resize_dock_content_actions(placement));
    if let Some(id) = restore_window_id.filter(|id| Some(*id) != anchor_window_id) {
        actions.push(Action::FocusWindow { id });
    }
    actions
}

fn resize_dock_content_actions(placement: &DockPlacement) -> Vec<Action> {
    let total_width = placement
        .windows
        .iter()
        .map(|window| f64::from(window.original_width))
        .sum::<f64>();
    if total_width <= 0.0 {
        return Vec::new();
    }

    placement
        .windows
        .iter()
        .map(|window| Action::SetWindowWidth {
            id: Some(window.window_id),
            change: SizeChange::SetProportion(
                ipc_percent(placement.content_width) * f64::from(window.original_width)
                    / total_width,
            ),
        })
        .collect()
}

fn restore_dock_actions(placement: &DockPlacement) -> Vec<Action> {
    placement
        .windows
        .iter()
        .map(|window| Action::SetWindowWidth {
            id: Some(window.window_id),
            change: SizeChange::SetFixed(window.original_width),
        })
        .collect()
}

fn dock_viewport_anchor_id(placement: &DockPlacement) -> Option<u64> {
    placement
        .windows
        .iter()
        .min_by_key(|window| window.column_idx)
        .map(|window| window.window_id)
}

fn dock_placement_contains_column(placement: &DockPlacement, column_idx: usize) -> bool {
    placement
        .windows
        .iter()
        .any(|window| window.column_idx == column_idx)
}

fn dock_viewport_restore_action(
    anchor_window_id: u64,
    restore_window_id: Option<u64>,
    focused_window_id: Option<u64>,
) -> Option<Action> {
    (focused_window_id == Some(anchor_window_id))
        .then_some(restore_window_id)
        .flatten()
        .filter(|id| *id != anchor_window_id)
        .map(|id| Action::FocusWindow { id })
}

fn dms_has_interactive_layer_on_output(layers: &[LayerSurface], output_name: &str) -> bool {
    layers.iter().any(|layer| {
        layer.output == output_name
            && layer.namespace.starts_with("dms:")
            && layer.keyboard_interactivity != LayerSurfaceKeyboardInteractivity::None
    })
}

fn maximized_dock_placement(
    placement: &DockPlacement,
    window_id: u64,
    column_idx: usize,
    current_width: i32,
) -> DockPlacement {
    let original_width = placement
        .windows
        .iter()
        .find(|window| window.window_id == window_id || window.column_idx == column_idx)
        .map_or(current_width, |window| window.original_width);
    DockPlacement {
        windows: vec![DockWindowPlacement {
            window_id,
            column_idx,
            original_width,
        }],
        ..placement.clone()
    }
}

fn detached_maximized_window_restore_action(restore: &DockMaximizeRestore) -> Option<Action> {
    (!restore
        .placement
        .windows
        .iter()
        .any(|window| window.column_idx == restore.column_idx))
    .then_some(Action::SetWindowWidth {
        id: Some(restore.window_id),
        change: SizeChange::SetFixed(restore.previous_width),
    })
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

fn auxiliary_window_actions(window_id: u64) -> [Action; 5] {
    [
        Action::MoveWindowToFloating {
            id: Some(window_id),
        },
        Action::SetWindowWidth {
            id: Some(window_id),
            change: SizeChange::SetProportion(ipc_percent(AUXILIARY_WIDTH)),
        },
        Action::SetWindowHeight {
            id: Some(window_id),
            change: SizeChange::SetProportion(ipc_percent(AUXILIARY_HEIGHT)),
        },
        Action::CenterWindow {
            id: Some(window_id),
        },
        Action::FocusWindow { id: window_id },
    ]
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
    panel_config: PanelConfig,
    dock: Option<DockPlacement>,
}

#[derive(Debug, Clone, PartialEq)]
struct DockPlacement {
    workspace_id: u64,
    panel_width: f64,
    content_width: f64,
    windows: Vec<DockWindowPlacement>,
}

#[derive(Debug, Clone)]
struct DockMaximizeRestore {
    placement: DockPlacement,
    host_window_id: Option<u64>,
    window_id: u64,
    column_idx: usize,
    previous_width: i32,
}

#[derive(Debug, Clone, Copy)]
struct DockViewportReflow {
    anchor_window_id: u64,
    restore_window_id: Option<u64>,
    started_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DockWindowPlacement {
    window_id: u64,
    column_idx: usize,
    original_width: i32,
}

#[derive(Debug, Clone)]
struct DockColumnCandidate {
    placement: DockWindowPlacement,
    is_preferred: bool,
    focus_secs: u64,
    focus_nanos: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisibilityPhase {
    Opening,
    Visible,
}

#[derive(Debug, Clone)]
struct PanelRuntimeState {
    fixed: bool,
    docked: bool,
    expanded: bool,
    normal_width: f64,
    dock_width: f64,
    dock_min_width: f64,
}

impl PanelRuntimeState {
    fn new(normal_width: f64) -> Self {
        Self {
            fixed: false,
            docked: false,
            expanded: false,
            normal_width,
            dock_width: DOCKED_WIDTH,
            dock_min_width: DOCKED_WIDTH,
        }
    }

    fn effective_dock_width(&self) -> f64 {
        self.dock_width.max(self.dock_min_width)
    }

    fn current_width(&self) -> f64 {
        if self.docked {
            self.effective_dock_width()
        } else if self.expanded {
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
    panel_window_ids: HashMap<String, u64>,
    dock_maximize_restore: HashMap<String, DockMaximizeRestore>,
    runtime_by_panel: HashMap<String, PanelRuntimeState>,
    pending: HashMap<String, PendingPanel>,
    parking_in_flight: HashMap<u64, Instant>,
    dock_viewport_reflow: HashMap<String, DockViewportReflow>,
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
            panel_window_ids: HashMap::new(),
            dock_maximize_restore: HashMap::new(),
            runtime_by_panel: HashMap::new(),
            pending: HashMap::new(),
            parking_in_flight: HashMap::new(),
            dock_viewport_reflow: HashMap::new(),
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
            ControlCommand::Dock {
                panel,
                output,
                change,
            } => {
                self.change_dock(panel.as_deref(), output.as_deref(), change)
                    .await
            }
            ControlCommand::DockWidth { panel, width } => {
                self.change_dock_width(&panel, width).await
            }
            ControlCommand::Expand {
                panel,
                output,
                change,
            } => {
                self.change_expansion(panel.as_deref(), output.as_deref(), change)
                    .await
            }
            ControlCommand::MaximizeColumn => self.maximize_column().await,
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

        // Keep one stable window identity for the sidebar. Applications such
        // as Obsidian may create settings or pop-out windows with the same
        // app_id, and those must remain ordinary application windows.
        self.panel_window_ids.insert(name.into(), window_id);

        let (expanded, docked, dock_width) = {
            let runtime = self
                .runtime_by_panel
                .entry(name.into())
                .or_insert_with(|| PanelRuntimeState::new(panel.width));
            runtime.normal_width = panel.width;
            (
                runtime.expanded,
                runtime.docked,
                runtime.effective_dock_width(),
            )
        };
        let mut effective_panel = panel.clone();
        if expanded && !docked {
            effective_panel.width = EXPANDED_WIDTH;
        }

        let mut dock = None;
        let mut dock_host_window_id = None;
        let mut niri = NiriClient::connect().await?;
        let actions = if docked {
            // Commands can arrive before layout events generated by the
            // previous command. Read a current snapshot so rapid hide/show or
            // dock/undock cycles never reuse stale widths or floating state.
            self.refresh_windows(&mut niri).await?;
            let panel_window = self
                .windows
                .get(&window_id)
                .context("the panel window disappeared before it could be placed")?;
            let source_workspace_id = panel_window.workspace_id;
            let output_width = Self::output_logical_width(&mut niri, &output_name).await?;
            let (host_window_id, placement) = self.dock_placement(
                workspace_id,
                restore_window_id,
                output_width,
                panel.margin,
                dock_width,
                None,
            );
            dock_host_window_id = host_window_id;
            let actions = dock_actions(
                window_id,
                DockActionContext {
                    source_workspace_id,
                    target_workspace_id: workspace_id,
                    workspace_height: self
                        .workspace_tiled_height(workspace_id)
                        .or(workspace_height),
                    margin: panel.margin,
                    focus_window_id: host_window_id,
                },
                &placement,
            );
            dock = Some(placement);
            actions
        } else {
            show_actions(&effective_panel, window_id, workspace_id, workspace_height)
        };
        for action in actions {
            niri.action(action).await?;
        }

        let restore_window_id = dock_host_window_id.or(restore_window_id);
        self.active.insert(
            output_name.clone(),
            ActivePanel {
                name: name.into(),
                output_name: output_name.clone(),
                window_id,
                workspace_id,
                restore_window_id,
                close_animation_ms: panel.close_animation_ms,
                side: if docked { Side::Right } else { panel.side },
                margin: panel.margin,
                phase: if docked {
                    VisibilityPhase::Visible
                } else {
                    VisibilityPhase::Opening
                },
                panel_config: panel.clone(),
                dock,
            },
        );
        self.parking_in_flight.remove(&window_id);
        self.pending.remove(name);
        if docked {
            self.settle_active_dock_width(&mut niri, window_id).await?;
        }
        tracing::info!(
            panel = name,
            output = output_name,
            window_id,
            workspace_id,
            docked,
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

    async fn change_dock(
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
        let current = self
            .runtime_by_panel
            .get(&panel)
            .is_some_and(|runtime| runtime.docked);
        let docked = change.apply(current);

        if docked != current
            && let Some((output_name, active)) = self
                .active
                .iter()
                .find(|(_, active)| active.name == panel)
                .map(|(output, active)| (output.clone(), active.clone()))
        {
            if docked {
                let align_viewport = self
                    .workspaces
                    .get(&active.workspace_id)
                    .is_some_and(|workspace| workspace.is_focused);
                self.dock_active_panel(
                    &output_name,
                    active.workspace_id,
                    active.restore_window_id,
                    align_viewport,
                )
                .await?;
            } else {
                self.undock_active_panel(&output_name).await?;
            }
        }

        let runtime = self
            .runtime_by_panel
            .entry(panel.clone())
            .or_insert_with(|| PanelRuntimeState::new(normal_width));
        runtime.docked = docked;

        tracing::info!(panel, docked, "panel dock state changed");
        Ok(format!(
            "panel {panel} {}",
            if docked {
                "docked"
            } else {
                "restored to floating mode"
            }
        ))
    }

    async fn dock_active_panel(
        &mut self,
        output_name: &str,
        workspace_id: u64,
        preferred_host_id: Option<u64>,
        align_viewport: bool,
    ) -> Result<()> {
        let active = self
            .active
            .get(output_name)
            .cloned()
            .with_context(|| format!("no panel is associated with {output_name}"))?;
        let mut niri = NiriClient::connect().await?;
        self.refresh_windows(&mut niri).await?;
        let panel_window = self
            .windows
            .get(&active.window_id)
            .cloned()
            .context("the active panel window no longer exists")?;
        let output_width = Self::output_logical_width(&mut niri, output_name).await?;
        let dock_width = self
            .runtime_by_panel
            .get(&active.name)
            .map_or(DOCKED_WIDTH, PanelRuntimeState::effective_dock_width);
        let maximize_restore = self.dock_maximize_restore.get(output_name).cloned();
        let previous_dock = maximize_restore
            .as_ref()
            .map(|restore| &restore.placement)
            .or(active.dock.as_ref());
        let (host_window_id, placement) = self.dock_placement(
            workspace_id,
            preferred_host_id,
            output_width,
            active.margin,
            dock_width,
            previous_dock,
        );
        let mut actions = Vec::new();
        if previous_dock != Some(&placement)
            && let Some(old_dock) = previous_dock
        {
            actions.extend(restore_dock_actions(old_dock));
        }
        if let Some(action) = maximize_restore
            .as_ref()
            .and_then(detached_maximized_window_restore_action)
        {
            actions.push(action);
        }
        let preserve_panel_geometry = panel_window.workspace_id != Some(workspace_id)
            && panel_window.is_floating
            && active.dock.is_some()
            && self
                .runtime_by_panel
                .get(&active.name)
                .is_some_and(|runtime| runtime.docked);
        if preserve_panel_geometry {
            actions.extend(dock_workspace_follow_actions(
                active.window_id,
                panel_window.workspace_id,
                workspace_id,
                &placement,
                align_viewport.then_some(host_window_id).flatten(),
            ));
        } else {
            actions.extend(dock_actions(
                active.window_id,
                DockActionContext {
                    source_workspace_id: panel_window.workspace_id,
                    target_workspace_id: workspace_id,
                    workspace_height: self.workspace_tiled_height(workspace_id),
                    margin: active.margin,
                    focus_window_id: align_viewport.then_some(host_window_id).flatten(),
                },
                &placement,
            ));
        }

        for action in actions {
            niri.action(action).await?;
        }

        if let Some(active) = self.active.get_mut(output_name) {
            active.workspace_id = workspace_id;
            active.restore_window_id = host_window_id;
            active.side = Side::Right;
            if panel_window.workspace_id != Some(workspace_id) {
                active.phase = VisibilityPhase::Opening;
            }
            active.dock = Some(placement.clone());
        }
        self.dock_maximize_restore.remove(output_name);
        if !preserve_panel_geometry {
            self.settle_active_dock_width(&mut niri, active.window_id)
                .await?;
        }
        tracing::debug!(
            panel = active.name,
            output = output_name,
            workspace_id,
            host_window_id,
            "docked panel synchronized with active workspace"
        );
        Ok(())
    }

    async fn reflow_dock_content_for_host(
        &mut self,
        output_name: &str,
        workspace_id: u64,
        host_window_id: u64,
    ) -> Result<()> {
        let active = self
            .active
            .get(output_name)
            .cloned()
            .with_context(|| format!("no panel is associated with {output_name}"))?;
        let mut niri = NiriClient::connect().await?;
        self.refresh_windows(&mut niri).await?;
        let output_width = Self::output_logical_width(&mut niri, output_name).await?;
        let dock_width = self
            .runtime_by_panel
            .get(&active.name)
            .map_or(DOCKED_WIDTH, PanelRuntimeState::effective_dock_width);
        let maximize_restore = self.dock_maximize_restore.get(output_name).cloned();
        let previous_dock = maximize_restore
            .as_ref()
            .map(|restore| &restore.placement)
            .or(active.dock.as_ref());
        let (_, placement) = self.dock_placement(
            workspace_id,
            Some(host_window_id),
            output_width,
            active.margin,
            dock_width,
            previous_dock,
        );

        let mut actions = Vec::new();
        if previous_dock != Some(&placement)
            && let Some(old_dock) = previous_dock
        {
            actions.extend(restore_dock_actions(old_dock));
        }
        if let Some(action) = maximize_restore
            .as_ref()
            .and_then(detached_maximized_window_restore_action)
        {
            actions.push(action);
        }
        actions.extend(resize_dock_content_actions(&placement));
        for action in actions {
            niri.action(action).await?;
        }

        if let Some(current) = self.active.get_mut(output_name) {
            current.restore_window_id = Some(host_window_id);
            current.dock = Some(placement.clone());
        }
        self.dock_maximize_restore.remove(output_name);
        self.anchor_dock_viewport(&mut niri, output_name, &placement, Some(host_window_id))
            .await?;
        tracing::debug!(
            panel = active.name,
            output = output_name,
            workspace_id,
            host_window_id,
            "docked content reflowed for focused column"
        );
        Ok(())
    }

    async fn sync_docked_host_focus(
        &mut self,
        output_name: &str,
        workspace_id: u64,
        event_window_id: u64,
    ) -> Result<()> {
        let live_window_id = Self::live_workspace_active_window_id(workspace_id).await?;
        if let Some(workspace) = self.workspaces.get_mut(&workspace_id) {
            workspace.active_window_id = live_window_id;
        }
        if live_window_id != Some(event_window_id) {
            tracing::debug!(
                output = output_name,
                workspace_id,
                event_window_id,
                live_window_id,
                "ignored stale dock focus event"
            );
            return Ok(());
        }

        let host_column_idx = self
            .windows
            .get(&event_window_id)
            .and_then(|window| window.layout.pos_in_scrolling_layout)
            .map(|(column_idx, _)| column_idx);
        let host_is_already_managed = host_column_idx.is_some_and(|column_idx| {
            self.active
                .get(output_name)
                .and_then(|active| active.dock.as_ref())
                .is_some_and(|placement| dock_placement_contains_column(placement, column_idx))
        });

        if host_is_already_managed {
            if let Some(active) = self.active.get_mut(output_name) {
                active.restore_window_id = Some(event_window_id);
            }
            if let Some(restore) = self.dock_maximize_restore.get_mut(output_name) {
                restore.host_window_id = Some(event_window_id);
            }
        } else {
            self.reflow_dock_content_for_host(output_name, workspace_id, event_window_id)
                .await?;
        }
        Ok(())
    }

    async fn change_dock_width(&mut self, panel: &str, width: f64) -> Result<String> {
        self.ensure_ready()?;
        if !(DOCKED_WIDTH..=MAX_DOCKED_WIDTH).contains(&width) {
            bail!("dock width must be between 0.30 and 0.50");
        }
        let normal_width = self
            .config
            .panels
            .get(panel)
            .with_context(|| format!("unknown panel: {panel}"))?
            .width;
        let effective_width = {
            let runtime = self
                .runtime_by_panel
                .entry(panel.into())
                .or_insert_with(|| PanelRuntimeState::new(normal_width));
            if !runtime.docked {
                bail!("{panel} is not docked");
            }
            runtime.dock_width = width;
            runtime.effective_dock_width()
        };

        if let Some((output_name, active)) = self
            .active
            .iter()
            .find(|(_, active)| active.name == panel)
            .map(|(output, active)| (output.clone(), active.clone()))
        {
            let mut placement = active
                .dock
                .clone()
                .context("the dock layout is not ready")?;
            let mut maximize_restore = self.dock_maximize_restore.get(&output_name).cloned();
            let mut niri = NiriClient::connect().await?;
            let output_width = Self::output_logical_width(&mut niri, &output_name).await?;
            placement.panel_width = effective_width;
            placement.content_width =
                dock_content_width(output_width, effective_width, active.margin);
            if let Some(restore) = maximize_restore.as_mut() {
                restore.placement.panel_width = placement.panel_width;
                restore.placement.content_width = placement.content_width;
            }
            let restore_window_id = self
                .workspaces
                .get(&active.workspace_id)
                .is_some_and(|workspace| workspace.is_focused)
                .then_some(active.restore_window_id)
                .flatten();
            for action in dock_width_actions(
                active.window_id,
                active.margin,
                &placement,
                restore_window_id,
            ) {
                niri.action(action).await?;
            }
            if let Some(current) = self.active.get_mut(&output_name) {
                current.dock = Some(placement.clone());
            }
            if let Some(restore) = maximize_restore {
                self.dock_maximize_restore
                    .insert(output_name.clone(), restore);
            }
            self.settle_active_dock_width(&mut niri, active.window_id)
                .await?;
        }

        tracing::info!(panel, width, effective_width, "dock width changed");
        Ok(format!(
            "panel {panel} dock width set to {:.0}%",
            effective_width * 100.0
        ))
    }

    async fn maximize_column_natively(niri: &mut NiriClient) -> Result<String> {
        niri.action(Action::MaximizeColumn {}).await?;
        Ok("focused column maximize toggled".into())
    }

    async fn anchor_dock_viewport(
        &mut self,
        niri: &mut NiriClient,
        output_name: &str,
        placement: &DockPlacement,
        restore_window_id: Option<u64>,
    ) -> Result<()> {
        let Some(anchor_window_id) = dock_viewport_anchor_id(placement) else {
            return Ok(());
        };

        let reflow = DockViewportReflow {
            anchor_window_id,
            restore_window_id,
            started_at: Instant::now(),
        };
        self.dock_viewport_reflow
            .insert(output_name.to_owned(), reflow);
        niri.action(Action::FocusWindow {
            id: anchor_window_id,
        })
        .await?;
        niri.action(Action::SetWindowWidth {
            id: Some(anchor_window_id),
            change: SizeChange::SetProportion(100.0),
        })
        .await?;

        // Making the first managed column fill the niri work area forces the
        // scrolling viewport to its left edge. Shrinking the complete group
        // afterwards keeps that edge fixed and leaves the docked panel's side
        // of the output unused by tiled windows.
        sleep(DOCK_SETTLE_DELAY).await;
        self.refresh_windows(niri).await?;
        let focused_window_id = self
            .windows
            .values()
            .find(|window| window.is_focused)
            .map(|window| window.id);
        for action in resize_dock_content_actions(placement) {
            niri.action(action).await?;
        }
        if let Some(action) =
            dock_viewport_restore_action(anchor_window_id, restore_window_id, focused_window_id)
        {
            niri.action(action).await?;
        }
        self.dock_viewport_reflow.insert(
            output_name.to_owned(),
            DockViewportReflow {
                started_at: Instant::now(),
                ..reflow
            },
        );
        Ok(())
    }

    fn is_internal_dock_viewport_focus(&self, output_name: &str, window_id: u64) -> bool {
        self.dock_viewport_reflow
            .get(output_name)
            .is_some_and(|reflow| {
                reflow.started_at.elapsed() < DOCK_VIEWPORT_REFLOW_GRACE
                    && (window_id == reflow.anchor_window_id
                        || Some(window_id) == reflow.restore_window_id)
            })
    }

    async fn maximize_column(&mut self) -> Result<String> {
        self.ensure_ready()?;
        let mut niri = NiriClient::connect().await?;
        self.refresh_windows(&mut niri).await?;

        let Some(focused) = self
            .windows
            .values()
            .find(|window| window.is_focused)
            .cloned()
        else {
            return Self::maximize_column_natively(&mut niri).await;
        };
        let Some(workspace_id) = focused.workspace_id else {
            return Self::maximize_column_natively(&mut niri).await;
        };
        let Some(output_name) = self
            .workspaces
            .get(&workspace_id)
            .and_then(|workspace| workspace.output.clone())
        else {
            return Self::maximize_column_natively(&mut niri).await;
        };
        let Some(active) = self.active.get(&output_name).cloned() else {
            return Self::maximize_column_natively(&mut niri).await;
        };
        if !self
            .runtime_by_panel
            .get(&active.name)
            .is_some_and(|runtime| runtime.docked)
            || !self.is_regular_tiled_window_on(focused.id, workspace_id)
        {
            return Self::maximize_column_natively(&mut niri).await;
        }

        if let Some(restore) = self.dock_maximize_restore.remove(&output_name) {
            for action in resize_dock_content_actions(&restore.placement) {
                niri.action(action).await?;
            }
            niri.action(Action::SetWindowWidth {
                id: Some(restore.window_id),
                change: SizeChange::SetFixed(restore.previous_width),
            })
            .await?;
            if let Some(current) = self.active.get_mut(&output_name) {
                current.dock = Some(restore.placement);
                current.restore_window_id = restore.host_window_id;
            }
            tracing::info!(
                output = output_name,
                window_id = focused.id,
                "dock-aware column maximize restored"
            );
            return Ok("focused column restored within the dock layout".into());
        }

        let dock = active.dock.context("the dock layout is not ready")?;
        let (column_idx, _) = focused
            .layout
            .pos_in_scrolling_layout
            .context("the focused window is not in a tiled column")?;
        let maximized = maximized_dock_placement(
            &dock,
            focused.id,
            column_idx,
            focused.layout.tile_size.0.round() as i32,
        );
        for action in resize_dock_content_actions(&maximized) {
            niri.action(action).await?;
        }
        self.dock_maximize_restore.insert(
            output_name.clone(),
            DockMaximizeRestore {
                placement: dock,
                host_window_id: active.restore_window_id,
                window_id: focused.id,
                column_idx,
                previous_width: focused.layout.tile_size.0.round() as i32,
            },
        );
        if let Some(current) = self.active.get_mut(&output_name) {
            current.dock = Some(maximized);
            current.restore_window_id = Some(focused.id);
        }
        tracing::info!(
            output = output_name,
            window_id = focused.id,
            "column maximized within the dock content width"
        );
        Ok("focused column maximized beside the dock".into())
    }

    async fn undock_active_panel(&mut self, output_name: &str) -> Result<()> {
        let active = self
            .active
            .get(output_name)
            .cloned()
            .with_context(|| format!("no panel is associated with {output_name}"))?;
        let expanded = self
            .runtime_by_panel
            .get(&active.name)
            .is_some_and(|runtime| runtime.expanded);
        let mut panel = active.panel_config.clone();
        if expanded {
            panel.width = EXPANDED_WIDTH;
        }

        let mut niri = NiriClient::connect().await?;
        self.refresh_windows(&mut niri).await?;
        let mut actions = Vec::new();
        let dock_to_restore = self
            .dock_maximize_restore
            .get(output_name)
            .map(|restore| &restore.placement)
            .or(active.dock.as_ref());
        if let Some(dock) = dock_to_restore {
            actions.extend(restore_dock_actions(dock));
        }
        if let Some(action) = self
            .dock_maximize_restore
            .get(output_name)
            .and_then(detached_maximized_window_restore_action)
        {
            actions.push(action);
        }
        actions.extend(show_actions(
            &panel,
            active.window_id,
            active.workspace_id,
            self.workspace_tiled_height(active.workspace_id),
        ));

        for action in actions {
            niri.action(action).await?;
        }
        if let Some(active) = self.active.get_mut(output_name) {
            active.dock = None;
            active.phase = VisibilityPhase::Opening;
            active.side = panel.side;
        }
        self.dock_maximize_restore.remove(output_name);
        self.dock_viewport_reflow.remove(output_name);
        Ok(())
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
        if self
            .runtime_by_panel
            .get(&panel)
            .is_some_and(|runtime| runtime.docked)
        {
            bail!("{panel} is docked; undock it before changing its floating width");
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
        self.dock_maximize_restore.remove(output_name);
        self.dock_viewport_reflow.remove(output_name);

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

        if let Some(active) = &active {
            self.restore_dock_host(active).await?;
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
            self.dock_maximize_restore.remove(&output);
        }
        self.pending.remove(panel);
        self.parking_in_flight.remove(&window.id);
        self.panel_window_ids.remove(panel);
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

        self.restore_dock_host(active).await?;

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

    async fn restore_dock_host(&self, active: &ActivePanel) -> Result<()> {
        let maximize_restore = self.dock_maximize_restore.get(&active.output_name);
        let Some(dock) = maximize_restore
            .map(|restore| &restore.placement)
            .or(active.dock.as_ref())
        else {
            return Ok(());
        };
        let mut niri = NiriClient::connect().await?;
        for action in restore_dock_actions(dock) {
            niri.action(action).await?;
        }
        if let Some(action) = maximize_restore.and_then(detached_maximized_window_restore_action) {
            niri.action(action).await?;
        }
        Ok(())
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
        self.panel_window_ids
            .retain(|name, _| self.config.panels.contains_key(name));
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
                let docked = runtime.is_some_and(|runtime| runtime.docked);
                let dock_width = runtime.map_or(DOCKED_WIDTH, |runtime| runtime.dock_width);
                let dock_min_width = runtime.map_or(DOCKED_WIDTH, |runtime| runtime.dock_min_width);
                let current_width = active
                    .and_then(|active| active.dock.as_ref())
                    .map(|dock| dock.panel_width)
                    .or_else(|| runtime.map(PanelRuntimeState::current_width))
                    .unwrap_or(normal_width);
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
                    "docked": docked,
                    "expanded": expanded,
                    "normal_width": normal_width,
                    "dock_width": dock_width,
                    "dock_min_width": dock_min_width,
                    "current_width": current_width,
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

    async fn refresh_windows(&mut self, niri: &mut NiriClient) -> Result<()> {
        let Response::Windows(windows) = niri.request(Request::Windows).await? else {
            bail!("niri returned an unexpected response while reading windows");
        };
        self.windows = windows
            .into_iter()
            .map(|window| (window.id, window))
            .collect();
        Ok(())
    }

    async fn live_workspace_active_window_id(workspace_id: u64) -> Result<Option<u64>> {
        let mut niri = NiriClient::connect().await?;
        let Response::Workspaces(workspaces) = niri.request(Request::Workspaces).await? else {
            bail!("niri returned an unexpected response while reading workspaces");
        };
        workspaces
            .into_iter()
            .find(|workspace| workspace.id == workspace_id)
            .map(|workspace| workspace.active_window_id)
            .with_context(|| format!("niri no longer reports workspace {workspace_id}"))
    }

    async fn dms_owns_null_focus(output_name: &str) -> Result<bool> {
        let mut niri = NiriClient::connect().await?;
        let Response::Layers(layers) = niri.request(Request::Layers).await? else {
            bail!("niri returned an unexpected response while reading layer surfaces");
        };
        Ok(dms_has_interactive_layer_on_output(&layers, output_name))
    }

    async fn output_logical_width(niri: &mut NiriClient, output_name: &str) -> Result<f64> {
        let Response::Outputs(outputs) = niri.request(Request::Outputs).await? else {
            bail!("niri returned an unexpected response while reading outputs");
        };
        outputs
            .get(output_name)
            .and_then(|output| output.logical)
            .map(|logical| f64::from(logical.width))
            .with_context(|| format!("niri did not report logical geometry for {output_name}"))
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
        if let Some(window) = self
            .panel_window_ids
            .get(panel)
            .and_then(|window_id| self.windows.get(window_id))
            .filter(|window| self.config.panel_matches(panel, window.app_id.as_deref()))
        {
            return Some(window);
        }

        self.windows
            .values()
            .filter(|window| self.config.panel_matches(panel, window.app_id.as_deref()))
            .max_by_key(|window| {
                let timestamp = window.focus_timestamp;
                (
                    !window.is_floating,
                    window.layout.tile_size.1.round() as i64,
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
                    && !self.is_managed_panel_window(window)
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

    fn is_managed_panel_window(&self, window: &Window) -> bool {
        self.managed_panel_name_for_window(window).is_some()
    }

    fn panel_name_for_window(&self, window: &Window) -> Option<&str> {
        self.config.panels.keys().find_map(|name| {
            self.config
                .panel_matches(name, window.app_id.as_deref())
                .then_some(name.as_str())
        })
    }

    fn managed_panel_name_for_window(&self, window: &Window) -> Option<&str> {
        let name = self.panel_name_for_window(window)?;
        (self.panel_window_id(name) == Some(window.id)).then_some(name)
    }

    fn panel_window_id(&self, name: &str) -> Option<u64> {
        self.panel_window_ids.get(name).copied().or_else(|| {
            self.active
                .values()
                .find(|active| active.name == name)
                .map(|active| active.window_id)
        })
    }

    fn should_present_as_auxiliary(&self, name: &str, window_id: u64) -> bool {
        self.panel_window_id(name)
            .map_or(!self.pending.contains_key(name), |panel_window_id| {
                panel_window_id != window_id
            })
    }

    fn is_regular_tiled_window_on(&self, window_id: u64, workspace_id: u64) -> bool {
        self.windows.get(&window_id).is_some_and(|window| {
            window.workspace_id == Some(workspace_id)
                && !window.is_floating
                && !self.is_managed_panel_window(window)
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
                    && !self.is_managed_panel_window(window)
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

    fn dock_placement(
        &self,
        workspace_id: u64,
        preferred_host_id: Option<u64>,
        output_width: f64,
        margin: u32,
        preferred_panel_width: f64,
        previous: Option<&DockPlacement>,
    ) -> (Option<u64>, DockPlacement) {
        let panel_width = previous.map_or(preferred_panel_width, |placement| placement.panel_width);
        let host_window_id = preferred_host_id
            .filter(|id| self.is_regular_tiled_window_on(*id, workspace_id))
            .or_else(|| self.regular_tiled_window_id(workspace_id, None));
        let previous = previous.filter(|placement| placement.workspace_id == workspace_id);

        let mut by_column = HashMap::<usize, DockColumnCandidate>::new();
        for window in self.windows.values().filter(|window| {
            window.workspace_id == Some(workspace_id)
                && !window.is_floating
                && !self.is_managed_panel_window(window)
        }) {
            let Some((column_idx, _)) = window.layout.pos_in_scrolling_layout else {
                continue;
            };
            let current_width = window.layout.tile_size.0.round() as i32;
            if current_width <= 0 {
                continue;
            }
            let original_width = previous
                .and_then(|placement| {
                    placement
                        .windows
                        .iter()
                        .find(|saved| saved.column_idx == column_idx)
                })
                .map_or(current_width, |saved| saved.original_width);
            let timestamp = window.focus_timestamp;
            let candidate = DockColumnCandidate {
                placement: DockWindowPlacement {
                    window_id: window.id,
                    column_idx,
                    original_width,
                },
                is_preferred: Some(window.id) == host_window_id,
                focus_secs: timestamp.map_or(0, |value| value.secs),
                focus_nanos: timestamp.map_or(0, |value| value.nanos),
            };
            let rank = |candidate: &DockColumnCandidate| {
                (
                    candidate.is_preferred,
                    candidate.focus_secs,
                    candidate.focus_nanos,
                )
            };
            match by_column.entry(column_idx) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(candidate);
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if rank(&candidate) > rank(entry.get()) {
                        entry.insert(candidate);
                    }
                }
            }
        }

        let mut candidates = by_column.into_values().collect::<Vec<_>>();
        candidates.sort_by_key(|candidate| candidate.placement.column_idx);
        let Some(host_idx) = candidates
            .iter()
            .position(|candidate| candidate.is_preferred)
        else {
            return (
                host_window_id,
                DockPlacement {
                    workspace_id,
                    panel_width,
                    content_width: dock_content_width(output_width, panel_width, margin),
                    windows: Vec::new(),
                },
            );
        };

        if let Some(previous) = previous
            && previous
                .windows
                .iter()
                .any(|window| window.column_idx == candidates[host_idx].placement.column_idx)
            && previous.windows.iter().all(|saved| {
                candidates
                    .iter()
                    .any(|candidate| candidate.placement.column_idx == saved.column_idx)
            })
        {
            let windows = previous
                .windows
                .iter()
                .filter_map(|saved| {
                    candidates
                        .iter()
                        .find(|candidate| candidate.placement.column_idx == saved.column_idx)
                        .map(|candidate| DockWindowPlacement {
                            window_id: candidate.placement.window_id,
                            ..*saved
                        })
                })
                .collect();
            return (
                host_window_id,
                DockPlacement {
                    workspace_id,
                    panel_width,
                    content_width: dock_content_width(output_width, panel_width, margin),
                    windows,
                },
            );
        }

        let mut left = host_idx;
        let mut right = host_idx;
        let mut total_width = f64::from(candidates[host_idx].placement.original_width);
        loop {
            let mut neighbors = Vec::with_capacity(2);
            if left > 0
                && candidates[left - 1].placement.column_idx + 1
                    == candidates[left].placement.column_idx
            {
                neighbors.push((true, left - 1));
            }
            if right + 1 < candidates.len()
                && candidates[right].placement.column_idx + 1
                    == candidates[right + 1].placement.column_idx
            {
                neighbors.push((false, right + 1));
            }
            neighbors.sort_by_key(|(_, idx)| {
                (candidates[*idx].focus_secs, candidates[*idx].focus_nanos)
            });
            let Some((is_left, idx)) = neighbors.into_iter().rev().find(|(_, idx)| {
                total_width + f64::from(candidates[*idx].placement.original_width)
                    <= output_width + 1.0
            }) else {
                break;
            };
            total_width += f64::from(candidates[idx].placement.original_width);
            if is_left {
                left = idx;
            } else {
                right = idx;
            }
        }

        (
            host_window_id,
            DockPlacement {
                workspace_id,
                panel_width,
                content_width: dock_content_width(output_width, panel_width, margin),
                windows: candidates[left..=right]
                    .iter()
                    .map(|candidate| candidate.placement)
                    .collect(),
            },
        )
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
        self.is_managed_panel_window(first)
            && windows.all(|window| self.is_managed_panel_window(window))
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
                let name = self.managed_panel_name_for_window(window)?;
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

    async fn present_auxiliary_panel_window(&self, name: &str, window_id: u64) -> Result<()> {
        let mut niri = NiriClient::connect().await?;
        for action in auxiliary_window_actions(window_id) {
            niri.action(action).await?;
        }
        sleep(AUXILIARY_SETTLE_DELAY).await;
        niri.action(Action::CenterWindow {
            id: Some(window_id),
        })
        .await?;
        tracing::info!(
            panel = name,
            window_id,
            "auxiliary application window opened floating and centered"
        );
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
            || !self.is_managed_panel_window(window)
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
            .is_some_and(|runtime| runtime.fixed || runtime.docked)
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

    fn mark_placed_panels_visible(&mut self) {
        for active in self.active.values_mut() {
            if active.phase == VisibilityPhase::Opening
                && self
                    .windows
                    .get(&active.window_id)
                    .is_some_and(|window| window.workspace_id == Some(active.workspace_id))
            {
                active.phase = VisibilityPhase::Visible;
            }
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
        let focus_belongs_to_panel =
            focused_id
                .and_then(|id| self.windows.get(&id))
                .is_some_and(|window| {
                    self.config
                        .panel_matches(&active.name, window.app_id.as_deref())
                });
        (active.phase == VisibilityPhase::Visible
            && focused_id != Some(active.window_id)
            && !focus_belongs_to_panel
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

    async fn correct_active_panel_position(
        &mut self,
        changed_window: Option<u64>,
        dock_width_settled: bool,
    ) -> Result<()> {
        let Some((active_output, active)) = self
            .active
            .iter()
            .find(|(_, active)| Some(active.window_id) == changed_window)
            .map(|(output, active)| (output.clone(), active.clone()))
        else {
            return Ok(());
        };
        if active.side != Side::Right {
            return Ok(());
        }
        let Some(window) = self.windows.get(&active.window_id).cloned() else {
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
        let mut actions = Vec::new();
        if (current_x - target_x).abs() > 1.0 {
            actions.push(Action::MoveFloatingWindow {
                id: Some(active.window_id),
                x: PositionChange::SetFixed(target_x),
                y: PositionChange::AdjustFixed(0.0),
            });
        }

        let mut updated_dock = active.dock.clone();
        let mut dock_changed = false;
        if dock_width_settled && let Some(dock) = updated_dock.as_mut() {
            let requested_width = dock.panel_width;
            let panel_width = actual_dock_width(output_width, window.layout.tile_size.0);
            let content_width = dock_content_width(output_width, panel_width, active.margin);
            if dock_width_is_constrained(output_width, requested_width, panel_width)
                && let Some(runtime) = self.runtime_by_panel.get_mut(&active.name)
            {
                runtime.dock_min_width = runtime.dock_min_width.max(panel_width);
            }
            if (dock.content_width - content_width).abs() * output_width > 1.0 {
                dock_changed = true;
                dock.panel_width = panel_width;
                dock.content_width = content_width;
                actions.extend(resize_dock_content_actions(dock));
            }
        }

        if dock_changed
            && let Some(updated_dock) = updated_dock.as_ref()
            && let Some(restore) = self.dock_maximize_restore.get_mut(&active_output)
        {
            restore.placement.panel_width = updated_dock.panel_width;
            restore.placement.content_width = updated_dock.content_width;
        }

        if actions.is_empty() {
            if dock_changed
                && let Some(updated_dock) = updated_dock
                && let Some(current) = self.active.get_mut(&active_output)
            {
                current.dock = Some(updated_dock);
            }
            return Ok(());
        }
        for action in actions {
            niri.action(action).await?;
        }
        if dock_changed
            && let Some(updated_dock) = updated_dock
            && let Some(current) = self.active.get_mut(&active_output)
        {
            current.dock = Some(updated_dock);
        }
        tracing::debug!(
            panel = active.name,
            current_x,
            target_x,
            actual_width = window.layout.tile_size.0,
            "synchronized floating panel with its actual width"
        );
        Ok(())
    }

    async fn settle_active_dock_width(
        &mut self,
        niri: &mut NiriClient,
        window_id: u64,
    ) -> Result<()> {
        sleep(DOCK_SETTLE_DELAY).await;
        self.refresh_windows(niri).await?;
        self.correct_active_panel_position(Some(window_id), true)
            .await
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
        self.dock_viewport_reflow
            .retain(|_, reflow| reflow.started_at.elapsed() < DOCK_VIEWPORT_REFLOW_GRACE);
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
        let workspace_active_window_change = match &event {
            Event::WorkspaceActiveWindowChanged {
                workspace_id,
                active_window_id,
            } => Some((*workspace_id, *active_window_id)),
            _ => None,
        };
        let closed_window = match &event {
            Event::WindowClosed { id } => Some(*id),
            _ => None,
        };
        let closed_panel = closed_window.and_then(|id| {
            self.windows
                .get(&id)
                .and_then(|window| self.managed_panel_name_for_window(window))
                .map(str::to_owned)
        });
        let opened_panel_window = match &event {
            Event::WindowOpenedOrChanged { window } if !self.windows.contains_key(&window.id) => {
                self.panel_name_for_window(window)
                    .map(|name| (name.to_owned(), window.id))
            }
            _ => None,
        };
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
        let known_windows = &self.windows;
        self.panel_window_ids
            .retain(|_, window_id| known_windows.contains_key(window_id));
        self.mark_placed_panels_visible();

        if let Some((name, window_id)) = opened_panel_window
            && self.should_present_as_auxiliary(&name, window_id)
            && let Err(error) = self.present_auxiliary_panel_window(&name, window_id).await
        {
            tracing::warn!(
                panel = name,
                window_id,
                %error,
                "failed to present an auxiliary application window"
            );
        }

        let focused_panel_id = self
            .windows
            .values()
            .find(|window| window.is_focused)
            .map(|window| window.id);
        self.mark_focused_panel_visible(focused_panel_id);

        if let Some(panel) = closed_panel {
            self.panel_window_ids.remove(&panel);
            self.runtime_by_panel.remove(&panel);
        }

        for output in self.active_outputs_to_clear(closed_window) {
            if let Some(active) = self.active.remove(&output) {
                if let Err(error) = self.restore_dock_host(&active).await {
                    tracing::warn!(
                        panel = active.name,
                        %error,
                        "failed to restore dock host after panel disappeared"
                    );
                }
                self.dock_maximize_restore.remove(&output);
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
            if let Err(error) = self
                .correct_active_panel_position(Some(window_id), false)
                .await
            {
                tracing::warn!(%error, "failed to correct floating panel position");
            }
        }

        if let Some(focused_id) = focus_change {
            self.mark_focused_panel_visible(focused_id);
            if let Err(error) = self.deflect_hidden_panel_focus(focused_id).await {
                tracing::warn!(%error, "failed to deflect focus from a parked panel");
            }
            if let Some(output_name) = self.output_to_close_after_focus_change(focused_id) {
                let dms_owns_focus = if focused_id.is_none() {
                    match Self::dms_owns_null_focus(&output_name).await {
                        Ok(owns_focus) => owns_focus,
                        Err(error) => {
                            tracing::warn!(%error, "failed to inspect layer-shell focus");
                            false
                        }
                    }
                } else {
                    false
                };
                if dms_owns_focus {
                    tracing::debug!(
                        output = output_name,
                        "kept panel open while an interactive DMS layer has focus"
                    );
                } else if let Err(error) =
                    self.hide_output(&output_name, HideTrigger::FocusLost).await
                {
                    tracing::warn!(%error, "failed to close panel after focus loss");
                }
            }
        }

        if let Some(workspace_id) = workspace_change {
            let docked_output = self
                .workspaces
                .get(&workspace_id)
                .and_then(|workspace| workspace.output.clone())
                .filter(|output| {
                    self.active.get(output).is_some_and(|active| {
                        self.runtime_by_panel
                            .get(&active.name)
                            .is_some_and(|runtime| runtime.docked)
                    })
                });
            if let Some(output_name) = docked_output {
                let target_workspace = self.workspaces.get(&workspace_id);
                let preferred_host_id =
                    target_workspace.and_then(|workspace| workspace.active_window_id);
                let align_viewport = target_workspace.is_some_and(|workspace| workspace.is_focused);
                if let Err(error) = self
                    .dock_active_panel(
                        &output_name,
                        workspace_id,
                        preferred_host_id,
                        align_viewport,
                    )
                    .await
                {
                    tracing::warn!(%error, "failed to move docked panel to active workspace");
                }
            } else if let Some(output_name) =
                self.output_to_close_after_workspace_change(workspace_id)
                && let Err(error) = self.hide_output(&output_name, HideTrigger::FocusLost).await
            {
                tracing::warn!(%error, "failed to close panel after workspace focus loss");
            }
        }

        if let Some((workspace_id, active_window_id)) = workspace_active_window_change
            && let Some(host_window_id) =
                active_window_id.filter(|id| self.is_regular_tiled_window_on(*id, workspace_id))
            && let Some(output_name) = self
                .workspaces
                .get(&workspace_id)
                .filter(|workspace| workspace.is_active)
                .and_then(|workspace| workspace.output.clone())
            && !self.is_internal_dock_viewport_focus(&output_name, host_window_id)
            && self.active.get(&output_name).is_some_and(|active| {
                active.workspace_id == workspace_id
                    && active.restore_window_id != Some(host_window_id)
                    && self
                        .runtime_by_panel
                        .get(&active.name)
                        .is_some_and(|runtime| runtime.docked)
            })
            && let Err(error) = self
                .sync_docked_host_focus(&output_name, workspace_id, host_window_id)
                .await
        {
            tracing::warn!(%error, "failed to pair docked panel with active window");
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
    use niri_ipc::{Layer, WindowLayout};

    use super::*;
    use crate::config::EXAMPLE_CONFIG;

    fn test_state() -> State {
        let config: Config = toml::from_str(EXAMPLE_CONFIG).unwrap();
        State::new(config, PathBuf::new())
    }

    fn panel_config(name: &str) -> PanelConfig {
        let config: Config = toml::from_str(EXAMPLE_CONFIG).unwrap();
        config.panels[name].clone()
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
    fn docking_builds_a_floating_thirty_percent_panel_and_seventy_percent_content() {
        let placement = DockPlacement {
            workspace_id: 7,
            panel_width: DOCKED_WIDTH,
            content_width: 0.70,
            windows: vec![DockWindowPlacement {
                window_id: 11,
                column_idx: 1,
                original_width: 1912,
            }],
        };
        let actions = dock_actions(
            42,
            DockActionContext {
                source_workspace_id: Some(7),
                target_workspace_id: 7,
                workspace_height: Some(1032),
                margin: 4,
                focus_window_id: Some(11),
            },
            &placement,
        );

        assert!(matches!(
            actions.as_slice(),
            [
                Action::MoveWindowToFloating { id: Some(42) },
                Action::SetWindowWidth {
                    id: Some(42),
                    change: SizeChange::SetProportion(30.0),
                },
                Action::SetWindowHeight {
                    id: Some(42),
                    change: SizeChange::SetFixed(1032),
                },
                Action::MoveFloatingWindow {
                    id: Some(42),
                    x: PositionChange::SetProportion(70.0),
                    y: PositionChange::SetFixed(4.0),
                },
                Action::MoveFloatingWindow {
                    id: Some(42),
                    x: PositionChange::AdjustFixed(-4.0),
                    y: PositionChange::AdjustFixed(0.0),
                },
                Action::FocusWindow { id: 11 },
                Action::SetWindowWidth {
                    id: Some(11),
                    change: SizeChange::SetProportion(70.0),
                },
            ]
        ));
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, Action::MoveWindowToTiling { .. }))
        );
    }

    #[test]
    fn dock_follows_a_workspace_without_stealing_focus() {
        let placement = DockPlacement {
            workspace_id: 8,
            panel_width: DOCKED_WIDTH,
            content_width: 0.70,
            windows: vec![DockWindowPlacement {
                window_id: 21,
                column_idx: 1,
                original_width: 1600,
            }],
        };
        let actions = dock_actions(
            42,
            DockActionContext {
                source_workspace_id: Some(7),
                target_workspace_id: 8,
                workspace_height: None,
                margin: 0,
                focus_window_id: None,
            },
            &placement,
        );

        assert!(matches!(
            actions[0],
            Action::MoveWindowToWorkspace {
                window_id: Some(42),
                reference: WorkspaceReferenceArg::Id(8),
                focus: false,
            }
        ));
        assert!(matches!(
            actions[1],
            Action::MoveWindowToFloating { id: Some(42) }
        ));
        assert!(!actions.iter().any(|action| matches!(
            action,
            Action::FocusWindow { .. }
                | Action::FocusTiling {}
                | Action::MoveWindowToTiling { .. }
                | Action::CenterVisibleColumns {}
        )));
    }

    #[test]
    fn an_existing_dock_keeps_its_geometry_while_following_a_workspace() {
        let placement = DockPlacement {
            workspace_id: 8,
            panel_width: DOCKED_WIDTH,
            content_width: 0.70,
            windows: vec![DockWindowPlacement {
                window_id: 21,
                column_idx: 1,
                original_width: 1600,
            }],
        };
        let actions = dock_workspace_follow_actions(42, Some(7), 8, &placement, None);

        assert!(matches!(
            actions.as_slice(),
            [
                Action::MoveWindowToWorkspace {
                    window_id: Some(42),
                    reference: WorkspaceReferenceArg::Id(8),
                    focus: false,
                },
                Action::SetWindowWidth {
                    id: Some(21),
                    change: SizeChange::SetProportion(70.0),
                },
            ]
        ));
        assert!(!actions.iter().any(|action| matches!(
            action,
            Action::MoveWindowToFloating { .. }
                | Action::SetWindowHeight { .. }
                | Action::MoveFloatingWindow { .. }
        )));
    }

    #[test]
    fn dock_preserves_the_ratio_of_two_side_by_side_windows() {
        let placement = DockPlacement {
            workspace_id: 7,
            panel_width: DOCKED_WIDTH,
            content_width: 0.70,
            windows: vec![
                DockWindowPlacement {
                    window_id: 11,
                    column_idx: 1,
                    original_width: 800,
                },
                DockWindowPlacement {
                    window_id: 21,
                    column_idx: 2,
                    original_width: 1200,
                },
            ],
        };
        let actions = resize_dock_content_actions(&placement);

        assert!(matches!(
            actions[0],
            Action::SetWindowWidth {
                id: Some(11),
                change: SizeChange::SetProportion(28.0),
            }
        ));
        assert!(matches!(
            actions[1],
            Action::SetWindowWidth {
                id: Some(21),
                change: SizeChange::SetProportion(42.0),
            }
        ));
    }

    #[test]
    fn dock_viewport_uses_the_leftmost_managed_column_as_its_anchor() {
        let placement = DockPlacement {
            workspace_id: 7,
            panel_width: DOCKED_WIDTH,
            content_width: 0.70,
            windows: vec![
                DockWindowPlacement {
                    window_id: 31,
                    column_idx: 3,
                    original_width: 900,
                },
                DockWindowPlacement {
                    window_id: 11,
                    column_idx: 1,
                    original_width: 1000,
                },
                DockWindowPlacement {
                    window_id: 21,
                    column_idx: 2,
                    original_width: 800,
                },
            ],
        };

        assert_eq!(dock_viewport_anchor_id(&placement), Some(11));
        assert!(dock_placement_contains_column(&placement, 2));
        assert!(!dock_placement_contains_column(&placement, 4));
    }

    #[test]
    fn dock_activation_anchors_before_resizing_without_a_full_width_pulse() {
        let placement = DockPlacement {
            workspace_id: 7,
            panel_width: DOCKED_WIDTH,
            content_width: 0.70,
            windows: vec![
                DockWindowPlacement {
                    window_id: 11,
                    column_idx: 1,
                    original_width: 800,
                },
                DockWindowPlacement {
                    window_id: 21,
                    column_idx: 2,
                    original_width: 1200,
                },
            ],
        };
        let actions = anchored_resize_dock_content_actions(&placement, Some(21));

        assert!(matches!(
            actions.as_slice(),
            [
                Action::FocusWindow { id: 11 },
                Action::SetWindowWidth {
                    id: Some(11),
                    change: SizeChange::SetProportion(28.0),
                },
                Action::SetWindowWidth {
                    id: Some(21),
                    change: SizeChange::SetProportion(42.0),
                },
                Action::FocusWindow { id: 21 },
            ]
        ));
        assert!(!actions.iter().any(|action| matches!(
            action,
            Action::SetWindowWidth {
                change: SizeChange::SetProportion(100.0),
                ..
            }
        )));
    }

    #[test]
    fn dock_viewport_does_not_restore_over_a_newer_user_focus() {
        assert!(matches!(
            dock_viewport_restore_action(11, Some(21), Some(11)),
            Some(Action::FocusWindow { id: 21 })
        ));
        assert!(dock_viewport_restore_action(11, Some(21), Some(31)).is_none());
        assert!(dock_viewport_restore_action(11, Some(11), Some(11)).is_none());
    }

    #[test]
    fn only_interactive_dms_layers_preserve_a_panel_on_null_focus() {
        let mut layer = LayerSurface {
            namespace: "dms:popout".into(),
            output: "DP-1".into(),
            layer: Layer::Overlay,
            keyboard_interactivity: LayerSurfaceKeyboardInteractivity::OnDemand,
        };

        assert!(dms_has_interactive_layer_on_output(
            std::slice::from_ref(&layer),
            "DP-1"
        ));
        assert!(!dms_has_interactive_layer_on_output(
            std::slice::from_ref(&layer),
            "HDMI-A-1"
        ));

        layer.namespace = "dms:bar".into();
        layer.keyboard_interactivity = LayerSurfaceKeyboardInteractivity::None;
        assert!(!dms_has_interactive_layer_on_output(
            std::slice::from_ref(&layer),
            "DP-1"
        ));

        layer.namespace = "other-shell:menu".into();
        layer.keyboard_interactivity = LayerSurfaceKeyboardInteractivity::Exclusive;
        assert!(!dms_has_interactive_layer_on_output(&[layer], "DP-1"));
    }

    #[test]
    fn dock_viewport_reflow_only_suppresses_its_own_focus_events() {
        let mut state = test_state();
        state.dock_viewport_reflow.insert(
            "DP-1".into(),
            DockViewportReflow {
                anchor_window_id: 11,
                restore_window_id: Some(21),
                started_at: Instant::now(),
            },
        );

        assert!(state.is_internal_dock_viewport_focus("DP-1", 11));
        assert!(state.is_internal_dock_viewport_focus("DP-1", 21));
        assert!(!state.is_internal_dock_viewport_focus("DP-1", 31));
    }

    #[test]
    fn changing_dock_width_moves_the_panel_and_resizes_two_windows() {
        let placement = DockPlacement {
            workspace_id: 7,
            panel_width: 0.42,
            content_width: 0.58,
            windows: vec![
                DockWindowPlacement {
                    window_id: 11,
                    column_idx: 1,
                    original_width: 800,
                },
                DockWindowPlacement {
                    window_id: 21,
                    column_idx: 2,
                    original_width: 1200,
                },
            ],
        };
        let actions = dock_width_actions(42, 0, &placement, None);

        assert_eq!(actions.len(), 4);
        assert!(matches!(
            actions[0],
            Action::SetWindowWidth {
                id: Some(42),
                change: SizeChange::SetProportion(value),
            } if (value - 42.0).abs() < 0.000_001
        ));
        assert!(matches!(
            actions[1],
            Action::MoveFloatingWindow {
                id: Some(42),
                x: PositionChange::SetProportion(value),
                y: PositionChange::AdjustFixed(0.0),
            } if (value - 58.0).abs() < 0.000_001
        ));
        assert!(matches!(
            actions[2],
            Action::SetWindowWidth {
                id: Some(11),
                change: SizeChange::SetProportion(value),
            } if (value - 23.2).abs() < 0.000_001
        ));
        assert!(matches!(
            actions[3],
            Action::SetWindowWidth {
                id: Some(21),
                change: SizeChange::SetProportion(value),
            } if (value - 34.8).abs() < 0.000_001
        ));
    }

    #[test]
    fn dock_aware_maximize_uses_all_content_and_preserves_restore_width() {
        let placement = DockPlacement {
            workspace_id: 7,
            panel_width: 0.40,
            content_width: 0.60,
            windows: vec![
                DockWindowPlacement {
                    window_id: 11,
                    column_idx: 1,
                    original_width: 800,
                },
                DockWindowPlacement {
                    window_id: 21,
                    column_idx: 2,
                    original_width: 1200,
                },
            ],
        };

        let maximized = maximized_dock_placement(&placement, 21, 2, 360);
        assert_eq!(
            maximized.windows,
            vec![DockWindowPlacement {
                window_id: 21,
                column_idx: 2,
                original_width: 1200,
            }]
        );
        assert!(matches!(
            resize_dock_content_actions(&maximized).as_slice(),
            [Action::SetWindowWidth {
                id: Some(21),
                change: SizeChange::SetProportion(value),
            }] if (*value - 60.0).abs() < 0.000_001
        ));
        assert_eq!(restore_dock_actions(&placement).len(), 2);

        let detached = DockMaximizeRestore {
            placement,
            host_window_id: Some(11),
            window_id: 31,
            column_idx: 3,
            previous_width: 954,
        };
        assert!(matches!(
            detached_maximized_window_restore_action(&detached),
            Some(Action::SetWindowWidth {
                id: Some(31),
                change: SizeChange::SetFixed(954),
            })
        ));
    }

    #[test]
    fn undocking_restores_every_resized_window() {
        let placement = DockPlacement {
            workspace_id: 7,
            panel_width: DOCKED_WIDTH,
            content_width: 0.70,
            windows: vec![
                DockWindowPlacement {
                    window_id: 11,
                    column_idx: 1,
                    original_width: 800,
                },
                DockWindowPlacement {
                    window_id: 21,
                    column_idx: 2,
                    original_width: 1200,
                },
            ],
        };
        let actions = restore_dock_actions(&placement);

        assert!(matches!(
            actions.as_slice(),
            [
                Action::SetWindowWidth {
                    id: Some(11),
                    change: SizeChange::SetFixed(800),
                },
                Action::SetWindowWidth {
                    id: Some(21),
                    change: SizeChange::SetFixed(1200),
                },
            ]
        ));
    }

    #[test]
    fn empty_dock_placement_has_no_content_resize_actions() {
        let placement = DockPlacement {
            workspace_id: 7,
            panel_width: DOCKED_WIDTH,
            content_width: 0.70,
            windows: Vec::new(),
        };
        assert!(resize_dock_content_actions(&placement).is_empty());
        assert!(restore_dock_actions(&placement).is_empty());
    }

    #[test]
    fn single_dock_window_receives_all_seventy_percent() {
        let placement = DockPlacement {
            workspace_id: 7,
            panel_width: DOCKED_WIDTH,
            content_width: 0.70,
            windows: vec![DockWindowPlacement {
                window_id: 11,
                column_idx: 1,
                original_width: 1280,
            }],
        };
        assert!(matches!(
            resize_dock_content_actions(&placement).as_slice(),
            [Action::SetWindowWidth {
                id: Some(11),
                change: SizeChange::SetProportion(70.0),
            }]
        ));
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
    fn auxiliary_windows_are_floated_centered_and_focused() {
        let actions = auxiliary_window_actions(42);
        assert!(matches!(
            actions[0],
            Action::MoveWindowToFloating { id: Some(42) }
        ));
        assert!(matches!(
            actions[1],
            Action::SetWindowWidth {
                id: Some(42),
                change: SizeChange::SetProportion(value),
            } if value == 60.0
        ));
        assert!(matches!(
            actions[2],
            Action::SetWindowHeight {
                id: Some(42),
                change: SizeChange::SetProportion(value),
            } if value == 70.0
        ));
        assert!(matches!(actions[3], Action::CenterWindow { id: Some(42) }));
        assert!(matches!(actions[4], Action::FocusWindow { id: 42 }));
    }

    #[test]
    fn registered_panel_window_wins_over_a_focused_auxiliary_window() {
        let mut state = test_state();
        let mut main = window(42, Some("obsidian"), 7);
        main.is_floating = true;
        main.layout.tile_size.1 = 1000.0;
        state.windows.insert(42, main);
        let mut settings = window(50, Some("obsidian"), 7);
        settings.is_focused = true;
        settings.is_floating = true;
        settings.layout.tile_size.1 = 700.0;
        state.windows.insert(50, settings);

        assert_eq!(
            state.find_panel_window("obsidian").map(|window| window.id),
            Some(42)
        );

        state.panel_window_ids.insert("obsidian".into(), 42);

        assert_eq!(
            state.find_panel_window("obsidian").map(|window| window.id),
            Some(42)
        );
        assert!(state.is_managed_panel_window(&state.windows[&42]));
        assert!(!state.is_managed_panel_window(&state.windows[&50]));
        assert!(state.should_present_as_auxiliary("obsidian", 50));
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
            panel_config: panel_config("obsidian"),
            dock: None,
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
    fn dock_content_reserves_the_floating_panels_right_margin() {
        let width = dock_content_width(1920.0, DOCKED_WIDTH, 4);
        assert!((width - 0.697_916_666_666_666_6).abs() < f64::EPSILON);
        assert_eq!(dock_content_width(1920.0, DOCKED_WIDTH, 0), 0.70);
    }

    #[test]
    fn dock_content_adapts_to_an_application_minimum_width() {
        let panel_width = actual_dock_width(1920.0, 680.0);
        let content_width = dock_content_width(1920.0, panel_width, 4);

        assert!((panel_width - 680.0 / 1920.0).abs() < f64::EPSILON);
        assert!((content_width - (1236.0 / 1920.0)).abs() < f64::EPSILON);
        assert_eq!(actual_dock_width(1920.0, 500.0), DOCKED_WIDTH);
    }

    #[test]
    fn dock_minimum_ignores_subpixel_rounding() {
        let rounded_forty_nine_percent = 941.0 / 1920.0;
        assert!(!dock_width_is_constrained(
            1920.0,
            0.49,
            rounded_forty_nine_percent,
        ));

        let ticktick_minimum = 921.0 / 2560.0;
        assert!(dock_width_is_constrained(
            2560.0,
            DOCKED_WIDTH,
            ticktick_minimum,
        ));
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
        state.panel_window_ids.insert("ticktick".into(), 42);
        let mut floating = window(50, Some("dialog"), 7);
        floating.is_floating = true;
        state.windows.insert(50, floating);

        assert_eq!(state.regular_tiled_window_id(7, Some(42)), Some(11));
        assert!(state.is_regular_tiled_window_on(11, 7));
        assert!(!state.is_regular_tiled_window_on(42, 7));
    }

    #[test]
    fn dock_placement_keeps_two_visible_columns_side_by_side() {
        let mut state = test_state();
        state.workspaces.insert(7, workspace(7, 1, None, true));

        let mut left = window(11, Some("browser"), 7);
        left.layout.pos_in_scrolling_layout = Some((1, 1));
        left.layout.tile_size.0 = 954.0;
        state.windows.insert(11, left);

        let mut right = window(12, Some("terminal"), 7);
        right.layout.pos_in_scrolling_layout = Some((2, 1));
        right.layout.tile_size.0 = 954.0;
        state.windows.insert(12, right);

        let (host, placement) = state.dock_placement(7, Some(12), 1920.0, 0, DOCKED_WIDTH, None);
        assert_eq!(host, Some(12));
        assert_eq!(
            placement.windows,
            vec![
                DockWindowPlacement {
                    window_id: 11,
                    column_idx: 1,
                    original_width: 954,
                },
                DockWindowPlacement {
                    window_id: 12,
                    column_idx: 2,
                    original_width: 954,
                },
            ]
        );
    }

    #[test]
    fn dock_placement_reuses_original_widths_until_workspace_restore() {
        let mut state = test_state();
        state.workspaces.insert(7, workspace(7, 1, None, true));

        let mut left = window(11, Some("browser"), 7);
        left.layout.pos_in_scrolling_layout = Some((1, 1));
        left.layout.tile_size.0 = 670.0;
        state.windows.insert(11, left);

        let mut right = window(12, Some("terminal"), 7);
        right.layout.pos_in_scrolling_layout = Some((2, 1));
        right.layout.tile_size.0 = 1000.0;
        state.windows.insert(12, right);

        let previous = DockPlacement {
            workspace_id: 7,
            panel_width: DOCKED_WIDTH,
            content_width: 0.70,
            windows: vec![
                DockWindowPlacement {
                    window_id: 11,
                    column_idx: 1,
                    original_width: 900,
                },
                DockWindowPlacement {
                    window_id: 12,
                    column_idx: 2,
                    original_width: 1010,
                },
            ],
        };
        let (_, placement) =
            state.dock_placement(7, Some(11), 1920.0, 0, DOCKED_WIDTH, Some(&previous));
        assert_eq!(placement, previous);
    }

    #[test]
    fn hidden_panel_column_does_not_join_separate_content_columns() {
        let mut state = test_state();
        state.workspaces.insert(7, workspace(7, 1, None, true));

        let mut host = window(11, Some("browser"), 7);
        host.layout.pos_in_scrolling_layout = Some((1, 1));
        host.layout.tile_size.0 = 800.0;
        state.windows.insert(11, host);

        let mut hidden_panel = window(42, Some("ticktick"), 7);
        hidden_panel.layout.pos_in_scrolling_layout = Some((2, 1));
        hidden_panel.layout.tile_size.0 = 500.0;
        state.windows.insert(42, hidden_panel);
        state.panel_window_ids.insert("ticktick".into(), 42);

        let mut separate = window(12, Some("terminal"), 7);
        separate.layout.pos_in_scrolling_layout = Some((3, 1));
        separate.layout.tile_size.0 = 800.0;
        state.windows.insert(12, separate);

        let (_, placement) = state.dock_placement(7, Some(11), 1920.0, 0, DOCKED_WIDTH, None);
        assert_eq!(placement.windows.len(), 1);
        assert_eq!(placement.windows[0].window_id, 11);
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
        state.panel_window_ids.insert("ticktick".into(), 42);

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
                panel_config: panel_config("obsidian"),
                dock: None,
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
        let mut auxiliary = window(52, Some("obsidian"), 20);
        auxiliary.is_floating = true;
        state.windows.insert(52, auxiliary);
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
                panel_config: panel_config("ticktick"),
                dock: None,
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
                panel_config: panel_config("obsidian"),
                dock: None,
            },
        );

        assert_eq!(
            state.output_to_close_after_focus_change(Some(11)),
            Some("DP-1".into())
        );
        assert_eq!(state.output_to_close_after_focus_change(Some(50)), None);
        assert_eq!(state.output_to_close_after_focus_change(Some(52)), None);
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
                panel_config: panel_config("ticktick"),
                dock: None,
            },
        );
        state.runtime_by_panel.insert(
            "ticktick".into(),
            PanelRuntimeState {
                fixed: true,
                docked: false,
                expanded: false,
                normal_width: 0.60,
                dock_width: DOCKED_WIDTH,
                dock_min_width: DOCKED_WIDTH,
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
                panel_config: panel_config("obsidian"),
                dock: None,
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
                panel_config: panel_config("ticktick"),
                dock: None,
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
                docked: false,
                expanded: false,
                normal_width: 0.60,
                dock_width: DOCKED_WIDTH,
                dock_min_width: DOCKED_WIDTH,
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
                docked: false,
                expanded: true,
                normal_width: 0.55,
                dock_width: DOCKED_WIDTH,
                dock_min_width: DOCKED_WIDTH,
            },
        );

        let runtime = &state.runtime_by_panel["obsidian"];
        assert!(runtime.fixed);
        assert!(!runtime.docked);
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
                docked: false,
                expanded: true,
                normal_width: 0.55,
                dock_width: DOCKED_WIDTH,
                dock_min_width: DOCKED_WIDTH,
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

    #[test]
    fn status_reports_the_effective_docked_width() {
        let mut state = test_state();
        state.runtime_by_panel.insert(
            "obsidian".into(),
            PanelRuntimeState {
                fixed: false,
                docked: true,
                expanded: false,
                normal_width: 0.55,
                dock_width: 0.34,
                dock_min_width: 0.36,
            },
        );
        state.active.insert(
            "DP-1".into(),
            ActivePanel {
                name: "obsidian".into(),
                output_name: "DP-1".into(),
                window_id: 5,
                workspace_id: 7,
                restore_window_id: None,
                close_animation_ms: 260,
                side: Side::Right,
                margin: 4,
                phase: VisibilityPhase::Visible,
                panel_config: panel_config("obsidian"),
                dock: Some(DockPlacement {
                    workspace_id: 7,
                    panel_width: 0.36,
                    content_width: 0.64,
                    windows: Vec::new(),
                }),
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
        assert_eq!(panel["fixed"], false);
        assert_eq!(panel["docked"], true);
        assert_eq!(panel["normal_width"], 0.55);
        assert_eq!(panel["dock_width"], 0.34);
        assert_eq!(panel["dock_min_width"], 0.36);
        assert_eq!(panel["current_width"], 0.36);
        assert!(state.panel_is_fixed("obsidian"));
    }
}
