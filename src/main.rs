//! ghostwave on iced: a tab of terminal panes laid out by iced's `pane_grid`,
//! painted on one clipped canvas, with pane frames, labels, click-to-focus and
//! wheel scrollback.

use ghostwave::config::Config;
use ghostwave::keymap::{Action, Mode};
use ghostwave::ui_fonts;
use iced::{
    Background, Element, Fill, Length, Padding, Point, Size, Subscription, Task, keyboard,
    widget::{Stack, pane_grid},
};
use libghostty_vt::key;

pub mod ai;
mod app;
mod autosave;
pub mod chrome_widgets;
#[allow(dead_code)]
mod grid_session;
mod input;
mod keys;
mod measure;
pub mod palette;
mod pane;
mod pane_canvas;
mod panes_grid;
pub mod preview;
mod pty_bridge;
mod remote;
pub mod scratchpad;
pub mod search_overlay;
pub mod sessions_overlay;
mod tick;
mod ui_config;
mod ui_session;
pub mod visualizer;

use app::AppState;
use pane::PaneEntry;

/// Whether `GHOST_ICED_DEBUG` is set, read once: the mouse, paint and visualizer
/// paths all ask, and the flag cannot change under a running process.
pub(crate) fn debug_trace() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var_os("GHOST_ICED_DEBUG").is_some())
}

/// Whether `GHOSTWAVE_DEBUG_CURSOR` is set, read once, for the same reason.
pub(crate) fn debug_cursor() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var_os("GHOSTWAVE_DEBUG_CURSOR").is_some())
}

/// The link under a Ctrl+left-press, if the press landed on one; `None` for every
/// other event, so the caller forwards it to the pane unchanged.
fn ctrl_clicked_link(
    pane: &mut pane::Pane,
    rect: ghostwave::layout::Rect,
    ev: ghostwave::term::MouseEv,
    mods: libghostty_vt::key::Mods,
    cell: ghostwave::term::CellDims,
    padding: f32,
) -> Option<String> {
    let left_press = matches!(
        ev.kind,
        ghostwave::term::MouseEvKind::Press(libghostty_vt::mouse::Button::Left)
    );
    if !left_press || !mods.contains(libghostty_vt::key::Mods::CTRL) {
        return None;
    }
    let libghostty_vt::terminal::Point::Viewport(at) =
        pane.term.grid_point(ev.x, ev.y, rect, cell, padding)
    else {
        return None;
    };
    pane.term.link_at_cell(at.y, at.x).map(|(target, _, _)| target)
}

/// Cell metrics are measured from it and the canvas draws text with it.
pub const FONT_BYTES: &[u8] = ui_fonts::PRIMARY_BYTES;

/// Replaced by the first `resize_events` message.
const START_WINDOW: Size = Size::new(1200.0, 800.0);

/// Events the iced runtime delivers, plus the mouse events the canvas synthesizes.
#[derive(Clone, Debug)]
pub enum Message {
    /// Carries pty output already coalesced by the pane's reader thread.
    Output {
        /// The pane's own identity, not its position — see [`pane::PaneId`].
        id: pane::PaneId,
        data: Vec<u8>,
    },
    /// Signals that a pane's child exited or its pty errored out.
    Exited { id: pane::PaneId, reason: String },
    /// Carries the new window size; every pane's grid follows from it.
    Resized(Size),
    /// The window's device-pixel ratio, from the compositor.
    Scaled(f32),
    /// Advances the wave and expires the toast; subscribed only while something
    /// is actually animating.
    Tick,
    /// Writes the session file; published by the background autosave thread.
    Autosave,
    /// Offers every idle terminal one bounded scrollback-compression step;
    /// published by its own ticker, which runs even when the animation tick is
    /// `Off`.
    CompressTick,
    /// The window manager asked the window to close.
    CloseRequested(iced::window::Id),
    /// Focuses the tab whose chip was clicked in the tab bar.
    FocusTab(usize),
    /// The inline tab-rename field's text changed.
    RenameInput(String),
    /// The inline tab-rename field was submitted.
    RenameConfirm,
    /// Focuses a pane by its tab-local index.
    FocusPane(usize),
    /// Takes the keyboard for the scratchpad overlay without touching the layout's
    /// focus: published when the overlay is clicked.
    FocusScratchpad,
    /// A pane-local mouse event: forwarded into the application (when it tracks
    /// the mouse) or into selection / viewport scrolling.
    Mouse {
        tab: usize,
        /// The pane's identity. Not its index: the index is resolved only when
        /// the message is handled, by which point the layout may have changed.
        pane: pane::PaneId,
        ev: ghostwave::term::MouseEv,
        /// Modifier state for the pane's encoder; iced's mouse events do not
        /// carry it.
        mods: libghostty_vt::key::Mods,
    },
    /// Dispatches a key press through [`keys::keypress`] and then
    /// [`input::key_press`], or [`input::repeat`] when the platform repeated it.
    KeyDown {
        key: keyboard::Key,
        physical: keyboard::key::Physical,
        modifiers: keyboard::Modifiers,
        text: Option<String>,
        /// The platform generated this one because the key is held down.
        repeat: bool,
    },
    /// Matters only to a pane: the kitty keyboard protocol lets an application ask
    /// for release events, and a modal bind must not leak its release into the shell.
    KeyUp {
        key: keyboard::Key,
        physical: keyboard::key::Physical,
        modifiers: keyboard::Modifiers,
    },
    /// The pane-grid layer's split drag: the split's new ratio, in `[0, 1]`.
    GridResize { split: pane_grid::Split, ratio: f32 },
    /// The pane-grid layer's pane drag: picked, dropped or cancelled.
    GridDrag(pane_grid::DragEvent),
    /// A message from the command palette overlay.
    Palette(palette::PaletteMessage),
    /// A message from the scrollback search overlay.
    Search(search_overlay::SearchMessage),
    /// A message from the named-session picker.
    Sessions(sessions_overlay::SessionsMessage),
    /// A message from an AI chat pane's own widgets: its prompt input, its send
    /// button, its clear button.
    Ai {
        /// The pane's own identity, not its position.
        id: pane::PaneId,
        msg: ai::AiMessage,
    },
    /// Fallback font bytes discovered and parsed on a background thread after
    /// launch, ready to register with iced's font database.
    FallbacksReady(std::sync::Arc<std::sync::Mutex<Option<Vec<Vec<u8>>>>>),
    /// A message no handler acts on: for a widget that must emit one but whose value
    /// is owned elsewhere.
    Noop,
}

struct App {
    state: AppState,
}

/// Whether the synthetic self-test drag has already run.
static SELF_TEST_DRAG_DONE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether the visualizer pane has already been opened by the debug hook.
static VIZ_OPENED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl App {
    fn new(config: Config) -> (Self, Task<Message>) {
        let cell = pane::cell_dims(ui_fonts::primary_bytes(), config.font_size, config.row_gap);
        let state =
            AppState::new_or_restore(config, cell, START_WINDOW).expect("spawn the first pane");
        eprintln!(
            "[ghostwave] cell {:.2}x{:.1} px, baseline {:.1}, theme {}, frames {}, session '{}', tab '{}' with {} pane(s)",
            cell.w,
            cell.h,
            cell.baseline,
            state.theme.name,
            state.show_frames,
            state.current_session,
            state.current().name,
            state.current().panes.iter().filter(|p| p.is_some()).count()
        );
        let scale = iced::window::latest()
            .and_then(|id| iced::window::scale_factor(id))
            .map(Message::Scaled);
        let fallbacks = load_fallbacks_async();

        (Self { state }, Task::batch([scale, fallbacks]))
    }

    fn title(&self) -> String {
        let tab = self.state.current();
        if let Some(content) = tab.entry(tab.active).and_then(PaneEntry::content) {
            return format!("{} — ghostwave", content.label());
        }
        if self.state.config.dynamic_title != crate::ui_config::DynamicTitleMode::Off {
            if let Some(pane) = tab.pane(tab.active) {
                let guard = pane.lock().unwrap();
                let title = guard.cached_title();
                if !title.is_empty() {
                    return format!("{title} — ghostwave");
                }
            }
        }
        "ghostwave (iced)".to_string()
    }

    /// Drives one synthetic drag through the normal mouse path, so the selection
    /// painter can be exercised without a pointer at the window. Enabled by
    /// `GHOST_ICED_SELFTEST`.
    fn self_test_drag(&mut self) {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| std::env::var_os("GHOST_ICED_SELFTEST").is_some())
            || SELF_TEST_DRAG_DONE.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let button = libghostty_vt::mouse::Button::Left;
        let tab = self.state.active_tab;
        let mods = keys::current_mods();
        for (index, y0) in [(0usize, 300.0f32), (1, 600.0)] {
            let pane = match self.state.pane_mut(self.state.active_tab, index) {
                Some(pane) => pane.lock().unwrap().id,
                None => continue,
            };
            let ev = |kind: ghostwave::term::MouseEvKind,
                      x: f32,
                      y: f32,
                      any_pressed: bool,
                      button_down: Option<libghostty_vt::mouse::Button>| {
                Message::Mouse {
                    tab,
                    pane,
                    ev: ghostwave::term::MouseEv {
                        kind,
                        x,
                        y,
                        any_pressed,
                        button_down,
                    },
                    mods,
                }
            };
            let _ = self.update(ev(
                ghostwave::term::MouseEvKind::Press(button),
                60.0,
                y0,
                false,
                None,
            ));
            for step in 1..=12 {
                let step = step as f32;
                let _ = self.update(ev(
                    ghostwave::term::MouseEvKind::Motion,
                    60.0 + step * 30.0,
                    y0 + step * 14.0,
                    true,
                    Some(button),
                ));
            }
            let _ = self.update(ev(
                ghostwave::term::MouseEvKind::Release(button),
                420.0,
                y0 + 168.0,
                true,
                Some(button),
            ));
            eprintln!("[ghostwave] selftest drag finished in pane {pane:?}");
        }
    }

    /// Opens the visualizer pane once, so its canvas can be exercised without a
    /// pointer or key injection at the window. Enabled by `GHOST_ICED_VIZ`.
    fn open_visualizer_once(&mut self) {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| std::env::var_os("GHOST_ICED_VIZ").is_some())
            || VIZ_OPENED.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        input::execute(&mut self.state, Action::Ghostwave);
        eprintln!("[ghostwave] viz hook: visualizer pane opened");
    }

    /// Opens a Ctrl+clicked link: a URL in the browser, anything else through
    /// the app's own preview pane.
    fn open_link(&mut self, target: String) {
        if target.starts_with("http://") || target.starts_with("https://") {
            let spawned = std::process::Command::new("xdg-open")
                .arg(&target)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            if let Err(e) = spawned {
                self.state.toast(format!("could not open {target}: {e}"));
            }
            return;
        }
        input::execute(&mut self.state, Action::OpenFile(target));
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let mut follow = Task::none();
        match message {
            Message::Output { id, data } => {
                if let Some(pane) = self.state.pane_by_id(id) {
                    let (total, current) = {
                        let mut guard = pane.lock().unwrap();
                        guard.ingest(&data);
                        guard.refresh_search();
                        (guard.term.search.matches.len(), guard.term.search.current)
                    };
                    self.state.pty_activity = true;
                    self.state.sync_auto_theme();
                    if let Some(search) = self.state.search.as_mut() {
                        search.set_total_matches(total);
                        search.set_match_index(current);
                    }
                }
            }
            Message::Exited { id, reason } => {
                if let Some(pane) = self.state.pane_by_id(id) {
                    pane.lock().unwrap().exited(&reason);
                }
            }
            Message::Resized(size) => self.state.set_window(size),
            Message::Scaled(scale) => self.state.set_scale(scale),
            Message::Tick => {
                self.open_visualizer_once();
                self.self_test_drag();
                self.state.tick()
            }
            Message::Autosave => ui_session::save(&self.state),
            Message::CompressTick => self.state.compress_idle_step(),
            Message::CloseRequested(_) => self.state.quit = true,
            Message::FocusTab(index) => {
                if index < self.state.tabs.len() {
                    self.state.goto_tab(index);
                    if matches!(self.state.mode, Mode::RenameTab | Mode::RenamePane) {
                        self.state.mode = Mode::Normal;
                    }
                }
            }
            Message::RenameInput(text) => {
                if self.state.mode == ghostwave::keymap::Mode::RenameTab {
                    self.state.rename_buf = text;
                }
            }
            Message::RenameConfirm => input::execute(&mut self.state, Action::ConfirmRename),
            Message::FocusPane(index) => self.state.focus(index),
            Message::FocusScratchpad => {
                if self.state.scratchpad.is_open() {
                    self.state.scratchpad.keyboard_focus = true;
                }
            }
            Message::Mouse {
                tab,
                pane,
                ev,
                mods,
            } => {
                if let Some(pane_ref) = self.state.pane_by_id(pane) {
                    let mut guard = pane_ref.lock().unwrap();
                    if debug_trace() {
                        eprintln!(
                            "[ghostwave] mouse tab {tab} pane {pane:?} {:?} x {:.1} y {:.1} button_down {:?}",
                            ev.kind, ev.x, ev.y, ev.button_down
                        );
                    }
                    let (w, h) = guard
                        .last_bounds
                        .map(|b| (b.width, b.height))
                        .unwrap_or_else(|| {
                            (
                                guard.term.cols as f32 * self.state.cell.w,
                                guard.term.rows as f32 * self.state.cell.h,
                            )
                        });
                    let rect = ghostwave::layout::Rect {
                        x: 0.0,
                        y: 0.0,
                        w,
                        h,
                    };
                    let link = ctrl_clicked_link(&mut guard, rect, ev, mods, self.state.cell, self.state.config.padding);
                    if link.is_none() {
                        guard.mouse_event(rect, self.state.cell, self.state.config.padding, ev, mods);
                    }
                    drop(guard);
                    if let Some(target) = link {
                        self.open_link(target);
                    }
                }
            }
            Message::KeyDown {
                key,
                physical,
                modifiers,
                text,
                repeat,
            } => {
                keys::note_modifiers(modifiers);
                let before = self.overlay_selection();
                if !self.overlay_key(&key, modifiers, text.as_deref()) {
                    if let Some(kp) = keys::keypress(&key, physical, modifiers, text.as_deref()) {
                        if repeat {
                            input::repeat(&mut self.state, kp);
                        } else {
                            input::key_press(&mut self.state, kp, key::Action::Press);
                        }
                    }
                }
                if before != self.overlay_selection() {
                    follow = self.follow_overlay_selection();
                }
            }
            Message::KeyUp {
                key,
                physical,
                modifiers,
            } => {
                keys::note_modifiers(modifiers);
                if !self.overlay_open() {
                    if let Some(kp) = keys::keypress(&key, physical, modifiers, None) {
                        input::key_release(&mut self.state, kp);
                    }
                }
            }
            Message::GridResize { split, ratio } => self.state.grid_resize(split, ratio),
            Message::GridDrag(event) => self.state.grid_drag(event),
            Message::Palette(message) => {
                if let Some(palette) = self.state.palette.as_mut() {
                    match palette.update(message) {
                        Some(palette::PaletteAction::Execute(action)) => {
                            self.state.palette = None;
                            input::execute(&mut self.state, action);
                        }
                        Some(palette::PaletteAction::Close) => self.state.palette = None,
                        None => {}
                    }
                }
            }
            Message::Search(message) => {
                let closing = matches!(message, search_overlay::SearchMessage::Close);
                let pane = self.state.input_pane();
                let mut term = pane.as_ref().map(|pane| pane.lock().unwrap());
                if let Some(search) = self.state.search.as_mut() {
                    search.update_with_term(message, term.as_mut().map(|guard| &mut guard.term));
                }
                if let Some(guard) = term.as_mut() {
                    guard.refresh_search();
                    let matches = guard.term.search.matches.len();
                    let current = guard.term.search.current;
                    if let Some(search) = self.state.search.as_mut() {
                        search.set_total_matches(matches);
                        search.set_match_index(current);
                    }
                }
                if closing {
                    self.state.search = None;
                    self.state.mode = ghostwave::keymap::Mode::Normal;
                }
            }
            Message::Ai { id, msg } => {
                if let Some(content) = self.state.content_by_id_mut(id) {
                    if let Some(ai) = content.as_ai_mut() {
                        ai.update(msg);
                        ai.poll();
                    }
                }
            }
            Message::Sessions(message) => ui_session::picker_message(&mut self.state, message),
            Message::FallbacksReady(slot) => {
                let fonts = slot
                    .lock()
                    .ok()
                    .and_then(|mut guard| guard.take())
                    .unwrap_or_default();
                if !fonts.is_empty() {
                    for tab in &self.state.tabs {
                        for handle in tab.term_handles() {
                            handle.lock().unwrap().term.force_repaint = true;
                        }
                    }
                    if let Some(handle) = self.state.scratchpad.pane_handle() {
                        handle.lock().unwrap().term.force_repaint = true;
                    }
                    follow = Task::batch(
                        fonts
                            .into_iter()
                            .map(|bytes| iced::font::load(bytes).map(|_| Message::Noop)),
                    );
                }
            }
            Message::Noop => {}
        }
        if self.state.quit {
            ui_session::save(&self.state);
            return iced::exit();
        }
        follow
    }

    /// The open list overlay's selected row and list length.
    fn overlay_selection(&self) -> Option<(usize, usize)> {
        if let Some(palette) = self.state.palette.as_ref() {
            return Some((palette.selected, palette.filtered_items().len()));
        }
        self.state
            .session_picker
            .as_ref()
            .map(|picker| (picker.selected, picker.entries.len()))
    }

    /// Scrolls the open list overlay so the row the keyboard just moved to stays
    /// in view. The offset is relative: a row's height is the widget's business.
    fn follow_overlay_selection(&self) -> Task<Message> {
        let (id, selected, len) = match &self.state.palette {
            Some(palette) => (
                palette.list_id.clone(),
                palette.selected,
                palette.filtered_items().len(),
            ),
            None => match &self.state.session_picker {
                Some(picker) => (
                    picker.list_id.clone(),
                    picker.selected,
                    picker.entries.len(),
                ),
                None => return Task::none(),
            },
        };
        let y = if len <= 1 {
            0.0
        } else {
            selected as f32 / (len - 1) as f32
        };
        iced::widget::operation::snap_to(
            id,
            iced::widget::operation::RelativeOffset {
                x: None,
                y: Some(y),
            },
        )
    }

    /// Whether an overlay currently owns the keyboard.
    fn overlay_open(&self) -> bool {
        self.state.palette.is_some()
            || self.state.search.is_some()
            || self.state.session_picker.is_some()
    }

    /// Routes a key to the open overlay, if any; returns whether one consumed it.
    ///
    /// Overlays are exclusive: panes get no key while one is up, and an unwanted key is dropped rather than falling through to the shell.
    fn overlay_key(
        &mut self,
        key: &keyboard::Key,
        modifiers: keyboard::Modifiers,
        text: Option<&str>,
    ) -> bool {
        if self.state.palette.is_some() {
            self.palette_key(key, modifiers, text);
            return true;
        }
        if self.state.search.is_some() {
            self.search_key(key, modifiers, text);
            return true;
        }
        if self.state.session_picker.is_some() {
            self.sessions_key(key, modifiers);
            return true;
        }
        false
    }

    /// Applies a key to the command palette: navigation, submission and dismissal
    /// through the palette's own iced handler, text through its query.
    fn palette_key(
        &mut self,
        key: &keyboard::Key,
        modifiers: keyboard::Modifiers,
        text: Option<&str>,
    ) {
        let action = self
            .state
            .palette
            .as_mut()
            .and_then(|palette| palette.handle_iced_key(key, &modifiers));
        match action {
            Some(palette::PaletteAction::Execute(action)) => {
                self.state.palette = None;
                input::execute(&mut self.state, action);
            }
            Some(palette::PaletteAction::Close) => self.state.palette = None,
            None => {
                if let Some(palette) = self.state.palette.as_mut() {
                    if is_backspace(key) {
                        palette.backspace();
                    } else if let Some(c) = typed_char(text) {
                        palette.type_char(c);
                    }
                }
            }
        }
    }

    /// Applies a key to the search overlay through the module's own key map,
    /// driving the search actions so the overlay and the pane's search stay in
    /// step.
    fn search_key(
        &mut self,
        key: &keyboard::Key,
        modifiers: keyboard::Modifiers,
        text: Option<&str>,
    ) {
        match search_overlay::handle_key(key, modifiers) {
            Some(search_overlay::SearchMessage::Close) => {
                input::close_search(&mut self.state);
                self.state.mode = ghostwave::keymap::Mode::Normal;
            }
            Some(search_overlay::SearchMessage::NextMatch) => {
                input::execute(&mut self.state, Action::SearchNext)
            }
            Some(search_overlay::SearchMessage::PrevMatch) => {
                input::execute(&mut self.state, Action::SearchPrev)
            }
            Some(search_overlay::SearchMessage::ToggleCaseSensitive) => {
                input::execute(&mut self.state, Action::SearchToggleCase)
            }
            Some(search_overlay::SearchMessage::QueryChanged(_)) => {}
            None => {
                if is_backspace(key) {
                    input::search_backspace(&mut self.state);
                } else if let Some(c) = typed_char(text) {
                    input::search_push_char(&mut self.state, c);
                }
            }
        }
    }

    /// Applies a key to the session picker: the overlay's own key map decides what
    /// the key means, and the session module performs what it asks for.
    fn sessions_key(&mut self, key: &keyboard::Key, modifiers: keyboard::Modifiers) {
        if let Some(message) = sessions_overlay::handle_key(key, modifiers) {
            ui_session::picker_message(&mut self.state, message);
        }
    }

    /// Every visible float, bottom-to-top, each positioned at its own rect.
    ///
    /// A float's pane lives in the tab but has no grid cell; this full-size layer carries it at `position()` via padding (iced has no absolute positioning).
    fn float_layer(&self) -> Option<Element<'_, Message>> {
        let tab = self.state.current();
        let tab_index = self.state.active_tab;
        let mut floats: Vec<_> = self.state.scratchpad.visible_floats().collect();
        floats.sort_by_key(|float| float.z_index);

        let mut layers: Vec<Element<'_, Message>> = Vec::new();
        for float in floats {
            let Some(index) = tab.index_of(float.id()) else {
                continue;
            };
            let Some(handle) = tab.pane(index).cloned() else {
                continue;
            };
            layers.push(self.pane_layer(
                handle,
                float.id(),
                tab_index,
                index,
                float.position(),
                float.size(),
                Message::FocusPane(index),
            ));
        }

        (!layers.is_empty()).then(|| Stack::with_children(layers).into())
    }

    /// The scratchpad overlay, painted for every tab while it is open.
    ///
    /// The terminal is owned by the scratchpad state, not a tab, so this layer never resolves a tab's `panes`.
    fn scratchpad_layer(&self) -> Option<Element<'_, Message>> {
        let scratchpad = &self.state.scratchpad;
        if !scratchpad.is_open() {
            return None;
        }
        let handle = scratchpad.pane_handle()?.clone();
        let pane_id = scratchpad.pane_id()?;
        let rect = scratchpad.rect()?;
        Some(self.pane_layer(
            handle,
            pane_id,
            self.state.active_tab,
            // No tab-local index exists for the scratchpad; the canvas keeps this
            // field for its debug log only.
            usize::MAX,
            Point::new(rect.x, rect.y),
            Size::new(rect.width, rect.height),
            Message::FocusScratchpad,
        ))
    }

    /// One overlay pane — title bar plus terminal canvas — at `pos` and `size`.
    ///
    /// `tab_index` and `index` only tag mouse events and logs; pty messages are routed by `pane_id`.
    fn pane_layer(
        &self,
        handle: pane::SharedPane,
        pane_id: pane::PaneId,
        tab_index: usize,
        index: usize,
        pos: Point,
        size: Size,
        on_press: Message,
    ) -> Element<'_, Message> {
        use iced::widget::{Column, container, mouse_area, text};

        let theme = self.state.theme;
        let tracking = handle.lock().unwrap().mouse_tracking();
        let title = {
            let guard = handle.lock().unwrap();
            let cached = guard.cached_title();
            if cached.is_empty() {
                "float".to_string()
            } else {
                cached.to_string()
            }
        };
        let canvas = Element::new(panes_grid::PaneCanvas {
            tab: tab_index,
            pane: index,
            pane_id,
            handle,
            cell: self.state.cell,
            font_px: self.state.config.font_size,
            padding: self.state.config.padding,
            scale: self.state.scale,
            tracking,
            focused: true,
            theme,
        });
        let window = Column::with_children(vec![
            container(text(title).size(12.0).font(ui_fonts::primary()))
                .width(Fill)
                .padding([2.0, 6.0])
                .style(move |_theme| container::Style {
                    background: Some(Background::Color(pane_canvas::rgb(theme.tab_active))),
                    ..Default::default()
                })
                .into(),
            container(canvas)
                .width(Fill)
                .height(Fill)
                .style(move |_theme| container::Style {
                    border: iced::Border {
                        color: pane_canvas::rgb(theme.frame_active),
                        width: 2.0,
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .into(),
        ])
        .width(size.width)
        .height(size.height);
        container(mouse_area(window).on_press(on_press))
            .width(Fill)
            .height(Fill)
            .padding(Padding {
                top: pos.y,
                left: pos.x,
                ..Padding::ZERO
            })
            .into()
    }

    fn view(&self) -> Element<'_, Message> {
        let tab = self.state.current();
        let mouse_tracking: Vec<usize> = tab
            .panes
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let handle = entry.as_ref()?.term()?;
                handle.lock().unwrap().mouse_tracking().then_some(index)
            })
            .collect();
        let base = panes_grid::view(&self.state, mouse_tracking);
        let floats = self.float_layer();
        // The window is a column of bands — tab bar, panes, status bar. A Stack is
        // only for what pops up over them: floats, overlays and the toast.
        let main = iced::widget::Column::with_children(vec![
            chrome_widgets::tab_bar_for_state(&self.state),
            base,
            chrome_widgets::status_bar_for_state(&self.state),
        ])
        .width(Length::Fill)
        .height(Length::Fill);
        let mut layers: Vec<Element<'_, Message>> = Vec::new();
        if let Some(toast) = chrome_widgets::toast_for_state(&self.state) {
            layers.push(toast);
        }
        if let Some(floats) = floats {
            layers.push(floats);
        }
        if let Some(scratchpad) = self.scratchpad_layer() {
            layers.push(scratchpad);
        }
        if let Some(search) = self.state.search.as_ref() {
            layers.push(search_overlay::search_overlay_mapped(
                search,
                &self.state.theme,
                search_overlay::OverlayPosition::TopRight,
                Message::Search,
            ));
        }
        if let Some(picker) = self.state.session_picker.as_ref() {
            layers.push(sessions_overlay::view_mapped(
                picker,
                &self.state.theme,
                Message::Sessions,
            ));
        }
        if let Some(palette) = self.state.palette.as_ref() {
            layers.push(palette::view(palette, &self.state.theme).map(Message::Palette));
        }
        if layers.is_empty() {
            return main.into();
        }
        layers.insert(0, main.into());
        Stack::with_children(layers)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![
            iced::event::listen_with(key_listener),
            iced::window::resize_events().map(|(_id, size)| Message::Resized(size)),
            iced::window::events().filter_map(|(_id, event)| match event {
                iced::window::Event::Rescaled(scale) => Some(Message::Scaled(scale)),
                _ => None,
            }),
            iced::window::close_requests().map(Message::CloseRequested),
            autosave::subscription(),
        ];
        match self.state.tick_rate() {
            app::TickRate::Off => {}
            rate => subs.push(tick::subscription(rate)),
        }
        // Compression has its own low-rate ticker: the animation tick above is
        // not subscribed at all when the rate is `Off`, and an idle terminal is
        // exactly what needs its scrollback compressed.
        if self.state.has_term_panes() {
            subs.push(Subscription::run_with(
                app::compression::CompressTick,
                app::compression::stream,
            ));
        }
        for tab in &self.state.tabs {
            for handle in tab.term_handles() {
                let slot = { handle.lock().unwrap().rx.clone() };
                subs.push(Subscription::run_with(slot, pty_bridge::stream));
            }
        }
        // The scratchpad is in no tab, so its pty bridge is subscribed here.
        if let Some(handle) = self.state.scratchpad.pane_handle() {
            let slot = { handle.lock().unwrap().rx.clone() };
            subs.push(Subscription::run_with(slot, pty_bridge::stream));
        }
        Subscription::batch(subs)
    }
}

/// Whether the event is the Backspace key.
fn is_backspace(key: &keyboard::Key) -> bool {
    matches!(key, keyboard::Key::Named(keyboard::key::Named::Backspace))
}

/// The single printable character a key event produced, if it produced one.
///
/// A composed sequence (dead-key pair, IME pre-edit run) or a control character — Ctrl+C hands over `\u{3}` — is not text to type.
fn typed_char(text: Option<&str>) -> Option<char> {
    let mut chars = text?.chars();
    let c = chars.next()?;
    if chars.next().is_none() && !c.is_control() {
        Some(c)
    } else {
        None
    }
}

/// Key events are the only runtime events this front-end listens for; mouse input
/// goes through the canvas. An event a focused widget already consumed is dropped,
/// or a text field's character would arrive twice.
fn key_listener(
    event: iced::Event,
    status: iced::event::Status,
    _window: iced::window::Id,
) -> Option<Message> {
    if status == iced::event::Status::Captured {
        return None;
    }
    match event {
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            physical_key,
            modifiers,
            text,
            repeat,
            ..
        }) => Some(Message::KeyDown {
            key,
            physical: physical_key,
            modifiers,
            text: text.map(|t| t.to_string()),
            repeat,
        }),
        iced::Event::Keyboard(keyboard::Event::KeyReleased {
            key,
            physical_key,
            modifiers,
            ..
        }) => Some(Message::KeyUp {
            key,
            physical: physical_key,
            modifiers,
        }),
        iced::Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
            keys::note_modifiers(modifiers);
            None
        }
        _ => None,
    }
}

/// Discovers and parses system fallback fonts on a background thread so
/// `fc-list` and font disk I/O never block window creation or the first frame.
fn load_fallbacks_async() -> Task<Message> {
    let (tx, rx) = iced::futures::channel::oneshot::channel();
    let _ = std::thread::Builder::new()
        .name("ghostwave-fallbacks".into())
        .spawn(move || {
            let fallbacks = ui_fonts::fallback_bytes(12);
            ui_fonts::register_fallbacks(&fallbacks);
            let bytes: Vec<Vec<u8>> = fallbacks.into_iter().map(|(_, b)| b).collect();
            let _ = tx.send(bytes);
        });
    Task::future(async move {
        let bytes = rx.await.unwrap_or_default();
        Message::FallbacksReady(std::sync::Arc::new(std::sync::Mutex::new(Some(bytes))))
    })
}

fn main() -> iced::Result {
    let config = Config::load();
    ui_fonts::init(config.font_family.as_deref());

    let boot = config.clone();
    let mut app = iced::application(move || App::new(boot.clone()), App::update, App::view)
        .title(App::title)
        .subscription(App::subscription)
        .window_size(START_WINDOW)
        // Close requests reach the update loop, so the quit path saves first.
        .exit_on_close_request(false)
        .font(ui_fonts::PRIMARY_BYTES);
    if let Some(custom_bytes) = ui_fonts::custom_bytes() {
        app = app.font(custom_bytes);
    }
    app = app.default_font(ui_fonts::primary());
    app.run()
}
