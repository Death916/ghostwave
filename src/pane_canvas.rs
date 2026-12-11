//! iced canvas painter for a tab of ghostwave terminal panes: background,
//! per-cell fg/bg, text, underline/strikethrough, cursor, then the pane frames
//! and their labels. Rects are canvas-local coordinates.

use ghostwave::term::{CellDims, PlacementBox, ReconnectState, pane_placement_boxes};
use ghostwave::theme::Theme as GhostTheme;
use iced::advanced::image::{self, Image as IcedImage};
use iced::advanced::renderer::{Quad};
use iced::advanced::text::{self as adv_text, Text as AdvText};
use iced::font::{Style as FontStyle, Weight};
use iced::widget::text;
use iced::{
    Background, Border, Color, Font, Pixels, Point, Rectangle, Shadow, Size, alignment, mouse,
};

use libghostty_vt::kitty::graphics;
use libghostty_vt::render::{CursorViewport, CursorVisualStyle, Dirty};
use libghostty_vt::screen::CellWide;
use libghostty_vt::style::{RgbColor, Underline};

use crate::pane::{Pane, SharedPane};

use libghostty_vt::mouse as vt_mouse;

/// Label font size in px; the pane-grid layer's title band uses it too.
pub(crate) const LABEL_PX: f32 = 13.0;
/// Left/right inset of the label text inside its band, in px.
pub(crate) const LABEL_PAD: f32 = 8.0;
/// Width in px of the focused pane's frame stroke.
pub(crate) const FRAME_ACTIVE_W: f32 = 2.0;
/// Width in px of a frame stroke on a pane that is not focused.
pub(crate) const FRAME_INACTIVE_W: f32 = 1.0;
/// Alpha of the selection band drawn over a selected cell.
const BAND_ALPHA: f32 = 0.7;
/// The glyph for a search row's left-edge marker.
const MARKER_GLYPH: char = '\u{258F}';

/// Accumulates the `any_pressed` / `button_down` fields of [`MouseEv`] from the
/// event stream, which is what the app crate's mouse encoder reads.
#[derive(Default)]
pub struct CanvasState {
    /// Buttons currently held, newest last (`button_down` is the most recent
    /// press).
    pressed: Vec<mouse::Button>,
}

impl CanvasState {
    /// Records a press; the newest press is the one `button_down` reports.
    pub(crate) fn press(&mut self, button: mouse::Button) {
        self.pressed.push(button);
    }

    /// Records a release.
    pub(crate) fn release(&mut self, button: mouse::Button) {
        self.pressed.retain(|b| *b != button);
    }

    /// Whether any button is held.
    pub(crate) fn any_pressed(&self) -> bool {
        !self.pressed.is_empty()
    }

    pub(crate) fn button_down(&self) -> Option<vt_mouse::Button> {
        self.pressed.last().copied().and_then(vt_button)
    }
}

/// Only the three real buttons exist in both; the wheel arrives as
/// [`MouseEvKind::Wheel`].
pub(crate) fn vt_button(button: mouse::Button) -> Option<vt_mouse::Button> {
    match button {
        mouse::Button::Left => Some(vt_mouse::Button::Left),
        mouse::Button::Right => Some(vt_mouse::Button::Right),
        mouse::Button::Middle => Some(vt_mouse::Button::Middle),
        _ => None,
    }
}

/// Formats a pane or stack cell label with 1-based index and optional stack info.
pub fn format_pane_label(
    name: &str,
    index: usize,
    title: &str,
    stack: Option<(usize, usize)>,
    replace: bool,
) -> String {
    let base_name = if name.is_empty() { "pane" } else { name };
    let stack_suffix = match stack {
        Some((active, total)) if total > 1 => format!(" [{}/{}]", active + 1, total),
        _ => String::new(),
    };
    if title.is_empty() {
        format!("{base_name} {index}{stack_suffix}")
    } else if replace {
        format!("{title}{stack_suffix}")
    } else {
        format!("{base_name} {index}{stack_suffix} — {title}")
    }
}

/// Returns a cell's label string from its pane handle, 1-based position and optional stack info.
///
/// A remote pane's label also carries its connection state: a disconnected pane
/// shows no output of its own, so its label band is where it asks to be connected.
pub fn cell_label(
    pane: &SharedPane,
    index: usize,
    stack: Option<(usize, usize)>,
    replace: bool,
) -> String {
    let guard = pane.lock().unwrap();
    let label = format_pane_label(
        &guard.term.name,
        index,
        guard.cached_title(),
        stack,
        replace,
    );
    match remote_status(&guard) {
        Some(status) => format!("{label} — {status}"),
        None => label,
    }
}

/// The connection state a remote pane shows in its label band; `None` for a pane
/// that is not remote and for one that is connected.
fn remote_status(pane: &Pane) -> Option<String> {
    let remote = pane.term.remote.as_ref()?;
    match (&pane.term.reconnect, pane.term.exited.is_some()) {
        // A killed pane is not "disconnected": it says the kill is final and that
        // only an explicit connect brings it back.
        (ReconnectState::Off, _) => Some(format!("ssh {} — killed (Enter reconnect)", remote.host)),
        (ReconnectState::Waiting { attempt, .. }, _) => Some(format!(
            "ssh {} — reconnecting (attempt {attempt}) — Esc to stop",
            remote.host
        )),
        (_, true) => Some(format!(
            "ssh {} — disconnected (Enter connect | k kill)",
            remote.host
        )),
        _ => None,
    }
}

/// The x a search row's gutter marker is drawn at: one cell left of the text
/// origin, but never outside the canvas.
///
/// The gutter is only `padding` wide, so a cell wider than the gutter would
/// otherwise put the marker's ink past the canvas edge and onto the pane's own
/// frame stroke. Clamping keeps the marker visible and the stroke intact.
fn marker_x(padding: f32, cell_w: f32) -> f32 {
    (padding - cell_w).max(0.0)
}

/// The canvas-space rectangle a placement's image covers.
///
/// A placement's geometry is anchored at the terminal's text origin, i.e. the
/// pane rect inset by `padding` — carrying that inset here is what keeps image
/// ink off the pane's frame stroke. Takes and returns plain numbers so the pass
/// can be checked without a renderer.
pub(crate) fn placement_rect(
    b: &PlacementBox,
    origin: (f32, f32),
    padding: f32,
) -> (f32, f32, f32, f32) {
    (origin.0 + padding + b.x, origin.1 + padding + b.y, b.w, b.h)
}

/// A pane's rect plus the padding its frame reserves.
///
/// The image pass is clipped to `bounds` inset by `padding`, which is what keeps
/// image ink off the pane's stroke no matter where a placement sits.
#[derive(Clone, Copy)]
pub(crate) struct PaneBody {
    pub bounds: Rectangle,
    pub padding: f32,
}

impl PaneBody {
    /// The part of the canvas an image may cover.
    fn clip(self) -> Rectangle {
        let pad = self.padding;
        Rectangle::new(
            Point::new(self.bounds.x + pad, self.bounds.y + pad),
            Size::new(
                (self.bounds.width - 2.0 * pad).max(0.0),
                (self.bounds.height - 2.0 * pad).max(0.0),
            ),
        )
    }
}

/// Fills a solid rectangle using `Renderer::fill_quad`.
fn fill_rect<R: iced::advanced::Renderer>(renderer: &mut R, bounds: Rectangle, color: Color) {
    renderer.fill_quad(
        Quad {
            bounds,
            border: Border::default(),
            shadow: Shadow::default(),
            snap: false,
        },
        Background::Color(color),
    );
}

/// Paints the placements one layer at a time, clipped to the pane body.
///
/// Kitty puts a placement either below the background, between background and
/// text, or above text, and the pane has to paint the matching group before or
/// after its cells to preserve that order.
fn paint_placement_layer<R>(
    renderer: &mut R,
    images: &mut crate::pane::ImageCache,
    term: &libghostty_vt::Terminal<'_, '_>,
    boxes: &[PlacementBox],
    body: PaneBody,
    layer: graphics::Layer,
) where
    R: iced::advanced::Renderer + image::Renderer<Handle = iced::widget::image::Handle>,
{
    let mut layer_boxes = boxes.iter().filter(|b| b.layer == layer).peekable();
    if layer_boxes.peek().is_none() {
        return;
    }
    let clip = body.clip();
    let origin = (body.bounds.x, body.bounds.y);
    renderer.with_layer(clip, |r| {
        for b in layer_boxes {
            let Some(handle) = images.handle(term, b) else {
                continue;
            };
            let (x, y, w, h) = placement_rect(b, origin, body.padding);
            r.draw_image(
                IcedImage::new(handle),
                Rectangle::new(Point::new(x, y), Size::new(w, h)),
                clip,
            );
        }
    });
}

/// The rectangle a cursor of `style` covers in the cell at `origin`.
///
/// `origin` is the cell's top-left corner and `cell` its pitch, both in
/// canvas-local px. A bar is an eighth of the cell wide (at least one pixel, so
/// it survives a small font), an underline one pixel tall on the cell's last
/// row, and every other style — block, hollow, … — the whole cell box.
pub(crate) fn cursor_geometry(
    origin: Point,
    cell: Size,
    style: CursorVisualStyle,
) -> (Point, Size) {
    match style {
        CursorVisualStyle::Bar => (origin, Size::new((cell.width / 8.0).max(1.0), cell.height)),
        CursorVisualStyle::Underline => (
            Point::new(origin.x, origin.y + cell.height - 1.0),
            Size::new(cell.width, 1.0),
        ),
        _ => (origin, cell),
    }
}

/// The column a cursor at `vp` covers: the head cell when it sits on the tail of
/// a wide glyph, whose ink starts there.
fn cursor_col(vp: CursorViewport) -> u16 {
    if vp.at_wide_tail {
        vp.x.saturating_sub(1)
    } else {
        vp.x
    }
}

/// Whether the cursor is drawn as an outline rather than a solid fill: a hollow
/// block, and every cursor of a pane that does not hold focus.
fn cursor_is_hollow(style: CursorVisualStyle, focused: bool) -> bool {
    !focused || style == CursorVisualStyle::BlockHollow
}

/// What one paint emitted, so a test can count the work rather than eyeball it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PaintStats {
    /// `fill_text` primitives: one per run, plus one per cell that cannot join
    /// a run.
    pub fill_text: usize,
    /// Cells that carried a glyph.
    pub glyph_cells: usize,
    /// Rows replayed from the previous frame's decoded paint.
    pub rows_reused: usize,
    /// Rows whose cells were walked and decoded.
    pub rows_decoded: usize,
}

/// One primitive of a decoded row, in canvas coordinates until [`Self::shift`]
/// moves it to the pane's text origin.
#[derive(Clone, Debug)]
enum RowOp {
    /// A background run covering `w` px from `x`, the row's full pitch tall.
    Fill { x: f32, w: f32, color: Color },
    /// An underline/strikethrough rect, `y` px below the row's top.
    Rule {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: Color,
    },
    /// Glyphs (or the search marker) at `x`, baseline `baseline` px below the
    /// row's top.
    Text {
        content: String,
        x: f32,
        baseline: f32,
        color: Color,
        font: Font,
        shaping: text::Shaping,
    },
}

impl RowOp {
    /// Moves the op from canvas coordinates to the origin a replay draws from.
    fn shift(&mut self, dx: f32, dy: f32) {
        match self {
            RowOp::Fill { x, .. } => *x += dx,
            RowOp::Rule { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
            RowOp::Text { x, baseline, .. } => {
                *x += dx;
                *baseline += dy;
            }
        }
    }

    /// Emits the op with its row's top-left at (`ox`, `top`).
    #[allow(clippy::too_many_arguments)]
    fn draw<R>(
        &self,
        renderer: &mut R,
        ox: f32,
        top: f32,
        cell_h: f32,
        font_px: f32,
        ascent: f32,
        clip_bounds: Rectangle,
        stats: &mut PaintStats,
    ) where
        R: iced::advanced::Renderer + adv_text::Renderer<Font = Font>,
    {
        match self {
            RowOp::Fill { x, w, color } => {
                fill_rect(
                    renderer,
                    Rectangle::new(Point::new(ox + x, top), Size::new(*w, cell_h)),
                    *color,
                );
            }
            RowOp::Rule { x, y, w, h, color } => {
                fill_rect(
                    renderer,
                    Rectangle::new(Point::new(ox + x, top + y), Size::new(*w, *h)),
                    *color,
                );
            }
            RowOp::Text {
                content,
                x,
                baseline,
                color,
                font,
                shaping,
            } => emit_text(
                renderer,
                content.clone(),
                ox + x,
                top + baseline,
                *color,
                font_px,
                ascent,
                *font,
                *shaping,
                clip_bounds,
                stats,
            ),
        }
    }
}

/// The per-frame inputs a decoded row depends on besides the terminal's cells:
/// colours, positions and which cells join a run, all of which can change while
/// a row stays clean.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RowKey {
    cols: u16,
    rows: u16,
    cell_w: f32,
    cell_h: f32,
    baseline: f32,
    font_px: f32,
    scale: f32,
    /// The frame's padding, which moves every row's ink.
    padding_bits: u32,
    /// The sub-pixel phase of the text origin, which a snapped rect can change
    /// without changing `cell_w`.
    ox_phase_bits: u32,
    default_bg: Color,
    default_fg: Color,
    band: Color,
    match_band: Color,
    /// Fingerprint of the search state, which highlights cells without dirtying
    /// any row.
    search: u64,
    /// Index of the search match the highlight is on; it moves without either
    /// the query or the match list changing.
    search_current: usize,
    /// Fingerprint of the 256-colour palette, which OSC 4 rewrites under cells
    /// that stay clean.
    palette: u64,
}

/// One row's decoded paint, kept until the row changes.
#[derive(Default)]
struct RowPaint {
    /// `None` until the row has been decoded once.
    key: Option<RowKey>,
    /// The row's selection when it was decoded: selecting does not dirty a row.
    selection: Option<(u16, u16)>,
    /// The column the cursor was on when this row was decoded, if it was: the
    /// cursor's cell keeps its inverted glyph, and the cursor moves without
    /// dirtying every row it leaves.
    cursor: Option<u16>,
    ops: Vec<RowOp>,
    glyph_cells: usize,
    /// Per-cell backgrounds, kept only while the cursor debug line is on.
    fills: Vec<Option<Color>>,
}

impl RowPaint {
    fn reset(&mut self) {
        self.key = None;
        self.selection = None;
        self.cursor = None;
        self.ops.clear();
        self.glyph_cells = 0;
        self.fills.clear();
    }
}

/// Per-pane reuse of decoded rows: a pane that repaints on a tick with no new
/// output replays the previous frame's per-row primitives instead of walking
/// every cell again.
#[derive(Default)]
pub(crate) struct RowPaintCache {
    rows: Vec<RowPaint>,
}

impl RowPaintCache {
    /// The cached paint for row `idx`, if it was decoded from the same key, the
    /// same selection and the same cursor.
    fn get(
        &self,
        idx: usize,
        key: RowKey,
        selection: Option<(u16, u16)>,
        cursor: Option<u16>,
    ) -> Option<&RowPaint> {
        let paint = self.rows.get(idx)?;
        (paint.key == Some(key) && paint.selection == selection && paint.cursor == cursor)
            .then_some(paint)
    }

    fn slot(&mut self, idx: usize) -> &mut RowPaint {
        while self.rows.len() <= idx {
            self.rows.push(RowPaint::default());
        }
        &mut self.rows[idx]
    }

    /// Drops rows past `len` (the viewport shrank).
    fn truncate(&mut self, len: usize) {
        self.rows.truncate(len);
    }

    /// Forgets every decoded row, so the next frame walks the cells again.
    fn clear(&mut self) {
        for paint in &mut self.rows {
            paint.reset();
        }
    }
}

/// Whether the terminal marked a row as needing a redraw. An unreadable flag is
/// treated as dirty: a stale row is a wrong screen, a redrawn one is only a
/// wasted frame.
fn row_is_dirty(row: &libghostty_vt::render::RowIteration<'_, '_>) -> bool {
    row.dirty().unwrap_or(true)
}

/// A fingerprint of the state that decides which cells are highlighted: search
/// repaints cells without touching the terminal, so a cached row must be thrown
/// away when any of it changes — `current` included, since it moves the active match.
fn search_fingerprint(search: &ghostwave::search::SearchState) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    search.active.hash(&mut hasher);
    search.query.hash(&mut hasher);
    search.matches.hash(&mut hasher);
    search.current.hash(&mut hasher);
    hasher.finish()
}

/// A fingerprint of the 256-colour palette, which re-resolves every cell colour
/// carrying a palette index without dirtying a row.
fn palette_fingerprint(palette: &[RgbColor; 256]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for c in palette {
        (c.r, c.g, c.b).hash(&mut hasher);
    }
    hasher.finish()
}

/// Paints one pane's terminal content into `rect`, in window coordinates.
///
/// `scale` is the device ratio; it decides which cells may join a text
/// run (see [`near_subpixel_edge`]). `focused` decides whether the cursor is a
/// solid block with inverted text or a hollow outline.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_pane<R>(
    renderer: &mut R,
    pane: &mut Pane,
    rect: Rectangle,
    cell: CellDims,
    padding: f32,
    scale: f32,
    font_px: f32,
    font: Font,
    theme: &GhostTheme,
    focused: bool,
) -> PaintStats
where
    R: iced::advanced::Renderer
        + adv_text::Renderer<Font = Font>
        + image::Renderer<Handle = iced::widget::image::Handle>,
{
    paint_pane_in(
        renderer, pane, rect, cell, padding, scale, font_px, font, theme, focused, true, true,
    )
}

/// Paints the pane, batching neighbouring cells into one `fill_text` per run;
/// `batch = false` and `reuse = false` are the two older painters, for the render
/// test to diff the arms pixel for pixel. Production passes both `true`.
#[allow(clippy::too_many_arguments)]
fn paint_pane_in<R>(
    renderer: &mut R,
    pane: &mut Pane,
    rect: Rectangle,
    cell: CellDims,
    padding: f32,
    scale: f32,
    font_px: f32,
    font: Font,
    theme: &GhostTheme,
    focused: bool,
    batch: bool,
    reuse: bool,
) -> PaintStats
where
    R: iced::advanced::Renderer
        + adv_text::Renderer<Font = Font>
        + image::Renderer<Handle = iced::widget::image::Handle>,
{
    let mut stats = PaintStats::default();
    let pane_id = pane.id;
    let debug = crate::debug_trace();
    let debug_cursor = crate::debug_cursor();
    pane.refresh_search();
    let Pane { term, scratch, .. } = pane;
    let mut selected_cells = 0usize;
    let crate::pane::RenderScratch {
        render_state,
        row_it,
        cell_it,
        images,
        rows: row_cache,
        placements,
        last_terminal_colors,
        ..
    } = scratch;

    let cw = cell.w;
    let ch = cell.h;
    let ox = rect.x + padding;
    let oy = rect.y + padding;
    let ascent = crate::measure::ascent(font_px);

    let snapshot = match render_state.update(&term.term) {
        Ok(s) => s,
        Err(_) => return stats,
    };
    let colors = match snapshot.colors() {
        Ok(c) => c,
        Err(_) => return stats,
    };
    if term.on_primary_screen() {
        let to_rgb = |c: RgbColor| ghostwave::theme::Rgb(c.r, c.g, c.b);
        let mut pal = [ghostwave::theme::Rgb(0, 0, 0); 16];
        for (slot, c) in pal.iter_mut().zip(colors.palette.iter()) {
            *slot = to_rgb(*c);
        }
        *last_terminal_colors = Some((
            to_rgb(colors.background),
            to_rgb(colors.foreground),
            colors.cursor.map(to_rgb),
            pal,
        ));
    }

    let (default_bg, default_fg) = if ghostwave::theme::is_auto(theme.name) {
        (to_color(colors.background), to_color(colors.foreground))
    } else {
        (rgb(theme.bg), rgb(theme.fg))
    };
    let cursor_color = colors
        .cursor
        .map(to_color)
        .unwrap_or_else(|| rgb(theme.cursor));
    let cursor_style = term
        .cursor_style
        .or_else(|| snapshot.cursor_visual_style().ok())
        .unwrap_or(CursorVisualStyle::Block);
    // libghostty-vt 0.2.2 exposes no cursor-text colour, so a solid block inverts
    // its glyph to the pane background.
    let cursor_ink = default_bg;
    // Read once, so the debug line, the cell loop and the rect drawn at the end
    // all speak about the same cursor.
    let cursor_visible = snapshot.cursor_visible().unwrap_or(false);
    let cursor_viewport = snapshot.cursor_viewport().ok().flatten();
    // The cell whose glyph a solid block cursor has to invert, if there is one.
    let solid_cursor_cell = (focused && cursor_visible && cursor_style == CursorVisualStyle::Block)
        .then(|| cursor_viewport.map(|vp| (vp.y, cursor_col(vp))))
        .flatten();
    let mut cursor_wide = false;
    let mut cursor_cell_fill: Option<Color> = None;
    // Kitty images: BelowBg goes before the pane background quad, BelowText goes
    // after the pane background quad and before cell fills/text, and AboveText
    // goes in its own layer after all rows and cursor so it composites above
    // text. Everything is clipped to the pane body, so a placement can never
    // paint on the pane's frame stroke. Virtual (unicode-placeholder) placements
    // are not in the explicit list — their position lives in the placeholder
    // cells, so they are reconstructed from this frame's snapshot.
    let mut boxes = pane_placement_boxes(term, cell);
    if term.saw_kitty_graphics {
        let virtual_boxes = placements.update(&term.term, &snapshot, row_it, cell);
        boxes.extend_from_slice(virtual_boxes);
    }
    // `z` orders placements within a layer, and a virtual placement's position
    // comes from its cells rather than the store's order.
    boxes.sort_by_key(|b| b.z);
    let body = PaneBody {
        bounds: rect,
        padding,
    };
    paint_placement_layer(
        renderer,
        images,
        &term.term,
        &boxes,
        body,
        graphics::Layer::BelowBg,
    );
    fill_rect(renderer, rect, default_bg);
    paint_placement_layer(
        renderer,
        images,
        &term.term,
        &boxes,
        body,
        graphics::Layer::BelowText,
    );

    // A full repaint means the terminal's own row flags are no longer a
    // trustworthy account of what changed, so nothing may be replayed.
    let full_repaint = term.force_repaint || matches!(snapshot.dirty(), Ok(Dirty::Full));
    if full_repaint {
        row_cache.clear();
    }

    let mut rows = match row_it.update(&snapshot) {
        Ok(it) => it,
        Err(_) => return stats,
    };

    let mut y = oy;
    let mut row_idx: u32 = 0;
    let mut text_buf = String::with_capacity(128);
    let mut runs = TextRuns::new(batch);
    let mut rects: Vec<(f32, f32, Color)> = Vec::new();
    let band = Color {
        a: BAND_ALPHA,
        ..selection_band(theme, default_bg, default_fg)
    };
    let match_band = rgb(theme.search_match);
    let key = RowKey {
        cols: snapshot.cols().unwrap_or(0),
        rows: snapshot.rows().unwrap_or(0),
        cell_w: cw,
        cell_h: ch,
        baseline: cell.baseline,
        font_px,
        scale,
        padding_bits: padding.to_bits(),
        ox_phase_bits: (ox * scale).fract().to_bits(),
        default_bg,
        default_fg,
        band,
        match_band,
        search: search_fingerprint(&term.search),
        search_current: term.search.current,
        palette: palette_fingerprint(&colors.palette),
    };

    while let Some(row) = rows.next() {
        let sel_range = row
            .selection()
            .ok()
            .flatten()
            .map(|s| (s.start_x.min(s.end_x), s.start_x.max(s.end_x)));
        let cursor_here = solid_cursor_cell
            .filter(|(cursor_row, _)| *cursor_row as u32 == row_idx)
            .map(|(_, cursor_col)| cursor_col);

        // A row the terminal did not dirty keeps last frame's primitives; the
        // key covers everything else that can move its ink.
        if reuse
            && !row_is_dirty(row)
            && let Some(cached) = row_cache.get(row_idx as usize, key, sel_range, cursor_here)
        {
            for op in &cached.ops {
                op.draw(renderer, ox, y, ch, font_px, ascent, rect, &mut stats);
            }
            stats.glyph_cells += cached.glyph_cells;
            stats.rows_reused += 1;
            if debug_cursor
                && let Some(vp) = cursor_viewport
                && vp.y as u32 == row_idx
            {
                cursor_cell_fill = Some(
                    cached
                        .fills
                        .get(vp.x as usize)
                        .copied()
                        .flatten()
                        .unwrap_or(default_bg),
                );
            }
            y += ch;
            row_idx += 1;
            continue;
        }

        let mut x = ox;
        let mut col_idx: u16 = 0;
        let mut ops: Vec<RowOp> = Vec::new();
        let mut row_glyphs = 0usize;
        let mut fills: Vec<Option<Color>> = Vec::new();
        // Underline/strikethrough for this row, flushed after the backgrounds:
        // a rect painted earlier is covered by any later cell fill.
        let mut rules: Vec<(Rectangle, Color)> = Vec::new();

        let Ok(mut cells) = cell_it.update(row) else {
            // The row was not painted, so it stays dirty for the next frame.
            row_cache.slot(row_idx as usize).reset();
            y += ch;
            row_idx += 1;
            continue;
        };

        while let Some(c) = cells.next() {
            text_buf.clear();

            let mut fg = default_fg;
            let mut cell_bg: Option<Color> = None;
            let mut has_glyphs = false;

            if c.graphemes_len().unwrap_or(0) > 0 {
                let _ = c.graphemes_utf8(&mut text_buf);
                strip_ignorables(&mut text_buf);
                // A kitty unicode placeholder is a drawing instruction for an
                // image, not text: the image is painted by the placement pass,
                // and drawing U+10EEEE here is the tofu block it replaces.
                if text_buf.starts_with(ghostwave::term::KITTY_PLACEHOLDER) {
                    text_buf.clear();
                }
                has_glyphs = !text_buf.trim().is_empty();
            }

            // Read for every cell: an inverse or faint blank carries its colour
            // without carrying a glyph.
            if let Ok(Some(fg_c)) = c.fg_color() {
                fg = to_color(fg_c);
            }

            if let Ok(Some(bg_c)) = c.bg_color() {
                let c_bg = to_color(bg_c);
                if c_bg != default_bg {
                    cell_bg = Some(c_bg);
                }
            }

            let mut underline = false;
            let mut strikethrough = false;
            let mut bold = false;
            let mut italic = false;
            let mut faint = false;
            let mut invisible = false;
            if c.has_styling().unwrap_or(false)
                && let Ok(style) = c.style()
            {
                if style.inverse {
                    let new_bg = fg;
                    fg = cell_bg.unwrap_or(default_bg);
                    cell_bg = if new_bg == default_bg {
                        None
                    } else {
                        Some(new_bg)
                    };
                }
                underline = style.underline != Underline::None;
                strikethrough = style.strikethrough;
                bold = style.bold;
                italic = style.italic;
                faint = style.faint;
                invisible = style.invisible;
            }

            if faint {
                fg.a *= 0.6;
            }
            if invisible {
                has_glyphs = false;
            }

            let selected = sel_range.is_some_and(|(c0, c1)| col_idx >= c0 && col_idx <= c1);
            let active_match = term.search.is_active_match(row_idx, col_idx);
            let matched = active_match || term.search.contains(row_idx, col_idx);
            if selected {
                selected_cells += 1;
            }

            let baseline_y = y + cell.baseline;
            let fill = if matched {
                fg = rgb(theme.bg);
                Some(if active_match {
                    rgb(theme.frame_active)
                } else {
                    match_band
                })
            } else if selected {
                Some(band)
            } else {
                cell_bg
            };
            fills.push(fill);

            if debug_cursor
                && cursor_viewport.is_some_and(|vp| vp.y as u32 == row_idx && vp.x == col_idx)
            {
                cursor_cell_fill = Some(fill.unwrap_or(default_bg));
            }

            if solid_cursor_cell == Some((row_idx as u16, col_idx)) {
                fg = cursor_ink;
                if c.raw_cell().ok().and_then(|cell| cell.wide().ok()) == Some(CellWide::Wide) {
                    cursor_wide = true;
                }
            }

            if underline {
                let thickness = 1.0;
                rules.push((
                    Rectangle::new(
                        Point::new(x, (baseline_y + 1.0).min(y + ch - thickness)),
                        Size::new(cw, thickness),
                    ),
                    fg,
                ));
            }
            if strikethrough {
                let thickness = 1.0;
                let at = baseline_y - font_px * 0.3;
                rules.push((
                    Rectangle::new(
                        Point::new(x, at.clamp(y, y + ch - thickness)),
                        Size::new(cw, thickness),
                    ),
                    fg,
                ));
            }

            if has_glyphs {
                row_glyphs += 1;
                let face = text_buf
                    .chars()
                    .next()
                    .map(crate::ui_fonts::face_for)
                    .unwrap_or(font);
                let face = if bold || italic {
                    Font {
                        weight: if bold { Weight::Bold } else { Weight::Normal },
                        style: if italic {
                            FontStyle::Italic
                        } else {
                            FontStyle::Normal
                        },
                        ..face
                    }
                } else {
                    face
                };
                if face == font && !near_subpixel_edge(x * scale) {
                    runs.push(&mut ops, &text_buf, x, cw, baseline_y, fg, font);
                } else {
                    // A fallback face or a subpixel-bin-edge cell: drawn alone so
                    // its position is the cell loop's own arithmetic. See
                    // `near_subpixel_edge`.
                    runs.flush(&mut ops, font);
                    push_text(
                        &mut ops,
                        &text_buf,
                        x,
                        baseline_y,
                        fg,
                        face,
                        text::Shaping::Advanced,
                    );
                }
            } else if text_buf == " " {
                // A blank cell carries only an advance, so it can keep a run
                // going but never starts one.
                runs.advance_blank(x, cw, baseline_y);
            } else {
                // A cell without ink and without a space is a hole: whatever
                // moves the pen next, this run cannot span it.
                runs.flush(&mut ops, font);
            }

            x += cw;
            col_idx += 1;
        }

        runs.flush(&mut ops, font);
        rects.clear();
        fill_rects(&fills, ox, cw, &mut rects);
        // `rects` are x-relative to the text origin; the ops below are canvas
        // coordinates, which the shift at the end of the row normalises.
        for &(x, w, color) in &rects {
            ops.push(RowOp::Fill {
                x: ox + x,
                w,
                color,
            });
        }
        for (r, color) in &rules {
            ops.push(RowOp::Rule {
                x: r.x,
                y: r.y,
                w: r.width,
                h: r.height,
                color: *color,
            });
        }

        if term.search.row_has_match(row_idx) {
            ops.push(RowOp::Text {
                content: MARKER_GLYPH.to_string(),
                x: rect.x + marker_x(padding, cw),
                baseline: y + cell.baseline,
                color: match_band,
                font,
                shaping: text::Shaping::Advanced,
            });
        }

        for op in &mut ops {
            op.shift(-ox, -y);
        }
        for op in &ops {
            op.draw(renderer, ox, y, ch, font_px, ascent, rect, &mut stats);
        }
        stats.glyph_cells += row_glyphs;
        stats.rows_decoded += 1;

        let paint = row_cache.slot(row_idx as usize);
        paint.reset();
        paint.key = Some(key);
        paint.selection = sel_range;
        paint.cursor = cursor_here;
        paint.ops = ops;
        paint.glyph_cells = row_glyphs;
        if debug_cursor {
            paint.fills = fills;
        }

        let _ = row.set_dirty(false);
        y += ch;
        row_idx += 1;
    }
    row_cache.truncate(row_idx as usize);

    if cursor_visible && let Some(vp) = cursor_viewport {
        let cell_origin = Point::new(ox + cursor_col(vp) as f32 * cw, oy + vp.y as f32 * ch);
        let span = if cursor_wide && cursor_style != CursorVisualStyle::Bar {
            2.0 * cw
        } else {
            cw
        };
        let (at, extent) = cursor_geometry(cell_origin, Size::new(span, ch), cursor_style);
        if cursor_is_hollow(cursor_style, focused) {
            renderer.fill_quad(
                Quad {
                    bounds: Rectangle::new(at, extent),
                    border: Border {
                        color: cursor_color,
                        width: 1.0,
                        radius: 0.0.into(),
                    },
                    shadow: Shadow::default(),
                    snap: false,
                },
                Background::Color(Color::TRANSPARENT),
            );
        } else {
            fill_rect(renderer, Rectangle::new(at, extent), cursor_color);
        }

        if debug_cursor {
            eprintln!(
                "[cursor] pane={pane_id:?} visible={cursor_visible} blinking={:?} viewport=({},{} wide_tail={}) style={cursor_style:?} color={:?} cell_bg={:?} at=({:.2},{:.2}) extent=({:.2}x{:.2}) cell=({cw}x{ch})",
                snapshot.cursor_blinking().ok(),
                vp.x,
                vp.y,
                vp.at_wide_tail,
                cursor_color,
                cursor_cell_fill,
                at.x,
                at.y,
                extent.width,
                extent.height,
            );
        }
    } else if debug_cursor {
        eprintln!(
            "[cursor] pane={pane_id:?} NOT DRAWN visible={cursor_visible} viewport={cursor_viewport:?} style={cursor_style:?} color={cursor_color:?}"
        );
    }

    // Placements in the top layer belong over the cells; see the note on the
    // lower layers above.
    paint_placement_layer(
        renderer,
        images,
        &term.term,
        &boxes,
        body,
        graphics::Layer::AboveText,
    );

    if debug {
        eprintln!(
            "[paint] pane={pane_id:?} rect=({:.1},{:.1} {:.1}x{:.1}) selected_cells={selected_cells} matches={} glyphs={} fill_text={}",
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            term.search.matches.len(),
            stats.glyph_cells,
            stats.fill_text
        );
    }

    if full_repaint {
        term.force_repaint = false;
    }
    let _ = snapshot.set_dirty(Dirty::Clean);
    stats
}

/// The rectangles that cover `fills`, one per run of equal colour, with `x`
/// relative to `x0`.
fn fill_rects(fills: &[Option<Color>], x0: f32, cell_w: f32, out: &mut Vec<(f32, f32, Color)>) {
    let mut run: Option<(Color, f32)> = None;
    for (i, fill) in fills.iter().enumerate() {
        let x = x0 + i as f32 * cell_w;
        match (run, *fill) {
            (Some((color, start)), Some(next)) if color == next => {
                run = Some((color, start));
            }
            (Some((color, start)), _) => {
                out.push((start - x0, x - start, color));
                run = fill.map(|color| (color, x));
            }
            (None, Some(color)) => run = Some((color, x)),
            (None, None) => {}
        }
    }
    if let Some((color, start)) = run {
        let end = x0 + fills.len() as f32 * cell_w;
        out.push((start - x0, end - start, color));
    }
}

/// Paints a row's cell backgrounds as rectangles, one per run of equal colour,
/// covering the row's full pitch so no pane-background stripe is left under a
/// line of text.
#[cfg(test)]
pub(crate) fn fill_row_runs<R>(
    renderer: &mut R,
    y: f32,
    cell_h: f32,
    x0: f32,
    cell_w: f32,
    fills: &[Option<Color>],
) where
    R: iced::advanced::Renderer,
{
    let mut rects = Vec::new();
    fill_rects(fills, x0, cell_w, &mut rects);
    for (x, w, color) in rects {
        fill_rect(
            renderer,
            Rectangle::new(Point::new(x0 + x, y), Size::new(w, cell_h)),
            color,
        );
    }
}

/// Paints a row's underline/strikethrough rects. Must run after
/// [`fill_row_runs`]: a rect painted first is covered by the cell fills.
#[cfg(test)]
fn paint_rules<R>(renderer: &mut R, rules: &[(Rectangle, Color)])
where
    R: iced::advanced::Renderer,
{
    for (rect, color) in rules {
        fill_rect(renderer, *rect, *color);
    }
}

/// A pending `fill_text` run: neighbours in one row that share ink colour and
/// baseline. Only a single printable-ASCII character in the grid face joins a
/// run, and runs are shaped `Basic` so no pair kerning moves a glyph off pitch.
struct TextRuns {
    buf: String,
    open: bool,
    /// Where the run's first glyph goes, and the x the next cell must have for
    /// the run to continue.
    x: f32,
    next_x: f32,
    baseline_y: f32,
    fg: Color,
    /// Cells the pending run spans.
    cells: usize,
    /// Whether runs are built at all; `false` reproduces the per-cell painter.
    batch: bool,
}

impl TextRuns {
    fn new(batch: bool) -> Self {
        Self {
            buf: String::with_capacity(256),
            open: false,
            x: 0.0,
            next_x: 0.0,
            baseline_y: 0.0,
            fg: Color::BLACK,
            cells: 0,
            batch,
        }
    }

    /// Whether a cell's text may ride in a run at all.
    fn joins_runs(text: &str) -> bool {
        matches!(text.as_bytes(), [b] if b.is_ascii_graphic())
    }

    /// Adds one cell's glyphs to `ops`, joining the open run or adding the cell
    /// on its own.
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        ops: &mut Vec<RowOp>,
        text: &str,
        x: f32,
        cell_w: f32,
        baseline_y: f32,
        fg: Color,
        font: Font,
    ) {
        let joins = self.batch
            && Self::joins_runs(text)
            && self.open
            && self.fg == fg
            && self.baseline_y == baseline_y
            && self.next_x == x
            && self.cells < MAX_RUN_CELLS;
        if !joins {
            self.flush(ops, font);
            if !self.batch || !Self::joins_runs(text) {
                push_text(ops, text, x, baseline_y, fg, font, text::Shaping::Advanced);
                return;
            }
            self.open = true;
            self.cells = 0;
            self.x = x;
            self.baseline_y = baseline_y;
            self.fg = fg;
        }
        self.buf.push_str(text);
        self.cells += 1;
        self.next_x = x + cell_w;
    }

    /// Extends the open run over a blank cell, which carries only an advance.
    fn advance_blank(&mut self, x: f32, cell_w: f32, baseline_y: f32) {
        if self.batch
            && self.open
            && self.baseline_y == baseline_y
            && self.next_x == x
            && self.cells < MAX_RUN_CELLS
            && self.buf.len() < MAX_RUN_BYTES
        {
            self.buf.push(' ');
            self.cells += 1;
            self.next_x = x + cell_w;
        }
    }

    /// Emits the open run, if any, as one `fill_text`.
    fn flush(&mut self, ops: &mut Vec<RowOp>, font: Font) {
        if !self.open {
            return;
        }
        self.open = false;
        let content = std::mem::take(&mut self.buf);
        if content.is_empty() {
            return;
        }
        ops.push(RowOp::Text {
            content,
            x: self.x,
            baseline: self.baseline_y,
            color: self.fg,
            font,
            shaping: text::Shaping::Basic,
        });
    }
}

/// Longest run kept in one `fill_text`, in bytes and cells: a row is bounded by
/// the pane's cols, so this only bites on a very wide pane and bounds how far a
/// run's own pen can drift from the cell loop's. See [`near_subpixel_edge`].
const MAX_RUN_BYTES: usize = 4096;
const MAX_RUN_CELLS: usize = 64;

/// How close to a subpixel-bin edge a cell's pen may sit before it loses the
/// run: larger than the drift a 64-cell run can accumulate (a few hundredths of
/// a device pixel at the wide end of a 2880 px canvas), smaller than a bin.
const BIN_EDGE_PX: f32 = 0.02;

/// Whether a glyph's device-space x sits on one of cosmic-text's quarter-pixel
/// bin edges. A cell there keeps the one-cell path, whose position is the cell
/// loop's own arithmetic rather than a run's accumulated pen.
fn near_subpixel_edge(device_x: f32) -> bool {
    const EDGES: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
    let fract = device_x - device_x.floor();
    EDGES.iter().any(|edge| (fract - edge).abs() < BIN_EDGE_PX)
}

/// Draws one run (or cell) of text and counts the primitive.
///
/// `ascent` is the face's baseline-to-top distance at `font_px`, hoisted by the
/// caller so a run does not take the metric cache's lock.
#[allow(clippy::too_many_arguments)]
fn emit_text<R>(
    renderer: &mut R,
    content: String,
    x: f32,
    baseline_y: f32,
    color: Color,
    font_px: f32,
    ascent: f32,
    font: Font,
    shaping: text::Shaping,
    clip_bounds: Rectangle,
    stats: &mut PaintStats,
) where
    R: iced::advanced::Renderer + adv_text::Renderer<Font = Font>,
{
    if content.is_empty() {
        return;
    }
    renderer.fill_text(
        AdvText {
            content,
            bounds: Size::new(1_000_000.0, 1_000_000.0),
            size: Pixels(font_px),
            line_height: adv_text::LineHeight::Relative(1.2),
            font,
            align_x: alignment::Horizontal::Left.into(),
            align_y: alignment::Vertical::Top,
            shaping,
            wrapping: adv_text::Wrapping::default(),
        },
        Point::new(x, baseline_y - ascent),
        color,
        clip_bounds,
    );
    stats.fill_text += 1;
}

/// Adds one cell's text to `ops`, shaped as the cell's own characters.
#[allow(clippy::too_many_arguments)]
fn push_text(
    ops: &mut Vec<RowOp>,
    text: &str,
    x: f32,
    baseline_y: f32,
    color: Color,
    font: Font,
    shaping: text::Shaping,
) {
    if text.is_empty() {
        return;
    }
    ops.push(RowOp::Text {
        content: text.to_string(),
        x,
        baseline: baseline_y,
        color,
        font,
        shaping,
    });
}

/// Perceived-luminance gap between two colours, in `0.0..=1.0`.
fn luma_gap(a: Color, b: Color) -> f32 {
    let luma = |c: Color| 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
    (luma(a) - luma(b)).abs()
}

/// The band painted behind selected cells.
///
/// The theme's `selection` colour is used when it reads against the pane's
/// background. Themes whose selection colour sits almost on top of their
/// background (tokyonight: `#283457` on `#1a1b26`) would give a highlight that
/// is invisible on screen, so the band is mixed toward the foreground until it
/// is legible.
fn selection_band(theme: &GhostTheme, pane_bg: Color, ink: Color) -> Color {
    let band = rgb(theme.selection);
    if luma_gap(band, pane_bg) >= 0.15 {
        return band;
    }
    let mix = 0.35;
    Color {
        r: band.r * (1.0 - mix) + ink.r * mix,
        g: band.g * (1.0 - mix) + ink.g * mix,
        b: band.b * (1.0 - mix) + ink.b * mix,
        a: 1.0,
    }
}

/// Converts a libghostty [`RgbColor`] to an opaque iced [`Color`].
fn to_color(c: RgbColor) -> Color {
    Color::from_rgb8(c.r, c.g, c.b)
}

/// Converts the app crate's theme colour to an opaque iced [`Color`].
pub(crate) fn rgb(c: ghostwave::theme::Rgb) -> Color {
    Color::from_rgb8(c.0, c.1, c.2)
}

/// Drops zero-width / join-control codepoints (variation selectors, ZWSP/ZWJ,
/// word joiner, BOM) from a cell's grapheme cluster: they carry no ink and
/// cosmic-text would advance the cursor for some of them.
fn strip_ignorables(s: &mut String) {
    s.retain(|ch| {
        !matches!(
            ch,
            '\u{FE00}'..='\u{FE0F}' | '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}'
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostwave::term::PlacementBox;
    use libghostty_vt::kitty::graphics::Layer;

    /// The image pass draws inside the pane body, so its ink cannot reach the
    /// frame stroke.
    ///
    /// `paint_pane` gives the pass the pane's rect and the padding the frame
    /// reserves, and a placement's own geometry starts at the text origin — so
    /// the destination has to carry that inset. RED first: `PlacementBox` and
    /// the pass did not exist when this test was written.
    #[test]
    fn an_image_is_drawn_inside_the_pane_body() {
        let pane = (40.0, 12.0);
        let (pane_w, pane_h) = (300.0, 200.0);
        let padding = 6.0;
        let b = PlacementBox {
            image_id: 1,
            x: 0.0,
            y: 0.0,
            w: 20.0,
            h: 10.0,
            source: (0, 0, 20, 10),
            z: 0,
            layer: Layer::AboveText,
        };

        let (x, y, w, h) = placement_rect(&b, pane, padding);
        assert!(
            x >= pane.0 + padding,
            "image ink at x={x} starts left of the body inset {}",
            pane.0 + padding
        );
        assert!(
            y >= pane.1 + padding,
            "image ink at y={y} starts above the body inset {}",
            pane.1 + padding
        );
        assert!(
            x + w <= pane.0 + pane_w - padding,
            "image ink ends past the body's right edge"
        );
        assert!(
            y + h <= pane.1 + pane_h - padding,
            "image ink ends past the body's bottom edge"
        );

        // A placement scrolled partly off the top keeps the same origin: the
        // negative offset shifts it, it does not drop the inset.
        let scrolled = PlacementBox {
            x: -3.0,
            y: -5.0,
            ..b
        };
        let (sx, sy, ..) = placement_rect(&scrolled, pane, padding);
        assert_eq!(sx, pane.0 + padding - 3.0, "the body inset still applies");
        assert_eq!(sy, pane.1 + padding - 5.0, "the body inset still applies");
    }

    /// Every cell of a row painted with a non-default background leaves no
    /// pane-background pixel between the first row's top and the last row's
    /// bottom at 1.25x: the row pitch including `row_gap` is fully covered.
    #[test]
    fn filled_rows_leave_no_pane_background_between_them() {
        let theme = ghostwave::theme::by_name("tokyonight");
        let pane_bg = rgb(theme.bg);
        let (pw, ph) = (160u32, 100u32);
        let (cell_w, cell_h, rows, cols) = (10.0f32, 20.0f32, 5usize, 16usize);
        let ink = Color::from_rgb(0.2, 0.6, 0.9);

        let mut renderer = iced_tiny_skia::Renderer::new(crate::ui_fonts::primary(), Pixels(12.0));
        fill_rect(
            &mut renderer,
            Rectangle::with_size(Size::new(pw as f32, ph as f32)),
            pane_bg,
        );
        let fills: Vec<Option<Color>> = vec![Some(ink); cols];
        for row in 0..rows {
            fill_row_runs(&mut renderer, row as f32 * cell_h, cell_h, 0.0, cell_w, &fills);
        }

        let mut pixmap = tiny_skia::Pixmap::new(pw, ph).expect("pixmap");
        {
            let mut mask = tiny_skia::Mask::new(pw, ph).expect("mask");
            let viewport =
                iced_tiny_skia::graphics::Viewport::with_physical_size(Size::new(pw, ph), 1.0);
            renderer.draw(
                &mut pixmap.as_mut(),
                &mut mask,
                &viewport,
                &[Rectangle::with_size(Size::new(pw as f32, ph as f32))],
                pane_bg,
            );
        }

        let want = (
            (pane_bg.r * 255.0).round() as u8,
            (pane_bg.g * 255.0).round() as u8,
            (pane_bg.b * 255.0).round() as u8,
        );
        let data = pixmap.data();
        let mut bg_holes = 0usize;
        for y in 0..(rows as f32 * cell_h) as u32 {
            for x in 0..(cols as f32 * cell_w) as u32 {
                let i = ((y * pw + x) * 4) as usize;
                // `iced_tiny_skia` hands tiny-skia B, G, R (it targets
                // softbuffer's byte order), so the pixmap's first channel is
                // blue even though tiny-skia's own API calls it red.
                if (data[i + 2], data[i + 1], data[i]) == want {
                    bg_holes += 1;
                }
            }
        }
        assert_eq!(
            bg_holes, 0,
            "{bg_holes} pixels of pane background were left between or inside the filled rows"
        );
    }

    /// A pane with no child process: an empty terminal a test can feed bytes to.
    ///
    /// The panes are built by hand rather than through `pane::into_pane`, which
    /// forks a pty; a childless terminal needs none of that.
    fn headless_pane(cols: u16, rows: u16, cell: CellDims) -> Pane {
        let term =
            ghostwave::term::TermPane::new(cols, rows, cell, None, &[], None, 1000, 0, false, None)
                .expect("headless pane");
        let mut pane = Pane {
            id: crate::pane::PaneId(9001),
            term,
            scratch: crate::pane::RenderScratch::new().expect("render scratch"),
            dirty: true,
            last_bounds: None,
            rx: crate::pty_bridge::idle(crate::pane::PaneId(9001)),
            cached_title: String::new(),
        };
        pane.apply_theme(&ghostwave::theme::by_name("tokyonight"));
        pane
    }

    /// The pane's rect inset by the padding the frame reserves, in canvas-local px.
    const PADDING: f32 = 6.0;
    const FONT_PX: f32 = 12.0;

    /// A pane painted into an `iced_tiny_skia` frame and rasterised at `scale`.
    struct Raster {
        data: Vec<u8>,
        w: u32,
        h: u32,
    }

    impl Raster {
        /// The pixel at (x, y) as RGB. `iced_tiny_skia` hands tiny-skia B, G, R
        /// (softbuffer's byte order), so the first channel is blue.
        fn at(&self, x: u32, y: u32) -> (u8, u8, u8) {
            let i = ((y * self.w + x) * 4) as usize;
            (self.data[i + 2], self.data[i + 1], self.data[i])
        }

        /// How much of `ink` covers the pixel at (x, y), `0.0..=1.0`.
        ///
        /// A pixel is a blend of the background and the ink, so the coverage is
        /// the position along that segment; the mean over the channels the two
        /// colours actually differ in is robust to antialiasing.
        fn coverage(&self, x: u32, y: u32, bg: (u8, u8, u8), ink: (u8, u8, u8)) -> f32 {
            let px = self.at(x, y);
            let mut sum = 0.0;
            let mut n = 0.0;
            for (p, b, f) in [
                (px.0, bg.0, ink.0),
                (px.1, bg.1, ink.1),
                (px.2, bg.2, ink.2),
            ] {
                let d = f as f32 - b as f32;
                if d.abs() < 8.0 {
                    continue;
                }
                sum += ((p as f32 - b as f32) / d).clamp(0.0, 1.0);
                n += 1.0;
            }
            if n == 0.0 { 0.0 } else { sum / n }
        }
    }

    fn rasterise(pane: &mut Pane, size: Size, cell: CellDims, scale: f32) -> Raster {
        rasterise_with(pane, size, cell, scale, true).0
    }

    /// A pane painted with the text-run painter (`batch`) or the per-cell one,
    /// rasterised at `scale`, with the primitives that paint emitted.
    fn rasterise_with(
        pane: &mut Pane,
        size: Size,
        cell: CellDims,
        scale: f32,
        batch: bool,
    ) -> (Raster, PaintStats) {
        rasterise_arm(pane, size, cell, scale, batch, true)
    }

    /// [`rasterise_with`] with the row cache on or off and the pane focused or
    /// not.
    fn rasterise_arm(
        pane: &mut Pane,
        size: Size,
        cell: CellDims,
        scale: f32,
        batch: bool,
        reuse: bool,
    ) -> (Raster, PaintStats) {
        rasterise_pane(pane, size, cell, scale, batch, reuse, true)
    }

    /// [`rasterise_arm`] with the pane's focus passed through to the painter.
    fn rasterise_pane(
        pane: &mut Pane,
        size: Size,
        cell: CellDims,
        scale: f32,
        batch: bool,
        reuse: bool,
        focused: bool,
    ) -> (Raster, PaintStats) {
        let theme = ghostwave::theme::by_name("tokyonight");
        let font = crate::ui_fonts::primary();
        let mut renderer = iced_tiny_skia::Renderer::new(font, Pixels(12.0));
        let stats = paint_pane_in(
            &mut renderer,
            pane,
            Rectangle::with_size(size),
            cell,
            PADDING,
            scale,
            FONT_PX,
            font,
            &theme,
            focused,
            batch,
            reuse,
        );

        let w = (size.width * scale).round() as u32;
        let h = (size.height * scale).round() as u32;
        let mut pixmap = tiny_skia::Pixmap::new(w, h).expect("pixmap");
        {
            let mut mask = tiny_skia::Mask::new(w, h).expect("mask");
            let viewport =
                iced_tiny_skia::graphics::Viewport::with_physical_size(Size::new(w, h), scale);
            renderer.draw(
                &mut pixmap.as_mut(),
                &mut mask,
                &viewport,
                &[Rectangle::with_size(size)],
                rgb(theme.bg),
            );
        }
        let raster = Raster {
            data: pixmap.data().to_vec(),
            w,
            h,
        };
        (raster, stats)
    }

    /// Under `theme = "auto"`, an OSC 11 background override paints the pane body
    /// with the terminal's own colour (e.g. Stylix).
    #[test]
    fn an_osc11_background_paints_the_pane_body() {
        let cell = CellDims {
            w: 10.0,
            h: 20.0,
            baseline: 15.0,
        };
        let want = (0x12u8, 0x34, 0x56);
        let size = Size::new(200.0, 80.0);
        let mut pane = headless_pane(20, 4, cell);
        pane.ingest(b"\x1b]11;rgb:12/34/56\x07");

        let auto_theme = ghostwave::theme::by_name("auto");
        let font = crate::ui_fonts::primary();
        let mut renderer = iced_tiny_skia::Renderer::new(font, Pixels(12.0));
        let _ = paint_pane_in(
            &mut renderer,
            &mut pane,
            Rectangle::with_size(size),
            cell,
            PADDING,
            1.0,
            FONT_PX,
            font,
            &auto_theme,
            true,
            true,
            true,
        );
        let (w, h) = (size.width as u32, size.height as u32);
        let mut pixmap = tiny_skia::Pixmap::new(w, h).expect("pixmap");
        let mut mask = tiny_skia::Mask::new(w, h).expect("mask");
        let viewport =
            iced_tiny_skia::graphics::Viewport::with_physical_size(Size::new(w, h), 1.0);
        renderer.draw(
            &mut pixmap.as_mut(),
            &mut mask,
            &viewport,
            &[Rectangle::with_size(size)],
            rgb(auto_theme.bg),
        );
        let raster = Raster {
            data: pixmap.data().to_vec(),
            w,
            h,
        };

        let (x, y) = (190, 70);
        assert_eq!(
            raster.at(x, y),
            want,
            "the pane body at ({x}, {y}) is {:?}, not the OSC 11 background {want:?}",
            raster.at(x, y),
        );
    }

    /// When a built-in theme is explicitly chosen, its background stays active
    /// even if the shell emits an OSC 11 override (e.g. Stylix).
    #[test]
    fn a_builtin_theme_keeps_its_background_over_osc11() {
        let cell = CellDims {
            w: 10.0,
            h: 20.0,
            baseline: 15.0,
        };
        let theme = ghostwave::theme::by_name("tokyonight");
        let want = (theme.bg.0, theme.bg.1, theme.bg.2);
        let mut pane = headless_pane(20, 4, cell);
        pane.ingest(b"\x1b]11;rgb:0f/0f/0f\x07");
        let raster = rasterise(&mut pane, Size::new(200.0, 80.0), cell, 1.0);

        let (x, y) = (190, 70);
        assert_eq!(
            raster.at(x, y),
            want,
            "the built-in theme background at ({x}, {y}) was overwritten by OSC 11: {:?}",
            raster.at(x, y),
        );
    }

    /// The cursor the render state reports, after an update.
    fn reported_cursor(pane: &mut Pane) -> Option<(u16, u16)> {
        let snapshot = pane
            .scratch
            .render_state
            .update(&pane.term.term)
            .expect("render state update");
        snapshot
            .cursor_visual_style()
            .expect("cursor style is readable");
        snapshot
            .cursor_viewport()
            .expect("cursor viewport is readable")
            .map(|vp| (vp.x, vp.y))
    }

    /// A cursor of `style` puts ink inside its own cell, at 1.0 and at the
    /// laptop's 1.25 device ratio.
    ///
    /// Rasterised through `iced_tiny_skia`, i.e. the renderer the app draws
    /// with. The cell under the cursor holds a space, so the only ink in it is
    /// the cursor's: a shape that never reaches the pixmap leaves the cell at
    /// exactly the pane background, which is the bug this pins.
    #[test]
    fn the_cursor_is_painted_inside_its_cell() {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let theme = ghostwave::theme::by_name("tokyonight");
        let size = Size::new(240.0, 120.0);
        let bg = rgb(theme.bg);
        let bg_rgb = (
            (bg.r * 255.0).round() as u8,
            (bg.g * 255.0).round() as u8,
            (bg.b * 255.0).round() as u8,
        );
        // The pane's default foreground, which is what an unthemed cursor uses.
        let ink = rgb(theme.fg);
        let ink_rgb = (
            (ink.r * 255.0).round() as u8,
            (ink.g * 255.0).round() as u8,
            (ink.b * 255.0).round() as u8,
        );

        for (set_style, style) in [
            ("\x1b[2 q", CursorVisualStyle::Block),
            ("\x1b[6 q", CursorVisualStyle::Bar),
            ("\x1b[4 q", CursorVisualStyle::Underline),
        ] {
            for scale in [1.0f32, 1.25] {
                let mut pane = headless_pane(24, 6, cell);
                pane.ingest(set_style.as_bytes());
                // Two glyphs, so the cursor sits at column 2 — an empty cell.
                pane.ingest(b"> ");

                let raster = rasterise(&mut pane, size, cell, scale);
                let (col, row) = reported_cursor(&mut pane)
                    .unwrap_or_else(|| panic!("{style:?} at {scale}x reports no cursor"));

                let x0 = (PADDING + col as f32 * cell.w) * scale;
                let y0 = (PADDING + row as f32 * cell.h) * scale;
                let x1 = x0 + cell.w * scale;
                let y1 = y0 + cell.h * scale;

                let mut inked = Vec::new();
                for y in (y0.floor() as u32)..(y1.ceil() as u32).min(raster.h) {
                    for x in (x0.floor() as u32)..(x1.ceil() as u32).min(raster.w) {
                        if raster.coverage(x, y, bg_rgb, ink_rgb) >= 0.5 {
                            inked.push((x, y));
                        }
                    }
                }
                assert!(
                    !inked.is_empty(),
                    "{style:?} at {scale}x left no cursor pixel in its cell ({x0:.1},{y0:.1} {:.1}x{:.1}); the cell is still pane background",
                    cell.w * scale,
                    cell.h * scale
                );

                // The shape, not just the presence: a bar hugs the cell's left
                // edge, an underline its last row, a block covers its middle.
                match style {
                    CursorVisualStyle::Bar => {
                        let right = inked.iter().map(|(x, _)| *x).max().unwrap();
                        assert!(
                            right as f32 <= x0 + (cell.w / 8.0).max(1.0) * scale + 1.0,
                            "{style:?} at {scale}x reaches x={right}, past its eighth-wide bar"
                        );
                    }
                    CursorVisualStyle::Underline => {
                        let top = inked.iter().map(|(_, y)| *y).min().unwrap();
                        assert!(
                            top as f32 >= y1 - 2.0 * scale - 1.0,
                            "{style:?} at {scale}x starts at y={top}, above its bottom row ({y1:.1})"
                        );
                    }
                    _ => {
                        let cx = ((x0 + x1) / 2.0).floor() as u32;
                        let cy = ((y0 + y1) / 2.0).floor() as u32;
                        assert!(
                            raster.coverage(cx, cy, bg_rgb, ink_rgb) >= 0.5,
                            "{style:?} at {scale}x leaves its cell's centre ({cx},{cy}) unpainted"
                        );
                    }
                }
            }
        }
    }

    /// The cursor survives a repaint that carries no new terminal output.
    ///
    /// `paint_pane` ends every frame with `set_dirty(Clean)`, and the app
    /// repaints on ticks that produce no output — so the frame the owner sits
    /// looking at is this one. If the render state dropped the cursor position
    /// on a clean update, the second frame would lose the cursor's ink.
    #[test]
    fn the_cursor_survives_a_repaint_with_no_new_output() {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let theme = ghostwave::theme::by_name("tokyonight");
        let size = Size::new(240.0, 120.0);
        let bg = rgb(theme.bg);
        let ink = rgb(theme.fg);
        let to_rgb = |c: Color| {
            (
                (c.r * 255.0).round() as u8,
                (c.g * 255.0).round() as u8,
                (c.b * 255.0).round() as u8,
            )
        };
        let (bg_rgb, ink_rgb) = (to_rgb(bg), to_rgb(ink));

        let mut pane = headless_pane(24, 6, cell);
        pane.ingest(b"> ");

        for frame_no in 1..=2 {
            let raster = rasterise(&mut pane, size, cell, 1.0);
            let (col, row) = reported_cursor(&mut pane).unwrap_or_else(|| {
                panic!("frame {frame_no} reports no cursor after the previous frame ended clean")
            });
            let x0 = (PADDING + col as f32 * cell.w).floor() as u32;
            let y0 = (PADDING + row as f32 * cell.h).floor() as u32;
            let x1 = x0 + (cell.w) as u32;
            let y1 = y0 + (cell.h) as u32;

            let inked = (y0..y1)
                .flat_map(|y| (x0..x1).map(move |x| (x, y)))
                .filter(|(x, y)| raster.coverage(*x, *y, bg_rgb, ink_rgb) >= 0.5)
                .count();
            assert!(
                inked > 0,
                "frame {frame_no} painted no cursor pixel in cell ({col},{row}) at 1.0x"
            );
        }
    }

    /// The cursor's ink reaches the window at the position the pane actually
    /// sits, at 1.0 and 1.25.
    ///
    /// The canvas draws the pane translated to the widget's position and the
    /// frame is composited through the renderer's layer stack; a shape that
    /// survives the paint can still be lost in the compositing, which is the
    /// failure this app has hit before with canvas rectangles.
    #[test]
    fn the_cursor_reaches_the_window_at_the_panes_own_offset() {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let theme = ghostwave::theme::by_name("tokyonight");
        let pane_size = Size::new(320.0, 180.0);
        // A pane of a split: not at the window's origin, like the owner's.
        let origin = Point::new(613.0, 44.0);
        let window = Size::new(1600.0, 900.0);
        let to_rgb = |c: Color| {
            (
                (c.r * 255.0).round() as u8,
                (c.g * 255.0).round() as u8,
                (c.b * 255.0).round() as u8,
            )
        };
        let (bg_rgb, ink_rgb) = (to_rgb(rgb(theme.bg)), to_rgb(rgb(theme.fg)));

        for scale in [1.0f32, 1.25] {
            let mut pane = headless_pane(32, 9, cell);
            pane.ingest(b"> ");

            let font = crate::ui_fonts::primary();
            let mut renderer = iced_tiny_skia::Renderer::new(font, Pixels(12.0));
            {
                use iced::advanced::Renderer as _;
                renderer.reset(Rectangle::with_size(window));
                renderer.with_translation(iced::Vector::new(origin.x, origin.y), |r| {
                    paint_pane(
                        r,
                        &mut pane,
                        Rectangle::with_size(pane_size),
                        cell,
                        PADDING,
                        scale,
                        FONT_PX,
                        font,
                        &theme,
                        true,
                    );
                });
            }

            let (col, row) = reported_cursor(&mut pane)
                .unwrap_or_else(|| panic!("at {scale}x the pane reports no cursor"));
            let x0 = (origin.x + PADDING + col as f32 * cell.w) * scale;
            let y0 = (origin.y + PADDING + row as f32 * cell.h) * scale;

            let w = (window.width * scale).round() as u32;
            let h = (window.height * scale).round() as u32;
            let mut pixmap = tiny_skia::Pixmap::new(w, h).expect("pixmap");
            {
                let mut mask = tiny_skia::Mask::new(w, h).expect("mask");
                let viewport =
                    iced_tiny_skia::graphics::Viewport::with_physical_size(Size::new(w, h), scale);
                renderer.draw(
                    &mut pixmap.as_mut(),
                    &mut mask,
                    &viewport,
                    &[Rectangle::with_size(window)],
                    rgb(theme.bg),
                );
            }
            let raster = Raster {
                data: pixmap.data().to_vec(),
                w,
                h,
            };

            let mut found = false;
            for y in (y0.floor() as u32)..(y0 + cell.h * scale).ceil() as u32 {
                for x in (x0.floor() as u32)..(x0 + cell.w * scale).ceil() as u32 {
                    if raster.coverage(x, y, bg_rgb, ink_rgb) >= 0.5 {
                        found = true;
                    }
                }
            }
            assert!(
                found,
                "at {scale}x no cursor pixel reached the window in the cell at ({x0:.1},{y0:.1}) — the pane is at {origin:?}"
            );
        }
    }

    /// The marker's ink stays on the canvas, whatever the font makes a cell.
    ///
    /// It is drawn one cell left of the text origin and the gutter is only
    /// `padding` wide, so from `cell_w > padding` on that position is outside
    /// the canvas; from `cell_w > padding + inset` (font_size >= 17 at the
    /// defaults) the ink reaches the pane's frame stroke. The x is canvas-local,
    /// so `0.0` is the canvas edge.
    #[test]
    fn search_marker_stays_inside_the_canvas() {
        // (padding, cell_w) -> where the ink starts, canvas-local.
        let cases: [(f32, f32, f32); 5] = [
            (6.0, 7.2, 0.0),
            (6.0, 9.6, 0.0),
            (6.0, 10.8, 0.0),
            (6.0, 20.0, 0.0),
            (12.0, 7.2, 4.8),
        ];
        for (padding, cell_w, want) in cases {
            let x = marker_x(padding, cell_w);
            assert!(
                (x - want).abs() < 1e-4,
                "marker_x({padding}, {cell_w}) = {x}, want {want}"
            );
            assert!(
                x >= 0.0,
                "marker_x({padding}, {cell_w}) = {x}, left of the canvas edge"
            );
        }

        // No font at the default padding puts the ink past the canvas either.
        let mut cell_w = 1.0;
        while cell_w <= 32.0 {
            let x = marker_x(6.0, cell_w);
            assert!(
                x >= 0.0,
                "marker_x(6.0, {cell_w}) = {x}, left of the canvas edge"
            );
            assert!(
                x + cell_w / 8.0 <= 6.0 + cell_w,
                "marker ink at cell_w {cell_w} runs past the canvas: {x} + {}",
                cell_w / 8.0
            );
            cell_w += 0.125;
        }
    }
    /// Rasterises the painter's order — row fills, then the row's rules — and
    /// reads both pixels: the rule on the last row, the cell fill above it.
    #[test]
    fn underline_is_painted_above_the_cell_background() {
        let theme = ghostwave::theme::by_name("tokyonight");
        let pane_bg = rgb(theme.bg);
        let (pw, ph) = (40u32, 20u32);
        let (cell_w, cell_h) = (20.0f32, 20.0f32);
        let cell_bg = Color::from_rgb(0.0, 0.0, 1.0);
        let rule = Color::from_rgb(1.0, 1.0, 1.0);

        let mut renderer = iced_tiny_skia::Renderer::new(crate::ui_fonts::primary(), Pixels(12.0));
        fill_rect(
            &mut renderer,
            Rectangle::with_size(Size::new(pw as f32, ph as f32)),
            pane_bg,
        );
        fill_row_runs(&mut renderer, 0.0, cell_h, 0.0, cell_w, &[Some(cell_bg); 2]);
        paint_rules(
            &mut renderer,
            &[(
                Rectangle::new(Point::new(0.0, cell_h - 1.0), Size::new(cell_w * 2.0, 1.0)),
                rule,
            )],
        );

        let mut pixmap = tiny_skia::Pixmap::new(pw, ph).expect("pixmap");
        {
            let mut mask = tiny_skia::Mask::new(pw, ph).expect("mask");
            let viewport =
                iced_tiny_skia::graphics::Viewport::with_physical_size(Size::new(pw, ph), 1.0);
            renderer.draw(
                &mut pixmap.as_mut(),
                &mut mask,
                &viewport,
                &[Rectangle::with_size(Size::new(pw as f32, ph as f32))],
                pane_bg,
            );
        }

        // `iced_tiny_skia` writes B, G, R (softbuffer order), as the no-holes
        // test above explains.
        let data = pixmap.data();
        let pixel = |x: u32, y: u32| {
            let i = ((y * pw + x) * 4) as usize;
            (data[i + 2], data[i + 1], data[i])
        };
        let bytes = |c: Color| {
            (
                (c.r * 255.0).round() as u8,
                (c.g * 255.0).round() as u8,
                (c.b * 255.0).round() as u8,
            )
        };
        assert_eq!(
            pixel(5, 19),
            bytes(rule),
            "the underline was covered by the cell background"
        );
        assert_eq!(
            pixel(5, 5),
            bytes(cell_bg),
            "the cell background itself did not paint"
        );
    }

    /// Registers the bundled face with iced's font system, which the app does
    /// with `iced::application(..).font(PRIMARY_BYTES)`.
    fn load_primary_face() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            iced::advanced::graphics::text::font_system()
                .write()
                .expect("font system")
                .load_font(std::borrow::Cow::Borrowed(crate::ui_fonts::primary_bytes()));
        });
    }

    /// 24 rows of the output the painter is slowest on: an `ls -la` listing with
    /// colours, underline / strike / inverse, a box drawing, a wide glyph and
    /// lines padded with spaces. No trailing newline: the screen is full.
    fn ls_screen() -> Vec<u8> {
        let rows = [
            "\x1b[1;34mtotal 48\x1b[0m",
            "drwxr-xr-x  3 death916 death916 4096 Dec  9 03:14 \x1b[1;34msrc\x1b[0m",
            "drwxr-xr-x  2 death916 death916 4096 Dec  9 03:14 \x1b[1;34massets\x1b[0m",
            "-rw-r--r--  1 death916 death916 6613 Dec  9 03:14 \x1b[32mCargo.toml\x1b[0m",
            "-rw-r--r--  1 death916 death916 4520 Dec  9 03:14 build.rs",
            "-rwxr-xr-x  1 death916 death916 9216 Dec  9 03:14 \x1b[1;32mghostwave\x1b[0m",
            "-rw-r--r--  1 death916 death916 1234 Dec  9 03:14 \x1b[4munderlined.rs\x1b[0m",
            "-rw-r--r--  1 death916 death916 1234 Dec  9 03:14 \x1b[9mstruck.rs\x1b[0m",
            "-rw-r--r--  1 death916 death916 1234 Dec  9 03:14 \x1b[7minverse.rs\x1b[0m",
            "-rw-r--r--  1 death916 death916   88 Dec  9 03:14 \x1b[33msession.json\x1b[0m",
            "-rw-r--r--  1 death916 death916 8192 Dec  9 03:14 README.md      ",
            "drwxr-xr-x  4 death916 death916 4096 Dec  9 03:14 tests          ",
            "├── src  │ └── main.rs",
            "日本語のテキスト px 混在",
            "-rw-r--r--  1 death916 death916 1234 Dec  9 03:14 \x1b[4;33munderline-bold\x1b[0m",
            "-rw-r--r--  1 death916 death916 1234 Dec  9 03:14 plain.txt",
            "-rw-r--r--  1 death916 death916 1234 Dec  9 03:14 \x1b[36mcyan.txt\x1b[0m",
            "-rw-r--r--  1 death916 death916 1234 Dec  9 03:14 \x1b[35mmagenta.txt\x1b[0m",
            "-rw-r--r--  1 death916 death916 1234 Dec  9 03:14 \x1b[31mred.txt\x1b[0m",
            "-rw-r--r--  1 death916 death916 1234 Dec  9 03:14 mixed-case-File.TXT",
            "",
            "-rw-r--r--  1 death916 death916 1234 Dec  9 03:14 spaced.txt   ",
            "-rw-r--r--  1 death916 death916 1234 Dec  9 03:14 last.txt",
            "\x1b[2m$ git status --short\x1b[0m",
        ];
        rows.join("\r\n").into_bytes()
    }

    /// An 80x24 pane holding `screen`, with one search match marked on row 2, so
    /// the match band and the row marker are in both renders.
    fn pane_with(screen: &[u8], cell: CellDims) -> Pane {
        let mut pane = headless_pane(80, 24, cell);
        pane.ingest(screen);
        pane.term.search.matches = vec![ghostwave::search::Match {
            row: 2,
            col_start: 31,
            col_end: 36,
        }];
        pane
    }

    /// Rasterises one pane through the real painter at a fractional origin.
    fn render_pane(
        pane: &mut Pane,
        cell: CellDims,
        padding: f32,
        rect: Rectangle,
        scale: f32,
        batch: bool,
    ) -> (Vec<u8>, u32, PaintStats) {
        let theme = ghostwave::theme::by_name("tokyonight");
        let size = Size::new(rect.x + rect.width, rect.y + rect.height);
        let (pw, ph) = (
            (size.width * scale).round() as u32,
            (size.height * scale).round() as u32,
        );

        let mut renderer =
            iced_tiny_skia::Renderer::new(crate::ui_fonts::primary(), Pixels(FONT_PX));
        let stats = paint_pane_in(
            &mut renderer,
            pane,
            rect,
            cell,
            padding,
            scale,
            FONT_PX,
            crate::ui_fonts::primary(),
            &theme,
            true,
            batch,
            true,
        );

        let mut pixmap = tiny_skia::Pixmap::new(pw, ph).expect("pixmap");
        {
            let mut mask = tiny_skia::Mask::new(pw, ph).expect("mask");
            let viewport =
                iced_tiny_skia::graphics::Viewport::with_physical_size(Size::new(pw, ph), scale);
            renderer.draw(
                &mut pixmap.as_mut(),
                &mut mask,
                &viewport,
                &[Rectangle::with_size(size)],
                rgb(theme.bg),
            );
        }
        (pixmap.data().to_vec(), pw, stats)
    }

    /// A full pane rasterised with text runs and with one `fill_text` per cell
    /// is byte-identical, and the batched arm emits an order of magnitude fewer
    /// primitives — at fractional origins too, where an ulp of pen drift shows.
    #[test]
    fn batched_text_runs_paint_the_same_pixels_with_far_fewer_primitives() {
        load_primary_face();
        let cell = crate::pane::cell_dims(crate::ui_fonts::primary_bytes(), FONT_PX, 4.0);
        let screen = ls_screen();

        let cases = [
            (1.0f32, 0.0f32, 0.0f32),
            (1.25, 0.0, 0.0),
            (1.25, 0.4, 0.0),
            (2.0, 0.0, 0.0),
        ];
        let mut numbers = Vec::new();
        for (scale, ox, oy) in cases {
            let rect = Rectangle::new(
                Point::new(ox, oy),
                Size::new(80.0 * cell.w + 2.0 * PADDING, 23.0 * cell.h + 2.0 * PADDING),
            );
            let mut per_cell = pane_with(&screen, cell);
            let mut batched = pane_with(&screen, cell);
            let (want, width, before) =
                render_pane(&mut per_cell, cell, PADDING, rect, scale, false);
            let (got, _, after) = render_pane(&mut batched, cell, PADDING, rect, scale, true);

            let pixels: Vec<(u32, u32)> = want
                .iter()
                .zip(&got)
                .enumerate()
                .filter(|(_, (a, b))| a != b)
                .map(|(i, _)| ((i as u32 / 4) % width, (i as u32 / 4) / width))
                .collect();
            assert!(
                pixels.is_empty(),
                "at {scale}x with the pane at ({ox},{oy}) the batched render differs from \
                 the per-cell one over {} of {} bytes ({} pixels differ, first {:?})",
                want.iter().zip(&got).filter(|(a, b)| a != b).count(),
                want.len(),
                pixels.len(),
                &pixels[..pixels.len().min(12)]
            );
            assert_eq!(
                before.glyph_cells, after.glyph_cells,
                "the two arms must draw the same cells"
            );
            assert!(
                after.fill_text * 10 <= before.fill_text,
                "at {scale}x batching only cut fill_text from {} to {} ({} glyph cells): \
                 not the order of magnitude this change is for",
                before.fill_text,
                after.fill_text,
                before.glyph_cells
            );
            numbers.push((scale, before, after));
        }
        for (scale, before, after) in numbers {
            println!(
                "at {scale}x: {} fill_text for {} glyph cells before, {} after ({}x fewer)",
                before.fill_text,
                before.glyph_cells,
                after.fill_text,
                before.fill_text as f32 / after.fill_text as f32
            );
        }
    }

    /// A pane whose origin puts every glyph on a subpixel-bin edge paints the
    /// same pixels: those cells keep the one-cell path, where the position is the
    /// cell loop's own arithmetic. `6.3` px is `15.375` device px at 1.25x.
    #[test]
    fn a_pane_on_a_subpixel_bin_edge_paints_the_same_pixels() {
        load_primary_face();
        let cell = crate::pane::cell_dims(crate::ui_fonts::primary_bytes(), FONT_PX, 4.0);
        let screen = ls_screen();
        for (scale, ox, oy) in [(1.25f32, 6.3f32, 4.7f32), (1.25, 0.25, 9.0)] {
            let rect = Rectangle::new(
                Point::new(ox, oy),
                Size::new(80.0 * cell.w + 2.0 * PADDING, 23.0 * cell.h + 2.0 * PADDING),
            );
            let mut per_cell = pane_with(&screen, cell);
            let mut batched = pane_with(&screen, cell);
            let (want, _, _) = render_pane(&mut per_cell, cell, PADDING, rect, scale, false);
            let (got, _, _) = render_pane(&mut batched, cell, PADDING, rect, scale, true);
            assert!(
                want == got,
                "at {scale}x with the pane at ({ox},{oy}) the batched render differs from \
                 the per-cell one on a subpixel-bin edge"
            );
        }
    }

    /// The kitty APC a TUI sends before its placeholder cells: a 2×2 raw-RGB
    /// image (`f=24`) as a virtual (`U=1`) placement over a 2×1 cell grid.
    const IMAGE_APC: &[u8] = b"\x1b_Ga=T,f=24,s=2,v=2,i=7,U=1,c=2,r=1;/wAAAP8AAAD///8A\x1b\\";

    /// Two placeholder cells — image id 7 as true colour, row 0 col 0 and col 1.
    const PLACEHOLDER_CELLS: &str = "\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{0305}\u{030D}";

    /// `pane` with [`IMAGE_APC`] placed on the second row and `scroll` lines of
    /// text printed under it.
    fn pane_with_image(cell: CellDims, scroll: usize) -> Pane {
        let mut pane = headless_pane(80, 20, cell);
        pane.ingest(IMAGE_APC);
        pane.ingest(b"\x1b[2;3H\x1b[38;2;0;0;7m");
        pane.ingest(PLACEHOLDER_CELLS.as_bytes());
        for _ in 0..scroll {
            pane.ingest(b"line of scrolling text with words\r\n");
        }
        pane.ingest(b"\x1b[1;1H");
        pane
    }

    /// A repaint with no new terminal output replays every row instead of
    /// walking its cells again.
    #[test]
    fn a_repaint_with_no_new_output_reuses_every_row() {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let size = Size::new(400.0, 200.0);
        let mut pane = headless_pane(40, 10, cell);
        pane.ingest(b"alpha beta gamma\r\ndelta epsilon\r\nzeta");

        let (_, first) = rasterise_arm(&mut pane, size, cell, 1.0, true, true);
        assert!(
            first.rows_decoded >= 3,
            "the first frame decodes: {first:?}"
        );
        assert_eq!(first.rows_reused, 0, "nothing to reuse on a first frame");

        let (_, second) = rasterise_arm(&mut pane, size, cell, 1.0, true, true);
        assert_eq!(
            second.rows_decoded, 0,
            "no new output, so no row may be decoded again: {second:?}"
        );
        assert_eq!(
            second.rows_reused, first.rows_decoded,
            "every row came back from the cache"
        );
        assert_eq!(
            second.fill_text, first.fill_text,
            "the cached rows emit the same primitives"
        );
        assert_eq!(second.glyph_cells, first.glyph_cells);

        // New output raises `force_repaint`, which the cache honours as a full
        // decode even though only one row changed.
        pane.ingest(b"\x1b[1;1Hnew");
        let (_, third) = rasterise_arm(&mut pane, size, cell, 1.0, true, true);
        assert!(
            third.rows_decoded >= 1 && third.rows_reused == 0,
            "a frame with new output must not replay rows: {third:?}"
        );
    }

    /// A reused row must not change a pixel: the second frame of an unchanged
    /// pane rasterises identically with the row cache on and off, at 1.0 and at
    /// the laptop's 1.25 device ratio.
    #[test]
    fn a_reused_row_paints_the_same_pixels() {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let size = Size::new(400.0, 200.0);
        for scale in [1.0f32, 1.25] {
            let mut cached = headless_pane(40, 10, cell);
            let mut fresh = headless_pane(40, 10, cell);
            for pane in [&mut cached, &mut fresh] {
                pane.ingest(b"alpha beta gamma\r\ndelta epsilon\r\n\x1b[4mzeta underline\x1b[0m");
            }
            let _ = rasterise_arm(&mut cached, size, cell, scale, true, true);
            let _ = rasterise_arm(&mut fresh, size, cell, scale, true, false);
            let (a, cached_stats) = rasterise_arm(&mut cached, size, cell, scale, true, true);
            let (b, fresh_stats) = rasterise_arm(&mut fresh, size, cell, scale, true, false);
            assert!(
                cached_stats.rows_reused > 0,
                "at {scale}x the second frame did not reuse a row: {cached_stats:?}"
            );
            assert!(
                a.data == b.data,
                "at {scale}x a reused row paints different pixels than a decoded one"
            );
            assert_eq!(cached_stats.fill_text, fresh_stats.fill_text);
        }
    }

    /// `pane` filled to the bottom, so the next line printed scrolls the whole
    /// pane up one row.
    fn ten_rows(pane: &mut Pane) {
        for line in 0..10 {
            pane.ingest(format!("row {line} of a ten-line pane\r\n").as_bytes());
        }
    }

    /// One more line into [`ten_rows`]: the cursor is on the last row, so every
    /// row moves up and the top row is pruned.
    fn one_more_line(pane: &mut Pane) {
        pane.ingest(b"another line\r\n");
    }

    /// Rows 1-8 as a scroll region with a footer in rows 9-10 that never moves,
    /// and the cursor parked on the region's bottom margin.
    fn region_with_a_footer(pane: &mut Pane) {
        pane.ingest(b"\x1b[9;1Hfooter nine\x1b[10;1Hfooter ten");
        pane.ingest(b"\x1b[1;8r\x1b[8;1H");
        for line in 0..4 {
            pane.ingest(format!("region row {line}\r\n").as_bytes());
        }
    }

    /// One more line into [`region_with_a_footer`]: rows 1-8 scroll, rows 9-10
    /// do not move.
    fn region_scrolls(pane: &mut Pane) {
        pane.ingest(b"region scrolls\r\n");
    }

    /// One scroll frame painted from identical pane state with the row cache on
    /// and off. Both panes take a warm-up frame first, the way a running app
    /// fills its cache. Returns the two rasters and their stats.
    fn scroll_frame(
        scale: f32,
        setup: fn(&mut Pane),
        scroll: fn(&mut Pane),
    ) -> (Raster, Raster, PaintStats, PaintStats) {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let size = Size::new(400.0, 200.0);
        let mut cached = headless_pane(40, 10, cell);
        let mut fresh = headless_pane(40, 10, cell);
        setup(&mut cached);
        setup(&mut fresh);
        let _ = rasterise_arm(&mut cached, size, cell, scale, true, true);
        let _ = rasterise_arm(&mut fresh, size, cell, scale, true, false);
        scroll(&mut cached);
        scroll(&mut fresh);
        let (a, cached_stats) = rasterise_arm(&mut cached, size, cell, scale, true, true);
        let (b, fresh_stats) = rasterise_arm(&mut fresh, size, cell, scale, true, false);
        (a, b, cached_stats, fresh_stats)
    }

    /// Asserts the two arms of a [`scroll_frame`] agree, naming the difference.
    fn assert_same_pixels(scale: f32, case: &str, a: &Raster, b: &Raster) {
        assert!(
            a.data == b.data,
            "{case} at {scale}x: a reused row paints different pixels than a decoded one \
             ({} of {} bytes differ)",
            a.data.iter().zip(&b.data).filter(|(x, y)| x != y).count(),
            a.data.len()
        );
    }

    /// One scroll frame of a pane filled to the bottom paints the same pixels
    /// with the row cache on as off. A scroll re-decodes every row (no reuse),
    /// so this is the guard against a moved row ever being reported clean.
    #[test]
    fn a_full_pane_scroll_paints_the_same_pixels() {
        for scale in [1.0f32, 1.25] {
            let (a, b, cached_stats, fresh_stats) = scroll_frame(scale, ten_rows, one_more_line);
            println!("full-pane scroll at {scale}x: {cached_stats:?}");
            assert_same_pixels(scale, "full-pane scroll", &a, &b);
            assert_eq!(cached_stats.fill_text, fresh_stats.fill_text);
            assert_eq!(
                (cached_stats.rows_decoded, cached_stats.rows_reused),
                (10, 0),
                "at {scale}x a scroll frame no longer re-decodes every row — re-check that \
                 the pixels above still match, then relax this assert: {cached_stats:?}"
            );
        }
    }

    /// Same, for a DECSTBM scroll region with a footer that does not move — the
    /// shape a full-screen TUI produces. Nothing is reused here either today;
    /// it is the guard for an engine that starts reporting untouched rows clean.
    #[test]
    fn a_scroll_region_paints_the_same_pixels() {
        for scale in [1.0f32, 1.25] {
            let (a, b, cached_stats, fresh_stats) =
                scroll_frame(scale, region_with_a_footer, region_scrolls);
            println!("region scroll at {scale}x: {cached_stats:?}");
            assert_eq!(
                cached_stats.rows_decoded + cached_stats.rows_reused,
                10,
                "at {scale}x the frame did not paint every row: {cached_stats:?}"
            );
            assert_same_pixels(scale, "region scroll", &a, &b);
            assert_eq!(cached_stats.fill_text, fresh_stats.fill_text);
        }
    }

    /// Placement geometry is not rebuilt for a frame in which only text moved.
    #[test]
    fn a_pane_with_an_image_reuses_its_placement_geometry() {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let size = Size::new(360.0, 180.0);
        let mut pane = pane_with_image(cell, 0);

        let _ = rasterise(&mut pane, size, cell, 1.0);
        let first = pane.scratch.placements.stats();
        assert_eq!(first.descriptor_reads, 1, "the first frame walks the store");
        assert!(first.rebuilt >= 1, "the first frame builds the boxes");

        // A repaint with no new output touches neither the store nor the boxes.
        let _ = rasterise(&mut pane, size, cell, 1.0);
        let second = pane.scratch.placements.stats();
        assert_eq!(
            second.descriptor_reads, first.descriptor_reads,
            "an unchanged frame must not walk the image store"
        );
        assert_eq!(
            second.rebuilt, first.rebuilt,
            "an unchanged frame reuses boxes"
        );
        assert_eq!(second.reused, first.reused + 1);

        // Text output on rows without a placeholder moves nothing.
        pane.ingest(b"\x1b[9;1Hmore output\r\n");
        let _ = rasterise(&mut pane, size, cell, 1.0);
        assert_eq!(
            pane.scratch.placements.stats().descriptor_reads,
            first.descriptor_reads,
            "text output must not re-read the image store"
        );
    }

    /// The image pass on its own: uncached versus cached, on one snapshot.
    #[test]
    fn placement_geometry_is_not_rebuilt_per_frame() {
        const FRAMES: u64 = 50;
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let pane = pane_with_image(cell, 18);
        let term = &pane.term.term;

        let mut render = libghostty_vt::render::RenderState::new().expect("render state");
        let snapshot = render.update(term).expect("snapshot");

        // The old path: a storage walk and a placeholder decode per frame.
        let start = std::time::Instant::now();
        for _ in 0..FRAMES {
            let boxes = ghostwave::term::virtual_placement_boxes(term, &snapshot, cell);
            assert_eq!(boxes.len(), 1, "the image is on screen");
        }
        let uncached = start.elapsed();

        // The cache on the same snapshot with the frame's dirty flags consumed:
        // a pane repainting with no new output.
        let mut rows = libghostty_vt::render::RowIterator::new().expect("row iterator");
        let mut cache = ghostwave::term::VirtualPlacementCache::default();
        {
            let mut it = rows.update(&snapshot).expect("rows");
            while let Some(row) = it.next() {
                let _ = row.set_dirty(false);
            }
        }
        let _ = snapshot.set_dirty(libghostty_vt::render::Dirty::Clean);
        let start = std::time::Instant::now();
        for _ in 0..FRAMES {
            assert_eq!(cache.update(term, &snapshot, &mut rows, cell).len(), 1);
        }
        let cached = start.elapsed();
        let stats = cache.stats();
        println!(
            "PLACEMENT-WORK frames={FRAMES} uncached={uncached:?} cached={cached:?} \
             storage_walks={} rebuilt={} reused={}",
            stats.descriptor_reads, stats.rebuilt, stats.reused
        );
        assert_eq!(
            stats.descriptor_reads, 1,
            "only the first frame walks the image store"
        );
        assert_eq!(
            stats.reused,
            FRAMES - 1,
            "every frame after the first reuses the boxes"
        );
    }

    /// What one arm of [`repaint_work_with_an_image_and_scrolling_text`] did.
    struct Measured {
        rows_decoded: usize,
        fill_text: usize,
        descriptors: u64,
        rebuilt: u64,
        reused: u64,
        elapsed: std::time::Duration,
    }

    fn measure(scroll: bool, reuse: bool, frames: usize) -> Measured {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let size = Size::new(720.0, 360.0);
        let mut pane = pane_with_image(cell, 18);
        let mut rows_decoded = 0;
        let mut fill_text = 0;
        let start = std::time::Instant::now();
        for _ in 0..frames {
            if scroll {
                pane.ingest(b"another line\r\n");
            }
            let (_, stats) = rasterise_arm(&mut pane, size, cell, 1.0, true, reuse);
            rows_decoded += stats.rows_decoded;
            fill_text += stats.fill_text;
        }
        let elapsed = start.elapsed();
        let stats = pane.scratch.placements.stats();
        Measured {
            rows_decoded,
            fill_text,
            descriptors: stats.descriptor_reads,
            rebuilt: stats.rebuilt,
            reused: stats.reused,
            elapsed,
        }
    }

    /// The repaint-heavy case the audit names — an image under text — for both
    /// painters; `--nocapture` prints the numbers the PR quotes. Its `scroll`
    /// arm writes from row 1, so it never scrolls: the pixel tests above do.
    #[test]
    fn repaint_work_with_an_image_and_scrolling_text() {
        const FRAMES: usize = 20;
        let mut report = String::new();
        for (label, scroll) in [("still", false), ("scrolling", true)] {
            let decoded = measure(scroll, false, FRAMES);
            let reused = measure(scroll, true, FRAMES);
            report.push_str(&format!(
                "{label}: decoded rows={} -> {}, fill_text={} -> {}, \
                 placement descriptors={} -> {}, rebuilt={} -> {}, cached frames={} ; \
                 {:?} -> {:?}\n",
                decoded.rows_decoded,
                reused.rows_decoded,
                decoded.fill_text,
                reused.fill_text,
                decoded.descriptors,
                reused.descriptors,
                decoded.rebuilt,
                reused.rebuilt,
                reused.reused,
                decoded.elapsed,
                reused.elapsed,
            ));
            assert!(
                reused.rows_decoded <= decoded.rows_decoded,
                "{label}: reuse decoded more rows than the plain painter"
            );
            assert!(
                reused.descriptors <= decoded.descriptors,
                "{label}: reuse walked the image store more often"
            );
        }
        println!("REPAINT-WORK\n{report}");
    }

    /// An iced colour as the bytes the raster holds.
    fn rgb8(c: Color) -> (u8, u8, u8) {
        (
            (c.r * 255.0).round() as u8,
            (c.g * 255.0).round() as u8,
            (c.b * 255.0).round() as u8,
        )
    }

    /// The colour palette entry `index` resolves to in the pane's render state.
    fn palette_colour(pane: &mut Pane, index: usize) -> (u8, u8, u8) {
        let snapshot = pane
            .scratch
            .render_state
            .update(&pane.term.term)
            .expect("render state update");
        let colors = snapshot.colors().expect("colors");
        let c = colors.palette[index];
        (c.r, c.g, c.b)
    }

    /// A grapheme-less cell paints its SGR foreground: the tail of an inverse
    /// wide glyph holds no grapheme but still has to paint the cell green.
    #[test]
    fn inverse_empty_cell_uses_sgr_fg_color() {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let size = Size::new(240.0, 120.0);
        let theme = ghostwave::theme::by_name("tokyonight");
        let default_fg = rgb8(rgb(theme.fg));

        // The card's own sequence: a printed space keeps a grapheme, so its
        // inverse box comes from the cell's background fill.
        let mut spaces = headless_pane(24, 6, cell);
        spaces.ingest(b"\x1b[32;7m   \x1b[0m");
        let green = palette_colour(&mut spaces, 2);
        assert_ne!(
            green, default_fg,
            "palette 2 must differ from the default fg"
        );
        let raster = rasterise(&mut spaces, size, cell, 1.0);
        let x = PADDING as u32 + cell.w as u32 / 2;
        let y = PADDING as u32 + cell.h as u32 / 2;
        assert_eq!(
            raster.at(x, y),
            green,
            "the inverse space at ({x},{y}) is {:?}, not the SGR green {green:?}",
            raster.at(x, y)
        );

        let mut pane = headless_pane(24, 6, cell);
        pane.ingest("\x1b[32;7m\u{65e5}\x1b[0m".as_bytes());
        let green = palette_colour(&mut pane, 2);
        assert_ne!(
            green, default_fg,
            "palette 2 must differ from the default fg"
        );

        let raster = rasterise(&mut pane, size, cell, 1.0);
        let x = PADDING as u32 + cell.w as u32 + cell.w as u32 / 2;
        let y = PADDING as u32 + cell.h as u32 / 2;
        assert_eq!(
            raster.at(x, y),
            green,
            "the wide glyph's tail cell at ({x},{y}) is {:?}, not the SGR green {green:?}",
            raster.at(x, y)
        );
    }

    /// A hollow block cursor outlines its cell and leaves the interior alone:
    /// for `BlockHollow` and for a pane that is not focused.
    #[test]
    fn block_hollow_cursor_leaves_interior_unfilled() {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let size = Size::new(240.0, 120.0);
        let theme = ghostwave::theme::by_name("tokyonight");
        let bg = rgb8(rgb(theme.bg));
        let ink = rgb8(rgb(theme.cursor));
        let x0 = PADDING as u32;
        let y0 = PADDING as u32;
        let cx = x0 + cell.w as u32 / 2;
        let cy = y0 + cell.h as u32 / 2;

        // libghostty-vt 0.2.2 reports Block/Underline/Bar for DECSCUSR 0-6 and
        // never BlockHollow, so the raster half drives the hollow branch through
        // the unfocused pane and the predicate covers BlockHollow itself.
        assert!(
            cursor_is_hollow(CursorVisualStyle::BlockHollow, true),
            "BlockHollow must be stroked, not filled"
        );
        let mut pane = headless_pane(24, 6, cell);
        pane.ingest(b"\x1b[2 q");
        let (raster, _) = rasterise_pane(&mut pane, size, cell, 1.0, true, true, false);
        assert!(
            raster.coverage(cx, cy, bg, ink) < 0.2,
            "the unfocused cursor's centre at ({cx},{cy}) is filled"
        );
        assert!(
            raster.coverage(x0, cy, bg, ink) >= 0.5,
            "the unfocused cursor's left border at ({x0},{cy}) is not drawn"
        );
        assert!(
            raster.coverage(cx, y0, bg, ink) >= 0.5,
            "the unfocused cursor's top border at ({cx},{y0}) is not drawn"
        );
    }

    /// A focused solid block fills its cell with the cursor colour and draws the
    /// glyph over it in the pane background, which is what makes it readable.
    #[test]
    fn solid_block_cursor_inverts_the_glyph() {
        load_primary_face();
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let size = Size::new(240.0, 120.0);
        let theme = ghostwave::theme::by_name("tokyonight");
        let bg = rgb8(rgb(theme.bg));
        let ink = rgb8(rgb(theme.cursor));

        let mut pane = headless_pane(24, 6, cell);
        pane.ingest(b"\x1b[1;1H#\x1b[1;1H");
        let (col, row) = reported_cursor(&mut pane).expect("the pane reports its cursor");
        let (raster, _) = rasterise_pane(&mut pane, size, cell, 1.0, true, true, true);
        let x0 = PADDING as u32 + col as u32 * cell.w as u32;
        let y0 = PADDING as u32 + row as u32 * cell.h as u32;

        let (mut block_px, mut glyph_px) = (0, 0);
        for y in y0..(y0 + cell.h as u32) {
            for x in x0..(x0 + cell.w as u32) {
                if raster.coverage(x, y, bg, ink) > 0.5 {
                    block_px += 1;
                } else if raster.coverage(x, y, ink, bg) > 0.5 {
                    glyph_px += 1;
                }
            }
        }
        assert!(
            block_px > (cell.w * cell.h / 2.0) as u32,
            "the focused block at ({col},{row}) is not filled with the cursor colour: \
             {block_px} of {} pixels, {glyph_px} inverted glyph pixels, cell corner {:?}",
            (cell.w * cell.h) as u32,
            raster.at(x0, y0)
        );
        assert!(
            glyph_px >= 4,
            "the block cursor covers its glyph: {glyph_px} background-coloured pixels in the cell"
        );
    }

    /// `SGR 8` (invisible) draws no glyph, which is how a password prompt hides
    /// what it echoes.
    #[test]
    fn invisible_sgr_skips_the_glyph() {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let size = Size::new(240.0, 120.0);
        let theme = ghostwave::theme::by_name("tokyonight");
        let bg = rgb8(rgb(theme.bg));

        let mut pane = headless_pane(24, 6, cell);
        pane.ingest(b"\x1b[8mX\x1b[0m");
        let raster = rasterise(&mut pane, size, cell, 1.0);
        for y in (PADDING as u32)..(PADDING as u32 + cell.h as u32) {
            for x in (PADDING as u32)..(PADDING as u32 + cell.w as u32) {
                assert_eq!(
                    raster.at(x, y),
                    bg,
                    "the invisible cell has ink at ({x},{y})"
                );
            }
        }
    }

    /// No DECSCUSR code makes the render state report `BlockHollow`, so the
    /// hollow branch is pinned through focus and this predicate.
    #[test]
    fn decscusr_never_reports_block_hollow() {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        for code in 0..=6 {
            let mut pane = headless_pane(24, 6, cell);
            pane.ingest(format!("\x1b[{code} q").as_bytes());
            let style = pane
                .scratch
                .render_state
                .update(&pane.term.term)
                .expect("update")
                .cursor_visual_style()
                .expect("cursor style");
            assert_ne!(
                style,
                CursorVisualStyle::BlockHollow,
                "DECSCUSR {code} reports a hollow block"
            );
        }
    }

    /// A full repaint or a `force_repaint` drops the decoded rows instead of
    /// replaying them.
    #[test]
    fn dirty_full_or_force_repaint_invalidates_row_cache() {
        let cell = CellDims {
            w: 9.0,
            h: 18.0,
            baseline: 14.0,
        };
        let size = Size::new(400.0, 200.0);
        let mut pane = headless_pane(40, 10, cell);
        pane.ingest(b"alpha beta gamma\r\ndelta epsilon\r\nzeta");

        let (_, first) = rasterise_arm(&mut pane, size, cell, 1.0, true, true);
        assert!(first.rows_decoded > 0, "the first frame decodes: {first:?}");
        let (_, reused) = rasterise_arm(&mut pane, size, cell, 1.0, true, true);
        assert!(
            reused.rows_reused > 0,
            "an unchanged frame must come from the cache: {reused:?}"
        );

        pane.term.force_repaint = true;
        let (_, forced) = rasterise_arm(&mut pane, size, cell, 1.0, true, true);
        assert_eq!(
            forced.rows_reused, 0,
            "force_repaint replayed cached rows: {forced:?}"
        );
        assert!(
            forced.rows_decoded >= first.rows_decoded,
            "force_repaint must decode every row: {forced:?}"
        );

        let (_, again) = rasterise_arm(&mut pane, size, cell, 1.0, true, true);
        assert!(again.rows_reused > 0, "the cache refilled: {again:?}");

        pane.scratch
            .render_state
            .update(&pane.term.term)
            .expect("render state update")
            .set_dirty(Dirty::Full)
            .expect("set dirty");
        let (_, full) = rasterise_arm(&mut pane, size, cell, 1.0, true, true);
        assert_eq!(
            full.rows_reused, 0,
            "a Full dirty state replayed cached rows: {full:?}"
        );
    }
}
