//! iced `pane_grid` pane layer: one canvas per terminal cell, painted at the
//! bounds iced gives it; the tab's own `pane_grid::State` is the layout
//! authority and a cell may hold a stack. Floating panes are out of scope.

use ghostwave::layout::SplitDir;
use ghostwave::term::{CellDims, MouseEv, MouseEvKind};
use ghostwave::theme::Rgb;
use ghostwave::theme::Theme as GhostTheme;
use iced::widget::canvas::{self, Action, Event, Frame, Geometry};
use iced::widget::pane_grid::{self, Axis, Content, PaneGrid, TitleBar};
use iced::widget::{Canvas, Stack, container, text};
use iced::{
    Background, Border, Element, Fill, Font, Length, Padding, Point, Rectangle, Renderer, Size,
    Theme, alignment, mouse,
};

use crate::Message;
use crate::app::{AppState, GridPane, Tab};
use crate::keys;
use crate::pane::{ContentPane, PaneEntry, PaneId, SharedPane};
use crate::pane_canvas::{self, CanvasState};
use crate::ui_fonts;

/// Background kept between the terminal areas of two neighbouring panes, in px.
///
/// Half is each pane's side of the divider, so the terminal areas stay apart while the cells themselves touch.
pub const PANE_GAP: f32 = 4.0;

/// Inset of a pane's terminal area inside its cell, in px.
pub const PANE_INSET: f32 = 2.0;

/// Height of a pane's label band (its title bar), in px.
pub const TITLE_H: f32 = 16.0;

/// A cell's smallest extent on either axis, in px.
pub const MIN_SIZE: f32 = 50.0;

/// Converts pane bounds in px to cols and rows, clamped to at least 1x1.
pub fn bounds_to_cols_rows(width: f32, height: f32, cell: CellDims, padding: f32) -> (u16, u16) {
    if width.is_nan() || height.is_nan() {
        return (1, 1);
    }
    let cols = ((width - 2.0 * padding) / cell.w).max(1.0) as u16;
    let rows = ((height - 2.0 * padding) / cell.h).max(1.0) as u16;
    (cols.max(1), rows.max(1))
}

/// Maps a clicked grid cell to the tab pane index of that cell's active member.
pub fn cell_active_pane_index(
    grid: &pane_grid::State<GridPane>,
    cell: pane_grid::Pane,
    index_of: impl Fn(PaneId) -> Option<usize>,
) -> Option<usize> {
    grid.get(cell)
        .and_then(GridPane::active_id)
        .and_then(index_of)
}

/// Maps a clicked grid cell to the tab pane index of that cell's active member.
pub fn click_to_pane_index(
    grid: &pane_grid::State<GridPane>,
    tab: &Tab,
    cell: pane_grid::Pane,
) -> Option<usize> {
    cell_active_pane_index(grid, cell, |id| tab.index_of(id))
}

/// Gutter the grid leaves between neighbouring cells, in px: none.
///
/// Cells touch so neighbouring frames meet; the gap that separates terminal areas is [`inset`]'s and a split is grabbable via [`SPLIT_GRAB_W`].
pub const SPACING: f32 = 0.0;

/// Width of the band, in px, in which a split can be grabbed, with frames on.
///
/// Handed to iced as split leeway only with frames on — without frames a band would swallow the click that focuses the pane.
pub const SPLIT_GRAB_W: f32 = 4.0;

/// Inset of a pane's terminal area inside its cell, in px.
///
/// [`PANE_GAP`] split over the two panes sharing an edge plus [`PANE_INSET`]; zero without frames, so panes touch.
pub fn inset(frames: bool) -> f32 {
    if frames {
        PANE_INSET + PANE_GAP / 2.0
    } else {
        0.0
    }
}

/// A cell's frame stroke and the inset it puts its terminal area at, in px.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellMetrics {
    /// Width of the frame stroke drawn on the cell's own edge.
    pub frame: f32,
    /// Inset of the terminal area inside the cell, the stroke included.
    pub padding: f32,
}

/// The frame stroke and the inset a cell's terminal area sits at, in px.
///
/// The padding is the same focused or not, so focus never moves text or resizes the terminal; only the stroke width follows focus.
pub fn cell_metrics(frames: bool, focused: bool) -> CellMetrics {
    let frame = if !frames {
        0.0
    } else if focused {
        pane_canvas::FRAME_ACTIVE_W
    } else {
        pane_canvas::FRAME_INACTIVE_W
    };
    let padding = if frames {
        inset(frames) + pane_canvas::FRAME_ACTIVE_W
    } else {
        0.0
    };
    CellMetrics { frame, padding }
}

/// Which side of a cell an edge is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

/// The cells that share `side` of `r`, each with the band of that edge it
/// covers as `(lo, hi)` along the perpendicular axis: a T layout's neighbour
/// meets only part of an edge, and one cell can face two of them.
fn neighbours(
    regions: &std::collections::BTreeMap<pane_grid::Pane, Rectangle>,
    pane: pane_grid::Pane,
    r: Rectangle,
    side: Side,
) -> Vec<(pane_grid::Pane, f32, f32)> {
    const EPS: f32 = 0.01;
    regions
        .iter()
        .filter_map(|(other, o)| {
            if *other == pane {
                return None;
            }
            let (meets, lo, hi) = match side {
                Side::Right => (
                    (o.x - (r.x + r.width)).abs() < EPS,
                    o.y.max(r.y),
                    (o.y + o.height).min(r.y + r.height),
                ),
                Side::Left => (
                    ((o.x + o.width) - r.x).abs() < EPS,
                    o.y.max(r.y),
                    (o.y + o.height).min(r.y + r.height),
                ),
                Side::Bottom => (
                    (o.y - (r.y + r.height)).abs() < EPS,
                    o.x.max(r.x),
                    (o.x + o.width).min(r.x + r.width),
                ),
                Side::Top => (
                    ((o.y + o.height) - r.y).abs() < EPS,
                    o.x.max(r.x),
                    (o.x + o.width).min(r.x + r.width),
                ),
            };
            (meets && hi - lo > EPS).then_some((*other, lo, hi))
        })
        .collect()
}

/// One frame stroke, in device pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stroke {
    /// A vertical stroke covers a column; a horizontal one covers a row.
    vertical: bool,
    /// First device column (vertical) or row (horizontal) covered.
    at: i32,
    /// First device row (vertical) or column (horizontal) covered.
    from: i32,
    /// One past the last device row (vertical) / column (horizontal) covered.
    to: i32,
    /// Width in device pixels, extending away from `at` toward the cell body.
    width: i32,
    /// Whether the edge is painted in the focused frame colour.
    active: bool,
}

impl Stroke {
    /// Whether two strokes cover the same pixels on the same axis.
    fn same_geometry(&self, other: &Stroke) -> bool {
        self.vertical == other.vertical
            && self.at == other.at
            && self.from == other.from
            && self.to == other.to
            && self.width == other.width
    }
}

/// The width of a frame stroke in device pixels — not logical ones, so at a
/// fractional ratio a one-pixel stroke still lands on one device pixel
/// instead of half-lit across two.
fn stroke_width(active: bool, scale: f32) -> i32 {
    if active {
        (pane_canvas::FRAME_ACTIVE_W * scale).round().max(1.0) as i32
    } else {
        (pane_canvas::FRAME_INACTIVE_W * scale).round().max(1.0) as i32
    }
}

/// Emits one edge of a cell, cut at the bands a focused neighbour shares so
/// only the shared band takes the active colour. `limit` is the canvas extent
/// across the stroke: a canvas narrower than the stroke must not panic.
#[allow(clippy::too_many_arguments)]
fn push_edge(
    out: &mut Vec<Stroke>,
    vertical: bool,
    at: i32,
    limit: i32,
    lo: i32,
    hi: i32,
    own_active: bool,
    focused_bands: &[(i32, i32)],
    scale: f32,
) {
    if hi <= lo {
        return;
    }
    let mut cuts = vec![lo, hi];
    if !own_active {
        for &(a, b) in focused_bands {
            cuts.push(a.clamp(lo, hi));
            cuts.push(b.clamp(lo, hi));
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    for band in cuts.windows(2) {
        let (from, to) = (band[0], band[1]);
        if to <= from {
            continue;
        }
        let active = own_active || focused_bands.iter().any(|&(a, b)| a <= from && b >= to);
        let w = stroke_width(active, scale);
        out.push(Stroke {
            vertical,
            at: at.clamp(0, (limit - w).max(0)),
            from,
            to,
            width: w,
            active,
        });
    }
}

/// Every frame stroke the grid needs, in device pixels: a cell owns its left and
/// top edges, cut at the bands its neighbours share; a right or bottom edge is
/// drawn only when nothing shares it.
pub(crate) fn frame_strokes(
    regions: &std::collections::BTreeMap<pane_grid::Pane, Rectangle>,
    focused: Option<pane_grid::Pane>,
    scale: f32,
    size: Size,
) -> Vec<Stroke> {
    let dev = |v: f32| (v * scale).round() as i32;
    let dev_w = dev(size.width).max(1);
    let dev_h = dev(size.height).max(1);
    let mut out: Vec<Stroke> = Vec::new();

    for (pane, r) in regions {
        let active_here = focused == Some(*pane);
        let right = neighbours(regions, *pane, *r, Side::Right);
        let bottom = neighbours(regions, *pane, *r, Side::Bottom);
        let left = neighbours(regions, *pane, *r, Side::Left);
        let top = neighbours(regions, *pane, *r, Side::Top);

        let x0 = dev(r.x).clamp(0, dev_w - 1);
        let x1 = dev(r.x + r.width).clamp(0, dev_w);
        let y0 = dev(r.y).clamp(0, dev_h - 1);
        let y1 = dev(r.y + r.height).clamp(0, dev_h);

        let bands = |ns: &[(pane_grid::Pane, f32, f32)]| -> Vec<(i32, i32)> {
            ns.iter()
                .filter(|(other, ..)| focused == Some(*other))
                .map(|&(_, lo, hi)| (dev(lo), dev(hi)))
                .collect()
        };
        push_edge(
            &mut out,
            true,
            x0,
            dev_w,
            y0,
            y1,
            active_here,
            &bands(&left),
            scale,
        );
        push_edge(
            &mut out,
            false,
            y0,
            dev_h,
            x0,
            x1,
            active_here,
            &bands(&top),
            scale,
        );

        // Right and bottom: only where nothing shares them, and inside the
        // canvas so the outermost line is not clipped away.
        if right.is_empty() {
            let active = active_here;
            let w = stroke_width(active, scale);
            out.push(Stroke {
                vertical: true,
                at: (x1 - w).clamp(0, (dev_w - w).max(0)),
                from: y0,
                to: y1,
                width: w,
                active,
            });
        }
        if bottom.is_empty() {
            let active = active_here;
            let w = stroke_width(active, scale);
            out.push(Stroke {
                vertical: false,
                at: (y1 - w).clamp(0, (dev_h - w).max(0)),
                from: x0,
                to: x1,
                width: w,
                active,
            });
        }
    }

    // Two cells that round onto the same boundary emit the same pixels; keep
    // one stroke, focused if either owner was.
    let mut merged: Vec<Stroke> = Vec::with_capacity(out.len());
    for s in out {
        match merged.iter_mut().find(|m| m.same_geometry(&s)) {
            Some(m) => m.active |= s.active,
            None => merged.push(s),
        }
    }
    merged
}

/// Paints every frame stroke into `frame`, in canvas-local coordinates.
/// Generic over the renderer so a headless test can rasterise the same
/// strokes through `iced_tiny_skia`.
pub(crate) fn paint_frames<R>(
    frame: &mut Frame<R>,
    regions: &std::collections::BTreeMap<pane_grid::Pane, Rectangle>,
    focused: Option<pane_grid::Pane>,
    theme: &GhostTheme,
    scale: f32,
    size: Size,
) where
    R: iced::advanced::graphics::geometry::Renderer,
{
    let inv = 1.0 / scale;
    for stroke in frame_strokes(regions, focused, scale, size) {
        let color = if stroke.active {
            theme.frame_active
        } else {
            theme.frame
        };
        let (x, y, w, h) = if stroke.vertical {
            (
                stroke.at as f32 * inv,
                stroke.from as f32 * inv,
                stroke.width as f32 * inv,
                (stroke.to - stroke.from) as f32 * inv,
            )
        } else {
            (
                stroke.from as f32 * inv,
                stroke.at as f32 * inv,
                (stroke.to - stroke.from) as f32 * inv,
                stroke.width as f32 * inv,
            )
        };
        if w > 0.0 && h > 0.0 {
            frame.fill_rectangle(Point::new(x, y), Size::new(w, h), pane_canvas::rgb(color));
        }
    }
}

/// The cell rects currently visible on screen: when a pane is maximized/zoomed,
/// `iced::widget::PaneGrid` renders only that pane across the full bounds,
/// whereas `grid.layout().pane_regions(...)` still reports the un-maximized
/// split tree.
pub(crate) fn visible_regions(
    grid: &pane_grid::State<GridPane>,
    size: Size,
) -> std::collections::BTreeMap<pane_grid::Pane, Rectangle> {
    if let Some(pane) = grid.maximized()
        && grid.get(pane).is_some()
    {
        let mut regions = std::collections::BTreeMap::new();
        regions.insert(pane, Rectangle::new(Point::ORIGIN, size));
        return regions;
    }
    grid.layout().pane_regions(SPACING, MIN_SIZE, size)
}

/// The frame layer: one canvas over the whole grid, painting the strokes after
/// every cell has drawn its background.
struct FrameOverlay<'a> {
    grid: &'a pane_grid::State<GridPane>,
    /// The tab's focused pane, whose edges take the active frame colour.
    focused: Option<PaneId>,
    theme: GhostTheme,
    scale: f32,
}

impl canvas::Program<Message> for FrameOverlay<'_> {
    type State = ();

    fn update(
        &self,
        _state: &mut Self::State,
        _event: &Event,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Option<Action<Message>> {
        // The frames are paint only: a click belongs to the grid below.
        None
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let regions = visible_regions(self.grid, bounds.size());
        let focused = regions.iter().find_map(|(pane, _)| {
            let id = self.grid.get(*pane)?.active_id()?;
            (Some(id) == self.focused).then_some(*pane)
        });
        paint_frames(
            &mut frame,
            &regions,
            focused,
            &self.theme,
            self.scale,
            bounds.size(),
        );
        vec![frame.into_geometry()]
    }
}

/// The rect a pane paints into: the canvas' bounds snapped inward to whole
/// device pixels, so it covers only pixels the canvas owns and its edges stay
/// crisp at a fractional scale.
fn snap_to_device(bounds: Rectangle, scale: f32) -> Rectangle {
    let inv = 1.0 / scale;
    let x0 = ((bounds.x * scale).ceil() * inv) - bounds.x;
    let y0 = ((bounds.y * scale).ceil() * inv) - bounds.y;
    let x1 = ((bounds.x + bounds.width) * scale).floor() * inv - bounds.x;
    let y1 = ((bounds.y + bounds.height) * scale).floor() * inv - bounds.y;
    Rectangle {
        x: x0,
        y: y0,
        width: (x1 - x0).max(0.0),
        height: (y1 - y0).max(0.0),
    }
}

/// The grid axis a split direction splits along. `SplitDir::Horizontal` is
/// side-by-side, which is iced's vertical axis: the two enums are crossed.
pub fn axis(dir: SplitDir) -> Axis {
    match dir {
        SplitDir::Horizontal => Axis::Vertical,
        SplitDir::Vertical => Axis::Horizontal,
    }
}

/// The split direction a grid axis splits along; the inverse of [`axis`].
pub fn dir_of(axis: Axis) -> SplitDir {
    match axis {
        Axis::Vertical => SplitDir::Horizontal,
        Axis::Horizontal => SplitDir::Vertical,
    }
}

/// The pane-grid band of the window: the grid, with the pane frames painted
/// over it in one pass — a separate canvas, so a shared edge's stroke is drawn
/// once after every cell's background.
pub fn view<'a>(state: &'a AppState, mouse_tracking: Vec<usize>) -> Element<'a, Message> {
    let tab = state.current();
    let focused = tab.entry(tab.active).map(|entry| entry.id());
    let mut layers: Vec<Element<'a, Message>> = vec![grid(state, mouse_tracking).into()];
    layers.extend(frame_layer(
        state.show_frames,
        &tab.grid,
        focused,
        state.theme,
        state.scale,
    ));

    container(Stack::with_children(layers).width(Fill).height(Fill))
        .style(move |_theme| container::Style {
            background: Some(pane_canvas::rgb(state.theme.bg).into()),
            ..container::Style::default()
        })
        .width(Fill)
        .height(Fill)
        .into()
}

/// The frame layer for this grid, or `None` when frames are off: cells have no
/// frame inset in that mode, so a stroke stacked over them would cover glyphs.
fn frame_layer<'a>(
    show_frames: bool,
    grid: &'a pane_grid::State<GridPane>,
    focused: Option<PaneId>,
    theme: GhostTheme,
    scale: f32,
) -> Option<Element<'a, Message>> {
    show_frames.then(|| {
        Canvas::new(FrameOverlay {
            grid,
            focused,
            theme,
            scale,
        })
        .width(Fill)
        .height(Fill)
        .into()
    })
}

/// Builds the pane grid from the tab's own state: one pane per cell, each the
/// cell's active pane — a terminal drawn by its own canvas, or a content pane's
/// own widget — under a title bar, and framed by its own container border.
fn grid<'a>(state: &'a AppState, mouse_tracking: Vec<usize>) -> PaneGrid<'a, Message> {
    let tab = state.current();
    let tab_index = state.active_tab;
    let frames = state.show_frames;
    let active = tab.active;
    let theme = state.theme;
    let (cell, font_px, padding) = (state.cell, state.config.font_size, state.config.padding);
    let font = ui_fonts::primary();
    let scale = state.scale;
    let replace_title = state.config.dynamic_title != crate::ui_config::DynamicTitleMode::Off;

    PaneGrid::new(&tab.grid, move |_cell, payload: &GridPane, _maximized| {
        let index = payload.active_id().and_then(|id| tab.index_of(id));
        let entry = index.and_then(|index| tab.entry(index));
        let focused = index == Some(active);
        let metrics = cell_metrics(frames, focused);
        let (label_fg, band_bg) = label_band_colors(focused, &theme);
        let body: Element<'a, Message> = match entry {
            Some(PaneEntry::Term(handle)) => container(Element::new(PaneCanvas {
                tab: tab_index,
                pane: index.unwrap_or_default(),
                pane_id: entry.map(|entry| entry.id()).unwrap_or(PaneId(0)),
                handle: handle.clone(),
                cell,
                font_px,
                padding,
                scale,
                tracking: index.is_some_and(|index| mouse_tracking.contains(&index)),
                focused,
                theme,
            }))
            .padding(metrics.padding)
            .into(),
            Some(PaneEntry::Content(content)) => content_body(content, metrics.padding, theme),
            None => text("").into(),
        };
        let mut content = Content::new(body);
        if frames {
            let position = index.map(|index| index + 1).unwrap_or(1);
            let stack_info = if payload.panes.len() > 1 {
                Some((payload.active, payload.panes.len()))
            } else {
                None
            };
            let label = match entry {
                Some(PaneEntry::Term(handle)) => {
                    pane_canvas::cell_label(handle, position, stack_info, replace_title)
                }
                Some(PaneEntry::Content(content)) => content.label(),
                None => String::new(),
            };
            content = content.title_bar(TitleBar::new(label_band(&label, label_fg, band_bg, font)));
        }
        content.style(move |_theme| container::Style {
            background: Some(pane_canvas::rgb(theme.bg).into()),
            ..container::Style::default()
        })
    })
    .spacing(SPACING)
    .min_size(MIN_SIZE)
    .on_click(move |pane| {
        let index = click_to_pane_index(&tab.grid, tab, pane).unwrap_or(tab.active);
        Message::FocusPane(index)
    })
    .on_resize(if frames { SPLIT_GRAB_W } else { 0.0 }, |event| {
        Message::GridResize {
            split: event.split,
            ratio: event.ratio,
        }
    })
    .on_drag(Message::GridDrag)
    .style(move |_theme| grid_style(&theme))
    .width(Fill)
    .height(Fill)
}

/// A content pane's own widget tree, inset inside its cell's frame and clipped to it.
///
/// The pane is not a terminal, so it brings its own widget instead of a [`PaneCanvas`].
fn content_body<'a>(
    content: &'a ContentPane,
    inset: f32,
    theme: GhostTheme,
) -> Element<'a, Message> {
    let body: Element<'a, Message> = match content {
        ContentPane::Preview { pane, .. } => pane.view::<Message>(&theme),
        ContentPane::Ai { id, pane } => {
            let id = *id;
            pane.view(&Theme::Dark).map(move |msg| match msg {
                crate::ai::AiMessage::InputChanged(_) => Message::Noop,
                msg => Message::Ai { id, msg },
            })
        }
        ContentPane::Visualizer { pane, .. } => pane.view::<Message>(&theme),
    };
    container(body)
        .width(Fill)
        .height(Fill)
        .padding(inset)
        .clip(true)
        .into()
}

/// Text and band colour of a pane's title bar: the focused pair, then the dim
/// frame an unfocused row sits on.
pub(crate) fn label_band_colors(focused: bool, theme: &GhostTheme) -> (Rgb, Rgb) {
    if focused {
        (theme.tab_bg, theme.frame_active)
    } else {
        (theme.fg, theme.frame)
    }
}

/// The pane's label as a filled band, the canvas layer's chip turned into a title
/// bar; a long label is clipped rather than wrapped, so the band keeps its height.
fn label_band<'a>(label: &str, fg: Rgb, bg: Rgb, font: Font) -> Element<'a, Message> {
    container(
        text(label.to_string())
            .size(pane_canvas::LABEL_PX)
            .font(font)
            .color(pane_canvas::rgb(fg))
            .wrapping(text::Wrapping::None),
    )
    .width(Length::Shrink)
    .height(TITLE_H)
    .padding(Padding {
        top: 0.0,
        right: pane_canvas::LABEL_PAD,
        bottom: 0.0,
        left: pane_canvas::LABEL_PAD,
    })
    .align_y(alignment::Vertical::Center)
    .style(move |_theme| container::Style {
        background: Some(pane_canvas::rgb(bg).into()),
        text_color: Some(pane_canvas::rgb(fg)),
        ..container::Style::default()
    })
    .into()
}

/// The grid's own highlights in this front-end's palette: the drag target is a
/// tint of the focused frame colour, the split lines are the frame colours.
fn grid_style(theme: &GhostTheme) -> pane_grid::Style {
    pane_grid::Style {
        hovered_region: pane_grid::Highlight {
            background: Background::Color(iced::Color {
                a: 0.25,
                ..pane_canvas::rgb(theme.frame_active)
            }),
            border: Border {
                color: pane_canvas::rgb(theme.frame_active),
                width: pane_canvas::FRAME_ACTIVE_W,
                radius: 0.0.into(),
            },
        },
        picked_split: pane_grid::Line {
            color: pane_canvas::rgb(theme.frame_active),
            width: pane_canvas::FRAME_ACTIVE_W,
        },
        hovered_split: pane_grid::Line {
            color: pane_canvas::rgb(theme.frame),
            width: pane_canvas::FRAME_INACTIVE_W,
        },
    }
}

/// One pane's terminal, painted at the canvas's own bounds.
///
/// Mouse events arrive in pane coordinates; `bounds` is the canvas's rect in window coords, so pane-local position is the cursor offset.
pub struct PaneCanvas {
    /// Tab these panes belong to, so forwarded events can be tagged.
    pub tab: usize,
    /// The pane's index into its tab, kept for logging and mouse tracking.
    pub pane: usize,
    /// The pane's identity.
    ///
    /// Events are tagged with this rather than the index, which is only meaningful for the layout generation that produced it.
    pub pane_id: PaneId,
    pub handle: SharedPane,
    pub cell: CellDims,
    pub font_px: f32,
    pub padding: f32,
    /// The window's device-pixel ratio, for snapping the pane's fill to whole
    /// device pixels.
    pub scale: f32,
    /// The pane's application currently tracks the mouse; cursor motion is
    /// delivered to it continuously and only to it.
    pub tracking: bool,
    /// Whether this is the tab's focused pane, which decides the cursor's shape.
    pub focused: bool,
    pub theme: GhostTheme,
}

impl<Renderer> iced::advanced::Widget<Message, Theme, Renderer> for PaneCanvas
where
    Renderer: iced::advanced::Renderer
        + iced::advanced::text::Renderer<Font = Font>
        + iced::advanced::image::Renderer<Handle = iced::widget::image::Handle>,
{
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        _tree: &mut iced::advanced::widget::Tree,
        _renderer: &Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        iced::advanced::layout::Node::new(limits.max())
    }

    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<CanvasState>()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(CanvasState::default())
    }

    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<CanvasState>();
        let bounds = layout.bounds();
        match event {
            iced::Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                let point = cursor.position_over(bounds);
                debug_mouse("press", self.pane, Some(*button), state, bounds, point);
                let Some(point) = point else {
                    return;
                };
                let Some(pressed) = pane_canvas::vt_button(*button) else {
                    return;
                };
                state.press(*button);
                shell.publish(self.mouse_message(
                    point,
                    bounds,
                    MouseEvKind::Press(pressed),
                    state,
                ));
            }
            iced::Event::Mouse(mouse::Event::ButtonReleased(button)) => {
                let owned = state.any_pressed();
                state.release(*button);
                let point = cursor.position();
                debug_mouse(
                    if owned { "release" } else { "release:ignored" },
                    self.pane,
                    Some(*button),
                    state,
                    bounds,
                    point,
                );
                if !owned {
                    return;
                }
                let Some(released) = pane_canvas::vt_button(*button) else {
                    return;
                };
                let Some(point) = point else {
                    return;
                };
                shell.publish(self.mouse_message(
                    clamp_into(bounds, point),
                    bounds,
                    MouseEvKind::Release(released),
                    state,
                ));
            }
            iced::Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                let point = cursor.position();
                if state.any_pressed() {
                    debug_mouse("motion:drag", self.pane, None, state, bounds, point);
                    let Some(point) = point else {
                        return;
                    };
                    shell.publish(self.mouse_message(
                        clamp_into(bounds, point),
                        bounds,
                        MouseEvKind::Motion,
                        state,
                    ));
                    return;
                }
                if !self.tracking || cursor.position_over(bounds).is_none() {
                    debug_mouse("motion:dropped", self.pane, None, state, bounds, point);
                    return;
                }
                debug_mouse("motion", self.pane, None, state, bounds, point);
                let Some(point) = point else {
                    return;
                };
                shell.publish(self.mouse_message(point, bounds, MouseEvKind::Motion, state));
            }
            iced::Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                let Some(point) = cursor.position_over(bounds) else {
                    return;
                };
                let line_step = (self.cell.h as f32).max(1.0);
                let dy = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => *y,
                    mouse::ScrollDelta::Pixels { y, .. } => {
                        let notches = *y / line_step;
                        if notches.abs() > 0.0 && notches.abs() < 1.0 {
                            notches.signum()
                        } else {
                            notches
                        }
                    }
                };
                if dy == 0.0 {
                    return;
                }
                shell.publish(self.mouse_message(
                    point,
                    bounds,
                    MouseEvKind::Wheel(dy),
                    state,
                ));
            }
            _ => {}
        }
    }

    fn draw(
        &self,
        _tree: &iced::advanced::widget::Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let mut guard = self.handle.lock().unwrap();

        guard.last_bounds = Some(bounds);
        let (cols, rows) =
            bounds_to_cols_rows(bounds.width, bounds.height, self.cell, self.padding);
        guard.resize(cols, rows, self.cell);

        let local_rect = snap_to_device(bounds, self.scale);
        let pane_rect = Rectangle::new(
            Point::new(bounds.x + local_rect.x, bounds.y + local_rect.y),
            local_rect.size(),
        );

        // The paint stats (fill_text per paint) are only read by the render
        // test; production drops them.
        renderer.with_layer(bounds, |r| {
            let _ = pane_canvas::paint_pane(
                r,
                &mut guard,
                pane_rect,
                self.cell,
                self.padding,
                self.scale,
                self.font_px,
                ui_fonts::primary(),
                &self.theme,
                self.focused,
            );
        });
        guard.dirty = false;
    }
}

impl PaneCanvas {
    /// The mouse event for `point`, in the pane's own coordinates.
    fn mouse_message(
        &self,
        point: Point,
        bounds: Rectangle,
        kind: MouseEvKind,
        state: &CanvasState,
    ) -> Message {
        Message::Mouse {
            tab: self.tab,
            pane: self.pane_id,
            ev: MouseEv {
                kind,
                x: point.x - bounds.x,
                y: point.y - bounds.y,
                any_pressed: state.any_pressed(),
                button_down: state.button_down(),
            },
            mods: keys::current_mods(),
        }
    }
}

/// Clamps a window-space point into `bounds`, so a drag that leaves the pane still
/// reports a position inside it.
fn clamp_into(bounds: Rectangle, point: Point) -> Point {
    Point::new(
        point.x.clamp(bounds.x, bounds.x + bounds.width),
        point.y.clamp(bounds.y, bounds.y + bounds.height),
    )
}

/// Logs one canvas mouse event, when `GHOST_ICED_DEBUG` is set.
fn debug_mouse(
    label: &str,
    pane: usize,
    button: Option<mouse::Button>,
    state: &CanvasState,
    bounds: Rectangle,
    point: Option<Point>,
) {
    if !crate::debug_trace() {
        return;
    }
    eprintln!(
        "[mouse] {label} pane={pane} button={button:?} any_pressed={} button_down={:?} bounds=({:.1},{:.1} {:.1}x{:.1}) point={point:?}",
        state.any_pressed(),
        state.button_down(),
        bounds.x,
        bounds.y,
        bounds.width,
        bounds.height,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostwave::term::CellDims;
    use iced::widget::pane_grid::{self, Axis};

    #[test]
    fn bounds_to_cols_rows_calculations() {
        let cell = CellDims {
            w: 8.0,
            h: 16.0,
            baseline: 12.0,
        };
        let padding = 6.0;

        let (cols, rows) = bounds_to_cols_rows(800.0, 600.0, cell, padding);
        assert_eq!(cols, 98);
        assert_eq!(rows, 36);

        let (cols, rows) = bounds_to_cols_rows(556.80005, 384.25003, cell, padding);
        assert_eq!(cols, 68);
        assert_eq!(rows, 23);

        assert_eq!(bounds_to_cols_rows(0.0, 0.0, cell, padding), (1, 1));
        assert_eq!(bounds_to_cols_rows(10.0, 10.0, cell, padding), (1, 1));
        assert_eq!(bounds_to_cols_rows(-100.0, -50.0, cell, padding), (1, 1));
        assert_eq!(bounds_to_cols_rows(f32::NAN, 100.0, cell, padding), (1, 1));
        assert_eq!(bounds_to_cols_rows(100.0, f32::NAN, cell, padding), (1, 1));
    }

    #[test]
    fn stack_label_string_formatting() {
        use crate::pane_canvas::format_pane_label;

        assert_eq!(format_pane_label("", 1, "", None, false), "pane 1");
        assert_eq!(
            format_pane_label("term", 2, "fish", None, false),
            "term 2 — fish"
        );
        assert_eq!(
            format_pane_label("pane", 1, "top", Some((0, 1)), false),
            "pane 1 — top"
        );
        assert_eq!(
            format_pane_label("pane", 1, "sh", Some((0, 2)), false),
            "pane 1 [1/2] — sh"
        );
        assert_eq!(
            format_pane_label("pane", 2, "vim", Some((1, 3)), false),
            "pane 2 [2/3] — vim"
        );
        assert_eq!(
            format_pane_label("", 1, "", Some((2, 3)), false),
            "pane 1 [3/3]"
        );

        assert_eq!(format_pane_label("", 1, "", None, true), "pane 1");
        assert_eq!(format_pane_label("term", 2, "fish", None, true), "fish");
        assert_eq!(
            format_pane_label("pane", 1, "sh", Some((0, 2)), true),
            "sh [1/2]"
        );
        assert_eq!(
            format_pane_label("pane", 2, "vim", Some((1, 3)), true),
            "vim [2/3]"
        );
        assert_eq!(
            format_pane_label("", 1, "", Some((2, 3)), true),
            "pane 1 [3/3]"
        );
    }

    #[test]
    fn click_to_pane_index_mapping() {
        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(10)));
        let index_map = |id: PaneId| match id.0 {
            10 => Some(0),
            20 => Some(1),
            30 => Some(2),
            _ => None,
        };

        assert_eq!(cell_active_pane_index(&grid, root, index_map), Some(0));

        let (right, _split) = grid
            .split(Axis::Vertical, root, GridPane::single(PaneId(20)))
            .expect("split succeeds");

        assert_eq!(cell_active_pane_index(&grid, root, index_map), Some(0));
        assert_eq!(cell_active_pane_index(&grid, right, index_map), Some(1));

        let cell = grid.get_mut(root).expect("root exists");
        cell.panes.push(PaneId(30));
        cell.active = 1;

        assert_eq!(cell_active_pane_index(&grid, root, index_map), Some(2));

        let cell = grid.get_mut(root).expect("root exists");
        cell.active = 0;
        assert_eq!(cell_active_pane_index(&grid, root, index_map), Some(0));
    }

    /// Window size the framed-pane cases are laid out at: halves land on whole
    /// pixels, so the arithmetic below is exact.
    const W: f32 = 1200.0;
    /// See [`W`].
    const H: f32 = 800.0;

    /// The cell rects iced lays out for `grid` — the same call `PaneGrid::layout`
    /// makes, so the numbers are the engine's, not this test's.
    fn regions(
        grid: &pane_grid::State<GridPane>,
    ) -> std::collections::BTreeMap<pane_grid::Pane, Rectangle> {
        visible_regions(grid, iced::Size::new(W, H))
    }

    #[test]
    fn maximized_pane_hides_split_borders_in_frame_overlay() {
        let (mut grid, left) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (right, _) = grid
            .split(Axis::Vertical, left, GridPane::single(PaneId(2)))
            .expect("split grid");
        grid.maximize(right);

        let size = Size::new(W, H);
        let vis = visible_regions(&grid, size);
        assert_eq!(vis.len(), 1, "only the maximized pane is visible");
        assert_eq!(
            vis.get(&right).copied(),
            Some(Rectangle::new(Point::ORIGIN, size)),
            "maximized pane fills the full grid bounds"
        );

        let strokes = frame_strokes(&vis, Some(right), 1.0, size);
        assert_eq!(
            strokes.len(),
            4,
            "a maximized pane draws only its 4 outer edges, no inner split divider: {strokes:?}"
        );
        assert!(
            strokes.iter().all(|s| s.active),
            "every outer edge of the focused maximized pane is active"
        );
    }

    #[test]
    fn closing_pane_drops_its_border_from_frame_overlay() {
        let (mut grid, left) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (right, _) = grid
            .split(Axis::Vertical, left, GridPane::single(PaneId(2)))
            .expect("split grid");
        let _ = grid.close(right).expect("close right pane");

        let size = Size::new(W, H);
        let vis = visible_regions(&grid, size);
        assert_eq!(vis.len(), 1, "closed pane is no longer in visible regions");
        assert!(vis.contains_key(&left));

        let strokes = frame_strokes(&vis, Some(left), 1.0, size);
        assert_eq!(
            strokes.len(),
            4,
            "closing a split leaves only the 4 outer edges of the surviving pane: {strokes:?}"
        );
    }

    /// The band `width` px wide that a cell's frame stroke occupies on `side`.
    fn frame_edge(cell: Rectangle, width: f32, side: Side) -> Rectangle {
        match side {
            Side::Left => Rectangle { width, ..cell },
            Side::Right => Rectangle {
                x: cell.x + cell.width - width,
                width,
                ..cell
            },
            Side::Top => Rectangle {
                height: width,
                ..cell
            },
            Side::Bottom => Rectangle {
                y: cell.y + cell.height - width,
                height: width,
                ..cell
            },
        }
    }

    /// The cell's terminal area: below the label band, inside the frame and the
    /// pane inset.
    fn body(cell: Rectangle, padding: f32, frames: bool) -> Rectangle {
        let title = if frames { TITLE_H } else { 0.0 };
        Rectangle {
            x: cell.x + padding,
            y: cell.y + title + padding,
            width: cell.width - 2.0 * padding,
            height: cell.height - title - 2.0 * padding,
        }
    }

    /// Asserts one pair of neighbouring cells carries its frame on the edge they
    /// share: the two strokes meet on the boundary with no background band
    /// between them, and neither cell's terminal area reaches under a stroke.
    fn assert_framed_shared_edge(
        frames: bool,
        a: Rectangle,
        focused_a: bool,
        b: Rectangle,
        focused_b: bool,
    ) {
        let m_a = cell_metrics(frames, focused_a);
        let m_b = cell_metrics(frames, focused_b);
        let (w_a, w_b) = (m_a.frame, m_b.frame);
        let (pad_a, pad_b) = (m_a.padding, m_b.padding);
        assert!(w_a > 0.0 && w_b > 0.0, "both cells draw a frame stroke");

        // `b` is the neighbour to the right of, or below, `a`.
        let (side_a, side_b, gap, body_a, body_b) = if b.x > a.x + 0.01 {
            (
                Side::Right,
                Side::Left,
                b.x - (a.x + a.width),
                body(a, pad_a, frames),
                body(b, pad_b, frames),
            )
        } else {
            assert!(b.y > a.y + 0.01, "cells {a:?} and {b:?} are not neighbours");
            (
                Side::Bottom,
                Side::Top,
                b.y - (a.y + a.height),
                body(a, pad_a, frames),
                body(b, pad_b, frames),
            )
        };

        assert!(
            gap.abs() <= 0.01,
            "the two frames must meet on the shared edge, but {gap}px of \
             background sits between the cells ({a:?} | {b:?})",
        );

        let edge_a = frame_edge(a, w_a, side_a);
        let edge_b = frame_edge(b, w_b, side_b);
        let stroke_gap = match side_a {
            Side::Right | Side::Left => edge_b.x - (edge_a.x + edge_a.width),
            Side::Top | Side::Bottom => edge_b.y - (edge_a.y + edge_a.height),
        };
        assert!(
            stroke_gap.abs() <= 0.01,
            "the two frame strokes must touch across the shared edge, but they \
             are {stroke_gap}px apart ({edge_a:?} | {edge_b:?})",
        );

        // No cell's terminal area may sit under its neighbour's stroke.
        match side_a {
            Side::Right | Side::Left => {
                assert!(
                    body_b.x >= edge_a.x + edge_a.width - 0.01,
                    "the neighbour's terminal covers this cell's frame: \
                     body {body_b:?} vs stroke {edge_a:?}",
                );
                assert!(
                    body_a.x + body_a.width <= edge_b.x + 0.01,
                    "this cell's terminal covers the neighbour's frame: \
                     body {body_a:?} vs stroke {edge_b:?}",
                );
                assert!(
                    body_a.x + body_a.width <= body_b.x,
                    "the two terminal areas overlap: {body_a:?} | {body_b:?}",
                );
            }
            Side::Top | Side::Bottom => {
                assert!(
                    body_b.y >= edge_a.y + edge_a.height - 0.01,
                    "the neighbour's terminal covers this cell's frame: \
                     body {body_b:?} vs stroke {edge_a:?}",
                );
                assert!(
                    body_a.y + body_a.height <= edge_b.y + 0.01,
                    "this cell's terminal covers the neighbour's frame: \
                     body {body_a:?} vs stroke {edge_b:?}",
                );
                assert!(
                    body_a.y + body_a.height <= body_b.y,
                    "the two terminal areas overlap: {body_a:?} | {body_b:?}",
                );
            }
        }
    }

    /// The frame is drawn on every edge of a cell, shared ones included, so with frames on a cell's stroke and its neighbour's meet on the boundary and show a frame line.
    #[test]
    fn framed_panes_carry_their_frame_on_shared_edges() {
        // Two panes, side by side.
        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (right, _split) = grid
            .split(
                axis(SplitDir::Horizontal),
                root,
                GridPane::single(PaneId(2)),
            )
            .expect("split succeeds");
        let cells = regions(&grid);
        assert_framed_shared_edge(true, cells[&root], true, cells[&right], false);

        // Two panes, stacked.
        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (bottom, _split) = grid
            .split(axis(SplitDir::Vertical), root, GridPane::single(PaneId(2)))
            .expect("split succeeds");
        let cells = regions(&grid);
        assert_framed_shared_edge(true, cells[&root], true, cells[&bottom], false);

        // Four panes in a cross: every pane has a neighbour on each axis.
        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (bottom, _split) = grid
            .split(axis(SplitDir::Vertical), root, GridPane::single(PaneId(2)))
            .expect("split succeeds");
        let (top_right, _split) = grid
            .split(
                axis(SplitDir::Horizontal),
                root,
                GridPane::single(PaneId(3)),
            )
            .expect("split succeeds");
        let (bottom_right, _split) = grid
            .split(
                axis(SplitDir::Horizontal),
                bottom,
                GridPane::single(PaneId(4)),
            )
            .expect("split succeeds");
        let cells = regions(&grid);
        assert_framed_shared_edge(true, cells[&root], true, cells[&top_right], false);
        assert_framed_shared_edge(true, cells[&bottom], false, cells[&bottom_right], false);
        assert_framed_shared_edge(true, cells[&root], true, cells[&bottom], false);
        assert_framed_shared_edge(true, cells[&top_right], false, cells[&bottom_right], false);
    }

    /// Frames off is unchanged: no gutter, no inset, no stroke — the panes'
    /// terminal areas touch.
    #[test]
    fn frameless_panes_touch_with_no_gutter() {
        assert_eq!(SPACING, 0.0);
        assert_eq!(inset(false), 0.0);
        assert_eq!(
            cell_metrics(false, true),
            CellMetrics {
                frame: 0.0,
                padding: 0.0
            }
        );
        assert_eq!(
            cell_metrics(false, false),
            CellMetrics {
                frame: 0.0,
                padding: 0.0
            }
        );

        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (right, _split) = grid
            .split(
                axis(SplitDir::Horizontal),
                root,
                GridPane::single(PaneId(2)),
            )
            .expect("split succeeds");
        let cells = regions(&grid);

        let pad_a = cell_metrics(false, true).padding;
        let pad_b = cell_metrics(false, false).padding;
        let body_a = body(cells[&root], pad_a, false);
        let body_b = body(cells[&right], pad_b, false);

        assert_eq!(
            body_a.x + body_a.width,
            body_b.x,
            "frames off: the two panes' terminal areas touch, with no gutter",
        );
        assert_eq!(body_a.y, body_b.y);
        assert_eq!(body_a.height, body_b.height);
    }

    /// A canvas smaller than its own frame stroke must not panic: `clamp` on a
    /// reversed range is a panic, and a minimized window lays cells out at 0 or 1
    /// px wide.
    #[test]
    fn frame_strokes_does_not_panic_on_1x1_window() {
        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (right, _split) = grid
            .split(
                axis(SplitDir::Horizontal),
                root,
                GridPane::single(PaneId(2)),
            )
            .expect("split succeeds");
        for size in [
            Size::new(1.0, 1.0),
            Size::new(0.4, 0.4),
            Size::new(2.0, 1.0),
            Size::new(1.0, 0.0),
        ] {
            for focused in [None, Some(root), Some(right)] {
                let regions = grid.layout().pane_regions(SPACING, MIN_SIZE, size);
                let strokes = frame_strokes(&regions, focused, 1.0, size);
                for s in &strokes {
                    assert!(
                        s.at >= 0 && s.width >= 1 && s.to >= s.from,
                        "a {size:?} canvas emitted a nonsense stroke: {s:?}",
                    );
                }
            }
        }
    }

    /// Switching focus must not move a pane's terminal area: a padding that
    /// tracks the stroke width would shift the text by a pixel and resize the
    /// terminal on every focus change.
    #[test]
    fn focus_does_not_change_the_cell_padding() {
        for frames in [true, false] {
            let focused = cell_metrics(frames, true);
            let unfocused = cell_metrics(frames, false);
            assert_eq!(
                focused.padding, unfocused.padding,
                "frames={frames}: focus moved the padding from {} to {}",
                unfocused.padding, focused.padding,
            );
        }
        assert!(
            cell_metrics(true, true).frame > cell_metrics(true, false).frame,
            "the focused stroke is still the wider one",
        );
    }

    /// One cell can face two neighbours along a single side (a T junction). A
    /// focused neighbour lights only the band it shares, so the seam it owns
    /// shows the active colour and the rest of the edge does not.
    #[test]
    fn a_focused_t_junction_neighbour_lights_only_its_share() {
        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (right, _split) = grid
            .split(
                axis(SplitDir::Horizontal),
                root,
                GridPane::single(PaneId(2)),
            )
            .expect("split succeeds");
        let (bottom, _split) = grid
            .split(axis(SplitDir::Vertical), root, GridPane::single(PaneId(3)))
            .expect("split succeeds");

        let (half_w, half_h) = (W / 2.0, H / 2.0);
        let mut regions = std::collections::BTreeMap::new();
        regions.insert(
            root,
            Rectangle::new(Point::ORIGIN, Size::new(half_w, half_h)),
        );
        regions.insert(
            bottom,
            Rectangle::new(Point::new(0.0, half_h), Size::new(half_w, half_h)),
        );
        regions.insert(
            right,
            Rectangle::new(Point::new(half_w, 0.0), Size::new(half_w, H)),
        );

        let strokes = frame_strokes(&regions, Some(bottom), 1.0, Size::new(W, H));
        let seam: Vec<&Stroke> = strokes
            .iter()
            .filter(|s| s.vertical && s.at == half_w as i32)
            .collect();
        assert!(
            seam.iter()
                .any(|s| s.active && s.from == half_h as i32 && s.to == H as i32),
            "the focused neighbour's band is not lit: {seam:?}",
        );
        assert!(
            seam.iter()
                .any(|s| !s.active && s.from == 0 && s.to == half_h as i32),
            "the unfocused neighbour's band must stay dim: {seam:?}",
        );
    }

    /// The painted half of a shared edge: a pane's fill must stay clear of both
    /// strokes on an edge two cells share. The boundary comes from the engine's own
    /// layout ([`regions`]), not this module's arithmetic.
    #[test]
    fn painted_fill_cannot_reach_a_shared_edge() {
        // Stacked: `a` above `b`, both focus combinations.
        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (bottom, _split) = grid
            .split(axis(SplitDir::Vertical), root, GridPane::single(PaneId(2)))
            .expect("split succeeds");
        let cells = regions(&grid);
        let (a, b) = (cells[&root], cells[&bottom]);
        assert!(
            (b.y - (a.y + a.height)).abs() <= 0.01,
            "the stacked cells must touch on the shared edge: {a:?} | {b:?}",
        );
        for focused_a in [true, false] {
            let m_a = cell_metrics(true, focused_a);
            let boundary = b.y;
            let fill_reach = a.y + a.height - m_a.padding + 0.5;
            assert!(
                fill_reach <= a.y + a.height - m_a.frame - 3.5 + 0.01,
                "the fill reaches this pane's own stroke: reach {fill_reach}, \
                 stroke starts at {}",
                a.y + a.height - m_a.frame,
            );
            assert!(
                fill_reach <= boundary - (3.5 + m_a.frame) + 0.01,
                "the fill reaches the neighbour's stroke: reach {fill_reach}, \
                 boundary {boundary}",
            );
        }

        // Side by side: `a` left of `b`, both focus combinations.
        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (right, _split) = grid
            .split(
                axis(SplitDir::Horizontal),
                root,
                GridPane::single(PaneId(2)),
            )
            .expect("split succeeds");
        let cells = regions(&grid);
        let (a, b) = (cells[&root], cells[&right]);
        assert!(
            (b.x - (a.x + a.width)).abs() <= 0.01,
            "the side-by-side cells must touch on the shared edge: {a:?} | {b:?}",
        );
        for focused_a in [true, false] {
            let m_a = cell_metrics(true, focused_a);
            let boundary = b.x;
            let fill_reach = a.x + a.width - m_a.padding + 0.5;
            assert!(
                fill_reach <= a.x + a.width - m_a.frame - 3.5 + 0.01,
                "the fill reaches this pane's own stroke: reach {fill_reach}, \
                 stroke starts at {}",
                a.x + a.width - m_a.frame,
            );
            assert!(
                fill_reach <= boundary - (3.5 + m_a.frame) + 0.01,
                "the fill reaches the neighbour's stroke: reach {fill_reach}, \
                 boundary {boundary}",
            );
        }
    }

    /// A cell's fill is snapped inward to whole device pixels at any layout phase
    /// and any scale: it stays inside the canvas and its edges sit on device-pixel
    /// boundaries at the window's ratio.
    #[test]
    fn snapped_fill_stays_inside_the_canvas_and_on_device_pixels() {
        let cases: [(&str, Rectangle); 4] = [
            (
                "integer",
                Rectangle {
                    x: 592.0,
                    y: 24.0,
                    width: 597.0,
                    height: 640.0,
                },
            ),
            (
                "both fractional",
                Rectangle {
                    x: 592.5,
                    y: 24.25,
                    width: 597.75,
                    height: 640.5,
                },
            ),
            (
                "y rounds up",
                Rectangle {
                    x: 592.25,
                    y: 24.75,
                    width: 597.75,
                    height: 640.5,
                },
            ),
            (
                "worst phase",
                Rectangle {
                    x: 592.999,
                    y: 24.999,
                    width: 597.75,
                    height: 640.5,
                },
            ),
        ];

        for scale in [1.0, 1.25, 1.5, 2.0] {
            for (name, b) in cases {
                let local = snap_to_device(b, scale);
                let rect = Rectangle {
                    x: b.x + local.x,
                    y: b.y + local.y,
                    width: local.width,
                    height: local.height,
                };
                let dev = |v: f32| v * scale;
                let on_pixel = |v: f32| {
                    let d = dev(v);
                    (d - d.round()).abs() < 1e-4
                };
                assert!(
                    on_pixel(rect.x),
                    "{name} at {scale}x: x is not on a device pixel: {}",
                    rect.x
                );
                assert!(
                    on_pixel(rect.y),
                    "{name} at {scale}x: y is not on a device pixel: {}",
                    rect.y
                );
                assert!(
                    rect.x >= b.x - 1e-3,
                    "{name} at {scale}x: the fill starts before its canvas: {rect:?} vs {b:?}"
                );
                assert!(
                    rect.y >= b.y - 1e-3,
                    "{name} at {scale}x: the fill starts above its canvas: {rect:?} vs {b:?}"
                );
                assert!(
                    rect.x + rect.width <= b.x + b.width + 1e-3,
                    "{name} at {scale}x: the fill ends at {} past the canvas edge {}: {rect:?}",
                    rect.x + rect.width,
                    b.x + b.width,
                );
                assert!(
                    rect.y + rect.height <= b.y + b.height + 1e-3,
                    "{name} at {scale}x: the fill ends at {} past the canvas edge {}: {rect:?}",
                    rect.y + rect.height,
                    b.y + b.height,
                );
            }
        }

        // At an integer scale, whole-pixel bounds map to themselves.
        let b = cases[0].1;
        let local = snap_to_device(b, 1.0);
        let rect = Rectangle {
            x: b.x + local.x,
            y: b.y + local.y,
            width: local.width,
            height: local.height,
        };
        assert_eq!(rect, b, "integer bounds must map to themselves");
    }

    /// A 2×1 grid's shared edge is owned by exactly one cell and is one device
    /// pixel wide: exactly one vertical stroke covers the boundary column, spans
    /// the cells' full height, and only that cell emits it.
    #[test]
    fn a_shared_edge_has_exactly_one_owner_and_one_stroke() {
        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (right, _split) = grid
            .split(
                axis(SplitDir::Horizontal),
                root,
                GridPane::single(PaneId(2)),
            )
            .expect("split succeeds");
        let cells = regions(&grid);
        let (a, b) = (cells[&root], cells[&right]);
        let boundary = b.x;
        assert!(
            (boundary - (a.x + a.width)).abs() <= 0.01,
            "the cells must touch: {a:?} | {b:?}"
        );

        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            let strokes = frame_strokes(&cells, None, scale, iced::Size::new(W, H));
            let dev = |v: f32| (v * scale).round() as i32;
            let seam = dev(boundary);

            let at_seam: Vec<&Stroke> = strokes
                .iter()
                .filter(|s| s.vertical && s.at <= seam && seam < s.at + s.width)
                .collect();
            assert_eq!(
                at_seam.len(),
                1,
                "at {scale}x the seam column {seam} is covered by {} strokes: {at_seam:?}",
                at_seam.len()
            );
            let stroke = at_seam[0];
            assert_eq!(
                stroke.width,
                stroke_width(false, scale),
                "at {scale}x the seam stroke is {} device px, want {}",
                stroke.width,
                stroke_width(false, scale)
            );
            assert!(
                stroke.from <= dev(a.y) && stroke.to >= dev(a.y + a.height),
                "at {scale}x the seam stroke does not span the cells: {stroke:?}"
            );

            // No other stroke may touch the same column, which is what would
            // make the seam two pixels wide.
            let neighbours = strokes
                .iter()
                .filter(|s| s.vertical && s.at == seam && !std::ptr::eq(*s, stroke))
                .count();
            assert_eq!(neighbours, 0, "at {scale}x the seam is drawn twice");
        }
    }

    /// The focused pane's edge lights up whatever side of it the focus is on.
    #[test]
    fn a_focused_neighbour_lights_the_shared_edge() {
        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (right, _split) = grid
            .split(
                axis(SplitDir::Horizontal),
                root,
                GridPane::single(PaneId(2)),
            )
            .expect("split succeeds");
        let cells = regions(&grid);
        let seam = (cells[&right].x * 1.25).round() as i32;

        for focused in [Some(root), Some(right), None] {
            let strokes = frame_strokes(&cells, focused, 1.25, iced::Size::new(W, H));
            let at_seam: Vec<&Stroke> = strokes
                .iter()
                .filter(|s| s.vertical && s.at <= seam && seam < s.at + s.width)
                .collect();
            assert_eq!(at_seam.len(), 1, "one owner for the seam");
            assert_eq!(
                at_seam[0].active,
                focused.is_some(),
                "the seam follows either side's focus: focused={focused:?}"
            );
        }
    }

    /// A 2×1 grid rasterised headlessly at 1.25: the seam column is frame colour
    /// top to bottom, the pixels either side are pane background, and nothing is
    /// left in the window background colour.
    #[test]
    fn a_two_by_one_grid_renders_one_device_pixel_of_frame_on_the_seam() {
        use iced::advanced::graphics::geometry::Renderer as _;

        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (right, _split) = grid
            .split(
                axis(SplitDir::Horizontal),
                root,
                GridPane::single(PaneId(2)),
            )
            .expect("split succeeds");

        // 1201 logical px is 1501.25 device px at 1.25x, so the seam does not
        // land on a device pixel: exactly the case that used to lose it.
        let size = iced::Size::new(1201.0, 400.0);
        let scale = 1.25f32;
        let pw = (size.width * scale).round() as u32;
        let ph = (size.height * scale).round() as u32;
        let regions = grid.layout().pane_regions(SPACING, MIN_SIZE, size);
        let theme = ghostwave::theme::by_name("tokyonight");

        // A colour no theme uses: any pixel left in it is a hole in the paint.
        let window = iced::Color::from_rgb(1.0, 0.0, 1.0);

        let mut renderer = iced_tiny_skia::Renderer::new(ui_fonts::primary(), iced::Pixels(12.0));
        let mut frame =
            iced::widget::canvas::Frame::<iced_tiny_skia::Renderer>::new(&renderer, size);
        frame.fill_rectangle(Point::ORIGIN, size, window);
        for r in regions.values() {
            let snapped = snap_to_device(*r, scale);
            frame.fill_rectangle(
                Point::new(r.x + snapped.x, r.y + snapped.y),
                Size::new(snapped.width, snapped.height),
                pane_canvas::rgb(theme.bg),
            );
        }
        paint_frames(&mut frame, &regions, None, &theme, scale, size);
        renderer.draw_geometry(frame.into_geometry());

        let mut pixmap = tiny_skia::Pixmap::new(pw, ph).expect("pixmap");
        {
            let mut mask = tiny_skia::Mask::new(pw, ph).expect("mask");
            let viewport = iced_tiny_skia::graphics::Viewport::with_physical_size(
                iced::Size::new(pw, ph),
                scale,
            );
            renderer.draw(
                &mut pixmap.as_mut(),
                &mut mask,
                &viewport,
                &[Rectangle::with_size(size)],
                window,
            );
        }

        let data = pixmap.data();
        // `iced_tiny_skia` writes B, G, R (softbuffer's byte order), so the
        // pixmap's first channel is blue.
        let at = |x: u32, y: u32| {
            let i = ((y * pw + x) * 4) as usize;
            (data[i + 2], data[i + 1], data[i], data[i + 3])
        };
        let to_rgb = |c: iced::Color| {
            (
                (c.r * 255.0).round() as u8,
                (c.g * 255.0).round() as u8,
                (c.b * 255.0).round() as u8,
            )
        };
        let near = |px: (u8, u8, u8, u8), want: (u8, u8, u8)| {
            px.0.abs_diff(want.0) <= 2 && px.1.abs_diff(want.1) <= 2 && px.2.abs_diff(want.2) <= 2
        };
        let frame_rgb = to_rgb(pane_canvas::rgb(theme.frame));
        let bg_rgb = to_rgb(pane_canvas::rgb(theme.bg));
        let window_rgb = to_rgb(window);

        // The seam column, from the engine's own cell rects.
        let boundary = regions[&right].x;
        let seam = (boundary * scale).round() as u32;
        let stroke_h = stroke_width(false, scale) as u32;

        // (a) The whole seam column is frame colour, top to bottom.
        for y in 0..ph {
            assert!(
                near(at(seam, y), frame_rgb),
                "at {scale}x the seam column {seam} is not frame colour at row {y}: {:?}",
                at(seam, y)
            );
        }

        // (c) Exactly one device pixel: the columns either side of the seam are
        // pane background, not frame — away from the top and bottom strokes.
        for y in stroke_h..ph - stroke_h {
            for x in [seam - 1, seam + 1] {
                let px = at(x, y);
                assert!(
                    !near(px, frame_rgb),
                    "at {scale}x the stroke is wider than one device pixel: \
                     column {x} (row {y}) is frame colour {px:?}"
                );
                assert!(
                    near(px, bg_rgb),
                    "at {scale}x column {x} (row {y}) is {px:?}, want pane background"
                );
            }
        }

        // (b) Nothing is left in the window background colour: the fills and the
        // strokes cover the grid completely.
        let mut holes = 0usize;
        for y in 0..ph {
            for x in 0..pw {
                if at(x, y) == (window_rgb.0, window_rgb.1, window_rgb.2, 255) {
                    holes += 1;
                }
            }
        }
        assert_eq!(
            holes, 0,
            "at {scale}x {holes} pixels are still the window background"
        );
    }
}

/// Pixels of a pane drawn through the app's own widget path at `scale`: the
/// canvas the grid builds, in the padded container the grid puts it in, laid
/// out, drawn and clipped by iced — no hand-made frame.
#[cfg(test)]
mod pixel_probe {
    use super::*;
    use crate::pane::{Pane, PaneId, RenderScratch, SharedPane};
    use ghostwave::term::TermPane;
    use iced::advanced::widget::Tree;
    use iced::advanced::{renderer, Layout};
    use std::sync::{Arc, Mutex};

    /// The cell geometry the probe paints at: whole numbers, so one cell's
    /// centre and its corner are unambiguous at any ratio.
    fn cell() -> CellDims {
        CellDims {
            w: 10.0,
            h: 20.0,
            baseline: 15.0,
        }
    }

    /// Inset of the pane's text origin inside its canvas, in px — the app's
    /// `config.padding`.
    const PAD: f32 = 6.0;

    /// Inset the grid's cell container puts around the canvas, in px.
    const CELL_PAD: f32 = 4.0;

    /// A live pane with no child process: a real terminal, so the painter reads
    /// real cells, but nothing to talk to.
    fn probe_pane(cols: u16, rows: u16) -> SharedPane {
        let term = TermPane::new(
            cols,
            rows,
            cell(),
            None,
            &[],
            None,
            1000,
            1 << 20,
            false,
            None,
        )
        .expect("a terminal");
        let id = PaneId(0x9701);
        let mut pane = Pane {
            id,
            term,
            scratch: RenderScratch::new().expect("render scratch"),
            dirty: true,
            last_bounds: None,
            rx: crate::pty_bridge::idle(id),
            cached_title: String::new(),
        };
        pane.apply_theme(&theme());
        Arc::new(Mutex::new(pane))
    }

    fn theme() -> GhostTheme {
        ghostwave::theme::by_name("tokyonight")
    }

    /// The pane's canvas inside the cell container, as [`grid`] builds it.
    fn probe_element<'a>(
        pane: &SharedPane,
        font_px: f32,
        scale: f32,
    ) -> Element<'a, Message, Theme, iced_tiny_skia::Renderer> {
        let pane_id = pane.lock().unwrap().id;
        let canvas = Element::new(PaneCanvas {
            tab: 0,
            pane: 0,
            pane_id,
            handle: pane.clone(),
            cell: cell(),
            font_px,
            padding: PAD,
            scale,
            tracking: false,
            focused: true,
            theme: theme(),
        });
        container(canvas)
            .padding(CELL_PAD)
            .width(Fill)
            .height(Fill)
            .into()
    }

    /// Lays the element out at `size` logical px and draws it at `scale`.
    fn render(
        element: &mut Element<'_, Message, Theme, iced_tiny_skia::Renderer>,
        size: Size,
        scale: f32,
    ) -> tiny_skia::Pixmap {
        let font_px = 14.0;
        let mut renderer =
            iced_tiny_skia::Renderer::new(ui_fonts::primary(), iced::Pixels(font_px));
        let mut tree = Tree::new(&*element);
        let limits = iced::advanced::layout::Limits::new(Size::ZERO, size);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &Theme::Dark,
            &renderer::Style::default(),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &Rectangle::with_size(size),
        );

        let physical = Size::new(
            (size.width * scale).round().max(1.0),
            (size.height * scale).round().max(1.0),
        );
        let (pw, ph) = (physical.width as u32, physical.height as u32);
        let mut pixmap = tiny_skia::Pixmap::new(pw, ph).expect("pixmap");
        let mut mask = tiny_skia::Mask::new(pw, ph).expect("mask");
        let viewport =
            iced_tiny_skia::graphics::Viewport::with_physical_size(Size::new(pw, ph), scale);
        let mut surface = pixmap.as_mut();
        renderer.draw(
            &mut surface,
            &mut mask,
            &viewport,
            &[Rectangle::with_size(size)],
            pane_canvas::rgb(theme().bg),
        );
        pixmap
    }

    /// One pixel in RGB; `iced_tiny_skia` writes B, G, R, A (softbuffer order).
    fn rgb_at(pixmap: &tiny_skia::Pixmap, x: u32, y: u32) -> (u8, u8, u8) {
        let i = ((y * pixmap.width() + x) * 4) as usize;
        let data = pixmap.data();
        (data[i + 2], data[i + 1], data[i])
    }

    /// Every pixel of the surface that is exactly `want`.
    fn pixels_of(pixmap: &tiny_skia::Pixmap, want: (u8, u8, u8)) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        for y in 0..pixmap.height() {
            for x in 0..pixmap.width() {
                if rgb_at(pixmap, x, y) == want {
                    out.push((x, y));
                }
            }
        }
        out
    }

    /// The device-pixel rect cell `(row, col)` occupies on the surface.
    fn cell_rect(row: u32, col: u32, scale: f32) -> Rectangle {
        let dev = |v: f32| v * scale;
        let origin = (CELL_PAD + PAD) * scale;
        Rectangle {
            x: origin + col as f32 * dev(cell().w),
            y: origin + row as f32 * dev(cell().h),
            width: dev(cell().w),
            height: dev(cell().h),
        }
    }

    /// The fraction of `area` painted with anything but `bg`.
    ///
    /// Glyph ink covers well under half a cell, so above half is a fill.
    fn filled_fraction(pixmap: &tiny_skia::Pixmap, bg: (u8, u8, u8), area: Rectangle) -> f32 {
        let (mut filled, mut total) = (0usize, 0usize);
        let x0 = area.x.round().max(0.0) as u32;
        let y0 = area.y.round().max(0.0) as u32;
        let x1 = ((area.x + area.width).round() as u32).min(pixmap.width());
        let y1 = ((area.y + area.height).round() as u32).min(pixmap.height());
        for y in y0..y1 {
            for x in x0..x1 {
                total += 1;
                if rgb_at(pixmap, x, y) != bg {
                    filled += 1;
                }
            }
        }
        if total == 0 {
            return 0.0;
        }
        filled as f32 / total as f32
    }

    /// What the painter actually put on the surface, for a test that fails:
    /// the colours present, most common first.
    fn census(pixmap: &tiny_skia::Pixmap) -> Vec<((u8, u8, u8), usize)> {
        let mut counts: std::collections::HashMap<(u8, u8, u8), usize> = Default::default();
        for y in 0..pixmap.height() {
            for x in 0..pixmap.width() {
                *counts.entry(rgb_at(pixmap, x, y)).or_default() += 1;
            }
        }
        let mut out: Vec<((u8, u8, u8), usize)> = counts.into_iter().collect();
        out.sort_by(|a, b| b.1.cmp(&a.1));
        out.truncate(6);
        out
    }

    /// One colour from the theme, as the bytes the surface carries.
    fn rgb8(c: iced::Color) -> (u8, u8, u8) {
        (
            (c.r * 255.0).round() as u8,
            (c.g * 255.0).round() as u8,
            (c.b * 255.0).round() as u8,
        )
    }

    /// A block cursor fills its whole cell, so at the real ratio it must land.
    ///
    /// Glyph ink is far short of half a cell: above half is the cursor.
    #[test]
    fn the_cursor_is_painted_at_any_ratio() {
        use libghostty_vt::render::RenderState;

        for scale in [1.0f32, 1.25] {
            let pane = probe_pane(20, 4);
            pane.lock().unwrap().term.term.vt_write(b"hi");

            // What the terminal itself says about the cursor, so a failure here
            // can be told apart from a paint that was never asked for.
            let mut state = RenderState::new().expect("render state");
            {
                let guard = pane.lock().unwrap();
                let snapshot = state.update(&guard.term.term).expect("snapshot");
                eprintln!(
                    "scale {scale}: cursor_visible={:?} viewport={:?}",
                    snapshot.cursor_visible(),
                    snapshot.cursor_viewport().map(|v| v.map(|v| (v.x, v.y)))
                );
            }

            let size = Size::new(160.0, 80.0);
            let mut element = probe_element(&pane, 14.0, scale);
            let pixmap = render(&mut element, size, scale);
            let bg = rgb8(pane_canvas::rgb(theme().bg));
            let filled = filled_fraction(&pixmap, bg, cell_rect(0, 2, scale));
            eprintln!(
                "scale {scale}: cursor cell filled {filled:.2}, {:?}",
                census(&pixmap)
            );
            assert!(
                filled > 0.5,
                "at {scale}x the cursor cell is only {filled:.2} painted: the cursor is a \
                 filled rectangle and it did not land. Surface: {:?}",
                census(&pixmap)
            );
        }
    }

    /// A selection band is a filled rectangle over the selected cells; through
    /// the app's own mouse path it has to reach the surface at the real ratio.
    #[test]
    fn a_selection_band_is_painted_at_any_ratio() {
        use libghostty_vt::key::Mods;
        use libghostty_vt::mouse::Button;

        for scale in [1.0f32, 1.25] {
            let pane = probe_pane(20, 4);
            let rect = ghostwave::layout::Rect {
                x: 0.0,
                y: 0.0,
                w: 160.0,
                h: 80.0,
            };
            {
                let mut guard = pane.lock().unwrap();
                guard.term.term.vt_write(b"abcdefghij\r\n");
                let mid_y = PAD + cell().h / 2.0;
                let at = |col: u16| PAD + col as f32 * cell().w + cell().w / 2.0;
                guard.mouse_event(
                    rect,
                    cell(),
                    PAD,
                    MouseEv {
                        kind: MouseEvKind::Press(Button::Left),
                        x: at(0),
                        y: mid_y,
                        any_pressed: true,
                        button_down: Some(Button::Left),
                    },
                    Mods::empty(),
                );
                guard.mouse_event(
                    rect,
                    cell(),
                    PAD,
                    MouseEv {
                        kind: MouseEvKind::Motion,
                        x: at(4),
                        y: mid_y,
                        any_pressed: true,
                        button_down: Some(Button::Left),
                    },
                    Mods::empty(),
                );
                guard.mouse_event(
                    rect,
                    cell(),
                    PAD,
                    MouseEv {
                        kind: MouseEvKind::Release(Button::Left),
                        x: at(4),
                        y: mid_y,
                        any_pressed: false,
                        button_down: None,
                    },
                    Mods::empty(),
                );
            }

            let size = Size::new(160.0, 80.0);

            // What the terminal itself thinks is selected, so the expectation is
            // the engine's range and not a guess about the drag's end cell.
            let (c0, c1) = {
                use libghostty_vt::render::RenderState;
                let mut guard = pane.lock().unwrap();
                let crate::pane::Pane { term, scratch, .. } = &mut *guard;
                let mut state = RenderState::new().expect("render state");
                let snapshot = state.update(&term.term).expect("snapshot");
                let mut rows = scratch.row_it.update(&snapshot).expect("rows");
                let mut range = None;
                while let Some(row) = rows.next() {
                    if let Ok(Some(s)) = row.selection() {
                        range = Some((s.start_x.min(s.end_x), s.start_x.max(s.end_x)));
                        break;
                    }
                }
                range.unwrap_or_else(|| panic!("at {scale}x the drag selected nothing"))
            };

            let mut element = probe_element(&pane, 14.0, scale);
            let pixmap = render(&mut element, size, scale);
            let bg = rgb8(pane_canvas::rgb(theme().bg));
            for col in c0..=c1 {
                let filled = filled_fraction(&pixmap, bg, cell_rect(0, col as u32, scale));
                eprintln!("scale {scale}: selected cell {col} filled {filled:.2}");
                assert!(
                    filled > 0.5,
                    "at {scale}x selected cell {col} is only {filled:.2} painted: the \
                     selection band is a filled rectangle and it did not land. Surface: {:?}",
                    census(&pixmap)
                );
            }
            // Outside the selection the row is background: a fill that landed
            // everywhere would satisfy the loop above without being a band.
            let outside = c1 as u32 + 3;
            let leak = filled_fraction(&pixmap, bg, cell_rect(0, outside, scale));
            assert!(
                leak < 0.5,
                "at {scale}x cell {outside}, three cells past the selection {c0}..={c1}, is \
                 {leak:.2} painted: the band is not confined to the selection"
            );
        }
    }

    /// A cell whose SGR truecolour background is set must be that colour, in
    /// that cell, at every ratio.
    #[test]
    fn a_cell_background_reaches_the_window_at_any_ratio() {
        let want = (255u8, 0x40, 0x00);
        for scale in [1.0f32, 1.25, 1.5] {
            let pane = probe_pane(20, 4);
            pane.lock().unwrap().term.term.vt_write(
                format!("\x1b[48;2;{};{};{}m     \x1b[0m", want.0, want.1, want.2).as_bytes(),
            );
            let size = Size::new(160.0, 80.0);
            let mut element = probe_element(&pane, 14.0, scale);
            let pixmap = render(&mut element, size, scale);

            let hits = pixels_of(&pixmap, want);
            eprintln!(
                "scale {scale}: {} px of {want:?} out of {}x{}",
                hits.len(),
                pixmap.width(),
                pixmap.height()
            );
            assert!(
                !hits.is_empty(),
                "at {scale}x not one pixel of the cell background {want:?} reached the \
                 surface: the painter filled the cell but nothing landed"
            );

            // The ink has to sit inside cells 0..5 of the first row: the text
            // origin is the canvas bounds inset by PAD, one cell is 10x20 px.
            let dev = |v: f32| v * scale;
            let (ox, oy) = (dev(CELL_PAD + PAD), dev(CELL_PAD + PAD));
            let (x0, x1) = (ox - 2.0, ox + 5.0 * dev(cell().w) + 2.0);
            let (y0, y1) = (oy - 2.0, oy + dev(cell().h) + 2.0);
            let (min_x, max_x, min_y, max_y) = hits
                .iter()
                .fold((u32::MAX, 0u32, u32::MAX, 0u32), |(a, b, c, d), (x, y)| {
                    (a.min(*x), b.max(*x), c.min(*y), d.max(*y))
                });
            assert!(
                min_x as f32 >= x0
                    && max_x as f32 <= x1
                    && min_y as f32 >= y0
                    && max_y as f32 <= y1,
                "at {scale}x the cell background landed at x {min_x}..{max_x}, y \
                 {min_y}..{max_y}, outside the cells that asked for it: x {x0}..{x1}, \
                 y {y0}..{y1}"
            );
        }
    }

    /// Frames off must stack no frame canvas: with cells at zero inset a stroke
    /// would land straight on the terminal's glyphs, which is what the painted
    /// half of this test shows the overlay doing.
    #[test]
    fn frames_off_omits_frame_overlay() {
        const CW: f32 = 400.0;
        const CH: f32 = 200.0;
        let size = Size::new(CW, CH);
        let (mut grid, root) = pane_grid::State::new(GridPane::single(PaneId(1)));
        let (_right, _split) = grid
            .split(
                axis(SplitDir::Horizontal),
                root,
                GridPane::single(PaneId(2)),
            )
            .expect("split succeeds");
        let focused = grid.get(root).and_then(|cell| cell.active_id());
        assert!(focused.is_some(), "the left cell has an active pane");
        let th = theme();

        let layer_on = super::frame_layer(true, &grid, focused, th, 1.0);
        assert!(layer_on.is_some(), "frames on paints the frame layer");
        assert!(
            super::frame_layer(false, &grid, focused, th, 1.0).is_none(),
            "frames off must not build the frame layer",
        );

        use iced::advanced::graphics::geometry::Renderer as _;
        let regions = grid.layout().pane_regions(SPACING, MIN_SIZE, size);
        let mut renderer = iced_tiny_skia::Renderer::new(ui_fonts::primary(), iced::Pixels(12.0));
        let mut frames = Frame::<iced_tiny_skia::Renderer>::new(&renderer, size);
        paint_frames(&mut frames, &regions, Some(root), &th, 1.0, size);
        renderer.draw_geometry(frames.into_geometry());

        let (pw, ph) = (CW as u32, CH as u32);
        let mut pixmap = tiny_skia::Pixmap::new(pw, ph).expect("pixmap");
        {
            let mut mask = tiny_skia::Mask::new(pw, ph).expect("mask");
            let viewport =
                iced_tiny_skia::graphics::Viewport::with_physical_size(Size::new(pw, ph), 1.0);
            renderer.draw(
                &mut pixmap.as_mut(),
                &mut mask,
                &viewport,
                &[Rectangle::with_size(size)],
                pane_canvas::rgb(th.bg),
            );
        }

        let painted: usize = [
            rgb8(pane_canvas::rgb(th.frame)),
            rgb8(pane_canvas::rgb(th.frame_active)),
        ]
        .iter()
        .map(|colour| pixels_of(&pixmap, *colour).len())
        .sum();
        assert!(
            painted > 0,
            "the frame layer painted nothing, so omitting it proves nothing: {:?}",
            census(&pixmap),
        );
    }
}
