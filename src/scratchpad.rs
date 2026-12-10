//! Floating pane management and persistent scratchpad overlay.
//!
//! Provides data structures and layout management for floating terminal panes
//! positioned over the tiled grid, including the F12 / Ctrl+~ dropdown scratchpad.
//! Floating panes can be detached from the grid, moved, resized, hidden to the background,
//! cycled (Zellij-style `e`/`E`), and re-embedded back into their original layout position.

use std::sync::{Arc, Mutex};

pub use ghostwave::layout::FloatOrigin;
use ghostwave::theme::{STATUS_BAR_H, TAB_BAR_H};
use iced::widget::pane_grid;
use iced::{Point, Rectangle, Size};

use crate::app::{AppState, GridPane};
use crate::pane::{Pane, PaneId, SharedPane};

/// Default width ratio for scratchpad overlay (80% of window width).
pub const DEFAULT_SCRATCHPAD_WIDTH_RATIO: f32 = 0.80;

/// Default height ratio for scratchpad overlay (70% of available height).
pub const DEFAULT_SCRATCHPAD_HEIGHT_RATIO: f32 = 0.70;

/// Default top offset in pixels below the tab bar for top-drawer overlays.
pub const DEFAULT_TOP_OFFSET: f32 = 12.0;

/// Minimum width for a floating pane in pixels.
pub const MIN_FLOAT_WIDTH: f32 = 100.0;

/// Minimum height for a floating pane in pixels.
pub const MIN_FLOAT_HEIGHT: f32 = 60.0;

/// A floating terminal pane rendered as an overlay on top of the tiled grid.
#[derive(Clone, Debug)]
pub struct FloatingPane {
    /// Process-wide pane identity.
    pub pane: PaneId,
    /// Bounding rectangle in window coordinates.
    pub rect: Rectangle,
    /// Origin location where the pane was detached from, if any.
    pub origin: Option<FloatOrigin>,
    /// Whether the pane is hidden in the background.
    pub hidden: bool,
    /// Stacking order layer (higher z-indices render on top).
    pub z_index: usize,
}

impl FloatingPane {
    /// Creates a new visible floating pane at the specified bounds.
    pub fn new(pane: PaneId, rect: Rectangle, origin: Option<FloatOrigin>, z_index: usize) -> Self {
        Self {
            pane,
            rect,
            origin,
            hidden: false,
            z_index,
        }
    }

    /// Returns the identity of the floating pane.
    pub fn id(&self) -> PaneId {
        self.pane
    }

    /// Whether this pane is currently hidden from view.
    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    /// Returns the top-left position of the floating pane.
    pub fn position(&self) -> Point {
        Point::new(self.rect.x, self.rect.y)
    }

    /// Returns the size of the floating pane.
    pub fn size(&self) -> Size {
        Size::new(self.rect.width, self.rect.height)
    }
}

/// Geometry placement preset for the scratchpad overlay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScratchpadGeometry {
    /// Centered overlay within the window bounds.
    Centered {
        /// Ratio of window width (e.g. 0.80 for 80%).
        width_ratio: f32,
        /// Ratio of window height (e.g. 0.70 for 70%).
        height_ratio: f32,
    },
    /// Top-drawer overlay attached below the tab bar.
    TopDrawer {
        /// Ratio of window width (e.g. 0.80 for 80%).
        width_ratio: f32,
        /// Ratio of window height (e.g. 0.70 for 70%).
        height_ratio: f32,
        /// Top margin in pixels below the tab bar.
        top_offset: f32,
    },
    /// Fixed pixel bounds.
    Custom(Rectangle),
}

impl Default for ScratchpadGeometry {
    fn default() -> Self {
        Self::TopDrawer {
            width_ratio: DEFAULT_SCRATCHPAD_WIDTH_RATIO,
            height_ratio: DEFAULT_SCRATCHPAD_HEIGHT_RATIO,
            top_offset: DEFAULT_TOP_OFFSET,
        }
    }
}

impl ScratchpadGeometry {
    /// Creates a centered geometry preset.
    pub fn centered(width_ratio: f32, height_ratio: f32) -> Self {
        Self::Centered {
            width_ratio,
            height_ratio,
        }
    }

    /// Creates a top-drawer geometry preset.
    pub fn top_drawer(width_ratio: f32, height_ratio: f32, top_offset: f32) -> Self {
        Self::TopDrawer {
            width_ratio,
            height_ratio,
            top_offset,
        }
    }

    /// Computes the overlay rectangle within the specified window dimensions.
    pub fn compute_rect(&self, window: Size) -> Rectangle {
        match *self {
            Self::Centered {
                width_ratio,
                height_ratio,
            } => {
                let w = (window.width * width_ratio.clamp(0.1, 1.0))
                    .clamp(MIN_FLOAT_WIDTH, window.width.max(MIN_FLOAT_WIDTH));
                let h = (window.height * height_ratio.clamp(0.1, 1.0))
                    .clamp(MIN_FLOAT_HEIGHT, window.height.max(MIN_FLOAT_HEIGHT));
                let x = ((window.width - w) / 2.0).max(0.0);
                let y = ((window.height - h) / 2.0).max(0.0);
                Rectangle {
                    x,
                    y,
                    width: w,
                    height: h,
                }
            }
            Self::TopDrawer {
                width_ratio,
                height_ratio,
                top_offset,
            } => {
                let top = TAB_BAR_H + top_offset.max(0.0);
                let avail_h = (window.height - top - STATUS_BAR_H).max(MIN_FLOAT_HEIGHT);
                let w = (window.width * width_ratio.clamp(0.1, 1.0))
                    .clamp(MIN_FLOAT_WIDTH, window.width.max(MIN_FLOAT_WIDTH));
                let h = (avail_h * height_ratio.clamp(0.1, 1.0)).clamp(MIN_FLOAT_HEIGHT, avail_h);
                let x = ((window.width - w) / 2.0).max(0.0);
                let y = top;
                clamp_rect_to_window(
                    Rectangle {
                        x,
                        y,
                        width: w,
                        height: h,
                    },
                    window,
                )
            }
            Self::Custom(rect) => clamp_rect_to_window(rect, window),
        }
    }
}

/// The id of the pane the active tab has focused, read without locking it.
fn active_pane_id(app: &AppState) -> Option<PaneId> {
    let tab = app.tabs.get(app.active_tab)?;
    let entry = tab.panes.get(tab.active)?.as_ref()?;
    Some(entry.id())
}

/// State and manager for floating panes and the F12 scratchpad overlay.
///
/// The scratchpad terminal is owned here, not by a tab: it is in no tab's
/// `panes`, has no grid cell and never moves a tab's focus. That is what keeps
/// its visibility independent of whichever panes happen to be open, and what
/// lets it be drawn while any tab is active.
#[derive(Clone)]
pub struct ScratchpadState {
    /// Dedicated scratchpad terminal pane ID, if spawned.
    pub scratchpad_pane: Option<PaneId>,
    /// The live scratchpad terminal, if it has been spawned and is still held.
    pub pane: Option<SharedPane>,
    /// Whether the scratchpad dropdown is currently open — the only visibility bit.
    pub is_open: bool,
    /// Whether keys go to the scratchpad rather than the focused layout pane.
    /// Only meaningful while `is_open`.
    pub keyboard_focus: bool,
    /// Overlay bounds, resolved when the scratchpad is opened.
    pub rect: Option<Rectangle>,
    /// Geometry preset for scratchpad placement.
    pub geometry: ScratchpadGeometry,
    /// Active floating panes managed by this state.
    pub floating: Vec<FloatingPane>,
    /// Monotonically increasing counter for z-index ordering.
    pub next_z_index: usize,
    /// Index in `floating` of the currently focused floating pane.
    pub focused_float: Option<usize>,
    /// Cached window dimensions.
    pub last_window_size: Option<Size>,
}

impl Default for ScratchpadState {
    fn default() -> Self {
        Self::new()
    }
}

/// Hand-written because the terminal handle it owns is not `Debug`: the pane's
/// pty and VT state have no printable form, so this reports whether one is held.
impl std::fmt::Debug for ScratchpadState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScratchpadState")
            .field("scratchpad_pane", &self.scratchpad_pane)
            .field("has_pane", &self.pane.is_some())
            .field("is_open", &self.is_open)
            .field("keyboard_focus", &self.keyboard_focus)
            .field("rect", &self.rect)
            .field("geometry", &self.geometry)
            .field("floating", &self.floating)
            .field("next_z_index", &self.next_z_index)
            .field("focused_float", &self.focused_float)
            .field("last_window_size", &self.last_window_size)
            .finish()
    }
}

impl ScratchpadState {
    /// Creates a new closed scratchpad manager with default geometry.
    pub fn new() -> Self {
        Self {
            scratchpad_pane: None,
            pane: None,
            is_open: false,
            keyboard_focus: false,
            rect: None,
            geometry: ScratchpadGeometry::default(),
            floating: Vec::new(),
            next_z_index: 1,
            focused_float: None,
            last_window_size: None,
        }
    }

    /// Whether the scratchpad is currently open.
    pub fn is_open(&self) -> bool {
        self.is_open
    }

    /// Returns the scratchpad pane ID, if allocated.
    pub fn pane_id(&self) -> Option<PaneId> {
        self.scratchpad_pane
    }

    /// The live scratchpad terminal, if it has been spawned and not dropped.
    pub fn pane_handle(&self) -> Option<&SharedPane> {
        self.pane.as_ref()
    }

    /// The scratchpad's overlay bounds, as resolved the last time it was opened.
    pub fn rect(&self) -> Option<Rectangle> {
        self.rect
    }

    /// Whether keys currently go to the scratchpad rather than the layout pane.
    pub fn has_keyboard_focus(&self) -> bool {
        self.is_open && self.keyboard_focus
    }

    /// Returns all registered floating panes.
    pub fn floating_panes(&self) -> &[FloatingPane] {
        &self.floating
    }

    /// Returns an iterator over all non-hidden floating panes.
    pub fn visible_floats(&self) -> impl Iterator<Item = &FloatingPane> {
        self.floating.iter().filter(|f| !f.hidden)
    }

    /// Finds a floating pane by its pane ID.
    pub fn find_float(&self, pane: PaneId) -> Option<&FloatingPane> {
        self.floating.iter().find(|f| f.pane == pane)
    }

    /// Finds a mutable floating pane by its pane ID.
    pub fn find_float_mut(&mut self, pane: PaneId) -> Option<&mut FloatingPane> {
        self.floating.iter_mut().find(|f| f.pane == pane)
    }

    /// Whether the specified pane is currently floating.
    pub fn is_floating(&self, pane: PaneId) -> bool {
        self.floating.iter().any(|f| f.pane == pane)
    }

    /// Whether the specified pane is the dedicated scratchpad terminal.
    pub fn is_scratchpad(&self, pane: PaneId) -> bool {
        self.scratchpad_pane == Some(pane)
    }

    /// Returns the pane ID of the currently focused floating pane.
    pub fn focused_float_id(&self) -> Option<PaneId> {
        self.focused_float
            .and_then(|idx| self.floating.get(idx))
            .map(|f| f.pane)
    }

    /// Records the current window size, re-placing the open scratchpad and
    /// clamping every float inside the new bounds.
    pub fn set_window_size(&mut self, size: Size) {
        self.last_window_size = Some(size);
        if self.is_open {
            self.rect = Some(self.geometry.compute_rect(size));
        }
        for float in &mut self.floating {
            float.rect = clamp_rect_to_window(float.rect, size);
        }
    }

    /// Resolves the current window dimensions from recorded state or pane bounds.
    pub fn window_size(&self, app: &AppState) -> Size {
        if let Some(size) = self.last_window_size {
            return size;
        }
        let mut max_w: f32 = 0.0;
        let mut max_h: f32 = 0.0;
        for handle in app.current().term_handles() {
            if let Ok(guard) = handle.lock() {
                if let Some(b) = guard.last_bounds {
                    max_w = max_w.max(b.x + b.width);
                    max_h = max_h.max(b.y + b.height);
                }
            }
        }
        if max_w > 100.0 && max_h > 100.0 {
            Size::new(max_w, max_h + STATUS_BAR_H)
        } else {
            Size::new(1200.0, 800.0)
        }
    }

    /// Toggles the open/closed state of the scratchpad terminal.
    ///
    /// The first call spawns a fresh pty and resolves its overlay bounds; every
    /// later call only flips [`Self::is_open`]. The terminal is owned by this
    /// state and is never added to a tab, so nothing here touches a tab's
    /// `panes`, its grid or its focus. Hiding the scratchpad keeps the pty (and
    /// its scrollback) alive.
    pub fn toggle(&mut self, app: &mut AppState) {
        if let Some(id) = self.scratchpad_pane {
            if self.pane.is_some() {
                let open = self.toggle_state();
                if open {
                    self.keyboard_focus = true;
                    self.rect = Some(self.geometry.compute_rect(self.window_size(app)));
                    app.toast("scratchpad opened (F12 to hide)");
                } else {
                    app.toast("scratchpad hidden");
                }
                return;
            }
            // The handle is gone (a session load replaced the tabs): forget it
            // and spawn a fresh one below.
            self.scratchpad_pane = None;
            self.floating.retain(|f| f.pane != id);
        }

        let win_size = self.window_size(app);
        let rect = self.geometry.compute_rect(win_size);
        let (cols, rows) = crate::panes_grid::bounds_to_cols_rows(
            rect.width,
            rect.height,
            app.cell,
            app.config.padding,
        );
        let cols = cols.max(10);
        let rows = rows.max(5);

        let spawn_res = Pane::spawn(
            cols,
            rows,
            app.cell,
            app.config.scrollback,
            app.config.max_log_mb * 1024 * 1024,
            app.spawn_cwd().as_deref(),
        );

        match spawn_res {
            Ok(mut pane) => {
                pane.cached_title = "scratchpad".to_string();
                pane.apply_theme(&app.theme);
                let id = pane.id;
                let shared: SharedPane = Arc::new(Mutex::new(pane));
                self.scratchpad_pane = Some(id);
                self.pane = Some(shared);
                self.rect = Some(rect);
                self.is_open = true;
                self.keyboard_focus = true;
                app.toast("scratchpad opened (F12 to hide)");
            }
            Err(e) => {
                app.toast(format!("failed to spawn scratchpad: {e}"));
            }
        }
    }

    /// Flips the open flag and, when closing, gives the keys back to the layout.
    ///
    /// Returns the new open status.
    pub fn toggle_state(&mut self) -> bool {
        self.is_open = !self.is_open;
        if !self.is_open {
            self.keyboard_focus = false;
        }
        self.is_open
    }

    /// Detaches a pane into a float with the given bounds and origin tracking.
    ///
    /// A pane that is already floating is updated in place, so its position in
    /// [`Self::floating`] — and the focus index that names it — does not move.
    pub fn to_float(&mut self, pane: PaneId, bounds: Rectangle, origin: Option<FloatOrigin>) {
        self.next_z_index += 1;
        let z = self.next_z_index;
        let index = match self.floating.iter().position(|float| float.pane == pane) {
            Some(index) => {
                let float = &mut self.floating[index];
                float.rect = bounds;
                float.origin = origin;
                float.hidden = false;
                float.z_index = z;
                index
            }
            None => {
                self.floating.push(FloatingPane {
                    pane,
                    rect: bounds,
                    origin,
                    hidden: false,
                    z_index: z,
                });
                self.floating.len() - 1
            }
        };
        self.focused_float = Some(index);
    }

    /// Floats the focused pane out of its grid cell, or embeds it back if it is
    /// already floating.
    ///
    /// A floated pane keeps its place in `tab.panes` but loses its grid cell, so
    /// the grid stops painting it and the float layer takes over — the same split
    /// of duties the scratchpad uses. Floating one member of a stack leaves its
    /// siblings in their cell; the last pane of a tab is refused, because a tab
    /// with no tiled pane has nothing left to draw the layout around.
    pub fn toggle_float_pane(&mut self, app: &mut AppState) {
        let tab_index = app.active_tab;
        let Some(active) = active_pane_id(app) else {
            return;
        };
        if self.is_floating(active) {
            self.embed_into_grid(active, app);
            return;
        }
        let rect = self.geometry.compute_rect(self.window_size(app));
        let Some(cell) = app.tabs[tab_index]
            .index_of(active)
            .and_then(|index| app.tabs[tab_index].handle(index))
        else {
            return;
        };
        let stacked = app.tabs[tab_index]
            .grid
            .get(cell)
            .is_some_and(|grid_pane| grid_pane.panes.len() > 1);
        if !stacked && app.tabs[tab_index].grid.len() <= 1 {
            app.toast("cannot float the only pane in a tab");
            return;
        }
        {
            let tab = &mut app.tabs[tab_index];
            if stacked {
                if let Some(grid_pane) = tab.grid.get_mut(cell)
                    && let Some(pos) = grid_pane.panes.iter().position(|id| *id == active)
                {
                    grid_pane.panes.remove(pos);
                    grid_pane.active = grid_pane.active.min(grid_pane.panes.len() - 1);
                }
            } else {
                let _ = tab.grid.close(cell);
            }
        }
        self.to_float(active, rect, None);
        app.relayout();
        app.toast("floating pane (the same bind embeds it again)");
    }

    /// Puts a floating pane back into the active tab's grid and drops its float.
    ///
    /// The float has no cell of its own, so `tab.focused()` is `None` while it
    /// holds the keys: the pane then splits beside any cell, and a grid left
    /// without one is rebuilt around it. The pane is focused afterwards, so the
    /// keys stay in it.
    fn embed_into_grid(&mut self, pane: PaneId, app: &mut AppState) {
        self.floating.retain(|float| float.pane != pane);
        self.focused_float = None;
        let tab = &mut app.tabs[app.active_tab];
        let target = tab
            .focused()
            .or_else(|| tab.grid.iter().next().map(|(cell, _)| *cell));
        match target {
            Some(target) => {
                let _ = tab
                    .grid
                    .split(pane_grid::Axis::Vertical, target, GridPane::single(pane));
            }
            None => tab.grid = pane_grid::State::new(GridPane::single(pane)).0,
        }
        if let Some(index) = tab.index_of(pane) {
            tab.active = index;
        }
        app.toast("floating pane embedded");
        app.relayout();
    }

    /// Hides or shows the focused floating pane.
    ///
    /// Hiding the float that holds the keys moves the tab's focus to a tiled
    /// cell, so typing cannot land in a pane that is not drawn.
    pub fn toggle_hide_float(&mut self, app: &mut AppState) {
        let Some(active) = active_pane_id(app) else {
            return;
        };
        let Some(index) = self.floating.iter().position(|float| float.pane == active) else {
            app.toast("no floating pane here (float one first)");
            return;
        };
        self.floating[index].hidden = !self.floating[index].hidden;
        let hidden = self.floating[index].hidden;
        if hidden {
            let tiled = app.tabs[app.active_tab].grid.iter().find_map(|(_, cell)| {
                let id = cell.active_id()?;
                (!self.is_floating(id)).then_some(id)
            });
            if let Some(index) = tiled.and_then(|id| app.tabs[app.active_tab].index_of(id)) {
                app.focus(index);
            }
        }
        app.toast(if hidden {
            "floating pane hidden"
        } else {
            "floating pane shown"
        });
    }

    /// Focuses the next floating pane of the active tab, showing it if it was hidden.
    ///
    /// Only floats whose pane the active tab still holds are candidates, so a
    /// float left behind by another tab never takes the keys. The chosen float
    /// is raised above every other float.
    pub fn cycle_float(&mut self, app: &mut AppState) {
        let candidates: Vec<usize> = {
            let tab = &app.tabs[app.active_tab];
            self.floating
                .iter()
                .enumerate()
                .filter(|(_, float)| tab.index_of(float.pane).is_some())
                .map(|(index, _)| index)
                .collect()
        };
        if candidates.is_empty() {
            app.toast("no floating panes");
            return;
        }
        let current = active_pane_id(app)
            .and_then(|id| self.floating.iter().position(|float| float.pane == id));
        let next = match current.and_then(|index| candidates.iter().position(|&i| i == index)) {
            Some(pos) => candidates[(pos + 1) % candidates.len()],
            None => candidates[0],
        };
        self.next_z_index += 1;
        let z = self.next_z_index;
        let float = &mut self.floating[next];
        float.hidden = false;
        float.z_index = z;
        let pane = float.pane;
        self.focused_float = Some(next);
        if let Some(index) = app.tabs[app.active_tab].index_of(pane) {
            app.focus(index);
        }
        app.toast(format!("floating pane {}", next + 1));
    }

    /// Drops the floats of panes that have left the workspace, keeping the focus
    /// index pointing at the same float it named before.
    pub fn forget_panes(&mut self, gone: &[PaneId]) {
        let focused = self.focused_float_id();
        self.floating.retain(|float| !gone.contains(&float.pane));
        self.focused_float =
            focused.and_then(|id| self.floating.iter().position(|float| float.pane == id));
    }

    /// Re-attaches a floating pane back into the pane grid, returning its stored layout origin if tracked.
    pub fn embed(&mut self, pane: PaneId) -> Option<FloatOrigin> {
        let pos = self.floating.iter().position(|f| f.pane == pane)?;
        let removed = self.floating.remove(pos);
        if self.focused_float == Some(pos) {
            self.focused_float = if self.floating.is_empty() {
                None
            } else {
                Some(pos.min(self.floating.len() - 1))
            };
        } else if let Some(idx) = self.focused_float {
            if idx > pos {
                self.focused_float = Some(idx - 1);
            }
        }
        removed.origin
    }

    /// Toggles the hidden state of a floating pane (Zellij-style `e`).
    ///
    /// Returns the updated hidden state, or `None` if the pane is not floating.
    pub fn toggle_hide(&mut self, pane: PaneId) -> Option<bool> {
        let float = self.floating.iter_mut().find(|f| f.pane == pane)?;
        float.hidden = !float.hidden;
        Some(float.hidden)
    }

    /// Hides the currently focused floating pane.
    pub fn hide_focused(&mut self) -> Option<PaneId> {
        let idx = self.focused_float?;
        let float = self.floating.get_mut(idx)?;
        float.hidden = true;
        Some(float.pane)
    }

    /// Reveals a specific floating pane by clearing its hidden flag and raising its z-index.
    pub fn reveal(&mut self, pane: PaneId) -> bool {
        if let Some(pos) = self.floating.iter().position(|f| f.pane == pane) {
            self.floating[pos].hidden = false;
            self.next_z_index += 1;
            self.floating[pos].z_index = self.next_z_index;
            self.focused_float = Some(pos);
            true
        } else {
            false
        }
    }

    /// Translates a floating pane by `(delta_x, delta_y)`, clamping it within window dimensions.
    pub fn move_float(&mut self, pane: PaneId, delta_x: f32, delta_y: f32, window: Size) {
        if let Some(float) = self.find_float_mut(pane) {
            float.rect.x += delta_x;
            float.rect.y += delta_y;
            float.rect = clamp_rect_to_window(float.rect, window);
        }
    }

    /// Resizes a floating pane by `(delta_w, delta_h)`, clamping it within window dimensions.
    pub fn resize_float(&mut self, pane: PaneId, delta_w: f32, delta_h: f32, window: Size) {
        if let Some(float) = self.find_float_mut(pane) {
            float.rect.width = (float.rect.width + delta_w).max(MIN_FLOAT_WIDTH);
            float.rect.height = (float.rect.height + delta_h).max(MIN_FLOAT_HEIGHT);
            float.rect = clamp_rect_to_window(float.rect, window);
        }
    }
}

/// Clamps a rectangle to fit completely within bounding limits.
pub fn clamp_rect(rect: Rectangle, bounds: Rectangle) -> Rectangle {
    let min_w = MIN_FLOAT_WIDTH.min(bounds.width);
    let min_h = MIN_FLOAT_HEIGHT.min(bounds.height);
    let width = rect.width.clamp(min_w, bounds.width.max(min_w));
    let height = rect.height.clamp(min_h, bounds.height.max(min_h));
    let max_x = (bounds.x + bounds.width - width).max(bounds.x);
    let max_y = (bounds.y + bounds.height - height).max(bounds.y);
    let x = rect.x.clamp(bounds.x, max_x);
    let y = rect.y.clamp(bounds.y, max_y);
    Rectangle {
        x,
        y,
        width,
        height,
    }
}

/// Clamps a floating pane rectangle within window dimensions.
pub fn clamp_rect_to_window(rect: Rectangle, window: Size) -> Rectangle {
    clamp_rect(
        rect,
        Rectangle {
            x: 0.0,
            y: 0.0,
            width: window.width,
            height: window.height,
        },
    )
}

/// Clamps a floating pane rectangle within the content area (between tab bar and status bar).
pub fn clamp_rect_to_content(rect: Rectangle, window: Size) -> Rectangle {
    let top = TAB_BAR_H;
    let bottom = STATUS_BAR_H;
    let height = (window.height - top - bottom).max(0.0);
    clamp_rect(
        rect,
        Rectangle {
            x: 0.0,
            y: top,
            width: window.width,
            height,
        },
    )
}

/// Computes overlay coordinates for a given geometry preset and window size.
pub fn compute_overlay_rect(geometry: &ScratchpadGeometry, window: Size) -> Rectangle {
    geometry.compute_rect(window)
}

/// Structural equality comparison helper for [`FloatOrigin`].
pub fn float_origins_eq(a: &FloatOrigin, b: &FloatOrigin) -> bool {
    match (a, b) {
        (FloatOrigin::Root, FloatOrigin::Root) => true,
        (FloatOrigin::Stack { path: p1 }, FloatOrigin::Stack { path: p2 }) => p1 == p2,
        (
            FloatOrigin::Split {
                parent: p1,
                side: s1,
                dir: d1,
                ratio: r1,
            },
            FloatOrigin::Split {
                parent: p2,
                side: s2,
                dir: d2,
                ratio: r2,
            },
        ) => p1 == p2 && s1 == s2 && d1 == d2 && (r1 - r2).abs() < 1e-4,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostwave::layout::SplitDir;

    #[test]
    fn test_scratchpad_toggle_state() {
        let mut state = ScratchpadState::new();
        assert!(!state.is_open());
        assert_eq!(state.pane_id(), None);
        assert!(!state.has_keyboard_focus());

        let pane = PaneId(42);
        state.scratchpad_pane = Some(pane);

        assert!(state.toggle_state());
        assert!(state.is_open());
        assert!(
            !state.has_keyboard_focus(),
            "opening the flag alone does not take the keys"
        );

        state.keyboard_focus = true;
        assert!(state.has_keyboard_focus());

        assert!(!state.toggle_state());
        assert!(!state.is_open());
        assert!(
            !state.keyboard_focus,
            "hiding the scratchpad gives the keys back to the layout"
        );

        assert!(state.toggle_state());
        assert!(state.is_open());
        assert!(
            state.floating.is_empty(),
            "the scratchpad is not a float; floats belong to layout panes"
        );
    }

    #[test]
    fn test_floating_rect_clamping_within_window_bounds() {
        let win = Size::new(800.0, 600.0);

        let neg_rect = Rectangle {
            x: -120.0,
            y: -50.0,
            width: 300.0,
            height: 200.0,
        };
        let clamped_neg = clamp_rect_to_window(neg_rect, win);
        assert_eq!(clamped_neg.x, 0.0);
        assert_eq!(clamped_neg.y, 0.0);
        assert_eq!(clamped_neg.width, 300.0);
        assert_eq!(clamped_neg.height, 200.0);

        let overflow_rect = Rectangle {
            x: 700.0,
            y: 500.0,
            width: 300.0,
            height: 200.0,
        };
        let clamped_overflow = clamp_rect_to_window(overflow_rect, win);
        assert_eq!(clamped_overflow.x, 500.0);
        assert_eq!(clamped_overflow.y, 400.0);
        assert_eq!(clamped_overflow.width, 300.0);
        assert_eq!(clamped_overflow.height, 200.0);

        let small_rect = Rectangle {
            x: 100.0,
            y: 100.0,
            width: 20.0,
            height: 10.0,
        };
        let clamped_small = clamp_rect_to_window(small_rect, win);
        assert!(clamped_small.width >= MIN_FLOAT_WIDTH);
        assert!(clamped_small.height >= MIN_FLOAT_HEIGHT);

        let content_rect = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 300.0,
            height: 200.0,
        };
        let clamped_content = clamp_rect_to_content(content_rect, win);
        assert_eq!(clamped_content.y, TAB_BAR_H);
        assert!(clamped_content.y + clamped_content.height <= win.height - STATUS_BAR_H);
    }

    #[test]
    fn test_float_hiding_and_revealing() {
        let mut state = ScratchpadState::new();
        let p1 = PaneId(1);
        let p2 = PaneId(2);
        let rect = Rectangle {
            x: 10.0,
            y: 10.0,
            width: 200.0,
            height: 150.0,
        };

        state.to_float(p1, rect, None);
        state.to_float(p2, rect, None);

        assert!(!state.find_float(p1).unwrap().hidden);
        assert!(!state.find_float(p2).unwrap().hidden);

        assert_eq!(state.toggle_hide(p1), Some(true));
        assert!(state.find_float(p1).unwrap().hidden);
        assert!(!state.find_float(p2).unwrap().hidden);

        assert_eq!(state.toggle_hide(p1), Some(false));
        assert!(!state.find_float(p1).unwrap().hidden);

        state.toggle_hide(p1);
        assert!(state.find_float(p1).unwrap().hidden);

        assert!(state.reveal(p1));
        assert!(!state.find_float(p1).unwrap().hidden);
    }

    #[test]
    fn test_reembed_origin_tracking() {
        let mut state = ScratchpadState::new();
        let rect = Rectangle {
            x: 20.0,
            y: 20.0,
            width: 400.0,
            height: 300.0,
        };

        let p1 = PaneId(101);
        state.to_float(p1, rect, Some(FloatOrigin::Root));
        assert!(state.is_floating(p1));
        let origin1 = state.embed(p1);
        assert!(matches!(origin1, Some(FloatOrigin::Root)));
        assert!(!state.is_floating(p1));

        let p2 = PaneId(102);
        let split_origin = FloatOrigin::Split {
            parent: vec![0, 1],
            side: 1,
            dir: SplitDir::Vertical,
            ratio: 0.45,
        };
        state.to_float(p2, rect, Some(split_origin.clone()));
        let origin2 = state.embed(p2);
        assert!(origin2.is_some());
        assert!(float_origins_eq(&origin2.unwrap(), &split_origin));
        assert!(!state.is_floating(p2));

        let p3 = PaneId(103);
        let stack_origin = FloatOrigin::Stack {
            path: vec![1, 0, 1],
        };
        state.to_float(p3, rect, Some(stack_origin.clone()));
        let origin3 = state.embed(p3);
        assert!(origin3.is_some());
        assert!(float_origins_eq(&origin3.unwrap(), &stack_origin));

        assert!(state.embed(PaneId(999)).is_none());
    }

    #[test]
    fn test_geometry_overlay_computation() {
        let win = Size::new(1000.0, 800.0);

        let centered = ScratchpadGeometry::Centered {
            width_ratio: 0.8,
            height_ratio: 0.6,
        };
        let r1 = compute_overlay_rect(&centered, win);
        assert!((r1.width - 800.0).abs() < 0.01);
        assert!((r1.height - 480.0).abs() < 0.01);
        assert!((r1.x - 100.0).abs() < 0.01);
        assert!((r1.y - 160.0).abs() < 0.01);

        let top_drawer = ScratchpadGeometry::TopDrawer {
            width_ratio: 0.9,
            height_ratio: 0.5,
            top_offset: 20.0,
        };
        let r2 = compute_overlay_rect(&top_drawer, win);
        assert!((r2.width - 900.0).abs() < 0.01);
        assert!((r2.height - 362.0).abs() < 0.01);
        assert!((r2.x - 50.0).abs() < 0.01);
        assert!((r2.y - 50.0).abs() < 0.01);
    }

    #[test]
    fn test_revealing_a_float_raises_it_above_the_others() {
        let mut state = ScratchpadState::new();
        let p1 = PaneId(10);
        let p2 = PaneId(20);
        let rect = Rectangle::new(Point::new(10.0, 10.0), Size::new(200.0, 150.0));

        state.to_float(p1, rect, None);
        state.to_float(p2, rect, None);

        let z1 = state.find_float(p1).unwrap().z_index;
        let z2 = state.find_float(p2).unwrap().z_index;
        assert!(z2 > z1, "the later float starts on top");

        assert!(state.reveal(p1));
        let raised = state.find_float(p1).unwrap().z_index;
        assert!(raised > z2, "revealing a float puts it above every other");
        assert_eq!(state.focused_float_id(), Some(p1));
    }

    #[test]
    fn test_move_and_resize_float_clamping() {
        let mut state = ScratchpadState::new();
        let win = Size::new(1000.0, 800.0);
        let pane = PaneId(1);
        let rect = Rectangle {
            x: 100.0,
            y: 100.0,
            width: 300.0,
            height: 200.0,
        };
        state.to_float(pane, rect, None);

        state.move_float(pane, 50.0, 30.0, win);
        let f = state.find_float(pane).unwrap();
        assert_eq!(f.rect.x, 150.0);
        assert_eq!(f.rect.y, 130.0);

        state.move_float(pane, 2000.0, 2000.0, win);
        let f = state.find_float(pane).unwrap();
        assert_eq!(f.rect.x, 700.0);
        assert_eq!(f.rect.y, 600.0);

        state.resize_float(pane, 50.0, 50.0, win);
        let f = state.find_float(pane).unwrap();
        assert!(f.rect.width <= win.width);
        assert!(f.rect.height <= win.height);
    }

    use crate::app::AppState;
    use ghostwave::config::Config;

    /// A workspace with one shell pane in the suite's isolated data dir.
    fn workspace() -> AppState {
        let config = Config::load();
        let cell = crate::pane::cell_dims(crate::FONT_BYTES, config.font_size, config.row_gap);
        AppState::new(config, cell, Size::new(1200.0, 800.0)).expect("a workspace")
    }

    /// The float toggle as the action loop runs it, splitting the two mutable
    /// borrows with the same `mem::take`.
    fn toggle_float(state: &mut AppState) {
        let mut scratchpad = std::mem::take(&mut state.scratchpad);
        scratchpad.toggle_float_pane(state);
        state.scratchpad = scratchpad;
    }

    fn pane_id(state: &AppState, index: usize) -> PaneId {
        state.tabs[0].entry(index).expect("a pane").id()
    }

    fn in_grid(state: &AppState, id: PaneId) -> bool {
        state.tabs[0].grid.iter().any(|(_, cell)| cell.contains(id))
    }

    #[test]
    fn float_and_embed_round_trip_keeps_pane_in_grid() {
        let _guard = crate::ui_session::test_lock();
        let mut state = workspace();
        state.split(SplitDir::Vertical).expect("a second pane");
        let floated = pane_id(&state, 0);
        state.tabs[0].active = 0;

        toggle_float(&mut state);
        assert!(
            state.scratchpad.is_floating(floated),
            "the pane did not become a float"
        );
        assert!(!in_grid(&state, floated), "the float is still in the grid");

        toggle_float(&mut state);
        assert!(
            state.scratchpad.floating.is_empty(),
            "the pane was not embedded"
        );
        assert!(
            in_grid(&state, floated),
            "the pane did not return to the grid"
        );
    }

    #[test]
    fn floating_sole_pane_is_rejected_without_duplication() {
        let _guard = crate::ui_session::test_lock();
        let mut state = workspace();
        let only = pane_id(&state, 0);

        toggle_float(&mut state);

        assert!(
            state.scratchpad.floating.is_empty(),
            "the only pane of the tab was floated"
        );
        assert_eq!(state.tabs[0].grid.len(), 1, "the only grid cell was closed");
        assert!(in_grid(&state, only), "the sole pane left the grid");
    }

    #[test]
    fn floating_stacked_pane_preserves_siblings() {
        let _guard = crate::ui_session::test_lock();
        let mut state = workspace();
        state.split_stacked().expect("a stacked pane");
        let sibling = pane_id(&state, 0);
        let stacked = pane_id(&state, 1);

        toggle_float(&mut state);

        assert!(
            state.scratchpad.is_floating(stacked),
            "the stacked pane did not float"
        );
        assert!(
            in_grid(&state, sibling),
            "floating one member dropped its stacked sibling"
        );
        assert!(
            !in_grid(&state, stacked),
            "the float still holds a grid cell"
        );
    }

    #[test]
    fn break_pane_on_single_pane_tab_is_noop() {
        let _guard = crate::ui_session::test_lock();
        let mut state = workspace();

        state.break_pane();

        assert_eq!(state.tabs.len(), 1, "a tab was created from the only pane");
        assert!(state.active_pane().is_some(), "the tab lost its only pane");
    }
}
