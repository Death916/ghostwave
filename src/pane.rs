//! iced-side pane wrapper: `ghostwave::term::TermPane` in a lockable home, because
//! `canvas::Program::draw` takes `&self` while drawing mutates render state, plus
//! libghostty's per-draw render scratch.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ghostwave::config::AiConfig;
use ghostwave::keymap::KeyPress;
use ghostwave::term::{
    CellDims, PlacementBox, ReconnectState, RemoteSpec, TermPane, VirtualPlacementCache,
};
use libghostty_vt::key::{self, Mods};
use libghostty_vt::render::{CellIterator, RenderState, RowIterator};
use libghostty_vt::Terminal;

use crate::ai::AiPane;
use crate::ui_config::{DynamicTitleMode, PaneTitleFormat};
use crate::preview::PreviewPane;
use crate::pty_bridge::{self, PtyRxSlot};
use crate::visualizer::VisualizerPane;

/// Crate-wide alias for results that box their error.
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// A pane handle shared by the update loop (drains pty output, writes input) and the
/// canvas painter (reads the screen).
pub type SharedPane = Arc<Mutex<Pane>>;

/// Live terminal colors captured from the painter's render snapshot:
/// `(bg, fg, cursor, ANSI 0..16)`.
pub type TerminalColors = (
    ghostwave::theme::Rgb,
    ghostwave::theme::Rgb,
    Option<ghostwave::theme::Rgb>,
    [ghostwave::theme::Rgb; 16],
);

/// Reusable libghostty render state and iterators, kept across draws.
pub struct RenderScratch {
    pub render_state: RenderState<'static>,
    pub row_it: RowIterator<'static>,
    pub cell_it: CellIterator<'static>,
    /// Kitty placement textures, see [`ImageCache`].
    pub images: ImageCache,
    /// Decoded rows that did not change since the last paint, see
    /// [`crate::pane_canvas::RowPaintCache`].
    pub(crate) rows: crate::pane_canvas::RowPaintCache,
    /// Virtual (unicode-placeholder) placement geometry, see
    /// [`ghostwave::term::VirtualPlacementCache`].
    pub placements: VirtualPlacementCache,
    /// Most recent primary-screen terminal colors read by the painter.
    pub last_terminal_colors: Option<TerminalColors>,
    /// The search pass's own render state and row iterator: a `RenderState`
    /// consumes the terminal's dirty flags, so sharing the painter's would hide
    /// rows from it.
    search_state: RenderState<'static>,
    search_rows: RowIterator<'static>,
}

impl RenderScratch {
    pub fn new() -> Result<Self> {
        Ok(Self {
            render_state: RenderState::new()?,
            row_it: RowIterator::new()?,
            cell_it: CellIterator::new()?,
            images: ImageCache::default(),
            rows: crate::pane_canvas::RowPaintCache::default(),
            placements: VirtualPlacementCache::default(),
            last_terminal_colors: None,
            search_state: RenderState::new()?,
            search_rows: RowIterator::new()?,
        })
    }
}

/// How many placement textures one pane may keep.
///
/// The terminal can hold 64 MiB of images per pane, so the cache holds a fixed number of the most recently drawn to bound GPU memory.
const IMAGE_CACHE_CAP: usize = 32;

/// A cached texture is identified by the image and the crop it was built for:
/// scrolling a placement changes its source rectangle, not the image.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ImageKey {
    image_id: u32,
    source: (u32, u32, u32, u32),
}

struct ImageEntry {
    key: ImageKey,
    /// The image's content stamp when the texture was built.
    generation: u64,
    handle: iced::widget::image::Handle,
}

/// Least-recently-used cache of kitty placement textures.
///
/// Keyed by image id and source rect and invalidated by the image's generation stamp, so a retransmit re-uploads once and a scroll not at all.
#[derive(Default)]
pub struct ImageCache {
    /// Most recently used last.
    entries: Vec<ImageEntry>,
}

impl ImageCache {
    /// The texture to draw `b` with, cropping the stored image when the placement shows only part of it.
    ///
    /// `None` when the image is no longer stored or cannot be read; the pane then paints nothing for that placement.
    pub fn handle(&mut self, term: &Terminal<'_, '_>, b: &PlacementBox) -> Option<iced::widget::image::Handle> {
        let key = ImageKey {
            image_id: b.image_id,
            source: b.source,
        };

        if let Some(pos) = self.entries.iter().position(|e| e.key == key) {
            let fresh = ghostwave::term::image_generation(term, b.image_id);
            if fresh == Some(self.entries[pos].generation) {
                let hit = self.entries.remove(pos);
                let handle = hit.handle.clone();
                self.entries.push(hit);
                return Some(handle);
            }
            // The image changed under the same id: rebuild below.
            self.entries.remove(pos);
        }

        let rgba = ghostwave::term::placement_rgba(term, b)?;
        let handle =
            iced::widget::image::Handle::from_rgba(rgba.width, rgba.height, rgba.pixels);

        if self.entries.len() >= IMAGE_CACHE_CAP {
            self.entries.remove(0);
        }
        self.entries.push(ImageEntry {
            key,
            generation: rgba.generation,
            handle: handle.clone(),
        });
        Some(handle)
    }
}

/// A pane's process-wide identity, independent of its position in a tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PaneId(pub usize);

impl PaneId {
    fn next() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

pub struct Pane {
    pub id: PaneId,
    pub term: TermPane,
    pub scratch: RenderScratch,
    pub dirty: bool,
    /// Last bounds laid out and painted by iced.
    pub last_bounds: Option<iced::Rectangle>,
    /// The pane's pty output stream, already bridged into iced.
    pub rx: PtyRxSlot,
    /// Cached dynamic title updated on tick/pty events.
    pub cached_title: String,
}

/// What every live pane was spawned with, kept outside the pane's own lock.
///
/// Recorded at construction so a session save never waits on the pane's mutex, which the pty path also takes.
static PANE_META: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PaneId, ghostwave::session::PaneState>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Records what a pane was spawned with, for the session format to read later.
fn register_meta(id: PaneId, meta: ghostwave::session::PaneState) {
    if let Ok(mut map) = PANE_META.lock() {
        map.insert(id, meta);
    }
}

/// Forgets a pane's recorded metadata once the pane is gone.
pub fn forget_meta(id: PaneId) {
    if let Ok(mut map) = PANE_META.lock() {
        map.remove(&id);
    }
}

/// Runs `f` over the recorded metadata of `id`, without taking the pane's lock.
pub fn with_pane_meta<R>(id: PaneId, f: impl FnOnce(&ghostwave::session::PaneState) -> R) -> Option<R> {
    PANE_META.lock().ok()?.get(&id).map(f)
}

/// Wraps a built terminal as an iced pane: records what it was spawned with for
/// the session format, and bridges its pty — or an idle slot when it has no child
/// yet, which is how a restored remote pane waits for its reconnect.
fn into_pane(mut term: TermPane) -> Result<Pane> {
    let id = PaneId::next();
    register_meta(
        id,
        ghostwave::session::PaneState {
            program: term.program.clone(),
            args: term.args.clone(),
            cwd: term.cwd.clone(),
            remote: term.remote.clone(),
            log: term.log_name.clone(),
        },
    );
    let rx = match term.pty_rx.take() {
        Some(rx) => pty_bridge::spawn(id, rx),
        None => pty_bridge::idle(id),
    };
    Ok(Pane {
        id,
        term,
        scratch: RenderScratch::new()?,
        dirty: true,
        last_bounds: None,
        rx,
        cached_title: String::new(),
    })
}

/// Drops the pane's recorded spawn metadata with the pane itself, so the session
/// format's map cannot outlive the panes it describes.
impl Drop for Pane {
    fn drop(&mut self) {
        forget_meta(self.id);
    }
}

impl Pane {
    /// Forks a pty running the user's login shell, starts its reader thread and bridges its output.
    ///
    /// `cwd` is the start directory (`None` inherits the app's); `GHOST_ICED_FIXTURE` runs `/bin/sh -c <cmd>` instead.
    pub fn spawn(
        cols: u16,
        rows: u16,
        cell: CellDims,
        scrollback_lines: usize,
        log_cap_bytes: u64,
        cwd: Option<&str>,
    ) -> Result<Self> {
        let fixture = std::env::var("GHOST_ICED_FIXTURE")
            .ok()
            .filter(|c| !c.is_empty());
        let args: Vec<&str> = match fixture.as_deref() {
            Some(cmd) => vec!["-c", cmd],
            None => Vec::new(),
        };
        let program = if fixture.is_some() {
            Some("/bin/sh")
        } else {
            None
        };

        let term = TermPane::new(
            cols,
            rows,
            cell,
            program,
            &args,
            cwd,
            scrollback_lines,
            log_cap_bytes,
            true,
            None,
        )?;
        assert!(
            term.pty_rx.is_some(),
            "pty reader receiver (TermPane::new with spawn = true)"
        );
        into_pane(term)
    }

    /// Forks a pty running `program` with `args` — the path a remote pane takes, its child being `ssh`.
    ///
    /// `remote` is recorded so the pane comes back disconnected, not run at restore (see [`Self::restore_remote`]).
    pub fn spawn_program(
        cols: u16,
        rows: u16,
        cell: CellDims,
        scrollback_lines: usize,
        log_cap_bytes: u64,
        program: Option<&str>,
        args: &[&str],
        cwd: Option<&str>,
        remote: Option<RemoteSpec>,
    ) -> Result<Self> {
        let term = TermPane::new(
            cols,
            rows,
            cell,
            program,
            args,
            cwd,
            scrollback_lines,
            log_cap_bytes,
            true,
            remote,
        )?;
        into_pane(term)
    }

    /// Restores a pane from a saved session using pre-read tail bytes (from
    /// parallel disk I/O), reopens `log` in append mode, then spawns a fresh shell.
    #[allow(clippy::too_many_arguments)]
    pub fn restore_with_bytes(
        cols: u16,
        rows: u16,
        cell: CellDims,
        scrollback_lines: usize,
        log_cap_bytes: u64,
        program: Option<&str>,
        args: &[&str],
        cwd: Option<&str>,
        log: &str,
        tail: &[u8],
    ) -> Result<Self> {
        let mut term = TermPane::new_for_restore(
            cols,
            rows,
            cell,
            program,
            args,
            cwd,
            scrollback_lines,
            log_cap_bytes,
            None,
        )?;
        for chunk in tail.chunks(64 * 1024) {
            let _ = term.term.vt_write(chunk);
        }
        term.attach_existing_log(log, log_cap_bytes);
        term.spawn_child()?;
        into_pane(term)
    }

    /// Restores a remote pane using pre-read tail bytes, leaving it disconnected.
    #[allow(clippy::too_many_arguments)]
    pub fn restore_remote_with_bytes(
        cols: u16,
        rows: u16,
        cell: CellDims,
        scrollback_lines: usize,
        log_cap_bytes: u64,
        program: Option<&str>,
        args: &[&str],
        cwd: Option<&str>,
        log: &str,
        tail: &[u8],
        remote: RemoteSpec,
    ) -> Result<Self> {
        let mut term = TermPane::new_for_restore(
            cols,
            rows,
            cell,
            program,
            args,
            cwd,
            scrollback_lines,
            log_cap_bytes,
            Some(remote),
        )?;
        for chunk in tail.chunks(64 * 1024) {
            let _ = term.term.vt_write(chunk);
        }
        term.attach_existing_log(log, log_cap_bytes);
        term.exited = Some("disconnected (remote session)".to_string());
        term.last_exit_code = Some(1);
        term.reconnect = ReconnectState::Manual;
        into_pane(term)
    }

    /// Restores a pane from a saved session: replays the tail of `log`, reopens
    /// `log` in append mode (avoiding a full-file copy), then spawns a fresh shell.
    #[allow(clippy::too_many_arguments)]
    pub fn restore(
        cols: u16,
        rows: u16,
        cell: CellDims,
        scrollback_lines: usize,
        log_cap_bytes: u64,
        program: Option<&str>,
        args: &[&str],
        cwd: Option<&str>,
        log: &str,
    ) -> Result<Self> {
        let mut term = TermPane::new_for_restore(
            cols,
            rows,
            cell,
            program,
            args,
            cwd,
            scrollback_lines,
            log_cap_bytes,
            None,
        )?;
        ghostwave::session::replay_pane_log_tail(
            log,
            &mut term.term,
            log_cap_bytes,
            ghostwave::session::RESTORE_REPLAY_CAP,
        );
        term.attach_existing_log(log, log_cap_bytes);
        term.spawn_child()?;
        into_pane(term)
    }

    /// Restores a pane whose saved binding is a durable remote session: history
    /// replayed over a terminal with no child process, the pane left disconnected for
    /// `Enter` or the auto-reconnect loop.
    #[allow(clippy::too_many_arguments)]
    pub fn restore_remote(
        cols: u16,
        rows: u16,
        cell: CellDims,
        scrollback_lines: usize,
        log_cap_bytes: u64,
        program: Option<&str>,
        args: &[&str],
        cwd: Option<&str>,
        log: &str,
        remote: RemoteSpec,
    ) -> Result<Self> {
        let mut term = TermPane::new_for_restore(
            cols,
            rows,
            cell,
            program,
            args,
            cwd,
            scrollback_lines,
            log_cap_bytes,
            Some(remote),
        )?;
        ghostwave::session::replay_pane_log_tail(
            log,
            &mut term.term,
            log_cap_bytes,
            ghostwave::session::RESTORE_REPLAY_CAP,
        );
        term.attach_existing_log(log, log_cap_bytes);
        term.exited = Some("disconnected (remote session)".to_string());
        term.last_exit_code = Some(1);
        term.reconnect = ReconnectState::Manual;
        into_pane(term)
    }

    /// Drops this pane's local attach child and marks the binding killed.
    ///
    /// Sets `ReconnectState::Off` so no automatic path touches the pane; the pty is dropped, not signalled.
    pub fn kill_remote_child(&mut self) {
        self.term.pty_rx = None;
        self.term.pty = None;
        self.term.child = None;
        self.term.exited = Some("killed (remote session)".to_string());
        self.term.last_exit_code = Some(0);
        self.term.reconnect = ReconnectState::Off;
        self.term.force_repaint = true;
        self.dirty = true;
    }

    /// Reconnects a disconnected remote pane with an explicit-connect command, then
    /// restores its stored program and arguments so a save sees the canonical
    /// command. `false` when the fork failed; the pane is then still disconnected.
    pub fn respawn_remote_with(&mut self, program: &str, args: &[String]) -> bool {
        let (stored_program, stored_args) = (self.term.program.clone(), self.term.args.clone());
        self.term.program = Some(program.to_string());
        self.term.args = args.to_vec();
        let respawned = self.respawn_remote();
        self.term.program = stored_program;
        self.term.args = stored_args;
        respawned
    }

    /// Reconnects a disconnected remote pane: forks its stored command again and bridges the new pty, leaving the terminal and history alone.
    ///
    /// False when the fork failed; the pane stays disconnected with the reconnect state the caller decides.
    pub fn respawn_remote(&mut self) -> bool {
        if !self.term.respawn() {
            return false;
        }
        if let Some(rx) = self.term.pty_rx.take() {
            self.rx = pty_bridge::spawn(self.id, rx);
        }
        self.dirty = true;
        true
    }

    /// The host and daemon session this pane is bound to; `None` for a pane that
    /// is not a remote pane.
    pub fn remote_spec(&self) -> Option<(String, String)> {
        self.term
            .remote
            .as_ref()
            .map(|remote| (remote.host.clone(), remote.session.clone()))
    }

    /// Whether this pane is a remote pane with no live connection.
    pub fn remote_disconnected(&self) -> bool {
        self.term.remote.is_some() && self.term.exited.is_some()
    }

    /// Sets this pane's default foreground, background and cursor colour from
    /// `theme`; a terminal that sets its own colours overrides them.
    pub fn apply_theme(&mut self, theme: &ghostwave::theme::Theme) {
        let to_rgb = |c: ghostwave::theme::Rgb| libghostty_vt::style::RgbColor {
            r: c.0,
            g: c.1,
            b: c.2,
        };
        let _ = self.term.term.set_default_fg_color(Some(to_rgb(theme.fg)));
        let _ = self.term.term.set_default_bg_color(Some(to_rgb(theme.bg)));
        let _ = self
            .term
            .term
            .set_default_cursor_color(Some(to_rgb(theme.cursor)));
        self.term.force_repaint = true;
        self.dirty = true;
    }

    /// Returns the most recent primary-screen terminal colors captured by the
    /// painter, without touching any `RenderState` or terminal dirty flags.
    pub fn terminal_colors(&self) -> Option<TerminalColors> {
        self.scratch.last_terminal_colors
    }

    /// Writes pty output to the pane log first, then to the VT. Answers a font
    /// query in the same bytes on the way through — the iced path has no other
    /// response flush, so the reply is written back here.
    pub fn ingest(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let Some(log) = self.term.log.as_mut() {
            log.write(data);
        }
        self.term.scan_queries(data);
        self.term.term.vt_write(data);
        self.term.flush_response();
        self.term.force_repaint = true;
        self.dirty = true;
        self.mark_search_dirty();
    }

    /// Records that the child exited or the pty errored, reaping it for an exit code.
    pub fn exited(&mut self, reason: &str) {
        self.term.exited = Some(reason.to_string());
        self.term.last_exit_code = self.term.child.as_mut().and_then(|c| c.poll_reap());
        self.term.force_repaint = true;
        self.dirty = true;
    }

    /// Encodes and sends `kp` to the child, then flushes any VT response.
    pub fn key_press(&mut self, kp: &KeyPress, action: key::Action) {
        let consumed = if kp.text.is_some() && kp.mods.contains(Mods::SHIFT) {
            Mods::SHIFT
        } else {
            Mods::empty()
        };
        let text = kp.text.map(|c| c.to_string());
        let _ = self.term.handle_key(
            kp.key,
            kp.mods,
            consumed,
            ghostwave::keymap::unshifted_codepoint(kp.key),
            text.as_deref(),
            action,
        );
        self.term.flush_response();
        self.dirty = true;
    }

    /// Text input that is not a key press (IME commit, dead keys).
    #[allow(dead_code)]
    pub fn char_input(&mut self, c: char) {
        self.term.handle_char(c);
        self.term.flush_response();
        self.dirty = true;
    }

    /// Resizes the grid; a resize to the current size is a no-op.
    pub fn resize(&mut self, cols: u16, rows: u16, cell: CellDims) {
        let _ = self.term.set_grid(cols, rows, cell);
        self.dirty = true;
        self.mark_search_dirty();
    }

    /// Scrolls the viewport by `lines` and leaves the pane in scrolled state.
    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll(lines);
        self.dirty = true;
        self.mark_search_dirty();
    }

    /// Scrolls the viewport by whole pages, a page being the grid's row count.
    pub fn scroll_page(&mut self, pages: i32) {
        self.term.scroll_page(pages);
        self.dirty = true;
        self.mark_search_dirty();
    }

    pub fn scroll_half_page(&mut self, pages: i32) {
        self.term.scroll_half_page(pages);
        self.dirty = true;
        self.mark_search_dirty();
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_to_bottom();
        self.dirty = true;
        self.mark_search_dirty();
    }

    /// Resets the terminal, clearing the screen and the scrollback.
    pub fn clear_terminal(&mut self) -> Result<()> {
        let r = self.term.clear_terminal();
        self.dirty = true;
        self.mark_search_dirty();
        r
    }

    /// Copies the active selection to the clipboard; `Ok(false)` when there is nothing
    /// to copy.
    pub fn copy_selection(&mut self) -> Result<bool> {
        self.term.copy_selection()
    }

    /// Pastes the clipboard into the pane.
    pub fn paste_clipboard(&mut self) {
        self.term.paste_clipboard();
        self.term.flush_response();
        self.dirty = true;
    }

    /// Whether the application in this pane tracks the mouse, which it asks for with a
    /// VT sequence.
    pub fn mouse_tracking(&self) -> bool {
        self.term.term.is_mouse_tracking().unwrap_or(false)
    }

    /// Handles a mouse event inside this pane: forwarded to the application when it
    /// tracks the mouse, otherwise it drives selection and viewport scrolling. `rect`
    /// and `ev.x`/`ev.y` are pane-local logical px.
    pub fn mouse_event(
        &mut self,
        rect: ghostwave::layout::Rect,
        cell: CellDims,
        padding: f32,
        ev: ghostwave::term::MouseEv,
        mods: Mods,
    ) {
        let wheel = matches!(ev.kind, ghostwave::term::MouseEvKind::Wheel(_));
        let _ = self.term.handle_mouse(rect, cell, padding, ev, mods);
        self.term.flush_response();
        self.dirty = true;
        if wheel {
            self.mark_search_dirty();
        }
    }

    /// Marks the search pass stale when a viewport-scoped search is live; every
    /// path that rewrites or moves the viewport calls it and the next paint
    /// recomputes.
    fn mark_search_dirty(&mut self) {
        if self.term.search.active() {
            self.term.search.dirty = true;
        }
    }

    /// Recomputes this pane's search matches for the current viewport.
    ///
    /// The core runs this pass inside its own render function, which this front-end does not call, so it runs here instead.
    pub fn refresh_search(&mut self) {
        if !self.term.search.active() || !self.term.search.dirty {
            return;
        }
        let Pane { term, scratch, .. } = self;
        let ghostwave::term::TermPane {
            search, term: vt, ..
        } = term;
        let Ok(snapshot) = scratch.search_state.update(vt) else {
            return;
        };
        let Ok(mut rows) = scratch.search_rows.update(&snapshot) else {
            return;
        };
        search.matches.clear();
        if search.run_on_rows(&mut rows).is_ok() {
            search.dirty = false;
        }
    }

    /// Returns the foreground process command running in this pane, if detectable.
    pub fn foreground_process(&self) -> Option<String> {
        let pty = self.term.pty.as_ref()?;
        let fd = pty.as_raw_fd();
        if fd < 0 {
            return None;
        }
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        let fg_pid = nix::unistd::tcgetpgrp(borrowed).ok()?;
        if fg_pid.as_raw() <= 0 {
            return None;
        }
        let shell_pid = self.term.child.as_ref().and_then(|c| c.pid());
        if shell_pid.is_some_and(|sp| sp == fg_pid) {
            return None;
        }

        let comm_path = format!("/proc/{}/comm", fg_pid.as_raw());
        let comm = std::fs::read_to_string(&comm_path).ok()?;
        let comm = comm.trim();
        if comm.is_empty() {
            None
        } else {
            Some(comm.to_string())
        }
    }

    /// Detects current working directory of this pane, with tilde replacement for $HOME.
    pub fn current_dir(&self) -> Option<String> {
        let osc_pwd = self.term.pwd();
        let path = if !osc_pwd.is_empty() {
            Some(osc_pwd)
        } else if let Some(pid) = self.term.child.as_ref().and_then(|c| c.pid()) {
            std::fs::read_link(format!("/proc/{}/cwd", pid.as_raw()))
                .ok()
                .map(|p| p.to_string_lossy().to_string())
        } else {
            None
        }?;

        Some(shorten_home(&path))
    }

    /// Returns the cached dynamic title for this pane.
    pub fn cached_title(&self) -> &str {
        &self.cached_title
    }

    /// Recomputes and caches the dynamic title for this pane.
    pub fn update_title(&mut self, mode: DynamicTitleMode, format: PaneTitleFormat) {
        if mode == DynamicTitleMode::Off {
            self.cached_title.clear();
            return;
        }

        let osc_title = self.term.title();
        let fg_cmd = if mode == DynamicTitleMode::Process {
            self.foreground_process()
        } else {
            None
        };
        let dir = self.current_dir();

        self.cached_title = match format {
            PaneTitleFormat::Process => {
                if let Some(cmd) = fg_cmd {
                    cmd
                } else if !osc_title.is_empty() {
                    osc_title
                } else {
                    dir.unwrap_or_default()
                }
            }
            PaneTitleFormat::Pwd => {
                dir.unwrap_or_else(|| {
                    if let Some(cmd) = fg_cmd {
                        cmd
                    } else {
                        osc_title
                    }
                })
            }
            PaneTitleFormat::Both => match (fg_cmd, dir) {
                (Some(cmd), Some(d)) => format!("{cmd} ({d})"),
                (Some(cmd), None) => cmd,
                (None, Some(d)) => {
                    if !osc_title.is_empty() && osc_title != d {
                        format!("{osc_title} — {d}")
                    } else {
                        d
                    }
                }
                (None, None) => osc_title,
            },
        };
    }

    /// Dynamic title computed on demand; prefer [`Self::cached_title`] in rendering paths.
    #[allow(dead_code)]
    pub fn display_title(&self) -> String {
        if !self.cached_title.is_empty() {
            return self.cached_title.clone();
        }
        let osc_title = self.term.title();
        let fg_cmd = self.foreground_process();
        let dir = self.current_dir();

        match (fg_cmd, dir) {
            (Some(cmd), Some(d)) => format!("{cmd} ({d})"),
            (Some(cmd), None) => cmd,
            (None, Some(d)) => {
                if !osc_title.is_empty() && osc_title != d {
                    format!("{osc_title} — {d}")
                } else {
                    d
                }
            }
            (None, None) => osc_title,
        }
    }
}

/// A tab slot's occupant: the pane a `Tab::panes` index holds.
pub enum PaneEntry {
    /// A pty-backed terminal pane.
    Term(SharedPane),
    /// A file preview, AI chat or visualizer pane, which has no pty.
    Content(Box<ContentPane>),
}

impl PaneEntry {
    /// This entry's identity, which the grid payload and every id-tagged
    /// message address it by.
    pub fn id(&self) -> PaneId {
        match self {
            Self::Term(pane) => pane.lock().unwrap().id,
            Self::Content(content) => content.id(),
        }
    }

    /// This entry's terminal handle; `None` for a content pane. Every
    /// terminal-only path — the pty subscription, key send, resize, titles, the
    /// mouse-tracking scan and the sync broadcast — goes through this.
    pub fn term(&self) -> Option<&SharedPane> {
        match self {
            Self::Term(pane) => Some(pane),
            Self::Content(_) => None,
        }
    }

    /// Whether this entry is a terminal.
    pub fn is_term(&self) -> bool {
        matches!(self, Self::Term(_))
    }

    /// The content pane this entry holds, if it holds one.
    pub fn content(&self) -> Option<&ContentPane> {
        match self {
            Self::Term(_) => None,
            Self::Content(content) => Some(content),
        }
    }

    /// The content pane this entry holds, if it holds one.
    pub fn content_mut(&mut self) -> Option<&mut ContentPane> {
        match self {
            Self::Term(_) => None,
            Self::Content(content) => Some(content),
        }
    }
}

/// A cell's non-terminal pane: its own widget and state, plus the identity the grid payload and message routing address it by.
///
/// Its id comes from the same counter terminals draw on, so the grid payload and cells are unchanged by pane kind.
pub enum ContentPane {
    /// A file or directory preview.
    Preview {
        /// The pane's process-wide identity.
        id: PaneId,
        /// The previewed target's state and widget.
        pane: PreviewPane,
    },
    /// An AI assistant chat.
    Ai {
        /// The pane's process-wide identity.
        id: PaneId,
        /// The chat's state and widget.
        pane: AiPane,
    },
    /// The synthwave visualizer.
    Visualizer {
        /// The pane's process-wide identity.
        id: PaneId,
        /// The visualizer's state, which is also its canvas program.
        pane: VisualizerPane,
    },
}

impl ContentPane {
    /// A preview pane for `path`, loaded from disk.
    pub fn preview(path: impl Into<PathBuf>) -> Self {
        Self::Preview {
            id: PaneId::next(),
            pane: PreviewPane::open(path),
        }
    }

    /// An AI chat pane configured from `config`.
    pub fn ai(config: AiConfig) -> Self {
        Self::Ai {
            id: PaneId::next(),
            pane: AiPane::new(config),
        }
    }

    /// The synthwave visualizer pane.
    pub fn visualizer() -> Self {
        Self::Visualizer {
            id: PaneId::next(),
            pane: VisualizerPane::new(),
        }
    }

    /// This pane's identity, from the counter the terminals draw on.
    pub fn id(&self) -> PaneId {
        match self {
            Self::Preview { id, .. } | Self::Ai { id, .. } | Self::Visualizer { id, .. } => *id,
        }
    }

    /// The pane's kind: `preview`, `ai` or `visualizer`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Preview { .. } => "preview",
            Self::Ai { .. } => "ai",
            Self::Visualizer { .. } => "visualizer",
        }
    }

    /// The pane's label-band text: its kind, and for a preview the target's
    /// own name.
    pub fn label(&self) -> String {
        match self {
            Self::Preview { pane, .. } => {
                let name = pane
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| pane.path.display().to_string());
                format!("preview {name}")
            }
            Self::Ai { .. } => "ai".to_string(),
            Self::Visualizer { .. } => "ghostwave".to_string(),
        }
    }

    /// The preview pane, when this is one.
    pub fn as_preview(&self) -> Option<&PreviewPane> {
        match self {
            Self::Preview { pane, .. } => Some(pane),
            _ => None,
        }
    }

    /// The preview pane, when this is one.
    pub fn as_preview_mut(&mut self) -> Option<&mut PreviewPane> {
        match self {
            Self::Preview { pane, .. } => Some(pane),
            _ => None,
        }
    }

    /// The AI chat pane, when this is one.
    pub fn as_ai(&self) -> Option<&AiPane> {
        match self {
            Self::Ai { pane, .. } => Some(pane),
            _ => None,
        }
    }

    /// The AI chat pane, when this is one.
    pub fn as_ai_mut(&mut self) -> Option<&mut AiPane> {
        match self {
            Self::Ai { pane, .. } => Some(pane),
            _ => None,
        }
    }

    /// The visualizer pane, when this is one.
    pub fn as_visualizer(&self) -> Option<&VisualizerPane> {
        match self {
            Self::Visualizer { pane, .. } => Some(pane),
            _ => None,
        }
    }

    /// The visualizer pane, when this is one.
    pub fn as_visualizer_mut(&mut self) -> Option<&mut VisualizerPane> {
        match self {
            Self::Visualizer { pane, .. } => Some(pane),
            _ => None,
        }
    }
}

/// Condenses a path starting with `$HOME` into `~/...`.
pub fn shorten_home(path: &str) -> String {
    if let Ok(home) = std::env::var("HOME") {
        if path == home {
            return "~".to_string();
        } else if let Some(rel) = path.strip_prefix(&home) {
            if rel.starts_with('/') {
                return format!("~{rel}");
            }
        }
    }
    path.to_string()
}

/// Cell metrics from `font_bytes`: `cell_w = 'M' advance`,
/// `cell_h = ceil(ascent + descent + row_gap)`, `baseline = ascent + row_gap / 2`.
/// Bytes the face cannot supply fall back to the bundled face, never a panic.
pub fn cell_dims(font_bytes: &[u8], font_px: f32, row_gap: f32) -> CellDims {
    dims_from(font_bytes, font_px, row_gap)
        .or_else(|| dims_from(crate::FONT_BYTES, font_px, row_gap))
        .unwrap_or(CellDims {
            w: (font_px * 0.6).max(1.0),
            h: (font_px * 1.2 + row_gap).max(8.0).ceil(),
            baseline: font_px * 0.8 + row_gap / 2.0,
        })
}

/// Metrics of one face, or `None` when it does not parse or lacks horizontal
/// line metrics.
fn dims_from(font_bytes: &[u8], font_px: f32, row_gap: f32) -> Option<CellDims> {
    let face = ttf_parser::Face::parse(font_bytes, 0).ok()?;
    let upem = face.units_per_em();
    if upem == 0 {
        return None;
    }
    let scale = font_px / upem as f32;
    let ascent = face.ascender() as f32 * scale;
    let descent = -(face.descender() as f32 * scale);
    let m_advance = face
        .glyph_index('M')
        .and_then(|gid| face.glyph_hor_advance(gid))
        .unwrap_or(0) as f32
        * scale;
    Some(CellDims {
        w: m_advance.max(1.0),
        h: (ascent + descent + row_gap).max(8.0).ceil(),
        baseline: ascent + row_gap / 2.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pane with a terminal and no child process — the restored-remote shape,
    /// which is the only one that needs no pty.
    fn headless_pane() -> Pane {
        let term = TermPane::new(
            80,
            24,
            CellDims {
                w: 8.0,
                h: 16.0,
                baseline: 12.0,
            },
            None,
            &[],
            None,
            1000,
            1024 * 1024,
            false,
            None,
        )
        .expect("a terminal without a child is built headless");
        into_pane(term).expect("render scratch")
    }

    /// Output that arrives while a search is live must be searched: `ingest`
    /// marks the pass stale, so the next `refresh_search` sees the new line.
    #[test]
    fn pane_ingest_marks_active_search_dirty() {
        let mut pane = headless_pane();
        pane.term.search.start();
        pane.term.search.set_query("needle".to_string());
        pane.refresh_search();
        assert!(
            pane.term.search.matches.is_empty(),
            "the screen is empty, so there is nothing to match"
        );

        pane.ingest(b"needle\r\n");
        pane.refresh_search();

        assert_eq!(
            pane.term.search.matches.len(),
            1,
            "the line that just arrived is a match: {:?}",
            pane.term.search.matches
        );
    }

    /// A font signature is only a claim. Cell metrics must survive bytes that
    /// pass the magic check and cannot be parsed — they come from Fontconfig.
    #[test]
    fn cell_dims_fall_back_on_malformed_primary_bytes() {
        let mut malformed = vec![0x00, 0x01, 0x00, 0x00];
        malformed.extend_from_slice(&[0u8; 60]);
        let dims = cell_dims(&malformed, 14.0, 2.0);
        assert_eq!(dims, cell_dims(crate::FONT_BYTES, 14.0, 2.0));
    }

    /// A pane that never sees an OSC 12 draws the theme's cursor: `apply_theme`
    /// leaves the theme colour as the terminal's default cursor colour.
    #[test]
    fn apply_theme_sets_the_default_cursor_colour() {
        let id = PaneId(0x9a01);
        let term = TermPane::new(
            20,
            4,
            CellDims {
                w: 10.0,
                h: 20.0,
                baseline: 15.0,
            },
            None,
            &[],
            None,
            1000,
            1 << 20,
            false,
            None,
        )
        .expect("a terminal");
        let mut pane = Pane {
            id,
            term,
            scratch: RenderScratch::new().expect("render scratch"),
            dirty: false,
            last_bounds: None,
            rx: crate::pty_bridge::idle(id),
            cached_title: String::new(),
        };
        let theme = ghostwave::theme::by_name("tokyonight");
        pane.apply_theme(&theme);
        assert_eq!(
            pane.term.term.default_cursor_color().expect("a colour"),
            Some(libghostty_vt::style::RgbColor {
                r: theme.cursor.0,
                g: theme.cursor.1,
                b: theme.cursor.2,
            }),
            "the theme's cursor colour is the terminal's default",
        );
    }

    #[test]
    fn test_shorten_home() {
        if let Ok(home) = std::env::var("HOME") {
            assert_eq!(shorten_home(&home), "~");
            assert_eq!(shorten_home(&format!("{home}/foo/bar")), "~/foo/bar");
            assert_eq!(shorten_home("/tmp/foo"), "/tmp/foo");
        }
    }
}
