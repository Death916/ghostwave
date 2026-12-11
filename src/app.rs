//! iced-side session state: each tab's pane grid, its panes, and their geometry.
//!
//! A tab's [`pane_grid::State`] is its layout authority — splits, ratios, cells,
//! where the focus sits and which pane is zoomed all live there, and every pane's
//! bounds are read back from it rather than derived a second time.
//!
//! Inside a tab a pane is addressed by its index into [`Tab::panes`], which is
//! never reused (a closed pane leaves a tombstone). Anything that can outlive a
//! tab — pty output, exit notices — is addressed by [`PaneId`].

use std::sync::{Arc, Mutex};

use ghostwave::config::{Config, DurablePlacement};
use ghostwave::layout::{Dir, SplitDir};
use ghostwave::term::{CellDims, ReconnectState, RemoteSpec};
use ghostwave::theme::{self, Theme};
use iced::Size;
use iced::widget::pane_grid::{self, Axis, Split};

use crate::pane::{ContentPane, Pane, PaneEntry, PaneId, SharedPane};
use crate::panes_grid;
use crate::remote;

/// Ratios a resize keeps a split within, the same limits the canvas pane layer
/// applies when it moves one.
const RATIO_MIN: f32 = 0.1;
const RATIO_MAX: f32 = 0.9;

/// Grid a pane is born with; the pane's own bounds correct it before the first
/// paint.
const SPAWN_COLS: u16 = 80;
const SPAWN_ROWS: u16 = 24;

/// Grid a remote pane is born with, as the reference opened them: an ssh pane is
/// sized by its own bounds on the first paint like any other, and the remote
/// side sees this until then.
const REMOTE_COLS: u16 = 100;
const REMOTE_ROWS: u16 = 30;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// One cell of a tab's grid: the panes sharing it.
///
/// One pane is a plain pane; several are a zellij-style stack, `active` naming
/// the member that is drawn and typed into.
#[derive(Clone, Debug)]
pub struct GridPane {
    pub panes: Vec<PaneId>,
    pub active: usize,
}

impl GridPane {
    /// A cell holding one pane.
    pub fn single(id: PaneId) -> Self {
        Self {
            panes: vec![id],
            active: 0,
        }
    }

    /// The pane this cell shows.
    pub fn active_id(&self) -> Option<PaneId> {
        self.panes.get(self.active).copied()
    }

    /// Whether `id` is one of the cell's panes.
    pub fn contains(&self, id: PaneId) -> bool {
        self.panes.contains(&id)
    }

    /// Drops the shown pane and leaves the cell on its next member; `None` when
    /// the cell holds a single pane, whose cell closes instead.
    fn pop_active(&mut self) -> Option<PaneId> {
        if self.panes.len() < 2 {
            return None;
        }
        let gone = self.panes.remove(self.active);
        self.active = self.active.min(self.panes.len() - 1);
        Some(gone)
    }
}

pub struct Tab {
    pub name: String,
    /// Index = pane index. `None` = closed (tombstone, index never reused).
    pub panes: Vec<Option<PaneEntry>>,
    /// The tab's layout: one cell per pane or stack.
    pub grid: pane_grid::State<GridPane>,
    /// Index into `panes` of the focused pane, which the grid holds.
    pub active: usize,
    /// Status-bar SYNC chip: synchronised input across the tab's panes.
    pub sync_panes: bool,
}

impl Tab {
    fn new(name: String, entry: PaneEntry) -> Self {
        Self {
            name,
            grid: pane_grid::State::new(GridPane::single(entry.id())).0,
            panes: vec![Some(entry)],
            active: 0,
            sync_panes: false,
        }
    }

    /// A tab restored from a saved session: the panes it kept and the grid their
    /// saved layout tree converts to ([`crate::grid_session`]), with the first
    /// pane focused.
    pub fn restored(name: String, panes: Vec<PaneEntry>, grid: pane_grid::State<GridPane>) -> Self {
        Self {
            name,
            grid,
            panes: panes.into_iter().map(Some).collect(),
            active: 0,
            sync_panes: false,
        }
    }

    /// Tab-bar label: the tab's name, or the active pane's OSC title when the name
    /// is unset or still the generated `"Tab N"`.
    pub fn label(&self, index: usize) -> String {
        let generated = format!("Tab {}", index + 1);
        if !self.name.is_empty() && !self.name.starts_with("Tab ") {
            return self.name.clone();
        }
        if let Some(pane) = self.pane(self.active) {
            let guard = pane.lock().unwrap();
            if !guard.cached_title.is_empty() {
                return guard.cached_title.clone();
            }
        }
        generated
    }

    /// The pane at `index`, whatever kind it is.
    pub fn entry(&self, index: usize) -> Option<&PaneEntry> {
        self.panes.get(index)?.as_ref()
    }

    /// The pane at `index`, whatever kind it is.
    pub fn entry_mut(&mut self, index: usize) -> Option<&mut PaneEntry> {
        self.panes.get_mut(index)?.as_mut()
    }

    /// The content pane at `index`; `None` for a terminal or a tombstone.
    pub fn content(&self, index: usize) -> Option<&ContentPane> {
        self.entry(index)?.content()
    }

    /// The content pane at `index`; `None` for a terminal or a tombstone.
    pub fn content_mut(&mut self, index: usize) -> Option<&mut ContentPane> {
        self.entry_mut(index)?.content_mut()
    }

    /// The terminal at `index` — the accessor every terminal-only path reads.
    /// `None` for a content pane, which has no pty and no VT.
    pub fn pane(&self, id: usize) -> Option<&SharedPane> {
        self.entry(id)?.term()
    }

    /// Every live terminal in the tab, in index order; content panes are not in
    /// it.
    pub fn term_handles(&self) -> Vec<SharedPane> {
        self.panes
            .iter()
            .flatten()
            .filter_map(PaneEntry::term)
            .cloned()
            .collect()
    }

    /// The handle of the terminal with identity `id`, wherever the grid holds it.
    pub fn shared(&self, id: PaneId) -> Option<SharedPane> {
        self.panes
            .iter()
            .flatten()
            .find(|entry| entry.id() == id)
            .and_then(PaneEntry::term)
            .cloned()
    }

    /// The index (into `panes`) of the pane with identity `id`.
    pub fn index_of(&self, id: PaneId) -> Option<usize> {
        self.panes
            .iter()
            .position(|entry| entry.as_ref().is_some_and(|entry| entry.id() == id))
    }

    /// The grid cell holding the pane at `index`.
    pub fn handle(&self, index: usize) -> Option<pane_grid::Pane> {
        let id = self.entry(index)?.id();
        self.grid
            .iter()
            .find(|(_, cell)| cell.contains(id))
            .map(|(cell, _)| *cell)
    }

    /// The grid cell holding the focused pane.
    pub fn focused(&self) -> Option<pane_grid::Pane> {
        self.handle(self.active)
    }

    /// Focuses the pane with identity `id`, when the tab still holds it.
    ///
    /// A pane inside a stack also becomes the member its cell shows.
    fn focus_id(&mut self, id: PaneId) {
        let Some(index) = self.index_of(id) else {
            return;
        };
        self.active = index;
        let Some(cell) = self.handle(index).and_then(|cell| self.grid.get_mut(cell)) else {
            return;
        };
        if let Some(pos) = cell.panes.iter().position(|pane| *pane == id) {
            cell.active = pos;
        }
    }

    /// Leaves the slot of the pane with identity `id` empty.
    ///
    /// Dropping the last handle to a pane closes its pty child and stops its
    /// bridge thread; the slot itself stays, so no later pane takes its index.
    fn tombstone(&mut self, id: PaneId) {
        if let Some(index) = self.index_of(id) {
            self.panes[index] = None;
            // The pane is gone, so its recorded spawn metadata goes too; nothing
            // else reads it once no entry points at it.
            crate::pane::forget_meta(id);
        }
    }

    /// Appends a pane and focuses it; its index is the position it takes.
    fn push_entry(&mut self, entry: PaneEntry) -> usize {
        let index = self.panes.len();
        self.panes.push(Some(entry));
        self.active = index;
        index
    }

    /// Makes a pane the tab's only cell, for a tab left without a live one.
    fn repopulate(&mut self, id: PaneId, entry: PaneEntry) -> usize {
        self.grid = pane_grid::State::new(GridPane::single(id)).0;
        self.push_entry(entry)
    }

    /// Adds a pane beside the focused one, in its own cell, and focuses it.
    ///
    /// The new cell takes the `b` side of the split, which is the side the
    /// direction names: right of a horizontal split, below a vertical one.
    fn add_split(&mut self, dir: SplitDir, id: PaneId, entry: PaneEntry) -> usize {
        let Some(target) = self.focused() else {
            return self.repopulate(id, entry);
        };
        let split = self
            .grid
            .split(panes_grid::axis(dir), target, GridPane::single(id));
        if split.is_none() {
            return self.repopulate(id, entry);
        }
        self.push_entry(entry)
    }

    /// Adds a pane to the focused cell's stack and focuses it.
    fn add_stacked(&mut self, id: PaneId, pane: PaneEntry) -> usize {
        let Some(target) = self.focused() else {
            return self.repopulate(id, pane);
        };
        let Some(cell) = self.grid.get_mut(target) else {
            return self.repopulate(id, pane);
        };
        cell.panes.push(id);
        cell.active = cell.panes.len() - 1;
        self.push_entry(pane)
    }

    /// Drops the focused pane from its cell's stack, if it is in one.
    fn pop_focused_stack(&mut self) -> Option<(PaneId, Option<PaneId>)> {
        let target = self.focused()?;
        if self.grid.get(target)?.panes.len() < 2 {
            return None;
        }
        let gone = self.grid.get_mut(target)?.pop_active()?;
        let next = self.grid.get(target).and_then(GridPane::active_id);
        Some((gone, next))
    }

    /// Closes the focused pane; the last pane of a tab is never closed.
    ///
    /// The panes of a stack share one cell, so a stack loses one member and keeps
    /// its cell. Returns whether the grid changed.
    fn close_focused(&mut self) -> bool {
        if self.panes.iter().filter(|pane| pane.is_some()).count() <= 1 {
            return false;
        }
        if let Some((gone, next)) = self.pop_focused_stack() {
            self.tombstone(gone);
            if let Some(id) = next {
                self.focus_id(id);
            }
            return true;
        }
        let Some(target) = self.focused() else {
            return false;
        };
        let Some((cell, sibling)) = self.grid.close(target) else {
            return false;
        };
        for id in cell.panes {
            self.tombstone(id);
        }
        if let Some(id) = self.grid.get(sibling).and_then(GridPane::active_id) {
            self.focus_id(id);
        }
        true
    }

    /// Takes the focused pane out of the tab: its cell collapses, or — in a
    /// stack — keeps its other members. The vacated slot is tombstoned. `None`
    /// when the tab holds no live pane.
    ///
    /// A tab whose only cell is closed here keeps that cell without a pane, the
    /// same way the layout crate's tree keeps its empty sentinel: the tab stays
    /// until something is split into it.
    fn take_focused(&mut self) -> Option<(PaneId, PaneEntry)> {
        if let Some((gone, next)) = self.pop_focused_stack() {
            if let Some(id) = next {
                self.focus_id(id);
            }
            let index = self.index_of(gone)?;
            return Some((gone, self.panes[index].take()?));
        }
        let target = self.focused()?;
        let gone = self.grid.get(target)?.active_id()?;
        let index = self.index_of(gone)?;
        let pane = self.panes[index].take()?;
        if self.grid.len() > 1 {
            if let Some((_cell, sibling)) = self.grid.close(target) {
                if let Some(id) = self.grid.get(sibling).and_then(GridPane::active_id) {
                    self.focus_id(id);
                }
            }
        }
        Some((gone, pane))
    }

    /// Advances the focused cell's stack and focuses the newly shown pane; false
    /// when the focused pane is not in a stack.
    fn cycle_stack(&mut self) -> bool {
        let Some(target) = self.focused() else {
            return false;
        };
        let Some(cell) = self.grid.get_mut(target) else {
            return false;
        };
        if cell.panes.len() < 2 {
            return false;
        }
        cell.active = (cell.active + 1) % cell.panes.len();
        let next = cell.active_id();
        if let Some(id) = next {
            self.focus_id(id);
        }
        true
    }
}

pub struct AppState {
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    pub config: Config,
    pub theme: Theme,
    pub cell: CellDims,
    pub show_frames: bool,
    pub mode: ghostwave::keymap::Mode,
    /// Wave animation energy; never falls below 0.1.
    pub wave_energy: f32,
    /// Wave animation phase, in radians.
    pub wave_phase: f32,
    /// The toast message and the instant it was shown; at most one at a time.
    pub toast: Option<(String, std::time::Instant)>,
    /// Set when pty output arrived since the last tick; each tick with activity
    /// adds energy to the wave.
    pub pty_activity: bool,
    /// Set by the quit action; `update` closes the window.
    pub quit: bool,
    pub last_tab: Option<usize>,
    pub rename_buf: String,
    #[allow(dead_code)]
    pub rename_target: String,
    /// The command palette, while it is open. Keys and clicks go here, not to a pane.
    pub palette: Option<crate::palette::PaletteState>,
    /// The scrollback search overlay, while it is open.
    pub search: Option<crate::search_overlay::SearchState>,
    /// The named session this workspace is running inside.
    pub current_session: String,
    /// The named-session picker, while it is open. Keys and clicks go here.
    pub session_picker: Option<crate::sessions_overlay::SessionsOverlay>,
    /// Floating panes and the F12 scratchpad terminal.
    pub scratchpad: crate::scratchpad::ScratchpadState,
    /// Hosts whose ghostd binary is known to be present and current, so a
    /// reconnecting pane may connect without waiting for an upload.
    pub binary_ready: std::collections::HashSet<String>,
    /// Results of the background ghostd uploads, drained by [`AppState::tick`].
    pub(crate) remote_uploads: std::sync::mpsc::Receiver<crate::remote::UploadResult>,
    remote_upload_tx: std::sync::mpsc::Sender<crate::remote::UploadResult>,
    /// Uploads still in flight; the front-end keeps ticking while any is.
    uploads_in_flight: usize,
    /// Hosts with an upload already in flight, so a second request for the same
    /// host joins the first instead of racing it on the remote filesystem.
    uploads_pending: std::collections::HashSet<String>,
    /// The ssh seam: `ssh` in a real run, a recorder in tests.
    pub ssh: std::sync::Arc<dyn crate::remote::SshRunner>,
    last_tick: std::time::Instant,
    /// When the pane titles were last polled; `None` until the first pass, and
    /// [`TITLE_REFRESH_PERIOD`] apart after that.
    last_title_refresh: Option<std::time::Instant>,
    window: Size,
    /// The window's device-pixel ratio (1.25 on a fractionally scaled display);
    /// starts at 1.0 and is replaced once the front-end learns the real factor.
    /// Painters work in logical pixels and snap device-pixel strokes with this.
    pub scale: f32,
}

/// How often the pane titles are polled: a `/proc` walk per pane is far cheaper
/// than it is useful, and a title that lags half a second reads as live.
pub const TITLE_REFRESH_PERIOD: std::time::Duration = std::time::Duration::from_millis(500);

/// How often the front-end needs to be ticked: iced redraws on state change, so a
/// tick is only needed while something is animating.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TickRate {
    /// ~60 FPS: the wave is energized or a toast is on screen.
    Fast,
    /// 8 FPS: the wave idles.
    Slow,
    /// Nothing is animating; effectively no ticks (the period is an hour).
    Off,
}

/// Reports one upload's outcome to the front-end exactly once.
///
/// The upload runs on a detached thread, so the result has to arrive even when
/// the upload itself panics: a count that never comes back would pin the
/// front-end at the slow tick forever. The send happens once, from [`Self::report`]
/// or, failing that, from `Drop`.
struct UploadReport {
    host: String,
    tx: std::sync::mpsc::Sender<crate::remote::UploadResult>,
    reported: bool,
}

impl UploadReport {
    fn new(host: String, tx: std::sync::mpsc::Sender<crate::remote::UploadResult>) -> Self {
        Self {
            host,
            tx,
            reported: false,
        }
    }

    fn host(&self) -> &str {
        &self.host
    }

    fn report(&mut self, ok: bool) {
        self.reported = true;
        let _ = self.tx.send((self.host.clone(), ok));
    }
}

impl Drop for UploadReport {
    fn drop(&mut self) {
        if !self.reported {
            self.report(false);
        }
    }
}

impl AppState {
    pub fn new(config: Config, cell: CellDims, window: Size) -> Result<Self> {
        let theme = theme::by_name(&config.theme);
        let (remote_upload_tx, remote_uploads) = crate::remote::upload_channel();
        let mut state = Self {
            tabs: Vec::new(),
            active_tab: 0,
            config,
            theme,
            cell,
            show_frames: true,
            mode: ghostwave::keymap::Mode::Normal,
            wave_energy: 0.1,
            wave_phase: 0.0,
            toast: None,
            pty_activity: false,
            quit: false,
            last_tab: None,
            rename_buf: String::new(),
            rename_target: String::new(),
            palette: None,
            search: None,
            current_session: ghostwave::session::last_session(),
            session_picker: None,
            scratchpad: crate::scratchpad::ScratchpadState::new(),
            binary_ready: Default::default(),
            remote_uploads,
            remote_upload_tx,
            uploads_in_flight: 0,
            uploads_pending: Default::default(),
            ssh: std::sync::Arc::new(crate::remote::SystemSsh),
            last_tick: std::time::Instant::now(),
            last_title_refresh: None,
            window,
            scale: 1.0,
        };
        let (_, pane) = state.spawn_pane()?;
        state.scratchpad.set_window_size(window);
        state.tabs.push(Tab::new("Tab 1".to_string(), PaneEntry::Term(pane)));
        state.relayout();

        if let Ok(count) = std::env::var("GHOST_ICED_PANES").map(|v| v.parse::<usize>().unwrap_or(1))
        {
            for i in 1..count {
                let dir = if i % 2 == 1 {
                    SplitDir::Horizontal
                } else {
                    SplitDir::Vertical
                };
                if state.split(dir).is_err() {
                    eprintln!("[ghostwave] GHOST_ICED_PANES: stopped after {i} panes");
                    break;
                }
            }
        }

        state.refresh_titles();
        state.sync_auto_theme();
        Ok(state)
    }

    /// Refreshes dynamic process and directory titles across all panes in all tabs.
    ///
    /// Terminals only: a content pane has no process and no working directory.
    /// Polling a pane's process costs a `/proc` walk per pane, so the pass runs
    /// at most once per [`TITLE_REFRESH_PERIOD`], whatever the tick rate.
    pub fn refresh_titles(&mut self) {
        if self.config.dynamic_title == crate::ui_config::DynamicTitleMode::Off {
            return;
        }
        let due = self
            .last_title_refresh
            .is_none_or(|at| at.elapsed() >= TITLE_REFRESH_PERIOD);
        if !due {
            return;
        }
        self.last_title_refresh = Some(std::time::Instant::now());
        for tab in &self.tabs {
            for entry in tab.panes.iter().flatten() {
                if let Some(pane) = entry.term() {
                    pane.lock()
                        .unwrap()
                        .update_title(self.config.dynamic_title, self.config.pane_title_format);
                }
            }
        }
    }

    /// The directory a new pane opens in: the focused pane's live working
    /// directory, or `None` when there is none, which leaves the shell in the
    /// app's own directory.
    ///
    /// The pane is read with `try_lock`, so the spawn path never waits on a lock
    /// a caller may already hold.
    pub(crate) fn spawn_cwd(&self) -> Option<String> {
        let tab = self.tabs.get(self.active_tab)?;
        let pane = tab.pane(tab.active)?;
        let dir = pane.try_lock().ok()?.term.pwd();
        let path = std::path::Path::new(&dir);
        (path.is_absolute() && path.is_dir()).then_some(dir)
    }

    /// Forks a pty pane for this front-end, themed but not yet in any tab,
    /// starting in the focused pane's directory.
    pub(crate) fn spawn_pane(&self) -> Result<(PaneId, SharedPane)> {
        let cwd = self.spawn_cwd();
        let log_cap = self.config.max_log_mb * 1024 * 1024;
        let mut pane = match self.config.shell.as_deref() {
            Some(shell) => Pane::spawn_program(
                SPAWN_COLS,
                SPAWN_ROWS,
                self.cell,
                self.config.scrollback,
                log_cap,
                Some(shell),
                &[],
                cwd.as_deref(),
                None,
            )?,
            None => Pane::spawn(
                SPAWN_COLS,
                SPAWN_ROWS,
                self.cell,
                self.config.scrollback,
                log_cap,
                cwd.as_deref(),
            )?,
        };
        pane.apply_theme(&self.theme);
        pane.term.cursor_style = self
            .config
            .cursor_style
            .as_deref()
            .and_then(ghostwave::term::TermPane::parse_cursor_style);
        let id = pane.id;
        Ok((id, Arc::new(Mutex::new(pane))))
    }

    pub fn current(&self) -> &Tab {
        &self.tabs[self.active_tab]
    }

    /// A tab holding one fresh shell, for a session with nothing saved to
    /// restore.
    pub(crate) fn fresh_tab(&self) -> Result<Tab> {
        let (_, pane) = self.spawn_pane()?;
        Ok(Tab::new("Tab 1".to_string(), PaneEntry::Term(pane)))
    }

    /// Replaces the whole workspace with `tabs`, the first one focused — what
    /// loading a session does.
    ///
    /// The outgoing tabs are dropped, which closes their ptys: this front-end
    /// does not park a session the way the macroquad build does. Floating panes
    /// and the scratchpad go with their tab, so both are reset here rather than
    /// left holding panes that no longer exist.
    pub fn replace_tabs(&mut self, tabs: Vec<Tab>) {
        self.tabs = tabs;
        self.active_tab = 0;
        self.last_tab = None;
        self.scratchpad = crate::scratchpad::ScratchpadState::new();
        self.relayout();
    }

    pub fn set_window(&mut self, size: Size) {
        self.window = size;
        self.scratchpad.set_window_size(size);
        self.relayout();
    }

    /// Records the window's device-pixel ratio. Nothing is relaid out: the layout
    /// is in logical pixels, only device-pixel stroke snapping changes, and that
    /// is recomputed on the next paint.
    pub fn set_scale(&mut self, scale: f32) {
        if scale.is_finite() && scale > 0.0 {
            self.scale = scale;
        }
    }

    /// Advances the wave animation by the real elapsed time since the last tick,
    /// clamped to 1-100 ms.
    pub fn tick(&mut self) {
        let now = std::time::Instant::now();
        let dt = now
            .saturating_duration_since(self.last_tick)
            .as_secs_f32()
            .clamp(0.001, 0.1);
        self.last_tick = now;

        if self.pty_activity {
            self.wave_energy = (self.wave_energy + 0.12).min(2.5);
            self.pty_activity = false;
        }
        self.wave_energy = (self.wave_energy * (-3.713_f32 * dt).exp()).max(0.1);

        let speed_mult = if self.wave_energy > 0.15 {
            1.0 + self.wave_energy * 1.5
        } else {
            0.35
        };
        self.wave_phase += 2.4 * dt * self.config.wave_speed * speed_mult;
        let wrap = std::f32::consts::TAU * 100.0;
        if self.wave_phase > wrap {
            self.wave_phase -= wrap;
        }

        if let Some((_, at)) = &self.toast {
            if at.elapsed().as_secs_f32() >= 2.5 {
                self.toast = None;
            }
        }

        self.drain_remote_uploads();
        remote::reconnect_pass(
            &self.config,
            &self.binary_ready,
            &mut self.tabs,
            std::time::Instant::now(),
        );
        self.tick_content(dt);
        self.refresh_titles();
        self.sync_auto_theme();
    }

    /// `Fast` while an energized wave or a live visualizer is on screen, `Slow` for
    /// an idle wave, a toast, dynamic title polling, an AI reply in flight or a
    /// remote pane with work, otherwise `Off`; a lone toast only needs `Slow`.
    pub fn tick_rate(&self) -> TickRate {
        if (self.config.visual_wave && self.wave_energy > 0.15) || self.has_visualizer() {
            TickRate::Fast
        } else if self.config.visual_wave
            || self.toast.is_some()
            || self.config.dynamic_title != crate::ui_config::DynamicTitleMode::Off
            || self.ai_pending()
            || self.remote_activity()
        {
            TickRate::Slow
        } else {
            TickRate::Off
        }
    }

    /// Shows `message`, replacing any toast already on screen.
    #[allow(dead_code)]
    pub fn toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), std::time::Instant::now()));
    }

    /// Energizes the wave; called on every key press.
    pub fn bump_wave(&mut self) {
        if self.config.visual_wave {
            self.wave_energy = (self.wave_energy + 0.25).min(2.5);
        }
    }

    /// Sizes every terminal from its recorded bounds; a no-op when unchanged.
    ///
    /// A content pane has no VT grid and is not resized. The scratchpad terminal
    /// is owned by the scratchpad state rather than by a tab, so it is sized here
    /// explicitly.
    pub fn relayout(&mut self) {
        let cell = self.cell;
        let pad = self.config.padding;
        for handle in self.current().term_handles() {
            let mut guard = handle.lock().unwrap();
            if let Some(bounds) = guard.last_bounds {
                let (cols, rows) =
                    panes_grid::bounds_to_cols_rows(bounds.width, bounds.height, cell, pad);
                guard.resize(cols, rows, cell);
            }
        }
        if let Some(handle) = self.scratchpad.pane_handle() {
            let mut guard = handle.lock().unwrap();
            if let Some(bounds) = guard.last_bounds {
                let (cols, rows) =
                    panes_grid::bounds_to_cols_rows(bounds.width, bounds.height, cell, pad);
                guard.resize(cols, rows, cell);
            }
        }
    }

    /// Applies a split drag: the split keeps the ratio the grid reports, and the
    /// panes drawn at its bounds follow.
    pub fn grid_resize(&mut self, split: Split, ratio: f32) {
        self.tabs[self.active_tab].grid.resize(split, ratio);
        self.relayout();
    }

    /// Applies a pane drag from the pane grid: a pick focuses the pane, a drop
    /// moves it where it was released, a cancel is nothing to do.
    pub fn grid_drag(&mut self, event: pane_grid::DragEvent) {
        let tab_idx = self.active_tab;
        match event {
            pane_grid::DragEvent::Picked { pane } => {
                let picked = self.tabs[tab_idx]
                    .grid
                    .get(pane)
                    .and_then(GridPane::active_id);
                if let Some(id) = picked {
                    self.tabs[tab_idx].focus_id(id);
                }
            }
            pane_grid::DragEvent::Canceled { .. } => {}
            pane_grid::DragEvent::Dropped { pane, target } => {
                self.tabs[tab_idx].grid.drop(pane, target);
                self.relayout();
            }
        }
    }

    /// The focused pane's terminal; `None` when the focused pane is a content
    /// pane. Every terminal-only action reads this.
    pub fn active_pane(&self) -> Option<SharedPane> {
        let tab = self.current();
        tab.pane(tab.active).cloned()
    }

    /// The terminal keys and terminal-only actions go to: the scratchpad while
    /// it is open and holds the keyboard, otherwise the focused layout pane.
    ///
    /// Layout commands keep reading [`Self::active_pane`] / [`Self::focused_entry`]:
    /// the scratchpad overlay never becomes the target of a split, a close or a
    /// rename.
    pub fn input_pane(&self) -> Option<SharedPane> {
        if self.scratchpad.has_keyboard_focus() {
            if let Some(handle) = self.scratchpad.pane_handle() {
                return Some(handle.clone());
            }
        }
        self.active_pane()
    }

    /// The focused pane, whatever kind it is.
    pub fn focused_entry(&self) -> Option<&PaneEntry> {
        let tab = self.current();
        tab.entry(tab.active)
    }

    /// The focused pane, whatever kind it is.
    pub fn focused_entry_mut(&mut self) -> Option<&mut PaneEntry> {
        let tab = &mut self.tabs[self.active_tab];
        tab.entry_mut(tab.active)
    }

    /// The content pane with identity `id`, wherever it currently lives.
    pub fn content_by_id(&self, id: PaneId) -> Option<&ContentPane> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.panes.iter())
            .flatten()
            .find(|entry| entry.id() == id)
            .and_then(PaneEntry::content)
    }

    /// The content pane with identity `id`, wherever it currently lives.
    pub fn content_by_id_mut(&mut self, id: PaneId) -> Option<&mut ContentPane> {
        self.tabs
            .iter_mut()
            .flat_map(|tab| tab.panes.iter_mut())
            .flatten()
            .find(|entry| entry.id() == id)
            .and_then(PaneEntry::content_mut)
    }

    /// Whether any live content pane is an AI chat with a request in flight,
    /// whose reply the tick has to drain.
    pub fn ai_pending(&self) -> bool {
        self.content_panes()
            .any(|content| content.as_ai().is_some_and(|ai| ai.busy))
    }

    /// Whether a visualizer pane is live, which animates and so needs frames.
    pub fn has_visualizer(&self) -> bool {
        self.content_panes()
            .any(|content| content.as_visualizer().is_some())
    }

    /// Every live content pane, in tab-then-index order.
    fn content_panes(&self) -> impl Iterator<Item = &ContentPane> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.panes.iter())
            .flatten()
            .filter_map(PaneEntry::content)
    }

    /// Advances the content panes that wait on something other than input: the
    /// AI pane drains its worker's reply, the visualizer its own clock.
    pub fn tick_content(&mut self, dt: f32) {
        for tab in self.tabs.iter_mut() {
            for entry in tab.panes.iter_mut().flatten() {
                let Some(content) = entry.content_mut() else {
                    continue;
                };
                match content {
                    ContentPane::Ai { pane, .. } => pane.poll(),
                    ContentPane::Visualizer { pane, .. } => pane.tick(dt),
                    ContentPane::Preview { .. } => {}
                }
            }
        }
    }

    /// Focuses the pane at tab-local index `id`, terminal or content.
    pub fn focus(&mut self, id: usize) {
        let idx = self.active_tab;
        if self.tabs[idx].entry(id).is_some() {
            self.tabs[idx].active = id;
            self.scratchpad.keyboard_focus = false;
        }
    }

    /// Focuses the pane next to the focused one in `dir`, if the grid has one.
    pub fn focus_dir(&mut self, dir: Dir) {
        let tab = &mut self.tabs[self.active_tab];
        let Some(from) = tab.focused() else { return };
        let Some(next) = tab.grid.adjacent(from, direction(dir)) else {
            return;
        };
        if let Some(id) = tab.grid.get(next).and_then(GridPane::active_id) {
            tab.focus_id(id);
            self.scratchpad.keyboard_focus = false;
        }
    }

    /// Cycles the focus to the next pane in layout order.
    pub fn focus_next(&mut self) {
        let tab = &mut self.tabs[self.active_tab];
        let order = layout_order(&tab.grid);
        let Some(from) = tab.focused() else { return };
        let at = order.iter().position(|cell| *cell == from).unwrap_or(0);
        let next = order[(at + 1) % order.len()];
        if let Some(id) = tab.grid.get(next).and_then(GridPane::active_id) {
            tab.focus_id(id);
            self.scratchpad.keyboard_focus = false;
        }
    }

    /// Focuses the `i`-th pane in layout order; `i` is a position, not a pane
    /// index.
    pub fn focus_index(&mut self, i: usize) {
        let tab = &mut self.tabs[self.active_tab];
        let order = layout_order(&tab.grid);
        let target = order
            .get(i)
            .and_then(|cell| tab.grid.get(*cell))
            .and_then(GridPane::active_id);
        if let Some(id) = target {
            tab.focus_id(id);
            self.scratchpad.keyboard_focus = false;
        }
    }

    /// Splits the focused pane and focuses the new one, which lands on the side
    /// `dir` names.
    pub fn split(&mut self, dir: SplitDir) -> Result<usize> {
        let (id, pane) = self.spawn_pane()?;
        let tab = &mut self.tabs[self.active_tab];
        let index = tab.add_split(dir, id, PaneEntry::Term(pane));
        self.scratchpad.keyboard_focus = false;
        self.apply_terminal_colors();
        self.relayout();
        Ok(index)
    }

    /// Splits the focused pane with a *stacked* pane sharing its cell and focuses
    /// the new one.
    pub fn split_stacked(&mut self) -> Result<usize> {
        let (id, pane) = self.spawn_pane()?;
        let tab = &mut self.tabs[self.active_tab];
        let index = tab.add_stacked(id, PaneEntry::Term(pane));
        self.scratchpad.keyboard_focus = false;
        self.apply_terminal_colors();
        self.relayout();
        Ok(index)
    }

    /// Adds a content pane beside the focused one, in its own cell, and focuses
    /// it.
    ///
    /// A content pane has no pty and no VT, so nothing is sized and no terminal
    /// colours are applied; the grid carries it exactly as it carries a
    /// terminal, keyed by the id the content pane took from the same counter.
    pub fn add_content(&mut self, dir: SplitDir, content: ContentPane) -> usize {
        let id = content.id();
        let tab = &mut self.tabs[self.active_tab];
        let index = tab.add_split(dir, id, PaneEntry::Content(Box::new(content)));
        self.scratchpad.keyboard_focus = false;
        index
    }

    /// Closes the focused pane; the last pane in a tab is never closed.
    ///
    /// A focused floating pane is closed here as well: it holds no grid cell, so
    /// the grid's own close path cannot reach it.
    pub fn close_active(&mut self) {
        let focused_float = self
            .focused_entry()
            .map(PaneEntry::id)
            .filter(|id| self.scratchpad.is_floating(*id));
        if let Some(id) = focused_float {
            self.close_float(id);
            return;
        }
        if self.tabs[self.active_tab].close_focused() {
            self.relayout();
        }
    }

    /// Closes a floating pane: drops its slot, forgets the float, and puts the
    /// tab's focus on the first pane left. The last pane of a tab is kept.
    fn close_float(&mut self, id: PaneId) {
        let live = self.tabs[self.active_tab].panes.iter().flatten().count();
        if live <= 1 {
            self.toast("cannot close the only pane in a tab");
            return;
        }
        self.scratchpad.forget_panes(&[id]);
        let tab = &mut self.tabs[self.active_tab];
        tab.tombstone(id);
        if let Some(next) = tab.panes.iter().position(Option::is_some) {
            tab.active = next;
        }
        self.relayout();
    }

    pub fn pane_mut(&self, tab: usize, pane: usize) -> Option<SharedPane> {
        self.tabs.get(tab)?.pane(pane).cloned()
    }

    /// Finds the pane with this identity, wherever it currently lives.
    ///
    /// Pty messages arrive tagged with a [`PaneId`] rather than a location, so a pane
    /// that has moved between tabs still receives its own output. The scratchpad
    /// is not in any tab, so it is resolved from the scratchpad state.
    pub fn pane_by_id(&self, id: PaneId) -> Option<SharedPane> {
        self.tabs
            .iter()
            .find_map(|tab| tab.shared(id))
            .or_else(|| {
                let handle = self.scratchpad.pane_handle()?;
                (self.scratchpad.pane_id() == Some(id)).then(|| handle.clone())
            })
    }

    /// Whether any tab holds a terminal pane.
    pub fn has_term_panes(&self) -> bool {
        self.tabs.iter().any(|tab| !tab.term_handles().is_empty())
    }

    /// Offers each idle terminal one bounded scrollback-compression step.
    ///
    /// One pane's lock is taken, used and released per iteration, so no two
    /// panes are locked at once and no lock is held while anything else runs.
    /// Driven by [`Message::CompressTick`](crate::Message::CompressTick) on its
    /// own ticker rather than by [`AppState::tick`]: the latter does not run at
    /// all when [`AppState::tick_rate`] is `Off`.
    pub fn compress_idle_step(&self) {
        for tab in &self.tabs {
            for handle in tab.term_handles() {
                handle.lock().unwrap().term.compress_idle_step();
            }
        }
    }

    /// Opens a fresh tab and focuses it.
    pub fn new_tab(&mut self) {
        let (_, pane) = match self.spawn_pane() {
            Ok(pane) => pane,
            Err(e) => {
                eprintln!("ghostwave: failed to spawn shell: {e}");
                return;
            }
        };
        self.last_tab = Some(self.active_tab);
        let name = format!("Tab {}", self.tabs.len() + 1);
        self.tabs.push(Tab::new(name, PaneEntry::Term(pane)));
        self.active_tab = self.tabs.len() - 1;
        self.scratchpad.keyboard_focus = false;
        self.relayout();
    }

    /// Closes the active tab; the last tab is never removed, it is reset to a single
    /// fresh pane instead. The tab's floating panes go with it.
    pub fn close_tab(&mut self) {
        if self.tabs.len() > 1 {
            let closed: Vec<PaneId> = self.tabs[self.active_tab]
                .panes
                .iter()
                .flatten()
                .map(PaneEntry::id)
                .collect();
            self.tabs.remove(self.active_tab);
            self.scratchpad.forget_panes(&closed);
            if self.active_tab >= self.tabs.len() {
                self.active_tab = self.tabs.len() - 1;
            }
            self.scratchpad.keyboard_focus = false;
            self.relayout();
            return;
        }
        let (id, pane) = match self.spawn_pane() {
            Ok(pane) => pane,
            Err(e) => {
                eprintln!("ghostwave: failed to spawn shell: {e}");
                return;
            }
        };
        let closed: Vec<PaneId> = self.tabs[self.active_tab]
            .panes
            .iter()
            .flatten()
            .map(PaneEntry::id)
            .collect();
        self.scratchpad.forget_panes(&closed);
        let tab = &mut self.tabs[self.active_tab];
        tab.panes.clear();
        tab.panes.push(Some(PaneEntry::Term(pane)));
        tab.grid = pane_grid::State::new(GridPane::single(id)).0;
        tab.active = 0;
        self.scratchpad.keyboard_focus = false;
        self.relayout();
    }

    /// Switches to tab `idx` and remembers the tab it came from.
    pub fn goto_tab(&mut self, idx: usize) {
        if idx < self.tabs.len() {
            self.last_tab = Some(self.active_tab);
            self.active_tab = idx;
            self.scratchpad.keyboard_focus = false;
            self.relayout();
        }
    }

    /// Switches back to the tab that was active before the last switch.
    pub fn toggle_last_tab(&mut self) {
        if let Some(last) = self.last_tab {
            if last < self.tabs.len() {
                self.goto_tab(last);
            }
        }
    }

    /// Swaps the active tab with its neighbour in `dir`; each tab keeps its own
    /// grid, so nothing is re-laid out.
    pub fn move_tab(&mut self, dir: Dir) {
        let n = self.tabs.len();
        let next = match dir {
            Dir::Left => (self.active_tab + n - 1) % n,
            _ => (self.active_tab + 1) % n,
        };
        self.tabs.swap(self.active_tab, next);
        self.active_tab = next;
    }

    /// Toggles the frame strokes; the pane layer's chrome is part of the bounds a
    /// pane is drawn with, so the grids follow the new geometry.
    pub fn toggle_frames(&mut self) {
        self.show_frames = !self.show_frames;
        self.relayout();
    }

    /// Flips the status bar's SYNC chip and returns its new value.
    pub fn toggle_sync(&mut self) -> bool {
        let tab = &mut self.tabs[self.active_tab];
        tab.sync_panes = !tab.sync_panes;
        tab.sync_panes
    }

    /// Maximizes the focused pane to the whole content area, or restores the grid.
    pub fn toggle_zoom(&mut self) {
        let tab = &mut self.tabs[self.active_tab];
        if tab.grid.maximized().is_some() {
            tab.grid.restore();
        } else if let Some(target) = tab.focused() {
            tab.grid.maximize(target);
        }
        self.relayout();
    }

    /// Moves the focused pane's split by `delta`, clamped, so the panes on either
    /// side of it grow and shrink.
    ///
    /// The split moved is the nearest ancestor of the focused pane on the axis
    /// `dir` names; `Dir::Left`/`Dir::Up` grow its `a` side (the left/top pane),
    /// `Dir::Right`/`Dir::Down` its `b` side.
    pub fn resize(&mut self, dir: Dir, delta: f32) {
        let tab = &mut self.tabs[self.active_tab];
        let Some(from) = tab.focused() else { return };
        let Some((split, ratio)) = split_toward(tab.grid.layout(), from, dir) else {
            return;
        };
        let ratio = if dir.grows_a() {
            ratio + delta
        } else {
            ratio - delta
        };
        tab.grid.resize(split, ratio.clamp(RATIO_MIN, RATIO_MAX));
        self.relayout();
    }

    /// Swaps the focused pane with its neighbour in `dir`; the focused pane keeps
    /// its identity and moves into the neighbour's cell.
    pub fn move_pane(&mut self, dir: Dir) {
        let tab = &mut self.tabs[self.active_tab];
        let Some(from) = tab.focused() else { return };
        let Some(to) = tab.grid.adjacent(from, direction(dir)) else {
            return;
        };
        tab.grid.swap(from, to);
        self.relayout();
    }

    /// Swaps the focused pane with the next cell in layout order, wrapping to the
    /// first.
    pub fn move_pane_next(&mut self) {
        let tab = &mut self.tabs[self.active_tab];
        let order = layout_order(&tab.grid);
        let Some(from) = tab.focused() else { return };
        let at = order.iter().position(|cell| *cell == from).unwrap_or(0);
        tab.grid.swap(from, order[(at + 1) % order.len()]);
        self.relayout();
    }

    /// Swaps the focused pane with the previous cell in layout order, wrapping to
    /// the last.
    pub fn move_pane_prev(&mut self) {
        let tab = &mut self.tabs[self.active_tab];
        let order = layout_order(&tab.grid);
        let Some(from) = tab.focused() else { return };
        let at = order.iter().position(|cell| *cell == from).unwrap_or(0);
        tab.grid.swap(from, order[(at + order.len() - 1) % order.len()]);
        self.relayout();
    }

    /// Rotates the stack the focused pane sits in and focuses the newly exposed
    /// pane; stack panes share one cell.
    pub fn cycle_stack(&mut self) {
        if self.tabs[self.active_tab].cycle_stack() {
            self.relayout();
        } else {
            self.toast("not in a stack (create with pane-mode s)");
        }
    }

    /// Moves the focused pane into a brand-new tab.
    ///
    /// The pane keeps its own `Arc` — and with it its pty, its scrollback log and
    /// its bridge receiver, tagged with the pane's own [`PaneId`] — so moving it
    /// between tabs cannot misroute its output. The vacated slot is left as a
    /// tombstone: indices inside a tab are never reused. A tab holding a single
    /// live pane is left alone, since breaking it would leave a tab with no pane.
    pub fn break_pane(&mut self) {
        let old_tab = self.active_tab;
        if self.tabs[old_tab].panes.iter().flatten().count() <= 1 {
            self.toast("cannot break the only pane");
            return;
        }
        let taken = self.tabs[old_tab].take_focused();
        let Some((_, entry)) = taken else { return };

        self.last_tab = Some(old_tab);
        let name = format!("Tab {}", self.tabs.len() + 1);
        self.tabs.push(Tab::new(name, entry));
        self.active_tab = self.tabs.len() - 1;
        self.scratchpad.keyboard_focus = false;
        self.relayout();
    }

    /// Switches the theme by name, re-pointing every live pane's terminal at the new
    /// palette and storing the choice in the config.
    pub fn apply_theme(&mut self, name: &str) {
        if theme::is_auto(name) {
            self.config.theme = theme::AUTO_THEME_NAME.to_string();
            self.theme = theme::by_name(theme::AUTO_THEME_NAME);
            self.sync_auto_theme();
            self.toast("theme: auto (terminal)");
            return;
        }
        let theme = theme::by_name(name);
        for tab in self.tabs.iter_mut() {
            for handle in tab.term_handles() {
                handle.lock().unwrap().apply_theme(&theme);
            }
        }
        if let Some(handle) = self.scratchpad.pane_handle() {
            handle.lock().unwrap().apply_theme(&theme);
        }
        self.theme = theme;
        self.config.theme = name.to_string();
        self.toast(format!("theme: {name}"));
    }

    /// Updates `self.theme` from the active primary-screen terminal's OSC 10/11/12/4
    /// colors when `config.theme == "auto"` (e.g. Stylix / pywal / wallust).
    pub fn sync_auto_theme(&mut self) {
        if !theme::is_auto(&self.config.theme) {
            return;
        }
        let handle = self
            .active_pane()
            .or_else(|| self.current().term_handles().into_iter().next());
        let Some(handle) = handle else {
            return;
        };
        let Ok(guard) = handle.try_lock() else {
            return;
        };
        if !guard.term.on_primary_screen() {
            return;
        }
        if let Some((bg, fg, cursor, palette)) = guard.terminal_colors() {
            self.theme = Theme::from_terminal_colors(bg, fg, cursor, &palette);
        }
    }

    /// Re-applies the current theme colors across all live terminals, and the
    /// configured cursor style when `cursor_style` names one this build knows.
    pub fn apply_terminal_colors(&self) {
        let cursor_style = self
            .config
            .cursor_style
            .as_deref()
            .and_then(ghostwave::term::TermPane::parse_cursor_style);
        for tab in &self.tabs {
            for handle in tab.term_handles() {
                let mut guard = handle.lock().unwrap();
                guard.apply_theme(&self.theme);
                guard.term.cursor_style = cursor_style;
            }
        }
        if let Some(handle) = self.scratchpad.pane_handle() {
            let mut guard = handle.lock().unwrap();
            guard.apply_theme(&self.theme);
            guard.term.cursor_style = cursor_style;
        }
    }

    // ---- remote/SSH panes (ghostd) ---------------------------------------

    /// Opens a plain `ssh <host>` connection in its own session (`ssh-<host>`) as
    /// a new tab.
    ///
    /// The connection is not durable — it has no ghostd binding, so it is not
    /// shown with the session manager's `ssh` marker and does not auto-reconnect.
    /// Re-running the command resumes it by re-opening the connection, which is
    /// what living in its own named session is for.
    pub fn connect_ssh(&mut self, host: &str) {
        if !remote::host_is_valid(host) {
            self.toast(format!("not an ssh destination: {host}"));
            return;
        }
        let target = remote::ssh_session(host);
        let fresh = if self.current_session != target {
            self.open_remote_session(&target)
        } else {
            false
        };
        match self.remote_pane(&remote::ssh_argv(host), None) {
            Ok(pane) => {
                self.push_remote_tab(pane, &format!("ssh {host}"), fresh);
                self.toast(format!("connecting to {host}"));
            }
            Err(e) => self.toast(format!("ssh failed: {e}")),
        }
    }

    /// Opens a durable remote pane on `host`: `ssh -t <host>` running the ghostd
    /// attach command, bound to `ghostwave-<host>` so it can be restored and
    /// killed independently of the local pane.
    ///
    /// `placement` decides which session the pane lands in: [`DurablePlacement::OwnSession`]
    /// switches to (or creates) `ssh-<host>` first, [`DurablePlacement::Pane`] adds the
    /// attach tab beside the current tabs and never switches session.
    ///
    /// The ghostd binary is uploaded in the background on first use; until the
    /// upload lands the pane's ssh reports the missing binary and exits, and the
    /// auto-reconnect loop retries. Re-running the command focuses the existing
    /// attach pane (one daemon serves one client at a time) instead of stacking a
    /// duplicate.
    pub fn connect_durable_ssh(&mut self, host: &str, placement: DurablePlacement) {
        if !remote::host_is_valid(host) {
            self.toast(format!("not an ssh destination: {host}"));
            return;
        }
        // One client per binding, whatever the placement: a binding a saved
        // session owns refuses here, before any session is created or switched
        // and before an ssh child is spawned. A live pane for the host in this
        // session is not a second attach, so it is left to be focused instead.
        if self.remote_pane_of_host(host).is_none() {
            if let Some(name) = self.durable_bound_elsewhere(host) {
                self.toast(format!("bound in session {name}"));
                return;
            }
        }
        match placement {
            DurablePlacement::OwnSession => {
                let target = remote::ssh_session(host);
                let fresh = if self.current_session != target {
                    self.open_remote_session(&target)
                } else {
                    false
                };
                self.attach_durable_pane(host, fresh);
            }
            DurablePlacement::Pane => self.attach_durable_pane(host, false),
        }
    }

    /// The saved session that holds a durable binding for `host` when it is not
    /// the session the workspace is in.
    ///
    /// The evidence is the saved session file ([`ghostwave::session::session_of_host`]),
    /// so a binding whose session is parked or closed still counts — there is no
    /// cross-window live pane registry. A live pane in this session is the
    /// caller's first check, not this one.
    fn durable_bound_elsewhere(&self, host: &str) -> Option<String> {
        ghostwave::session::session_of_host(host).filter(|name| *name != self.current_session)
    }

    /// Focuses the live attach pane for `host` in this session, or opens one.
    ///
    /// `fresh_session` is passed straight to [`Self::push_remote_tab`]: only the
    /// own-session placement ever sets it, because the new tab replaces the
    /// placeholder tab of the session that placement just created.
    fn attach_durable_pane(&mut self, host: &str, fresh_session: bool) {
        if let Some((tab, pane)) = self.remote_pane_of_host(host) {
            self.active_tab = tab;
            self.tabs[tab].active = pane;
            if self.remote_pane_needs_connect(tab, pane) {
                self.connect_remote_pane(tab, pane);
                self.toast(format!("reconnecting durable ssh: {host}"));
            } else {
                self.toast(format!("already attached to {host}"));
            }
            return;
        }
        // The binding is derived here and nowhere else: the session name a pane
        // is bound to is always the one its host owns.
        let spec = RemoteSpec::for_host(host);
        let argv = remote::attach_argv(host, &spec.session);
        self.ensure_remote_binary(host);
        match self.remote_pane(&argv, Some(spec)) {
            Ok(pane) => {
                self.push_remote_tab(pane, &format!("ds {host}"), fresh_session);
                self.toast(format!("durable ssh: {host}"));
            }
            Err(e) => self.toast(format!("ssh failed: {e}")),
        }
    }

    /// Connects the remote pane at `(tab, pane)` now: immediately when its host's
    /// ghostd binary is already there, otherwise once the upload lands.
    ///
    /// This is an **explicit** connect — a key or a `ds <host>` put the user here —
    /// so it runs the variant that clears the session's kill tombstone. That is
    /// also what puts a killed pane back in `Idle`: the fork resets the state, and
    /// nothing automatic ever gets this far (`reconnect_pass` skips `Off`).
    ///
    /// A manual connect spends no auto-reconnect attempt: the failure count is
    /// reset, so a pane the user reconnects by hand gets the full budget again.
    pub fn connect_remote_pane(&mut self, tab: usize, pane: usize) {
        let Some((host, session)) = self.remote_spec_of(tab, pane) else {
            return;
        };
        let ready = self.binary_ready.contains(&host);
        if !ready {
            self.ensure_remote_binary(&host);
        }
        let Some(handle) = self.pane_at(tab, pane) else {
            return;
        };
        let mut guard = handle.lock().unwrap();
        guard.term.reconnect_failures = 0;
        if ready {
            let argv = remote::attach_argv_explicit(&host, &session);
            let (program, args) = self.ssh.pane_command(&argv);
            if guard.respawn_remote_with(&program, &args) {
                return;
            }
            guard.term.reconnect = ReconnectState::Manual;
            drop(guard);
            self.toast("reconnect failed");
        } else {
            guard.term.reconnect = ReconnectState::Waiting {
                attempt: 1,
                next: std::time::Instant::now(),
            };
        }
    }

    /// Kills the remote session the pane at `(tab, pane)` is bound to, over a
    /// fresh ssh connection, and leaves the pane as a killed one.
    ///
    /// The local attach child is dropped and the pane put in
    /// [`ReconnectState::Off`] **before** the kill is spawned, so no reconnect
    /// tick can race it and no local ssh is left orphaned. The pane stays: only
    /// `Enter` brings it back, and a killed pane owes the clock nothing.
    ///
    /// A binding that did not come out of [`remote::remote_session`] is refused
    /// rather than sent: the session name reaches a remote command line, so it is
    /// never taken from a pane or a session file as given.
    pub fn kill_remote_pane(&mut self, tab: usize, pane: usize) -> bool {
        let Some((host, session)) = self.remote_spec_of(tab, pane) else {
            return false;
        };
        if !remote::binding_is_valid(&host, &session) {
            self.toast(format!("refusing to kill {session} on {host}"));
            return false;
        }
        if let Some(handle) = self.pane_at(tab, pane) {
            handle.lock().unwrap().kill_remote_child();
        }
        if !remote::spawn_kill(Arc::clone(&self.ssh), &host, &session) {
            self.toast(format!("refusing to kill {session} on {host}"));
            return false;
        }
        self.toast(format!("killed {session} on {host} — Enter reconnects"));
        true
    }

    /// Palette "Kill Remote Session": kills the remote session of the focused
    /// pane and closes the pane — the only way to be rid of a durable remote
    /// session completely.
    pub fn kill_active_remote_pane(&mut self) {
        let tab = self.active_tab;
        let pane = self.tabs[tab].active;
        let Some((host, session)) = self.remote_spec_of(tab, pane) else {
            self.toast("no remote session in active pane");
            return;
        };
        if self.kill_remote_pane(tab, pane) {
            // Closing is allowed because the kill was accepted: the pane holds a
            // dead child and the binding it pointed at is now terminal.
            self.close_active();
            self.toast(format!("killed remote session {session} on {host}"));
        }
    }

    /// Session manager `k`: kills every remote daemon the named session owns,
    /// then drops a session that held nothing else.
    ///
    /// The daemons are killed over fresh ssh connections, so this works when the
    /// panes are dead or the daemons are wedged; a session whose panes are ALL
    /// remote is removed, while a mixed one keeps its local tabs. The bindings
    /// come out of a session file here, so they are rederived from their host
    /// first and anything that does not check out is skipped.
    pub fn kill_session_remotes(&mut self, name: &str) {
        let (specs, pure) = if name == self.current_session {
            (
                Self::live_remote_specs(&self.tabs),
                Self::live_is_pure_remote(&self.tabs),
            )
        } else {
            (
                ghostwave::session::remote_specs(name),
                ghostwave::session::is_pure_remote(name),
            )
        };
        if specs.is_empty() {
            self.toast(format!("no remote sessions in {name}"));
            return;
        }
        let hosts = remote::dedupe_hosts(specs);
        let (valid, refused): (Vec<(String, String)>, Vec<(String, String)>) = hosts
            .into_iter()
            .partition(|(host, session)| remote::binding_is_valid(host, session));
        if valid.is_empty() {
            self.toast(format!(
                "no killable remote sessions in {name}: {} refused",
                refused.len()
            ));
            return;
        }
        for (host, session) in &valid {
            remote::spawn_kill(Arc::clone(&self.ssh), host, session);
        }
        let on = valid
            .iter()
            .map(|(host, _)| host.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if name != self.current_session && pure && refused.is_empty() {
            ghostwave::session::delete(name);
            crate::ui_session::refresh_picker(self);
            self.toast(format!(
                "killed {} remote session(s) on {on}, removed {name}",
                valid.len()
            ));
        } else {
            self.toast(format!(
                "killed {} remote session(s) on {on}",
                valid.len()
            ));
        }
    }

    /// Stops the auto-reconnect loop on the focused pane: it stays disconnected
    /// until Enter connects it.
    ///
    /// A killed pane is left alone: `Off` already means "nothing automatic runs",
    /// and downgrading it to `Manual` would silently stop the pane from saying it
    /// was killed. The guard lives here rather than in the key table so no future
    /// caller can reintroduce that downgrade.
    pub fn stop_remote_reconnect(&mut self) {
        if let Some(handle) = self.active_pane() {
            let mut guard = handle.lock().unwrap();
            if guard.term.reconnect == ReconnectState::Off {
                return;
            }
            guard.term.reconnect = ReconnectState::Manual;
        }
        self.toast("reconnect stopped — Enter to connect");
    }

    /// Whether the focused pane is a remote pane with no live connection, which
    /// is the state its own keys act on.
    pub fn remote_pane_disconnected(&self) -> bool {
        self.active_pane()
            .is_some_and(|handle| handle.lock().unwrap().remote_disconnected())
    }

    /// The host and daemon session of the pane at `(tab, pane)`.
    pub fn remote_spec_of(&self, tab: usize, pane: usize) -> Option<(String, String)> {
        self.pane_at(tab, pane)?.lock().unwrap().remote_spec()
    }

    /// Every (host, daemon session) pair across live tabs.
    pub(crate) fn live_remote_specs(tabs: &[Tab]) -> Vec<(String, String)> {
        let mut specs = Vec::new();
        for tab in tabs {
            for entry in tab.panes.iter().flatten() {
                if let Some(spec) = entry.term().and_then(|handle| handle.lock().unwrap().remote_spec()) {
                    specs.push(spec);
                }
            }
        }
        specs
    }

    /// Whether every live pane is a durable remote pane, so killing its daemons
    /// leaves nothing behind.
    fn live_is_pure_remote(tabs: &[Tab]) -> bool {
        let mut total = 0;
        let mut remote = 0;
        for tab in tabs {
            for entry in tab.panes.iter().flatten() {
                total += 1;
                if entry
                    .term()
                    .is_some_and(|handle| handle.lock().unwrap().term.remote.is_some())
                {
                    remote += 1;
                }
            }
        }
        total > 0 && total == remote
    }

    /// Whether any pane needs the reconnect pass, or a ghostd upload is still in
    /// flight; the front-end ticks while this is true, because the pass is what
    /// advances those panes and it runs on the tick.
    fn remote_activity(&self) -> bool {
        self.uploads_in_flight > 0 || remote::pending(&self.tabs)
    }

    /// The live pane at `(tab, pane)`, by identity rather than by borrow.
    fn pane_at(&self, tab: usize, pane: usize) -> Option<SharedPane> {
        self.tabs.get(tab)?.pane(pane).cloned()
    }

    /// The live remote pane bound to `host`, which is the pane a repeat `ds
    /// <host>` focuses instead of duplicating.
    fn remote_pane_of_host(&self, host: &str) -> Option<(usize, usize)> {
        for (tab_index, tab) in self.tabs.iter().enumerate() {
            for (pane_index, entry) in tab.panes.iter().enumerate() {
                let Some(handle) = entry.as_ref().and_then(PaneEntry::term) else {
                    continue;
                };
                let spec = handle.lock().unwrap().remote_spec();
                if spec.is_some_and(|(pane_host, _)| pane_host == host) {
                    return Some((tab_index, pane_index));
                }
            }
        }
        None
    }

    /// Whether the pane at `(tab, pane)` has a connection to (re)establish: it is
    /// disconnected, or an auto-reconnect is already under way.
    fn remote_pane_needs_connect(&self, tab: usize, pane: usize) -> bool {
        let Some(handle) = self.pane_at(tab, pane) else {
            return false;
        };
        let guard = handle.lock().unwrap();
        guard.term.exited.is_some() || guard.term.reconnect != ReconnectState::Idle
    }

    /// Switches to the session a remote pane belongs in, creating it when nothing
    /// has been saved under that name. `true` when it was created now.
    fn open_remote_session(&mut self, name: &str) -> bool {
        if crate::ui_session::names().iter().any(|saved| saved == name) {
            crate::ui_session::switch(self, name);
            false
        } else {
            crate::ui_session::start(self, name);
            true
        }
    }

    /// Forks a pane running the ssh `argv`, optionally bound to a durable remote
    /// session.
    ///
    /// Which program that is comes from the ssh seam, so a test can substitute a
    /// stand-in for `ssh` and no unit test dials a host.
    fn remote_pane(&self, argv: &[String], remote: Option<RemoteSpec>) -> Result<SharedPane> {
        let (program, args) = self.ssh.pane_command(argv);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let pane = Pane::spawn_program(
            REMOTE_COLS,
            REMOTE_ROWS,
            self.cell,
            self.config.scrollback,
            self.config.max_log_mb * 1024 * 1024,
            Some(program.as_str()),
            &args,
            None,
            remote,
        )?;
        Ok(Arc::new(Mutex::new(pane)))
    }

    /// Adds a tab holding a remote pane and focuses it.
    ///
    /// `fresh_session` replaces the placeholder tab instead of adding beside it.
    /// The reference opens a remote session with `tabs` emptied by `park_current`,
    /// so the attach pane is the session's only pane; this port cannot leave a
    /// workspace empty (`relayout` walks the current tab), so a session created
    /// here is born with one placeholder shell tab and that tab is the one the
    /// pane takes over. Without it a `ds` session would carry a stray local shell
    /// and stop being pure-remote — the condition `k` deletes a session on.
    fn push_remote_tab(&mut self, pane: SharedPane, name: &str, fresh_session: bool) {
        self.last_tab = None;
        if fresh_session && self.tabs.len() == 1 {
            self.tabs[0] = Tab::new(name.to_string(), PaneEntry::Term(pane));
            self.active_tab = 0;
        } else {
            self.tabs.push(Tab::new(name.to_string(), PaneEntry::Term(pane)));
            self.active_tab = self.tabs.len() - 1;
        }
        self.apply_terminal_colors();
        self.relayout();
    }

    /// Starts the background upload of `host`'s ghostd binary, unless it is
    /// already known good or an upload for that host is already in flight.
    ///
    /// The result arrives on the upload channel and is drained by the tick, which
    /// is what keeps running while an upload is in flight. One upload per host at
    /// a time is what keeps two panes — or a manual reconnect racing the first
    /// connect — from writing the same remote binary concurrently.
    fn ensure_remote_binary(&mut self, host: &str) {
        if !remote::host_is_valid(host) {
            remote::dbg(format!("upload {host}: not an ssh destination, not starting one"));
            return;
        }
        if self.binary_ready.contains(host) || !self.uploads_pending.insert(host.to_string()) {
            return;
        }
        let tx = self.remote_upload_tx.clone();
        let ssh = Arc::clone(&self.ssh);
        let host = host.to_string();
        self.uploads_in_flight += 1;
        std::thread::spawn(move || {
            let mut report = UploadReport::new(host, tx);
            let ok = remote::upload_ghostd(ssh.as_ref(), report.host());
            report.report(ok);
        });
    }

    /// Applies whatever the upload threads have reported: a host that is ready
    /// lets its waiting panes connect, a host that failed leaves them manual.
    fn drain_remote_uploads(&mut self) {
        while let Ok((host, ok)) = self.remote_uploads.try_recv() {
            self.uploads_pending.remove(&host);
            self.uploads_in_flight = self.uploads_in_flight.saturating_sub(1);
            if ok {
                self.binary_ready.insert(host.clone());
                self.respawn_waiting(&host);
            } else {
                self.set_remote_manual(&host);
                self.toast(format!("ghostd setup failed on {host}"));
            }
        }
    }

    /// Respawns every pane waiting to reconnect to `host`, now that its binary is
    /// there.
    ///
    /// A `Waiting` pane can come from either place: an explicit connect
    /// (`connect_remote_pane`, `ds <host>`) or the automatic pass, which puts a
    /// pane that exited non-zero into `Waiting` for its own attempt. So the safety
    /// of the unkill below does not rest on where the pane came from — it rests on
    /// uploads being started only by explicit connects: `ensure_remote_binary`'s
    /// callers are `connect_remote_pane` and `attach_durable_pane`, and
    /// `binary_ready` is insert-only, so this respawn (which runs the
    /// explicit-connect argv, tombstone-clearing and all) is always downstream of a
    /// user action. Any future automatic trigger for an upload would make this a
    /// resurrection path for a killed session.
    fn respawn_waiting(&mut self, host: &str) {
        if !remote::host_is_valid(host) {
            return;
        }
        let session = remote::remote_session(host);
        let argv = remote::attach_argv_explicit(host, &session);
        let (program, args) = self.ssh.pane_command(&argv);
        for tab in self.tabs.iter_mut() {
            for entry in tab.panes.iter_mut().flatten() {
                let Some(handle) = entry.term() else { continue };
                let Ok(mut guard) = handle.try_lock() else {
                    continue;
                };
                let waiting_here = guard
                    .term
                    .remote
                    .as_ref()
                    .is_some_and(|remote| remote.host == host)
                    && matches!(guard.term.reconnect, ReconnectState::Waiting { .. });
                if waiting_here {
                    let _ = guard.respawn_remote_with(&program, &args);
                }
            }
        }
    }

    /// Drops every pane bound to `host` to manual reconnection, after its ghostd
    /// upload failed.
    fn set_remote_manual(&mut self, host: &str) {
        for tab in self.tabs.iter_mut() {
            for entry in tab.panes.iter_mut().flatten() {
                let Some(handle) = entry.term() else { continue };
                let Ok(mut guard) = handle.try_lock() else {
                    continue;
                };
                if guard
                    .term
                    .remote
                    .as_ref()
                    .is_some_and(|remote| remote.host == host)
                {
                    guard.term.reconnect = ReconnectState::Manual;
                }
            }
        }
    }
}

/// iced's direction for a layout direction.
fn direction(dir: Dir) -> pane_grid::Direction {
    match dir {
        Dir::Left => pane_grid::Direction::Left,
        Dir::Right => pane_grid::Direction::Right,
        Dir::Up => pane_grid::Direction::Up,
        Dir::Down => pane_grid::Direction::Down,
    }
}

/// The cells of `state` in layout order: left to right, top to bottom.
fn layout_order(state: &pane_grid::State<GridPane>) -> Vec<pane_grid::Pane> {
    fn walk(node: &pane_grid::Node, out: &mut Vec<pane_grid::Pane>) {
        match node {
            pane_grid::Node::Split { a, b, .. } => {
                walk(a, out);
                walk(b, out);
            }
            pane_grid::Node::Pane(cell) => out.push(*cell),
        }
    }
    let mut out = Vec::new();
    walk(state.layout(), &mut out);
    out
}

/// The split `dir` moves, with its current ratio: the nearest ancestor of `pane`
/// on `dir`'s axis, which is the boundary between the pane and its neighbour on
/// that side.
fn split_toward(node: &pane_grid::Node, pane: pane_grid::Pane, dir: Dir) -> Option<(Split, f32)> {
    let axis: Axis = panes_grid::axis(dir.axis());
    let mut best = None;
    let mut node = node;
    loop {
        let pane_grid::Node::Split {
            id,
            axis: split_axis,
            ratio,
            a,
            b,
        } = node
        else {
            return best;
        };
        if *split_axis == axis {
            best = Some((*id, *ratio));
        }
        node = if holds(a, pane) {
            a
        } else if holds(b, pane) {
            b
        } else {
            return None;
        };
    }
}

/// Whether `node` is the given pane, or holds it somewhere below.
fn holds(node: &pane_grid::Node, pane: pane_grid::Pane) -> bool {
    match node {
        pane_grid::Node::Pane(cell) => *cell == pane,
        pane_grid::Node::Split { a, b, .. } => holds(a, pane) || holds(b, pane),
    }
}

/// The scrollback-compression ticker: publishes a [`Message::CompressTick`] on
/// a fixed period, on its own thread.
///
/// It is deliberately not part of [`crate::tick`]: `tick_rate()` answers `Off`
/// for an idle terminal, and `main` subscribes no ticker at all in that case,
/// which is exactly the pane that compression exists for. Modelled on
/// [`crate::autosave`].
pub mod compression {
    use std::pin::Pin;
    use std::time::Duration;

    use iced::futures::channel::mpsc as fmpsc;
    use iced::futures::Stream;

    use crate::Message;

    /// How often a pane is offered one bounded compression step.
    const PERIOD: Duration = Duration::from_secs(4);

    /// The compression subscription's identity, so iced keeps one publisher.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct CompressTick;

    /// Starts the compression ticker and streams its
    /// [`Message::CompressTick`]s.
    pub fn stream(slot: &CompressTick) -> Pin<Box<dyn Stream<Item = Message> + Send>> {
        let _ = slot;
        let (tx, rx) = fmpsc::unbounded::<Message>();

        let spawned = std::thread::Builder::new()
            .name("ghost-iced-compress".into())
            .spawn(move || loop {
                std::thread::sleep(PERIOD);
                if tx.unbounded_send(Message::CompressTick).is_err() {
                    return;
                }
            });

        if let Err(e) = spawned {
            eprintln!("[ghostwave] compression thread failed to start: {e}");
            return Box::pin(iced::futures::stream::pending::<Message>());
        }

        Box::pin(rx)
    }
}

#[cfg(test)]
mod tests {
    //! The remote-pane state machine over real tabs: a durable pane built
    //! DISCONNECTED (no child process, so nothing is ever dialled), the reconnect
    //! pass run against it, and where its kills and its bindings come from.

    use super::*;
    use ghostwave::config::RemoteConfig;
    use ghostwave::layout::Node;
    use std::collections::HashSet;

    /// The reconnect settings the tests run with, whatever the user's own config
    /// says: the reference defaults.
    fn config() -> Config {
        Config {
            remote: RemoteConfig {
                auto_reconnect: true,
                reconnect_attempts: 5,
                reconnect_delay_secs: 3,
                ..RemoteConfig::default()
            },
            ..Config::load()
        }
    }

    fn cell(config: &Config) -> CellDims {
        crate::pane::cell_dims(crate::FONT_BYTES, config.font_size, config.row_gap)
    }

    /// A workspace with its own throwaway session dir and one shell pane.
    fn workspace() -> AppState {
        let config = config();
        let dims = cell(&config);
        AppState::new(config, dims, iced::Size::new(1200.0, 800.0)).expect("a workspace")
    }

    fn ready(hosts: &[&str]) -> HashSet<String> {
        hosts.iter().map(|host| host.to_string()).collect()
    }

    /// A workspace whose ssh seam is a recorder, so the upload and kill paths can
    /// be asserted on without dialing anything.
    fn recorded_workspace() -> (AppState, Arc<crate::remote::testing::FakeSsh>) {
        let mut state = workspace();
        let ssh = Arc::new(crate::remote::testing::FakeSsh::default());
        state.ssh = ssh.clone();
        (state, ssh)
    }

    #[test]
    fn a_host_uploads_its_binary_once_while_the_first_upload_is_in_flight() {
        let _guard = crate::ui_session::test_lock();
        let (mut state, ssh) = recorded_workspace();

        state.ensure_remote_binary("prod");
        state.ensure_remote_binary("prod");

        let calls = ssh.wait_calls(1, std::time::Duration::from_secs(5));
        assert_eq!(calls.len(), 1, "the second request joined the first: {calls:?}");
        assert!(
            state.remote_activity(),
            "an upload in flight is what keeps the front-end ticking"
        );
    }

    #[test]
    fn a_host_can_upload_again_after_its_upload_failed() {
        let _guard = crate::ui_session::test_lock();
        let (mut state, ssh) = recorded_workspace();
        ssh.scripted.lock().unwrap().push_back(crate::remote::SshOutcome {
            status: Some(255),
            timed_out: false,
            stdout: Vec::new(),
        });

        state.ensure_remote_binary("prod");
        ssh.wait_calls(1, std::time::Duration::from_secs(5));
        // The report is sent by the upload thread after its last call returns, so
        // give the channel a bounded chance to deliver it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !state.uploads_pending.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
            state.drain_remote_uploads();
        }

        assert!(state.uploads_pending.is_empty(), "the upload reported back");
        assert!(!state.binary_ready.contains("prod"), "the failed host is not ready");
        assert!(!state.remote_activity(), "and nothing is left in flight");

        state.ensure_remote_binary("prod");

        let calls = ssh.wait_calls(2, std::time::Duration::from_secs(5));
        assert_eq!(calls.len(), 2, "the host is not stuck in flight: {calls:?}");
    }

    #[test]
    fn a_host_that_is_not_an_ssh_destination_is_never_uploaded_to() {
        let _guard = crate::ui_session::test_lock();
        let (mut state, ssh) = recorded_workspace();

        state.ensure_remote_binary("prod'; rm -rf ~; '");

        assert!(ssh.calls().is_empty(), "no ssh was opened: {:?}", ssh.calls());
        assert!(!state.remote_activity(), "nothing is in flight either");
    }

    /// A tab holding one DISCONNECTED remote pane for `host`, built without a
    /// child process.
    fn remote_tab(host: &str, program: &str, args: &[&str]) -> Tab {
        let config = config();
        let pane = Pane::restore_remote(
            80,
            24,
            cell(&config),
            config.scrollback,
            config.max_log_mb * 1024 * 1024,
            Some(program),
            args,
            None,
            "no-such-log",
            RemoteSpec {
                host: host.to_string(),
                session: remote::remote_session(host),
            },
        )
        .expect("a disconnected remote pane needs no connection to be built");
        let id = pane.id;
        let grid = crate::grid_session::state_from_node(&Node::Leaf { pane: 0 }, |_| id);
        Tab::restored(
            format!("ssh {host}"),
            vec![PaneEntry::Term(Arc::new(Mutex::new(pane)))],
            grid,
        )
    }

    /// A tab holding one CONNECTED remote pane for `host`: a real child
    /// (`/bin/sh -c cat`) that does nothing, so the kill path has a child to drop.
    fn connected_remote_tab(host: &str) -> Tab {
        let config = config();
        let pane = Pane::spawn_program(
            80,
            24,
            cell(&config),
            config.scrollback,
            config.max_log_mb * 1024 * 1024,
            Some("/bin/sh"),
            &["-c", "cat"],
            None,
            Some(RemoteSpec {
                host: host.to_string(),
                session: remote::remote_session(host),
            }),
        )
        .expect("a remote pane with a local child");
        let id = pane.id;
        let grid = crate::grid_session::state_from_node(&Node::Leaf { pane: 0 }, |_| id);
        Tab::restored(
            format!("ssh {host}"),
            vec![PaneEntry::Term(Arc::new(Mutex::new(pane)))],
            grid,
        )
    }

    /// A tab holding one pane that is not a terminal, for the purity check.
    fn content_tab() -> Tab {
        let content = ContentPane::visualizer();
        let id = content.id();
        let grid = crate::grid_session::state_from_node(&Node::Leaf { pane: 0 }, |_| id);
        Tab::restored("mixed".to_string(), vec![PaneEntry::Content(Box::new(content))], grid)
    }

    fn pane(tab: &Tab) -> SharedPane {
        tab.pane(0).cloned().expect("the tab's pane")
    }

    /// Arms `pane` as the pass leaves a pane whose attempt failed.
    fn arm_failed_attempt(tab: &Tab, failures: u32, code: i32) {
        let handle = pane(tab);
        let mut guard = handle.lock().unwrap();
        guard.term.exited = Some("process exited".to_string());
        guard.term.last_exit_code = Some(code);
        guard.term.reconnect_failures = failures;
        guard.term.reconnect = ReconnectState::Idle;
    }

    #[test]
    fn a_pane_that_died_enters_the_bounded_reconnect_loop() {
        let _guard = crate::ui_session::test_lock();
        let mut tab = remote_tab("prod", "/bin/sh", &["-c", "true"]);
        arm_failed_attempt(&tab, 0, 1);
        let now = std::time::Instant::now();
        remote::reconnect_pass(
            &config(),
            &ready(&["prod"]),
            std::slice::from_mut(&mut tab),
            now,
        );
        let handle = pane(&tab);
        let guard = handle.lock().unwrap();
        assert_eq!(guard.term.reconnect_failures, 1, "attempt 1 is spent arming the retry");
        assert_eq!(
            guard.term.reconnect,
            ReconnectState::Waiting {
                attempt: 1,
                next: now + std::time::Duration::from_secs(3),
            },
            "the first retry waits the configured 3s"
        );
        assert!(
            guard.term.exited.is_some(),
            "the pane is still disconnected while it waits"
        );
    }

    #[test]
    fn a_due_retry_respawns_the_pane_and_clears_its_disconnected_state() {
        let _guard = crate::ui_session::test_lock();
        let mut tab = remote_tab("prod", "/bin/sh", &["-c", "true"]);
        arm_failed_attempt(&tab, 0, 1);
        let now = std::time::Instant::now();
        remote::reconnect_pass(&config(), &ready(&["prod"]), std::slice::from_mut(&mut tab), now);
        remote::reconnect_pass(
            &config(),
            &ready(&["prod"]),
            std::slice::from_mut(&mut tab),
            now + std::time::Duration::from_secs(3),
        );
        let handle = pane(&tab);
        let guard = handle.lock().unwrap();
        assert!(guard.term.exited.is_none(), "the retry reconnected the pane");
        assert_eq!(guard.term.reconnect, ReconnectState::Idle);
        assert!(guard.term.child.is_some(), "its stored command runs again");
    }

    #[test]
    fn a_due_retry_waits_for_the_upload_instead_of_spending_the_attempt() {
        let _guard = crate::ui_session::test_lock();
        let mut tab = remote_tab("prod", "/bin/sh", &["-c", "true"]);
        arm_failed_attempt(&tab, 0, 1);
        let now = std::time::Instant::now();
        remote::reconnect_pass(&config(), &HashSet::new(), std::slice::from_mut(&mut tab), now);
        remote::reconnect_pass(
            &config(),
            &HashSet::new(),
            std::slice::from_mut(&mut tab),
            now + std::time::Duration::from_secs(3),
        );
        let handle = pane(&tab);
        let guard = handle.lock().unwrap();
        assert_eq!(guard.term.reconnect_failures, 1, "no second attempt was spent");
        assert_eq!(
            guard.term.reconnect,
            ReconnectState::Waiting {
                attempt: 1,
                next: now + std::time::Duration::from_secs(3) + std::time::Duration::from_millis(500),
            },
            "it re-arms half a second out, waiting for the ghostd upload"
        );
        assert!(guard.term.child.is_none(), "nothing is dialled before the upload");
    }

    #[test]
    fn the_retries_stop_at_the_configured_attempt_count() {
        let _guard = crate::ui_session::test_lock();
        for failures in [5, 6] {
            let mut tab = remote_tab("prod", "/bin/sh", &["-c", "true"]);
            arm_failed_attempt(&tab, failures, 1);
            remote::reconnect_pass(
                &config(),
                &ready(&["prod"]),
                std::slice::from_mut(&mut tab),
                std::time::Instant::now(),
            );
            let handle = pane(&tab);
            let guard = handle.lock().unwrap();
            assert_eq!(
                guard.term.reconnect,
                ReconnectState::Manual,
                "after {failures} failures the pane waits for the user"
            );
        }
    }

    #[test]
    fn a_clean_exit_or_auto_reconnect_off_drops_straight_to_manual() {
        let _guard = crate::ui_session::test_lock();

        let mut clean = remote_tab("prod", "/bin/sh", &["-c", "true"]);
        arm_failed_attempt(&clean, 0, 0);
        remote::reconnect_pass(
            &config(),
            &ready(&["prod"]),
            std::slice::from_mut(&mut clean),
            std::time::Instant::now(),
        );
        assert_eq!(
            pane(&clean).lock().unwrap().term.reconnect,
            ReconnectState::Manual,
            "a pane that exited cleanly is not reconnected"
        );

        let mut off = remote_tab("prod", "/bin/sh", &["-c", "true"]);
        arm_failed_attempt(&off, 0, 1);
        let config = Config {
            remote: RemoteConfig {
                auto_reconnect: false,
                ..config().remote
            },
            ..Config::load()
        };
        remote::reconnect_pass(
            &config,
            &ready(&["prod"]),
            std::slice::from_mut(&mut off),
            std::time::Instant::now(),
        );
        let handle = pane(&off);
        let guard = handle.lock().unwrap();
        assert_eq!(guard.term.reconnect, ReconnectState::Manual);
        assert_eq!(guard.term.reconnect_failures, 0, "no attempt was spent");
    }

    #[test]
    fn killing_a_connected_remote_pane_makes_it_off_and_unreachable_to_reconnect() {
        let _guard = crate::ui_session::test_lock();
        let (mut state, ssh) = recorded_workspace();
        let tab = connected_remote_tab("prod");
        let handle = pane(&tab);
        state.tabs = vec![tab];
        state.active_tab = 0;

        assert!(state.kill_remote_pane(0, 0), "the kill is accepted");

        {
            let guard = handle.lock().unwrap();
            assert_eq!(
                guard.term.reconnect,
                ReconnectState::Off,
                "the binding is killed, not merely disconnected"
            );
            assert!(guard.term.exited.is_some(), "the pane has no live connection");
            assert!(guard.term.child.is_none(), "the local attach child is gone");
        }
        assert_eq!(
            state.toast.as_ref().map(|(m, _)| m.as_str()),
            Some("killed ghostwave-prod on prod — Enter reconnects"),
            "the pane says what happened and how to undo it"
        );
        let calls = ssh.wait_calls(1, std::time::Duration::from_secs(5));
        assert_eq!(calls.len(), 1, "one ssh runs the kill: {calls:?}");
        assert!(calls[0].1.contains("ghostd"), "it is the remote kill: {calls:?}");

        // Three reconnect windows, far past any backoff: nothing may touch it.
        let now = std::time::Instant::now();
        for window in 1..=3 {
            remote::reconnect_pass(
                &config(),
                &ready(&["prod"]),
                std::slice::from_mut(&mut state.tabs[0]),
                now + std::time::Duration::from_secs(60 * window),
            );
        }
        let guard = handle.lock().unwrap();
        assert_eq!(guard.term.reconnect, ReconnectState::Off, "still killed");
        assert_eq!(guard.term.reconnect_failures, 0, "no attempt was spent");
        assert!(guard.term.child.is_none(), "and nothing was respawned");
        drop(guard);

        assert!(
            !remote::pending(&state.tabs),
            "a killed pane owes the clock nothing"
        );
    }

    #[test]
    fn enter_after_a_kill_clears_off_with_the_explicit_command() {
        let _guard = crate::ui_session::test_lock();
        let (mut state, ssh) = recorded_workspace();
        let tab = connected_remote_tab("prod");
        let handle = pane(&tab);
        state.tabs = vec![tab];
        state.active_tab = 0;
        assert!(state.kill_remote_pane(0, 0));
        state.binary_ready.insert("prod".to_string());

        state.connect_remote_pane(0, 0);

        let guard = handle.lock().unwrap();
        assert_eq!(
            guard.term.reconnect,
            ReconnectState::Idle,
            "the explicit connect clears the killed state"
        );
        assert!(guard.term.exited.is_none(), "and the pane is connected again");
        assert!(guard.term.child.is_some(), "its command runs again");
        assert_eq!(
            guard.term.program.as_deref(),
            Some("/bin/sh"),
            "the pane keeps its stored program, not the explicit command"
        );
        drop(guard);

        let argvs = ssh.pane_argvs();
        let last = argvs.last().expect("the explicit connect built an argv");
        assert_eq!(
            last.last().map(String::as_str),
            Some(remote::attach_cmd_explicit("ghostwave-prod").as_str()),
            "and it is the variant that un-kills: {last:?}"
        );
    }

    #[test]
    fn esc_on_a_killed_pane_leaves_it_killed_and_says_nothing() {
        let _guard = crate::ui_session::test_lock();
        let (mut state, _ssh) = recorded_workspace();
        let tab = connected_remote_tab("prod");
        let handle = pane(&tab);
        state.tabs = vec![tab];
        state.active_tab = 0;
        assert!(state.kill_remote_pane(0, 0));
        let killed_toast = state.toast.clone();

        state.stop_remote_reconnect();

        assert_eq!(
            handle.lock().unwrap().term.reconnect,
            ReconnectState::Off,
            "Esc must not downgrade a killed pane to Manual — the label would lie"
        );
        assert_eq!(
            state.toast, killed_toast,
            "and it must not claim it stopped a reconnect that was not running"
        );

        // The pane still tells the user it was killed, which is what `Off` feeds.
        let label = crate::pane_canvas::cell_label(&handle, 1, None, false);
        assert!(
            label.contains("killed (Enter reconnect)"),
            "the pane's label still says it was killed: {label:?}"
        );
    }

    #[test]
    fn the_live_specs_come_from_the_panes_and_a_mixed_tab_is_not_pure_remote() {
        let _guard = crate::ui_session::test_lock();
        let remote = remote_tab("prod", "/bin/sh", &["-c", "true"]);
        let content = content_tab();
        assert_eq!(
            AppState::live_remote_specs(std::slice::from_ref(&remote)),
            vec![("prod".to_string(), "ghostwave-prod".to_string())]
        );
        assert!(
            AppState::live_is_pure_remote(std::slice::from_ref(&remote)),
            "a tab of remote panes is a pure ds session"
        );
        assert!(
            !AppState::live_is_pure_remote(&[remote, content]),
            "a session with a local pane keeps its local tabs"
        );
    }

    #[test]
    fn a_workspace_finds_the_remote_pane_bound_to_a_host() {
        let _guard = crate::ui_session::test_lock();
        let mut state = workspace();
        state.replace_tabs(vec![remote_tab("prod", "/bin/sh", &["-c", "true"])]);
        assert_eq!(
            state.remote_pane_of_host("prod"),
            Some((0, 0)),
            "the pane is found by its host"
        );
        assert_eq!(state.remote_pane_of_host("other"), None);
        assert_eq!(
            state.remote_spec_of(0, 0),
            Some(("prod".to_string(), "ghostwave-prod".to_string()))
        );
        assert_eq!(state.remote_spec_of(0, 1), None, "there is no second pane");
    }

    /// A one-tab session whose only pane is a durable binding for `host`, as it
    /// looks in the session file.
    fn bound_session(host: &str, owner: &str) -> ghostwave::session::SessionState {
        use ghostwave::session::{PaneState, SessionState, TabState};
        SessionState {
            tabs: vec![TabState {
                name: format!("ds {host}"),
                panes: vec![PaneState {
                    program: Some("ssh".into()),
                    args: vec![],
                    cwd: None,
                    remote: Some(RemoteSpec {
                        host: host.to_string(),
                        session: remote::remote_session(host),
                    }),
                    log: format!("{owner}.log"),
                }],
                root: None,
                floating: vec![],
            }],
        }
    }

    #[test]
    fn a_binding_saved_in_another_session_is_not_attached_twice() {
        let _guard = crate::ui_session::test_lock();
        let (mut state, ssh) = recorded_workspace();
        let host = format!("saved-host-{}", std::process::id());
        let owner = format!("saved-owner-{}", std::process::id());
        state.current_session = format!("here-{}", std::process::id());
        let tabs_before = state.tabs.len();

        // A session that is saved but NOT open still owns the binding: the
        // refusal is decided on session-file evidence, not on a live pane.
        ghostwave::session::save(&owner, &bound_session(&host, &owner));

        state.connect_durable_ssh(&host, DurablePlacement::Pane);
        assert_eq!(
            state.toast.as_ref().map(|(message, _)| message.clone()),
            Some(format!("bound in session {owner}")),
            "the toast names the session that owns the binding (saved, not open)"
        );
        assert_eq!(state.tabs.len(), tabs_before, "and no attach pane is opened");
        assert!(ssh.calls().is_empty(), "no upload is started for a refused attach");

        // Once the owning session is gone the same command opens here.
        ghostwave::session::delete(&owner);
        state.connect_durable_ssh(&host, DurablePlacement::Pane);
        assert_eq!(
            state.toast.as_ref().map(|(message, _)| message.clone()),
            Some(format!("durable ssh: {host}"))
        );
        assert_eq!(state.tabs.len(), tabs_before + 1, "the attach pane opens in this session");
    }

    #[test]
    fn an_option_shaped_host_never_reaches_ssh() {
        let _guard = crate::ui_session::test_lock();
        let (mut state, ssh) = recorded_workspace();
        let tabs_before = state.tabs.len();
        for host in ["-F/etc/hosts", "-oProxyCommand=id"] {
            state.connect_durable_ssh(host, DurablePlacement::Pane);
            assert_eq!(
                state.toast.as_ref().map(|(message, _)| message.clone()),
                Some(format!("not an ssh destination: {host}")),
                "an option-shaped destination is refused before ssh argv"
            );
        }
        assert_eq!(state.tabs.len(), tabs_before, "no attach pane is opened");
        assert!(ssh.calls().is_empty(), "no ssh child is started");
    }

    #[test]
    fn an_own_session_placement_refuses_a_binding_saved_elsewhere() {
        let _guard = crate::ui_session::test_lock();
        let (mut state, ssh) = recorded_workspace();
        let pid = std::process::id();
        let host = format!("own-host-{pid}");
        let owner = format!("own-owner-{pid}");
        state.current_session = format!("here-{pid}");
        let tabs_before = state.tabs.len();
        let session_before = state.current_session.clone();

        // The owning session is saved and not open, so the refusal rests on
        // session-file evidence; the own-session placement must obey it too.
        ghostwave::session::save(&owner, &bound_session(&host, &owner));

        state.connect_durable_ssh(&host, DurablePlacement::OwnSession);
        assert_eq!(
            state.toast.as_ref().map(|(message, _)| message.clone()),
            Some(format!("bound in session {owner}")),
            "the own-session placement is refused like any other"
        );
        assert_eq!(
            state.current_session, session_before,
            "a refused attach does not switch or create a session"
        );
        assert_eq!(state.tabs.len(), tabs_before, "and opens no attach pane");
        assert!(
            ssh.calls().is_empty(),
            "no upload or ssh child for a refused own-session attach"
        );

        // A live binding in THIS session is focused rather than attached again.
        state.replace_tabs(vec![remote_tab(&host, "/bin/sh", &["-c", "true"])]);
        state.connect_durable_ssh(&host, DurablePlacement::OwnSession);
        assert_eq!(state.tabs.len(), 1, "the live pane is focused, not doubled");
        assert_eq!(state.remote_pane_of_host(&host), Some((0, 0)));

        ghostwave::session::delete(&owner);
    }

    /// A renamed session keeps its durable binding in the new file, while the
    /// name `ds <host>` targets no longer exists on disk. The own-session
    /// placement must read that file and refuse instead of starting a fresh
    /// session and opening a second attach on a daemon that serves one client.
    #[test]
    fn a_renamed_binding_still_refuses_a_fresh_own_session_attach() {
        let _guard = crate::ui_session::test_lock();
        let (mut state, ssh) = recorded_workspace();
        let pid = std::process::id();
        let host = format!("renamed-host-{pid}");
        let literal = remote::ssh_session(&host);
        let moved = format!("{literal}-moved-{pid}");

        ghostwave::session::save(&literal, &bound_session(&host, &literal));
        ghostwave::session::rename(&literal, &moved);
        assert!(
            ghostwave::session::load(&literal).is_none(),
            "the literal name is free again: a fresh session would be started"
        );
        assert_eq!(
            ghostwave::session::session_of_host(&host).as_deref(),
            Some(moved.as_str()),
            "the renamed file is the only record of the binding"
        );

        state.current_session = literal.clone();
        let tabs_before = state.tabs.len();

        state.connect_durable_ssh(&host, DurablePlacement::OwnSession);
        assert_eq!(
            state.toast.as_ref().map(|(message, _)| message.clone()),
            Some(format!("bound in session {moved}")),
            "the binding follows the rename, so the attach is refused"
        );
        assert_eq!(
            state.current_session, literal,
            "no fresh session is started in place of the renamed one"
        );
        assert_eq!(state.tabs.len(), tabs_before, "and no attach pane is opened");
        assert!(
            ssh.calls().is_empty(),
            "no upload or ssh child for a refused own-session attach"
        );
        assert!(
            ghostwave::session::load(&literal).is_none(),
            "the refusal leaves no session file behind under the old name"
        );

        ghostwave::session::delete(&moved);
    }

    #[test]
    fn killing_the_remotes_of_a_session_without_any_says_so() {
        let _guard = crate::ui_session::test_lock();
        let mut state = workspace();
        state.kill_session_remotes("no-such-session");
        assert_eq!(
            state.toast.as_ref().map(|(message, _)| message.as_str()),
            Some("no remote sessions in no-such-session")
        );
    }

    #[test]
    fn split_toward_picks_nearest_ancestor_in_three_column_layout() {
        let (mut grid, left) = pane_grid::State::new(GridPane::single(PaneId(0)));
        let (middle, root) = grid
            .split(
                panes_grid::axis(SplitDir::Horizontal),
                left,
                GridPane::single(PaneId(1)),
            )
            .expect("the root split");
        let (_, inner) = grid
            .split(
                panes_grid::axis(SplitDir::Horizontal),
                middle,
                GridPane::single(PaneId(2)),
            )
            .expect("the inner split");
        let (split, _) =
            split_toward(grid.layout(), middle, Dir::Right).expect("B has a split on its right");
        assert_eq!(
            split, inner,
            "the split right of B is the inner B|C one, not the root A|(B|C) one"
        );
        assert_ne!(split, root, "the root split is a whole column away");
    }
}
