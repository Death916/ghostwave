//! Terminal pane: libghostty-vt terminal + rendering + input + selection.
//! Adapted from ghostling-rs (https://github.com/Uzaaft/libghostty-rs).

use serde::{Deserialize, Serialize};

use std::{
    os::fd::{AsRawFd, OwnedFd},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use libghostty_vt::{
    Terminal, TerminalOptions,
    Error as VtError,
    alloc::Bytes,
    key::{self, Key, Mods},
    kitty::graphics::{self, Layer, PlacementIterator},
    mouse,
    render::{CellIterator, RenderState, RowIterator},
    style::StyleColor,
    screen::Screen,
    selection::gesture::{DragEvent, Geometry, Gesture, PressEvent, ReleaseEvent},
    terminal::{
        CompressionActivity, CompressionMode, CompressionResult, ConformanceLevel,
        DeviceAttributeFeature, DeviceAttributes, DeviceType, Mode, Point, PointCoordinate,
        PrimaryDeviceAttributes, ScrollViewport, SecondaryDeviceAttributes, SizeReportSize,
    },
    selection::FormatOptions,
};


use crate::{
    clipboard,
    layout::Rect,
    pty::{Child, Pty, WinSize},
    search::SearchState,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Shared state between the terminal and its effect callbacks.
#[derive(Default)]
struct Shared {
    title: Mutex<String>,
    pwd: Mutex<String>,
    bell: AtomicBool,
    size: Mutex<(u16, u16, u32, u32)>,
    /// Current pty master fd for terminal effect callbacks (VT queries).
    /// Updated on respawn (reconnect) so responses go to the new pty.
    effect_fd: Mutex<Option<OwnedFd>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellDims {
    pub w: f32,
    pub h: f32,
    /// Baseline offset within the cell: glyph baseline y = cell_top + baseline.
    /// Keeps glyphs and the block cursor aligned in the same cell.
    pub baseline: f32,
}

/// Where one kitty placement puts its image on a pane's surface.
///
/// Geometry is in pane-local CSS pixels: `x`/`y` start at the terminal's text
/// origin (the pane rect plus its padding) and are negative when the placement
/// has partly scrolled off the top or left. `w`/`h` are the placement's rendered
/// pixel size, which is the image's own pixel size unless the client asked for a
/// cell grid.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlacementBox {
    pub image_id: u32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Source rectangle in image pixels: `(x, y, width, height)`.
    pub source: (u32, u32, u32, u32),
    pub z: i32,
    pub layer: Layer,
}

/// Every placement the terminal is currently showing, in storage order,
/// skipping scrolled-out and virtual ones; any error yields an empty list so a
/// pane never loses its text over one unreadable placement.
pub fn placement_boxes(term: &Terminal<'_, '_>, cell: CellDims) -> Vec<PlacementBox> {
    let Ok(graphics) = term.kitty_graphics() else {
        return Vec::new();
    };
    let Ok(mut placements) = PlacementIterator::new() else {
        return Vec::new();
    };
    let Ok(mut iter) = placements.update(&graphics) else {
        return Vec::new();
    };

    let mut boxes = Vec::new();
    while let Some(p) = iter.next() {
        let Ok(image_id) = p.image_id() else { continue };
        let Some(image) = graphics.image(image_id) else { continue };
        let Ok(info) = p.placement_render_info(&image, term) else { continue };
        if !info.viewport_visible {
            continue;
        }
        let Ok(z) = p.z() else { continue };
        boxes.push(PlacementBox {
            image_id,
            x: info.viewport_col as f32 * cell.w,
            y: info.viewport_row as f32 * cell.h,
            w: info.pixel_width as f32,
            h: info.pixel_height as f32,
            source: (
                info.source_x,
                info.source_y,
                info.source_width,
                info.source_height,
            ),
            z,
            layer: layer_of(z),
        });
    }
    boxes
}

/// Every placement a pane is currently showing, without touching the image
/// storage when the pane has never received a kitty graphics APC (see
/// [`TermPane::saw_kitty_graphics`]).
pub fn pane_placement_boxes(term: &TermPane, cell: CellDims) -> Vec<PlacementBox> {
    if !term.saw_kitty_graphics {
        return Vec::new();
    }
    placement_boxes(&term.term, cell)
}

/// The kitty graphics protocol's unicode placeholder: the cell's foreground
/// colour carries the image id and combining diacritics carry its row and
/// column. Drawn as text it is the tofu block the image replaces.
pub const KITTY_PLACEHOLDER: char = '\u{10EEEE}';

/// The diacritics that carry a placeholder's row, column and high image-id
/// byte; the index into this table is the value (kitty's sorted
/// `rowcolumn-diacritics.txt`, so the lookup is a binary search).
const PLACEHOLDER_DIACRITICS: [char; 297] = [
    '\u{0305}', '\u{030d}', '\u{030e}', '\u{0310}', '\u{0312}', '\u{033d}', '\u{033e}', '\u{033f}',
    '\u{0346}', '\u{034a}', '\u{034b}', '\u{034c}', '\u{0350}', '\u{0351}', '\u{0352}', '\u{0357}',
    '\u{035b}', '\u{0363}', '\u{0364}', '\u{0365}', '\u{0366}', '\u{0367}', '\u{0368}', '\u{0369}',
    '\u{036a}', '\u{036b}', '\u{036c}', '\u{036d}', '\u{036e}', '\u{036f}', '\u{0483}', '\u{0484}',
    '\u{0485}', '\u{0486}', '\u{0487}', '\u{0592}', '\u{0593}', '\u{0594}', '\u{0595}', '\u{0597}',
    '\u{0598}', '\u{0599}', '\u{059c}', '\u{059d}', '\u{059e}', '\u{059f}', '\u{05a0}', '\u{05a1}',
    '\u{05a8}', '\u{05a9}', '\u{05ab}', '\u{05ac}', '\u{05af}', '\u{05c4}', '\u{0610}', '\u{0611}',
    '\u{0612}', '\u{0613}', '\u{0614}', '\u{0615}', '\u{0616}', '\u{0617}', '\u{0657}', '\u{0658}',
    '\u{0659}', '\u{065a}', '\u{065b}', '\u{065d}', '\u{065e}', '\u{06d6}', '\u{06d7}', '\u{06d8}',
    '\u{06d9}', '\u{06da}', '\u{06db}', '\u{06dc}', '\u{06df}', '\u{06e0}', '\u{06e1}', '\u{06e2}',
    '\u{06e4}', '\u{06e7}', '\u{06e8}', '\u{06eb}', '\u{06ec}', '\u{0730}', '\u{0732}', '\u{0733}',
    '\u{0735}', '\u{0736}', '\u{073a}', '\u{073d}', '\u{073f}', '\u{0740}', '\u{0741}', '\u{0743}',
    '\u{0745}', '\u{0747}', '\u{0749}', '\u{074a}', '\u{07eb}', '\u{07ec}', '\u{07ed}', '\u{07ee}',
    '\u{07ef}', '\u{07f0}', '\u{07f1}', '\u{07f3}', '\u{0816}', '\u{0817}', '\u{0818}', '\u{0819}',
    '\u{081b}', '\u{081c}', '\u{081d}', '\u{081e}', '\u{081f}', '\u{0820}', '\u{0821}', '\u{0822}',
    '\u{0823}', '\u{0825}', '\u{0826}', '\u{0827}', '\u{0829}', '\u{082a}', '\u{082b}', '\u{082c}',
    '\u{082d}', '\u{0951}', '\u{0953}', '\u{0954}', '\u{0f82}', '\u{0f83}', '\u{0f86}', '\u{0f87}',
    '\u{135d}', '\u{135e}', '\u{135f}', '\u{17dd}', '\u{193a}', '\u{1a17}', '\u{1a75}', '\u{1a76}',
    '\u{1a77}', '\u{1a78}', '\u{1a79}', '\u{1a7a}', '\u{1a7b}', '\u{1a7c}', '\u{1b6b}', '\u{1b6d}',
    '\u{1b6e}', '\u{1b6f}', '\u{1b70}', '\u{1b71}', '\u{1b72}', '\u{1b73}', '\u{1cd0}', '\u{1cd1}',
    '\u{1cd2}', '\u{1cda}', '\u{1cdb}', '\u{1ce0}', '\u{1dc0}', '\u{1dc1}', '\u{1dc3}', '\u{1dc4}',
    '\u{1dc5}', '\u{1dc6}', '\u{1dc7}', '\u{1dc8}', '\u{1dc9}', '\u{1dcb}', '\u{1dcc}', '\u{1dd1}',
    '\u{1dd2}', '\u{1dd3}', '\u{1dd4}', '\u{1dd5}', '\u{1dd6}', '\u{1dd7}', '\u{1dd8}', '\u{1dd9}',
    '\u{1dda}', '\u{1ddb}', '\u{1ddc}', '\u{1ddd}', '\u{1dde}', '\u{1ddf}', '\u{1de0}', '\u{1de1}',
    '\u{1de2}', '\u{1de3}', '\u{1de4}', '\u{1de5}', '\u{1de6}', '\u{1dfe}', '\u{20d0}', '\u{20d1}',
    '\u{20d4}', '\u{20d5}', '\u{20d6}', '\u{20d7}', '\u{20db}', '\u{20dc}', '\u{20e1}', '\u{20e7}',
    '\u{20e9}', '\u{20f0}', '\u{2cef}', '\u{2cf0}', '\u{2cf1}', '\u{2de0}', '\u{2de1}', '\u{2de2}',
    '\u{2de3}', '\u{2de4}', '\u{2de5}', '\u{2de6}', '\u{2de7}', '\u{2de8}', '\u{2de9}', '\u{2dea}',
    '\u{2deb}', '\u{2dec}', '\u{2ded}', '\u{2dee}', '\u{2def}', '\u{2df0}', '\u{2df1}', '\u{2df2}',
    '\u{2df3}', '\u{2df4}', '\u{2df5}', '\u{2df6}', '\u{2df7}', '\u{2df8}', '\u{2df9}', '\u{2dfa}',
    '\u{2dfb}', '\u{2dfc}', '\u{2dfd}', '\u{2dfe}', '\u{2dff}', '\u{a66f}', '\u{a67c}', '\u{a67d}',
    '\u{a6f0}', '\u{a6f1}', '\u{a8e0}', '\u{a8e1}', '\u{a8e2}', '\u{a8e3}', '\u{a8e4}', '\u{a8e5}',
    '\u{a8e6}', '\u{a8e7}', '\u{a8e8}', '\u{a8e9}', '\u{a8ea}', '\u{a8eb}', '\u{a8ec}', '\u{a8ed}',
    '\u{a8ee}', '\u{a8ef}', '\u{a8f0}', '\u{a8f1}', '\u{aab0}', '\u{aab2}', '\u{aab3}', '\u{aab7}',
    '\u{aab8}', '\u{aabe}', '\u{aabf}', '\u{aac1}', '\u{fe20}', '\u{fe21}', '\u{fe22}', '\u{fe23}',
    '\u{fe24}', '\u{fe25}', '\u{fe26}', '\u{10a0f}', '\u{10a38}', '\u{1d185}', '\u{1d186}',
    '\u{1d187}', '\u{1d188}', '\u{1d189}', '\u{1d1aa}', '\u{1d1ab}', '\u{1d1ac}', '\u{1d1ad}',
    '\u{1d242}', '\u{1d243}', '\u{1d244}',
];

/// What one placeholder cell says, after the protocol's inheritance rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlaceholderCell {
    image_id_low: u32,
    image_id_high: Option<u8>,
    image_row: u32,
    image_col: u32,
}

/// One contiguous run of placeholder cells on one screen row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaceholderRun {
    image_id_low: u32,
    image_id_high: Option<u8>,
    image_row: u32,
    image_col: u32,
    screen_row: u16,
    screen_col: u16,
    width: u16,
}

impl PlaceholderRun {
    /// The image id the run names: the high byte is only there when a cell
    /// carried its diacritic.
    fn image_id(&self) -> u32 {
        self.image_id_high
            .map_or(self.image_id_low, |h| ((h as u32) << 24) | self.image_id_low)
    }
}

/// Decodes one placeholder cell, or `None` when the cell is not one. The id's
/// low 24 bits are the *unresolved* fg colour — palette index for `38;5;N`,
/// r/g/b for `38;2;r;g;b`; missing diacritics inherit from the left cell.
fn placeholder_cell(
    cell: &libghostty_vt::render::CellIteration<'_, '_>,
    prev: Option<PlaceholderCell>,
) -> Option<PlaceholderCell> {
    let graphemes = cell.graphemes().ok()?;
    if graphemes.first() != Some(&KITTY_PLACEHOLDER) {
        return None;
    }
    let image_id_low = cell.style().ok().map_or(0, |style| match style.fg_color {
        StyleColor::Palette(index) => index.0 as u32,
        StyleColor::Rgb(rgb) => ((rgb.r as u32) << 16) | ((rgb.g as u32) << 8) | rgb.b as u32,
        StyleColor::None => 0,
    });
    let mut values = [None; 3];
    for (slot, ch) in values.iter_mut().zip(graphemes.iter().skip(1)) {
        *slot = PLACEHOLDER_DIACRITICS.binary_search(ch).ok().map(|i| i as u32);
    }
    let mut row = values[0];
    let mut col = values[1];
    let mut high = values[2].and_then(|v| u8::try_from(v).ok());
    if let Some(p) = prev.filter(|p| p.image_id_low == image_id_low) {
        match (row, col) {
            (None, None) => {
                row = Some(p.image_row);
                col = Some(p.image_col + 1);
                high = high.or(p.image_id_high);
            }
            (Some(r), None) if r == p.image_row => {
                col = Some(p.image_col + 1);
                high = high.or(p.image_id_high);
            }
            (Some(r), Some(c)) if r == p.image_row && c == p.image_col + 1 => {
                high = high.or(p.image_id_high);
            }
            _ => {}
        }
    }
    Some(PlaceholderCell {
        image_id_low,
        image_id_high: high,
        image_row: row.unwrap_or(0),
        image_col: col.unwrap_or(0),
    })
}

/// Every run of placeholder cells on the visible screen, row by row; rows
/// without the placeholder flag are skipped so text-only screens pay one flag
/// read per row.
pub fn placeholder_runs(snapshot: &libghostty_vt::render::Snapshot<'_, '_>) -> Vec<PlaceholderRun> {
    let mut out: Vec<PlaceholderRun> = Vec::new();
    let (Ok(mut rows), Ok(mut cells)) = (RowIterator::new(), CellIterator::new()) else {
        return out;
    };
    let Ok(mut row_it) = rows.update(snapshot) else {
        return out;
    };
    let mut row_idx: u16 = 0;
    while let Some(row) = row_it.next() {
        let has_placeholder = row
            .raw_row()
            .ok()
            .and_then(|r| r.has_kitty_virtual_placeholder().ok())
            .unwrap_or(false);
        if has_placeholder
            && let Ok(mut it) = cells.update(row)
        {
            let mut run: Option<PlaceholderRun> = None;
            let mut prev: Option<PlaceholderCell> = None;
            let mut col: u16 = 0;
            while let Some(c) = it.next() {
                match placeholder_cell(c, prev) {
                    Some(cell) => {
                        let extends = run.is_some_and(|r| {
                            r.image_id_low == cell.image_id_low
                                && r.image_id_high == cell.image_id_high
                                && r.image_row == cell.image_row
                                && r.screen_col + r.width == col
                                && r.image_col + r.width as u32 == cell.image_col
                        });
                        match run.as_mut() {
                            Some(r) if extends => r.width += 1,
                            _ => {
                                if let Some(done) = run.take() {
                                    out.push(done);
                                }
                                run = Some(PlaceholderRun {
                                    image_id_low: cell.image_id_low,
                                    image_id_high: cell.image_id_high,
                                    image_row: cell.image_row,
                                    image_col: cell.image_col,
                                    screen_row: row_idx,
                                    screen_col: col,
                                    width: 1,
                                });
                            }
                        }
                        prev = Some(cell);
                    }
                    None => {
                        if let Some(done) = run.take() {
                            out.push(done);
                        }
                        prev = None;
                    }
                }
                col += 1;
            }
            if let Some(done) = run {
                out.push(done);
            }
        }
        row_idx += 1;
    }
    out
}

/// A virtual placement's image, plus the grid it was declared over.
///
/// Everything here is storage state, not screen state: it stays valid until the
/// image store changes, which [`graphics::Graphics::generation`] reports.
#[derive(Clone, Copy, Debug)]
struct VirtualPlacement {
    image_id: u32,
    columns: u32,
    rows: u32,
    z: i32,
    source: (u32, u32, u32, u32),
    image_w: u32,
    image_h: u32,
}

/// The boxes a pane must paint for its unicode-placeholder (virtual) kitty
/// placements, rebuilt from the placeholder cells because libghostty gives
/// them no usable position. A run with no stored placement paints nothing.
pub fn virtual_placement_boxes(
    term: &Terminal<'_, '_>,
    snapshot: &libghostty_vt::render::Snapshot<'_, '_>,
    cell: CellDims,
) -> Vec<PlacementBox> {
    if cell.w <= 0.0 || cell.h <= 0.0 {
        return Vec::new();
    }
    let virtuals = virtual_placements(term);
    if virtuals.is_empty() {
        return Vec::new();
    }
    let runs = placeholder_runs(snapshot);
    place_virtuals(&virtuals, &runs, cell).0
}

/// One descriptor per virtual placement in the image storage. This is the storage
/// walk: the caller may keep the result until
/// [`graphics::Graphics::generation`] changes.
fn virtual_placements(term: &Terminal<'_, '_>) -> Vec<VirtualPlacement> {
    let Ok(graphics) = term.kitty_graphics() else {
        return Vec::new();
    };
    let Ok(mut placements_iter) = PlacementIterator::new() else {
        return Vec::new();
    };
    let Ok(mut iter) = placements_iter.update(&graphics) else {
        return Vec::new();
    };

    let mut virtuals: Vec<VirtualPlacement> = Vec::new();
    while let Some(p) = iter.next() {
        if !p.is_virtual().unwrap_or(false) {
            continue;
        }
        let (Ok(image_id), Ok(columns), Ok(rows), Ok(z)) =
            (p.image_id(), p.columns(), p.rows(), p.z())
        else {
            continue;
        };
        let Some(image) = graphics.image(image_id) else {
            continue;
        };
        let (Ok(image_w), Ok(image_h)) = (image.width(), image.height()) else {
            continue;
        };
        let source = match p.source_rect(&image) {
            Ok(r) => (r.x, r.y, r.width, r.height),
            Err(_) => (0, 0, image_w, image_h),
        };
        virtuals.push(VirtualPlacement {
            image_id,
            columns,
            rows,
            z,
            source,
            image_w,
            image_h,
        });
    }
    virtuals
}

/// Where each virtual placement lands on screen this frame, plus the screen rows
/// their runs came from (sorted, de-duplicated) so a caller can tell whether a
/// later frame's dirty rows could move them.
fn place_virtuals(
    virtuals: &[VirtualPlacement],
    runs: &[PlaceholderRun],
    cell: CellDims,
) -> (Vec<PlacementBox>, Vec<u16>) {
    let mut used_rows: Vec<u16> = Vec::new();
    for run in runs {
        if used_rows.last() != Some(&run.screen_row) {
            used_rows.push(run.screen_row);
        }
    }
    if virtuals.is_empty() || runs.is_empty() {
        return (Vec::new(), used_rows);
    }

    let mut origins: Vec<Option<(i64, i64)>> = vec![None; virtuals.len()];
    for run in runs {
        let Some(i) = match_placement(run, virtuals) else {
            continue;
        };
        let origin = (
            run.screen_col as i64 - run.image_col as i64,
            run.screen_row as i64 - run.image_row as i64,
        );
        origins[i] = Some(match origins[i] {
            Some((x, y)) => (x.min(origin.0), y.min(origin.1)),
            None => origin,
        });
    }

    let mut out: Vec<PlacementBox> = Vec::new();
    for (placement, origin) in virtuals.iter().zip(origins) {
        let Some((col, row)) = origin else {
            continue;
        };
        let grid_cols = if placement.columns > 0 {
            placement.columns
        } else {
            ((placement.image_w as f32 / cell.w).ceil() as u32).max(1)
        };
        let grid_rows = if placement.rows > 0 {
            placement.rows
        } else {
            ((placement.image_h as f32 / cell.h).ceil() as u32).max(1)
        };
        let box_w = grid_cols as f32 * cell.w;
        let box_h = grid_rows as f32 * cell.h;
        let (_, _, sw, sh) = placement.source;
        if sw == 0 || sh == 0 {
            continue;
        }
        // The image keeps its aspect ratio inside the declared grid, centred,
        // which is what kitty's own renderer does.
        let scale = (box_w / sw as f32).min(box_h / sh as f32);
        if !scale.is_finite() || scale <= 0.0 {
            continue;
        }
        let (w, h) = (sw as f32 * scale, sh as f32 * scale);
        out.push(PlacementBox {
            image_id: placement.image_id,
            x: col as f32 * cell.w + (box_w - w) / 2.0,
            y: row as f32 * cell.h + (box_h - h) / 2.0,
            w,
            h,
            source: placement.source,
            z: placement.z,
            layer: layer_of(placement.z),
        });
    }
    (out, used_rows)
}

/// What a [`VirtualPlacementCache`] did on the frames it was asked about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlacementCacheStats {
    /// Frames answered from the previous boxes without touching the storage.
    pub reused: u64,
    /// Frames that decoded placeholder cells again.
    pub rebuilt: u64,
    /// Frames that walked the image storage for placement descriptors.
    pub descriptor_reads: u64,
}

/// Per-pane cache of [`virtual_placement_boxes`]: descriptors keyed on
/// [`graphics::Graphics::generation`], geometry on the placeholder rows' dirty
/// flags. A frame where neither changed is answered from the previous boxes.
#[derive(Default)]
pub struct VirtualPlacementCache {
    /// Storage generation the descriptors were read at; `None` before the first
    /// read.
    generation: Option<u64>,
    /// Cell pitch the boxes were built for.
    cell: (f32, f32),
    virtuals: Vec<VirtualPlacement>,
    boxes: Vec<PlacementBox>,
    /// Screen rows that carried a placeholder run when `boxes` was built.
    rows: Vec<u16>,
    stats: PlacementCacheStats,
}

impl VirtualPlacementCache {
    /// The boxes to paint this frame, from the cache's own buffer. `rows` is the
    /// pane's reusable iterator: the dirty pass leaves it re-pointable at the same
    /// snapshot.
    pub fn update<'a>(
        &mut self,
        term: &Terminal<'a, '_>,
        snapshot: &libghostty_vt::render::Snapshot<'a, '_>,
        rows: &mut RowIterator<'a>,
        cell: CellDims,
    ) -> &[PlacementBox] {
        if cell.w <= 0.0 || cell.h <= 0.0 {
            self.clear();
            return &self.boxes;
        }
        let Ok(graphics) = term.kitty_graphics() else {
            self.clear();
            return &self.boxes;
        };
        let generation = graphics.generation().unwrap_or(0);
        let fresh_descriptors = self.generation != Some(generation);
        let resized = self.cell != (cell.w, cell.h);
        if !fresh_descriptors && !resized && !self.touches_placeholder_rows(snapshot, rows) {
            self.stats.reused += 1;
            return &self.boxes;
        }

        self.stats.rebuilt += 1;
        if fresh_descriptors {
            self.stats.descriptor_reads += 1;
            self.virtuals = virtual_placements(term);
            self.generation = Some(generation);
        }
        self.cell = (cell.w, cell.h);
        if self.virtuals.is_empty() {
            self.boxes.clear();
            self.rows.clear();
            return &self.boxes;
        }
        let runs = placeholder_runs(snapshot);
        let (boxes, rows) = place_virtuals(&self.virtuals, &runs, cell);
        self.boxes = boxes;
        self.rows = rows;
        &self.boxes
    }

    /// What the cache did over its lifetime; for tests that count the work
    /// rather than eyeball it.
    pub fn stats(&self) -> PlacementCacheStats {
        self.stats
    }

    fn clear(&mut self) {
        self.generation = None;
        self.virtuals.clear();
        self.boxes.clear();
        self.rows.clear();
    }

    /// Whether this frame's dirty rows could have moved a placeholder: a row
    /// that held a run last time, or one that now carries the placeholder flag
    /// (the only way a row gains one is by being written).
    fn touches_placeholder_rows<'a>(
        &self,
        snapshot: &libghostty_vt::render::Snapshot<'a, '_>,
        rows: &mut RowIterator<'a>,
    ) -> bool {
        let Ok(mut it) = rows.update(snapshot) else {
            return true;
        };
        let mut idx: u16 = 0;
        while let Some(row) = it.next() {
            let dirty = row.dirty().unwrap_or(true);
            if dirty {
                if self.rows.binary_search(&idx).is_ok() {
                    return true;
                }
                let holds_placeholder = row
                    .raw_row()
                    .ok()
                    .and_then(|r| r.has_kitty_virtual_placeholder().ok())
                    .unwrap_or(true);
                if holds_placeholder {
                    return true;
                }
            }
            idx = idx.saturating_add(1);
        }
        false
    }
}

/// The virtual placement a placeholder run names, if any: an exact match on
/// the id [`placeholder_cell`] decoded from the run's first cell.
fn match_placement(run: &PlaceholderRun, virtuals: &[VirtualPlacement]) -> Option<usize> {
    let id = run.image_id();
    virtuals.iter().position(|v| v.image_id == id)
}

/// Whether a byte stream contains the kitty graphics APC introducer `ESC _ G`;
/// the scanner carries the last two bytes across chunks, since a pty boundary
/// can split it.
#[derive(Default)]
struct ApcScanner {
    tail: [u8; 3],
    len: usize,
}

impl ApcScanner {
    /// Whether `data`, continuing where the previous chunk ended, contains
    /// `ESC _ G`.
    fn saw_graphics_apc(&mut self, data: &[u8]) -> bool {
        let mut window = self.tail;
        let mut len = self.len;
        let mut found = false;
        for &b in data {
            window = [window[1], window[2], b];
            len = (len + 1).min(3);
            if len == 3 && window == [0x1b, b'_', b'G'] {
                found = true;
            }
        }
        self.tail = window;
        self.len = len;
        found
    }
}

/// The filesystem path of an OSC 7 `file://host/path` report; anything that is
/// not such a URI is returned unchanged.
fn osc7_path(report: &str) -> String {
    let Some(rest) = report.strip_prefix("file://") else {
        return report.to_string();
    };
    match rest.find('/') {
        Some(at) => rest[at..].to_string(),
        None => report.to_string(),
    }
}

/// Whether a bare cell-run names a file rather than a number.
///
/// A decimal like `3.14` or a version like `v1.2` looks like a path to a naive
/// "has a dot" test, so the name only counts when it exists on disk: relative to
/// the process's own directory or to the pane's.
fn names_a_file(token: &str, pane_dir: &str) -> bool {
    let path = std::path::Path::new(token);
    if path.exists() {
        return true;
    }
    !pane_dir.is_empty() && std::path::Path::new(pane_dir).join(token).exists()
}

/// The kitty z-layer a placement's index falls in.
///
/// The boundaries are the protocol's: below everything, between background and
/// text, and above text.
fn layer_of(z: i32) -> Layer {
    if z < i32::MIN / 2 {
        Layer::BelowBg
    } else if z < 0 {
        Layer::BelowText
    } else {
        Layer::AboveText
    }
}

/// A stored image's pixels as RGBA8, cropped to a placement's source rectangle.
pub struct PlacementRgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    /// The image's content stamp; a change means these pixels are stale.
    pub generation: u64,
}

/// The content stamp of a stored image, or `None` if it is no longer stored.
///
/// The stamp changes when the image is retransmitted under the same id, so a
/// texture cache keyed on it never shows stale pixels.
pub fn image_generation(term: &Terminal<'_, '_>, image_id: u32) -> Option<u64> {
    let graphics = term.kitty_graphics().ok()?;
    graphics.image(image_id)?.generation().ok()
}

/// Copy one placement's image out as RGBA8, cropped to [`PlacementBox::source`].
///
/// libghostty stores decoded PNGs as RGBA, but the protocol also allows raw RGB,
/// gray and gray-alpha payloads, so every format is widened here. `None` means
/// the image is gone or in a format we cannot read; the pane then simply paints
/// no image for it.
pub fn placement_rgba(term: &Terminal<'_, '_>, b: &PlacementBox) -> Option<PlacementRgba> {
    let graphics = term.kitty_graphics().ok()?;
    let image = graphics.image(b.image_id)?;
    let generation = image.generation().ok()?;
    let (w, h) = (image.width().ok()?, image.height().ok()?);
    let format = image.format().ok()?;
    let full = widen_rgba(format, image.data().ok()?, w, h)?;

    let (sx, sy, sw, sh) = b.source;
    let cropped = if (sx, sy, sw, sh) == (0, 0, w, h) {
        full
    } else {
        crop_rgba(&full, w, h, b.source)?
    };

    Some(PlacementRgba {
        width: sw,
        height: sh,
        pixels: cropped,
        generation,
    })
}

/// Widen a stored image's pixels to RGBA8 (`w * h * 4` bytes).
fn widen_rgba(format: graphics::ImageFormat, data: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
    use graphics::ImageFormat;
    let px = (w as usize).checked_mul(h as usize)?;
    let need = match format {
        ImageFormat::Rgba => px.checked_mul(4)?,
        ImageFormat::Rgb => px.checked_mul(3)?,
        ImageFormat::GrayAlpha => px.checked_mul(2)?,
        ImageFormat::Gray => px,
        // PNG is decoded at ingest, so it is never what storage reports.
        _ => return None,
    };
    if data.len() < need {
        return None;
    }
    let mut out = Vec::with_capacity(px.checked_mul(4)?);
    match format {
        ImageFormat::Rgba => out.extend_from_slice(&data[..need]),
        ImageFormat::Rgb => {
            for c in data[..need].chunks_exact(3) {
                out.extend_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
        ImageFormat::GrayAlpha => {
            for c in data[..need].chunks_exact(2) {
                out.extend_from_slice(&[c[0], c[0], c[0], c[1]]);
            }
        }
        ImageFormat::Gray => {
            for &g in &data[..need] {
                out.extend_from_slice(&[g, g, g, 255]);
            }
        }
        _ => return None,
    }
    Some(out)
}

/// Copy `(sx, sy, sw, sh)` out of a full `w × h` RGBA buffer, or `None` if the
/// rectangle does not fit (including a `u32` overflow) or `full` is too short.
fn crop_rgba(full: &[u8], w: u32, h: u32, source: (u32, u32, u32, u32)) -> Option<Vec<u8>> {
    let (sx, sy, sw, sh) = source;
    if sw == 0
        || sh == 0
        || sx.checked_add(sw).is_none_or(|end| end > w)
        || sy.checked_add(sh).is_none_or(|end| end > h)
    {
        return None;
    }
    if full.len() < (w as usize).checked_mul(h as usize)?.checked_mul(4)? {
        return None;
    }
    let stride = (w as usize).checked_mul(4)?;
    let row_len = (sw as usize).checked_mul(4)?;
    let base = (sy as usize)
        .checked_mul(stride)?
        .checked_add((sx as usize).checked_mul(4)?)?;
    let mut out = Vec::with_capacity(row_len.checked_mul(sh as usize)?);
    for row in 0..sh as usize {
        let start = base.checked_add(row.checked_mul(stride)?)?;
        let end = start.checked_add(row_len)?;
        out.extend_from_slice(&full[start..end]);
    }
    Some(out)
}

/// Session-name prefix of a remote ghostd session: `ghostwave-<host token>`.
pub const REMOTE_SESSION_PREFIX: &str = "ghostwave-";

/// Longest ssh destination accepted, so a session file cannot feed an unbounded
/// token into a command line.
pub const HOST_MAX_LEN: usize = 255;

/// Whether `host` is a usable ssh destination: an alias, `user@host`,
/// `host:port`, `[v6]:port` or `ssh://…`, within [`HOST_MAX_LEN`], with no
/// whitespace, quotes or shell metacharacters, and no leading `-` (an ssh option).
pub fn host_is_valid(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host.len() <= HOST_MAX_LEN
        && host.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '.' | '-' | '_' | '@' | ':' | '/' | '[' | ']' | '%')
        })
}

/// The host as a filesystem-safe token, for session names.
pub fn sanitize_host(host: &str) -> String {
    host.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
        .collect()
}

/// The ghostd session a durable pane binds to on `host`: `ghostwave-<host>`.
///
/// This is the only source of a session name — a name stored in a session file
/// is rederived from its host ([`RemoteSpec::rederived`]) rather than trusted.
pub fn remote_session(host: &str) -> String {
    format!("{REMOTE_SESSION_PREFIX}{}", sanitize_host(host))
}

/// A durable remote session binding (ghostd). Saved with the session so
/// restore can re-show the pane in a disconnected state.
///
/// `session` is derived data: it is serialized for readability and backwards
/// compatibility, but deserialization rederives it from `host`, so a crafted
/// session file cannot choose the name that later reaches a remote command line
/// or a `pkill` pattern.
#[derive(Serialize, Clone, Debug)]
pub struct RemoteSpec {
    pub host: String,
    /// Session name on the remote host; always [`remote_session`] of `host`.
    pub session: String,
}

impl RemoteSpec {
    /// The binding for `host`, with the session name derived from it.
    pub fn for_host(host: &str) -> Self {
        Self {
            host: host.to_string(),
            session: remote_session(host),
        }
    }

    /// This binding with the session name rederived from its host.
    ///
    /// Used wherever a binding comes from outside the process — a session file,
    /// a hand-edited config — so nothing downstream has to trust a stored name.
    pub fn rederived(&self) -> Self {
        Self::for_host(&self.host)
    }
}

impl<'de> Deserialize<'de> for RemoteSpec {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Stored {
            host: String,
            /// Accepted from the file format, then ignored: the name is derived.
            #[serde(default)]
            #[allow(dead_code)]
            session: String,
        }
        let stored = Stored::deserialize(deserializer)?;
        Ok(RemoteSpec::for_host(&stored.host))
    }
}

/// Reconnect state machine for remote (ssh/ghostd) panes.
#[derive(Clone, Debug, PartialEq)]
pub enum ReconnectState {
    /// Connected or nothing to do.
    Idle,
    /// Auto-reconnecting: attempt N, retry not before `next`.
    Waiting { attempt: u32, next: std::time::Instant },
    /// Auto-reconnect exhausted/failed; Enter connects manually.
    Manual,
    /// The user killed this binding. No automatic path may reconnect or respawn
    /// it; only an explicit connect (`Enter`, `ds <host>`) resets it to `Idle`.
    Off,
}

/// A single terminal pane (one shell session).
pub struct TermPane {
    pub term: Terminal<'static, 'static>,
    render_state: RenderState<'static>,
    row_it: RowIterator<'static>,
    cell_it: CellIterator<'static>,
    key_encoder: key::Encoder<'static>,
    key_event: key::Event<'static>,
    mouse_encoder: mouse::Encoder<'static>,
    mouse_event: mouse::Event<'static>,
    pub response: Vec<u8>,
    /// Scanner for inbound font queries (`OSC 50`); its replies land in
    /// `response` and leave with `flush_response`.
    font_query: crate::font_query::Scanner,
    /// The family a font query is answered with, captured at construction from
    /// `ui_fonts::active_family()` so a pane answers what the app is actually
    /// configured to use.
    pub font_family: String,
    selection: SelectionState<'static>,
    /// None when the pane is in a disconnected state (no child process).
    pub pty: Option<Pty>,
    pub pty_rx: Option<std::sync::mpsc::Receiver<crate::pty::PtyMsg>>,
    pub child: Option<Child>,
    shared: Arc<Shared>,
    pub name: String,
    pub cols: u16,
    pub rows: u16,
    pub search: SearchState,
    /// Process exit message, if the shell exited.
    pub exited: Option<String>,
    /// Force full repaint next frame (selection/search/scroll changes).
    pub force_repaint: bool,
    last_mouse: (f32, f32),
    scroll_active: bool,
    /// Spawn info (for session restore).
    pub program: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    /// Durable remote session binding, if this pane is an ssh+ghostd pane.
    pub remote: Option<RemoteSpec>,
    /// Exit code of the last child (None until reaped).
    pub last_exit_code: Option<i32>,
    /// Reconnect state (remote panes only).
    pub reconnect: ReconnectState,
    /// Consecutive failed connect attempts (reset on manual connect).
    pub reconnect_failures: u32,
    /// Pane output log for durable sessions (managed asynchronously).
    pub log_name: String,
    pub log: Option<crate::session::AsyncPaneLog>,
    /// Optional cursor visual style override (from config).
    pub cursor_style: Option<libghostty_vt::render::CursorVisualStyle>,
    /// Idle scrollback-compression bookkeeping; see [`TermPane::compress_idle_step`].
    compression: IdleCompression,
    /// Whether any inbound chunk has carried a kitty graphics APC (`ESC _ G`),
    /// which gates the per-paint image-storage walk. It never clears, so a deleted
    /// image falls back to the slower path, never to a missed placement.
    pub saw_kitty_graphics: bool,
    /// Carries the bytes between chunks for [`Self::saw_kitty_graphics`].
    apc_scan: ApcScanner,
}

/// How long a terminal must sit unchanged before its scrollback is compressed.
const COMPRESSION_IDLE_DELAY: Duration = Duration::from_secs(2);

/// Schedule state for one terminal's idle scrollback compression.
///
/// The library's activity token is opaque: only equality is meaningful, and it
/// may wrap, so nothing here orders two tokens.
struct IdleCompression {
    /// The token the idle delay is measured from; `None` until first observed.
    token: Option<CompressionActivity>,
    /// When `token` last changed — the start of the idle delay.
    changed_at: Instant,
    /// The token a pass is already complete for: nothing to do until it moves.
    complete_for: Option<CompressionActivity>,
    /// The target told us reclamation is unavailable: stop asking.
    unsupported: bool,
}

impl IdleCompression {
    fn new() -> Self {
        Self {
            token: None,
            changed_at: Instant::now(),
            complete_for: None,
            unsupported: false,
        }
    }
}

impl TermPane {
    pub fn new(
        cols: u16,
        rows: u16,
        cell: CellDims,
        shell: Option<&str>,
        args: &[&str],
        cwd: Option<&str>,
        scrollback: usize,
        log_cap_bytes: u64,
        spawn: bool,
        remote: Option<RemoteSpec>,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            size: Mutex::new((cols, rows, cell.w.round() as u32, cell.h.round() as u32)),
            effect_fd: Mutex::new(None),
            ..Default::default()
        });

        // Ghostty's VT engine measures max_scrollback in BYTES, not lines.
        // Convert line count (< 1,000,000) to bytes (~1024 bytes/line, min 16MB),
        // or accept explicit byte budget if >= 1,000,000.
        let max_scrollback = if scrollback == 0 {
            0
        } else if scrollback < 1_000_000 {
            (scrollback * 1024).max(16 * 1024 * 1024)
        } else {
            scrollback
        };

        let mut term = Terminal::new(TerminalOptions {
            cols,
            rows,
            max_scrollback,
        })?;

        // A remote pane may be created disconnected (restore) — no child
        // process until the user connects or the reconnect loop fires.
        let (pty, child, pty_rx) = if spawn {
            let (p, c) = Pty::new(
                WinSize {
                    cols,
                    rows,
                    xpixel: (cols as f32 * cell.w).round() as u16,
                    ypixel: (rows as f32 * cell.h).round() as u16,
                },
                shell,
                args,
                cwd,
            )?;
            let rx = p.spawn_reader().ok();
            (Some(p), Some(c), rx)
        } else {
            (None, None, None)
        };
        // Pane output log for durable sessions (asynchronously written and truncated).
        let log = crate::session::AsyncPaneLog::open(log_cap_bytes);
        let log_name = log.as_ref().map(|l| l.name.clone()).unwrap_or_default();

        let effect_fd = pty.as_ref().and_then(|p| p.dup_raw().ok());
        *shared.effect_fd.lock().unwrap() = effect_fd;
        let shared_effects = shared.clone();

        term.resize(cols, rows, cell.w.round() as u32, cell.h.round() as u32)?;
        term
            .set_kitty_image_storage_limit(64 * 1024 * 1024)?
            .set_kitty_image_from_file_allowed(true)?
            .set_kitty_image_from_temp_file_allowed(true)?
            .set_kitty_image_from_shared_mem_allowed(true)?;
        // Storing a kitty image needs two independent prerequisites: storage
        // (set just above) and a PNG decoder. The decoder is process-global and
        // must live on the thread that owns the terminals, so it is installed
        // here, where every pane — local, remote or restored — passes through.
        install_png_decoder_once()?;

        term
            .on_pty_write({
                let shared = shared_effects.clone();
                move |_t, data| {
                    if let Some(fd) = shared.effect_fd.lock().unwrap().as_ref() {
                        write_raw(fd.as_raw_fd(), data);
                    }
                }
            })?
            .on_size({
                let shared = shared_effects.clone();
                move |_term| {
                    let (cols, rows, cw, ch) = *shared.size.lock().unwrap();
                    Some(SizeReportSize {
                        rows,
                        columns: cols,
                        cell_width: cw,
                        cell_height: ch,
                    })
                }
            })?
            .on_device_attributes(|_term| {
                Some(DeviceAttributes {
                    primary: PrimaryDeviceAttributes::new(
                        ConformanceLevel::VT220,
                        &[
                            DeviceAttributeFeature::COLUMNS_132,
                            DeviceAttributeFeature::SELECTIVE_ERASE,
                            DeviceAttributeFeature::ANSI_COLOR,
                        ],
                    ),
                    secondary: SecondaryDeviceAttributes {
                        device_type: DeviceType::VT220,
                        firmware_version: 1,
                        rom_cartridge: 0,
                    },
                    tertiary: Default::default(),
                })
            })?
            .on_xtversion(|_term| Some("ghostwave"))?
            .on_color_scheme(|_term| None)?
            .on_title_changed({
                let shared = shared_effects.clone();
                move |term| {
                    *shared.title.lock().unwrap() = term.title().unwrap_or("").to_string();
                }
            })?
            .on_pwd_changed({
                let shared = shared_effects.clone();
                move |term| {
                    *shared.pwd.lock().unwrap() = term.pwd().unwrap_or("").to_string();
                }
            })?
            .on_bell({
                let shared = shared_effects.clone();
                move |_term| {
                    shared.bell.store(true, Ordering::Relaxed);
                }
            })?
            .on_clipboard_write(|_term, clip| {
                for content in clip.contents() {
                    if content.mime.contains("text") || content.mime == "application/x-uri-list" {
                        clipboard::write_text(content.data);
                        break;
                    }
                }
                Ok(())
            })?;

        let key_encoder = key::Encoder::new()?;
        let key_event = key::Event::new()?;
        let mouse_encoder = mouse::Encoder::new()?;
        let mouse_event = mouse::Event::new()?;
        let render_state = RenderState::new()?;
        let row_it = RowIterator::new()?;
        let cell_it = CellIterator::new()?;

        Ok(Self {
            term,
            render_state,
            row_it,
            cell_it,
            key_encoder,
            key_event,
            mouse_encoder,
            mouse_event,
            response: Vec::with_capacity(64),
            font_query: crate::font_query::Scanner::new(),
            font_family: crate::ui_fonts::active_family().to_string(),
            selection: SelectionState::new()?,
            pty,
            pty_rx,
            child,
            shared,
            name: String::new(),
            cols,
            rows,
            search: SearchState::default(),
            exited: None,
            force_repaint: true,
            last_mouse: (0.0, 0.0),
            scroll_active: false,
            program: shell.map(String::from),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: cwd.map(String::from),
            remote,
            last_exit_code: None,
            reconnect: ReconnectState::Idle,
            reconnect_failures: 0,
            log_name,
            log,
            cursor_style: None,
            compression: IdleCompression::new(),
            saw_kitty_graphics: false,
            apc_scan: ApcScanner::default(),
        })
        .map(|mut pane| {
            if spawn {
                pane.prime_pty();
            }
            pane
        })
    }

    /// Offers the library one bounded scrollback-compression step and reports
    /// whether one ran: once per activity token, after `COMPRESSION_IDLE_DELAY` of
    /// no output. Storage only; call under the pane's lock, never per frame.
    pub fn compress_idle_step(&mut self) -> bool {
        if self.compression.unsupported {
            return false;
        }
        let Ok(token) = self.term.compression_activity() else {
            return false;
        };
        if self.compression.token != Some(token) {
            // New output since the last offer: restart the idle delay.
            self.compression.token = Some(token);
            self.compression.changed_at = Instant::now();
            return false;
        }
        if self.compression.complete_for == Some(token)
            || self.compression.changed_at.elapsed() < COMPRESSION_IDLE_DELAY
        {
            return false;
        }
        match self.term.compress(CompressionMode::Incremental) {
            Ok(CompressionResult::Pending) => true,
            Ok(CompressionResult::Complete) => {
                self.compression.complete_for = Some(token);
                true
            }
            Ok(CompressionResult::Unsupported) => {
                self.compression.unsupported = true;
                false
            }
            // A failed call is not the target saying "unsupported"; leave the
            // state alone and let the next offer retry.
            Err(_) => false,
        }
    }

    /// Parse a cursor style name string to `CursorVisualStyle`.
    pub fn parse_cursor_style(s: &str) -> Option<libghostty_vt::render::CursorVisualStyle> {
        match s.to_lowercase().trim() {
            "block" => Some(libghostty_vt::render::CursorVisualStyle::Block),
            "bar" | "beam" => Some(libghostty_vt::render::CursorVisualStyle::Bar),
            "underline" => Some(libghostty_vt::render::CursorVisualStyle::Underline),
            "hollow" | "block_hollow" => Some(libghostty_vt::render::CursorVisualStyle::BlockHollow),
            _ => None,
        }
    }

    /// Drains the child's first output burst — at most `PRIME_DEADLINE`, ending
    /// after `PRIME_IDLE` of silence once output has started — so a shell's
    /// startup queries are answered inside its read window.
    fn prime_pty(&mut self) {
        // 1s bound on blocking the caller (pane creation / session restore);
        // 60ms of silence with nothing more coming ends the burst.
        const PRIME_DEADLINE: std::time::Duration = std::time::Duration::from_millis(1000);
        const PRIME_IDLE: std::time::Duration = std::time::Duration::from_millis(60);

        let start = std::time::Instant::now();
        let mut saw_output = false;
        let mut last_output = std::time::Instant::now();
        while start.elapsed() < PRIME_DEADLINE {
            let active = self.poll_pty();
            self.flush_response();
            if active {
                saw_output = true;
                last_output = std::time::Instant::now();
                continue;
            }
            if self.exited.is_some() || (saw_output && last_output.elapsed() > PRIME_IDLE) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    pub fn title(&self) -> String {
        self.shared.title.lock().unwrap().clone()
    }

    /// The pane's working directory: the shell's own OSC 7 report when it has
    /// made one, else `/proc/{pid}/cwd`, else the directory it was spawned in.
    ///
    /// OSC 7 wins because it is the only source that survives ssh and container
    /// hops: `/proc` names this machine's view of the child, not the remote path.
    pub fn pwd(&self) -> String {
        let shared = self.shared.pwd.lock().unwrap().clone();
        if !shared.is_empty() {
            return osc7_path(&shared);
        }
        if let Some(child) = &self.child {
            if let Some(pid) = child.pid() {
                if let Ok(target) = std::fs::read_link(format!("/proc/{pid}/cwd")) {
                    let path = target.to_string_lossy().to_string();
                    if !path.is_empty() {
                        return path;
                    }
                }
            }
        }
        self.cwd.clone().unwrap_or_default()
    }

    pub fn set_grid(&mut self, cols: u16, rows: u16, cell: CellDims) -> Result<()> {
        if cols == self.cols && rows == self.rows {
            return Ok(());
        }
        self.cols = cols;
        self.rows = rows;
        *self.shared.size.lock().unwrap() = (cols, rows, cell.w.round() as u32, cell.h.round() as u32);
        self.term.resize(cols, rows, cell.w.round() as u32, cell.h.round() as u32)?;
        if let Some(pty) = self.pty.as_ref() {
            pty.resize(WinSize {
                cols,
                rows,
                xpixel: (cols as f32 * cell.w).round() as u16,
                ypixel: (rows as f32 * cell.h).round() as u16,
            });
        }
        self.force_repaint = true;
        Ok(())
    }

    /// Drain pty output into the terminal. Call every frame. Returns true
    /// when pty data was processed (used for event-driven frame pacing).
    pub fn poll_pty(&mut self) -> bool {
        if self.exited.is_some() {
            if let Some(child) = self.child.as_mut() {
                if let Some(code) = child.poll_reap() {
                    self.last_exit_code = Some(code);
                }
            }
            return false;
        }

        let Some(rx) = self.pty_rx.take() else {
            return false;
        };

        let mut had_activity = false;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                crate::pty::PtyMsg::Data(data) => {
                    if !data.is_empty() {
                        if let Some(log) = self.log.as_mut() {
                            log.write(&data);
                        }
                        self.scan_queries(&data);
                        self.term.vt_write(&data);
                        had_activity = true;
                    }
                }
                crate::pty::PtyMsg::Eof => {
                    self.exited = Some("process exited".into());
                    self.force_repaint = true;
                    self.last_exit_code = self.child.as_mut().and_then(|c| c.poll_reap());
                }
                crate::pty::PtyMsg::Error(e) => {
                    self.exited = Some(format!("pty error: {e}"));
                    self.force_repaint = true;
                    self.last_exit_code = self.child.as_mut().and_then(|c| c.poll_reap());
                }
            }
        }
        self.pty_rx = Some(rx);
        had_activity
    }

    pub fn write_input(&mut self, data: &[u8]) {
        if let Some(pty) = self.pty.as_ref() {
            pty.write(data);
        }
    }

    /// Start the child process (or restart it). program=None → $SHELL.
    /// Resets the exited/reconnect state. No priming (reconnect must not
    /// block the main loop).
    fn start_child(&mut self) -> crate::Result<()> {
        let size = WinSize {
            cols: self.cols,
            rows: self.rows,
            xpixel: 0,
            ypixel: 0,
        };
        let args: Vec<&str> = self.args.iter().map(|s| s.as_str()).collect();
        let (pty, child) = Pty::new(size, self.program.as_deref(), &args, self.cwd.as_deref())?;
        self.pty_rx = pty.spawn_reader().ok();
        self.pty = Some(pty);
        self.child = Some(child);
        if let Some(p) = self.pty.as_ref() {
            *self.shared.effect_fd.lock().unwrap() = p.dup_raw().ok();
        }
        self.exited = None;
        self.last_exit_code = None;
        self.reconnect = ReconnectState::Idle;
        self.force_repaint = true;
        Ok(())
    }

    /// Like start_child, then prime the pty so the shell's startup terminal
    /// probes get answered inside its read timeout. Used by the session
    /// restore path (terminal + history replay FIRST, shell second).
    pub fn spawn_child(&mut self) -> crate::Result<()> {
        self.start_child()?;
        self.prime_pty();
        Ok(())
    }

    /// Re-spawn the child (reconnect). Reuses the stored program/args; the
    /// terminal state and log are untouched so history survives.
    pub fn respawn(&mut self) -> bool {
        self.start_child().is_ok()
    }

    /// Seed the session log with replayed history (durable restore) so the
    /// restored scrollback survives further restarts.
    pub fn log_seed(&mut self, data: &[u8]) {
        if let Some(log) = self.log.as_mut() {
            log.seed(data);
        }
    }

    /// Scans inbound pty bytes for a font query and queues the reply in
    /// `response`, which `flush_response` writes back to the pty. The bytes
    /// themselves are not consumed — the VT still receives them unchanged.
    pub fn scan_queries(&mut self, data: &[u8]) {
        let replies = self.font_query.feed(data, &self.font_family);
        self.response.extend_from_slice(&replies);
        if !self.saw_kitty_graphics && self.apc_scan.saw_graphics_apc(data) {
            self.saw_kitty_graphics = true;
        }
    }

    pub fn flush_response(&mut self) {
        if !self.response.is_empty() {
            if let Some(pty) = self.pty.as_ref() {
                pty.write(&self.response);
            }
            self.response.clear();
        }
    }

    // ---- input -----------------------------------------------------------

    pub fn handle_key(&mut self, key: Key, mods: Mods, consumed: Mods, unshifted: char, text: Option<&str>, action: key::Action) -> Result<()> {
        self.key_event
            .set_action(action)
            .set_key(key)
            .set_mods(mods)
            .set_consumed_mods(consumed)
            .set_unshifted_codepoint(unshifted)
            .set_utf8(text);
        self.key_encoder
            .set_options_from_terminal(&self.term)
            .encode_to_vec(&self.key_event, &mut self.response)?;
        self.scroll_active = false;
        Ok(())
    }

    pub fn handle_char(&mut self, c: char) {
        if c.is_control() {
            return;
        }
        let mut buf = [0u8; 4];
        self.response.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        self.scroll_active = false;
    }

    /// Forward a mouse event to the application (if tracking) or update
    /// selection / viewport scrolling. `pos` is pane-local physical px.
    pub fn handle_mouse(
        &mut self,
        rect: Rect,
        cell: CellDims,
        padding: f32,
        ev: MouseEv,
        mods: Mods,
    ) -> Result<()> {
        self.mouse_event.set_mods(mods).set_position(mouse::Position {
            x: ev.x,
            y: ev.y,
        });
        self.mouse_encoder
            .set_options_from_terminal(&self.term)
            .set_size(mouse::EncoderSize {
                screen_width: rect.w as u32,
                screen_height: rect.h as u32,
                cell_width: cell.w.round() as u32,
                cell_height: cell.h.round() as u32,
                padding_top: padding as u32,
                padding_bottom: padding as u32,
                padding_left: padding as u32,
                padding_right: padding as u32,
            })
            .set_any_button_pressed(ev.any_pressed)
            .set_track_last_cell(true);

        match ev.kind {
            MouseEvKind::Press(btn) => {
                if btn == mouse::Button::Left && self.selection_allowed(mods)? {
                    self.selection.on_click(&self.term, ev.x, ev.y, rect, cell, padding)?;
                    self.force_repaint = true;
                    return Ok(());
                }
                self.mouse_event
                    .set_action(mouse::Action::Press)
                    .set_button(Some(btn));
                self.mouse_encoder
                    .encode_to_vec(&self.mouse_event, &mut self.response)?;
            }
            MouseEvKind::Release(btn) => {
                if btn == mouse::Button::Left && self.selection.is_selecting(&self.term)? {
                    self.selection.on_release(&self.term, ev.x, ev.y, rect, cell, padding)?;
                    let opts = FormatOptions::new().with_trim(true).with_unwrap(true);
                    if let Ok(Some(bytes)) = self.term.format_selection_alloc(None, opts) {
                        let text = String::from_utf8_lossy(bytes.as_ref()).into_owned();
                        if !text.is_empty() {
                            clipboard::write_primary_text(&text);
                        }
                    }
                    self.force_repaint = true;
                    return Ok(());
                }
                self.mouse_event
                    .set_action(mouse::Action::Release)
                    .set_button(Some(btn));
                self.mouse_encoder
                    .encode_to_vec(&self.mouse_event, &mut self.response)?;
            }
            MouseEvKind::Motion => {
                let moved = (ev.x - self.last_mouse.0).abs() > 0.5 || (ev.y - self.last_mouse.1).abs() > 0.5;
                // Only drag while the left button is physically held. ghostty's
                // gesture keeps left_click_count > 0 after release (for
                // double-click timing), so gating on click_count alone makes
                // any hover after a click extend the selection.
                let in_autoscroll = ev.y < padding || ev.y > rect.h - padding;
                if (moved || in_autoscroll)
                    && ev.button_down == Some(mouse::Button::Left)
                    && self.selection.is_selecting(&self.term)?
                {
                    let scrolled = self.selection.on_drag(
                        &mut self.term,
                        ev.x,
                        ev.y,
                        rect,
                        cell,
                        padding,
                        mods,
                    )?;
                    if scrolled {
                        self.scroll_active = true;
                    }
                    self.last_mouse = (ev.x, ev.y);
                    self.force_repaint = true;
                    return Ok(());
                }
                if moved {
                    self.mouse_event
                        .set_action(mouse::Action::Motion)
                        .set_button(ev.button_down);
                    self.mouse_encoder
                        .encode_to_vec(&self.mouse_event, &mut self.response)?;
                }
                self.last_mouse = (ev.x, ev.y);
            }
            MouseEvKind::Wheel(dy) => {
                if self.term.is_mouse_tracking()? {
                    let btn = if dy > 0.0 { mouse::Button::Four } else { mouse::Button::Five };
                    self.mouse_event.set_button(Some(btn)).set_action(mouse::Action::Press);
                    self.mouse_encoder.encode_to_vec(&self.mouse_event, &mut self.response)?;
                    self.mouse_event.set_action(mouse::Action::Release);
                    self.mouse_encoder.encode_to_vec(&self.mouse_event, &mut self.response)?;
                } else {
                    let delta: isize = (dy * -2.5) as isize;
                    self.term.scroll_viewport(ScrollViewport::Delta(delta));
                    self.scroll_active = true;
                    self.force_repaint = true;
                }
            }
        }
        Ok(())
    }

    fn selection_allowed(&self, mods: Mods) -> Result<bool> {
        let tracking = self.term.is_mouse_tracking()?;
        Ok(!tracking || mods.contains(Mods::SHIFT))
    }

    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_viewport(ScrollViewport::Delta(lines as isize));
        self.scroll_active = true;
        self.force_repaint = true;
    }

    pub fn scroll_page(&mut self, pages: i32) {
        let delta = self.rows as i32 * pages;
        let n = if pages < 0 {
            delta.min(-1)
        } else if pages > 0 {
            delta.max(1)
        } else {
            0
        };
        self.scroll(n);
    }

    pub fn scroll_half_page(&mut self, pages: i32) {
        let half = (self.rows as i32 / 2).max(1);
        self.scroll(half * pages);
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_viewport(ScrollViewport::Bottom);
        self.scroll_active = false;
        self.force_repaint = true;
    }

    /// Whether the pane is showing the primary screen, the one the scrollback
    /// belongs to.
    ///
    /// Full-screen programs (`less`, `vim`, `htop`) switch to the alternate
    /// screen while they run; the alternate screen keeps no history, so this is
    /// also the answer to "does the pane have scrollback to scroll right now".
    /// A failed read reports `false`: callers that take a key away from the
    /// program use this, and a program that owns the key is safer than one that
    /// silently loses it.
    pub fn on_primary_screen(&self) -> bool {
        matches!(self.term.active_screen(), Ok(Screen::Primary))
    }

    pub fn clear_terminal(&mut self) -> Result<()> {
        self.term.reset();
        self.force_repaint = true;
        Ok(())
    }

    // ---- selection / clipboard ------------------------------------------

    /// Copy the active selection.
    pub fn copy_selection(&mut self) -> Result<bool> {
        let opts = FormatOptions::new().with_trim(true).with_unwrap(true);
        if let Some(bytes) = self.term.format_selection_alloc(None, opts)? {
            let text = String::from_utf8_lossy(bytes.as_ref()).into_owned();
            if !text.is_empty() {
                self.term.set_selection(None)?;
                self.force_repaint = true;
                return Ok(clipboard::write_text(&text));
            }
        }
        Ok(false)
    }

    pub fn paste_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let is_bracketed = self.term.mode(Mode::BRACKETED_PASTE).unwrap_or(false);
        let mut data = text.as_bytes().to_vec();
        let mut buf = vec![0u8; data.len() * 2 + 64];
        match libghostty_vt::paste::encode(&mut data, is_bracketed, &mut buf) {
            Ok(len) => {
                self.write_input(&buf[..len]);
            }
            Err(libghostty_vt::error::Error::OutOfSpace { required }) => {
                buf.resize(required, 0);
                if let Ok(len) = libghostty_vt::paste::encode(&mut data, is_bracketed, &mut buf) {
                    self.write_input(&buf[..len]);
                } else {
                    self.write_input(text.as_bytes());
                }
            }
            Err(_) => {
                self.write_input(text.as_bytes());
            }
        }
    }

    pub fn paste_clipboard(&mut self) {
        if let Some(text) = clipboard::read_text().or_else(clipboard::read_primary_text) {
            self.paste_text(&text);
        }
    }

    pub fn paste_primary(&mut self) {
        if let Some(text) = clipboard::read_primary_text().or_else(clipboard::read_text) {
            self.paste_text(&text);
        }
    }

    pub fn is_mouse_tracking(&self) -> bool {
        self.term.is_mouse_tracking().unwrap_or(false)
    }

    // ---- rendering -------------------------------------------------------

    /// Grid point for a pane-local pixel position (clamped).
    pub fn grid_point(&self, px: f32, py: f32, rect: Rect, cell: CellDims, padding: f32) -> Point {
        let x = ((px - rect.x - padding) / cell.w).clamp(0.0, self.cols as f32) as u16;
        let y = ((py - rect.y - padding) / cell.h).clamp(0.0, self.rows as f32) as u32;
        Point::Viewport(PointCoordinate { x, y })
    }

    /// Detect if the cell at (row_idx, col_idx) contains a clickable URL or file path.
    /// Returns (target_string, start_col, end_col) if found.
    ///
    /// An OSC 8 hyperlink on the cell wins: its target is the URI the program
    /// declared, which need not appear in the visible text at all (`ls
    /// --hyperlink`, links whose label is a word) and is authoritative across
    /// wide glyphs and grapheme clusters. Bare URLs and paths in the row text
    /// are the fallback, so they stay clickable.
    pub fn link_at_cell(&mut self, row_idx: u32, col_idx: u16) -> Option<(String, u16, u16)> {
        if let Some(hit) = self.osc8_link_at(row_idx, col_idx) {
            return Some(hit);
        }
        let pane_dir = self.pwd();
        let snapshot = self.render_state.update(&self.term).ok()?;
        let mut row_it = self.row_it.update(&snapshot).ok()?;
        let mut cur_row = 0u32;
        while let Some(row) = row_it.next() {
            if cur_row == row_idx {
                let mut cell_it = self.cell_it.update(row).ok()?;
                let mut row_text = String::with_capacity(128);
                let mut char_to_col: Vec<u16> = Vec::with_capacity(128);
                let mut col = 0u16;
                let mut buf = String::with_capacity(8);

                while let Some(c) = cell_it.next() {
                    let graphemes = c.graphemes_len().unwrap_or(0);
                    if graphemes == 0 {
                        // A wide glyph's tail cell carries no text of its own;
                        // its head cell already contributed the character.
                        col += 1;
                        continue;
                    }
                    buf.clear();
                    if c.graphemes_utf8(&mut buf).is_ok() {
                        buf.retain(|ch| !matches!(ch, '\u{FE00}'..='\u{FE0F}' | '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}'));
                        let s = if buf.is_empty() { " " } else { &buf };
                        for ch in s.chars() {
                            row_text.push(ch);
                            char_to_col.push(col);
                        }
                    } else {
                        row_text.push(' ');
                        char_to_col.push(col);
                    }
                    col += 1;
                }

                // Scan row_text for URLs or file paths
                let mut start = 0;
                while start < row_text.len() {
                    let remaining = &row_text[start..];
                    if let Some(pos) = remaining.find(|c: char| !c.is_whitespace()) {
                        let token_start = start + pos;
                        let token_str = &row_text[token_start..];
                        let token_len = token_str.find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '`' || c == '<' || c == '>' || c == '(' || c == ')' || c == '[' || c == ']').unwrap_or(token_str.len());
                        let raw_token = &token_str[..token_len];
                        let clean = raw_token.trim_end_matches(|c: char| c == ',' || c == ';' || c == '.');

                        let is_url = clean.starts_with("http://") || clean.starts_with("https://");
                        let is_path = clean.contains('/') || names_a_file(clean, &pane_dir);

                        if (is_url || is_path) && clean.len() >= 3 {
                            let char_start = row_text[..token_start].chars().count();
                            let char_end = row_text[..token_start + clean.len()].chars().count();
                            let start_col = char_to_col.get(char_start).copied().unwrap_or(0);
                            let end_col = char_to_col.get(char_end.saturating_sub(1)).map(|&c| c + 1).unwrap_or(col);
                            if col_idx >= start_col && col_idx < end_col {
                                return Some((clean.to_string(), start_col, end_col));
                            }
                        }
                        start = token_start + token_len.max(1);
                    } else {
                        break;
                    }
                }
                break;
            }
            cur_row += 1;
        }
        None
    }

    /// The OSC 8 hyperlink covering a viewport cell, with the column range of
    /// the run of cells that shares it.
    fn osc8_link_at(&self, row: u32, col: u16) -> Option<(String, u16, u16)> {
        let uri = self.hyperlink_at(row, col)?;
        let mut start = col;
        while start > 0 && self.hyperlink_at(row, start - 1).as_deref() == Some(uri.as_str()) {
            start -= 1;
        }
        let mut end = col + 1;
        while end < self.cols && self.hyperlink_at(row, end).as_deref() == Some(uri.as_str()) {
            end += 1;
        }
        Some((uri, start, end))
    }

    /// The OSC 8 target a program declared for one viewport cell, if any.
    fn hyperlink_at(&self, row: u32, col: u16) -> Option<String> {
        let point = Point::Viewport(PointCoordinate { x: col, y: row });
        let grid_ref = self.term.grid_ref(point).ok()?;
        let mut buf = vec![0u8; 256];
        loop {
            match grid_ref.hyperlink_uri(&mut buf) {
                Ok(0) => return None,
                Ok(len) => return String::from_utf8(buf[..len].to_vec()).ok(),
                // The URI is longer than the buffer we guessed with; the
                // library reports the size it needs.
                Err(VtError::OutOfSpace { required }) if required > buf.len() => {
                    if required > 64 * 1024 {
                        return None;
                    }
                    buf.resize(required, 0);
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for TermPane {
    fn drop(&mut self) {
        *self.shared.effect_fd.lock().unwrap() = None;
    }
}

fn write_raw(fd: i32, data: &[u8]) {
    use std::os::fd::BorrowedFd;
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let mut remaining = data;
    while !remaining.is_empty() {
        match nix::unistd::write(fd, remaining) {
            Ok(len) => remaining = &remaining[len..],
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => break,
        }
    }
}

// ---- mouse events --------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub enum MouseEvKind {
    Press(mouse::Button),
    Release(mouse::Button),
    Motion,
    Wheel(f32),
}

#[derive(Clone, Copy, Debug)]
pub struct MouseEv {
    pub kind: MouseEvKind,
    pub x: f32,
    pub y: f32,
    pub any_pressed: bool,
    pub button_down: Option<mouse::Button>,
}

// ---- selection -----------------------------------------------------------

struct SelectionState<'alloc> {
    gesture: Gesture<'alloc>,
    press_event: PressEvent<'alloc>,
    release_event: ReleaseEvent<'alloc>,
    drag_event: DragEvent<'alloc>,
    start_time: Instant,
    last_autoscroll: Option<Instant>,
}

impl SelectionState<'_> {
    fn new() -> Result<Self> {
        let mut press_event = PressEvent::new()?;
        press_event.set_repeat_interval(Duration::from_millis(500))?;
        Ok(Self {
            gesture: Gesture::new()?,
            press_event,
            release_event: ReleaseEvent::new()?,
            drag_event: DragEvent::new()?,
            start_time: Instant::now(),
            last_autoscroll: None,
        })
    }

    fn is_selecting(&self, terminal: &Terminal<'_, '_>) -> Result<bool> {
        Ok(self.gesture.click_count(terminal)? > 0)
    }

    /// Convert pane-local pointer pos (already relative to the pane rect,
    /// i.e. surface-space) to a viewport cell. Padding is the grid inset.
    fn point(&self, x: f32, y: f32, rect: Rect, cell: CellDims, padding: f32, cols: u16, rows: u16) -> Point {
        let _ = rect;
        let max_col = cols.saturating_sub(1);
        let max_row = rows.saturating_sub(1);
        let px = ((x - padding) / cell.w).clamp(0.0, max_col as f32) as u16;
        let py = ((y - padding) / cell.h).clamp(0.0, max_row as f32) as u32;
        Point::Viewport(PointCoordinate { x: px, y: py })
    }

    fn on_click(
        &mut self,
        terminal: &Terminal<'_, '_>,
        x: f32,
        y: f32,
        rect: Rect,
        cell: CellDims,
        padding: f32,
    ) -> Result<()> {
        self.last_autoscroll = None;
        let point = self.point(x, y, rect, cell, padding, terminal.cols()?, terminal.rows()?);
        let grid_ref = terminal.grid_ref(point)?;
        let selection = self
            .press_event
            .set_repeat_distance(cell.w.into())?
            .set_time(self.start_time.elapsed())?
            .set_position(x.into(), y.into())?
            .apply(&mut self.gesture, terminal, grid_ref)?;
        terminal.set_selection(selection.as_ref())?;
        Ok(())
    }

    fn on_release(
        &mut self,
        terminal: &Terminal<'_, '_>,
        x: f32,
        y: f32,
        rect: Rect,
        cell: CellDims,
        padding: f32,
    ) -> Result<()> {
        self.last_autoscroll = None;
        let point = self.point(x, y, rect, cell, padding, terminal.cols()?, terminal.rows()?);
        let grid_ref = terminal.grid_ref(point).ok();
        self.release_event.apply(&mut self.gesture, terminal, grid_ref)?;
        Ok(())
    }

    fn on_drag(
        &mut self,
        terminal: &mut Terminal<'_, '_>,
        x: f32,
        y: f32,
        rect: Rect,
        cell: CellDims,
        padding: f32,
        mods: Mods,
    ) -> Result<bool> {
        let mut scrolled = false;
        let top_boundary = padding;
        let bottom_boundary = rect.h - padding;

        if y < top_boundary {
            if self.last_autoscroll.map_or(true, |t| t.elapsed() >= Duration::from_millis(35)) {
                let dist = (top_boundary - y).max(0.0);
                let lines = ((dist / cell.h as f32).ceil() as isize).clamp(1, 5);
                terminal.scroll_viewport(ScrollViewport::Delta(-lines));
                self.last_autoscroll = Some(Instant::now());
                scrolled = true;
            }
        } else if y > bottom_boundary {
            if self.last_autoscroll.map_or(true, |t| t.elapsed() >= Duration::from_millis(35)) {
                let dist = (y - bottom_boundary).max(0.0);
                let lines = ((dist / cell.h as f32).ceil() as isize).clamp(1, 5);
                terminal.scroll_viewport(ScrollViewport::Delta(lines));
                self.last_autoscroll = Some(Instant::now());
                scrolled = true;
            }
        } else {
            self.last_autoscroll = None;
        }

        let point = self.point(x, y, rect, cell, padding, terminal.cols()?, terminal.rows()?);
        let grid_ref = terminal.grid_ref(point)?;
        let geometry = Geometry {
            columns: terminal.cols()?.into(),
            cell_width: cell.w.round() as u32,
            padding_left: padding as u32,
            screen_height: rect.h as u32,
        };
        let rectangle = mods.contains(Mods::ALT)
            && (mods.contains(Mods::CTRL) || mods.contains(Mods::SUPER));
        let selection = self
            .drag_event
            .set_rectangle(rectangle)?
            .set_position(x.into(), y.into())?
            .apply(&mut self.gesture, terminal, grid_ref, geometry)?;
        terminal.set_selection(selection.as_ref())?;
        Ok(scrolled)
    }
}

thread_local! {
    /// This thread's one PNG-decoder install attempt: `None` until tried, then
    /// the outcome every later call on the thread repeats.
    static PNG_DECODER_STATE: std::cell::RefCell<Option<std::result::Result<(), String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Install the PNG decoder on this thread, at most once per thread.
///
/// Fails if this thread's first attempt failed, so a pane is never built
/// believing PNG payloads will be accepted when they will be rejected.
fn install_png_decoder_once() -> Result<()> {
    PNG_DECODER_STATE.with(|state| {
        let mut state = state.borrow_mut();
        if let Some(outcome) = state.as_ref() {
            return outcome.clone().map_err(Into::into);
        }
        let result = install_png_decoder();
        *state = Some(result.as_ref().map(|_| ()).map_err(ToString::to_string));
        result
    })
}

/// Install the kitty graphics PNG decoder for the calling thread.
///
/// Thread-local and one-way; it must run on the thread that owns the terminals.
pub fn install_png_decoder() -> Result<()> {
    graphics::set_png_decoder(Some(Box::new(PngDecoder)))?;
    Ok(())
}

struct PngDecoder;

impl graphics::DecodePng for PngDecoder {
    fn decode_png<'alloc>(
        &mut self,
        alloc: &'alloc libghostty_vt::alloc::Allocator<'_>,
        data: &[u8],
    ) -> Option<graphics::DecodedImage<'alloc>> {
        use png::{ColorType, Decoder, Transformations};
        use std::io::Cursor;

        let mut decoder = Decoder::new(Cursor::new(data));
        decoder.set_transformations(Transformations::ALPHA | Transformations::STRIP_16);

        let mut frame = decoder.read_info().ok()?;
        // 0.18 answers None when the frame's output size cannot be computed
        // (checked arithmetic), which is an image we cannot decode either.
        let mut buf = vec![0u8; frame.output_buffer_size()?];
        let info = frame.next_frame(&mut buf).ok()?;
        let src = &buf[..info.buffer_size()];

        let px = (info.width as usize).checked_mul(info.height as usize)?;
        let out_len = px.checked_mul(4)?;
        let mut rgba = Vec::with_capacity(out_len);
        match info.color_type {
            ColorType::Rgba => rgba.extend_from_slice(src),
            ColorType::Rgb => {
                for c in src.as_chunks::<3>().0 {
                    rgba.extend_from_slice(&[c[0], c[1], c[2], 255]);
                }
            }
            ColorType::GrayscaleAlpha => {
                for c in src.as_chunks::<2>().0 {
                    rgba.extend_from_slice(&[c[0], c[0], c[0], c[1]]);
                }
            }
            ColorType::Grayscale => {
                for &g in src {
                    rgba.extend_from_slice(&[g, g, g, 255]);
                }
            }
            _ => return None,
        }
        if rgba.len() != out_len {
            return None;
        }

        let mut bytes = Bytes::new_with_alloc(alloc, rgba.len()).ok()?;
        bytes.copy_from_slice(&rgba);

        Some(graphics::DecodedImage {
            width: info.width,
            height: info.height,
            data: bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1×1 opaque red PNG, encoded at test time so the payload is a real
    /// PNG the `png` crate accepts rather than a magic constant.
    fn one_pixel_png_b64() -> String {
        let mut png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png, 1, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            writer.write_image_data(&[255, 0, 0, 255]).expect("png data");
        }
        base64(&png)
    }

    /// Standard base64 (RFC 4648): the kitty APC payload is base64 of the file.
    fn base64(data: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
            let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
            for i in 0..4 {
                if i < chunk.len() + 1 {
                    out.push(T[(n >> (18 - 6 * i) & 0x3f) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    /// The APC a kitty client sends for `kitten icat x.png`: transmit and
    /// display (`a=T`) a PNG (`f=100`) with a known image id.
    fn kitty_png_apc(image_id: u32) -> Vec<u8> {
        let mut apc = format!("\x1b_Gi={image_id},a=T,f=100;{}", one_pixel_png_b64()).into_bytes();
        apc.extend_from_slice(b"\x1b\\");
        apc
    }

    /// Green control, not fix evidence: storage is enabled but this test thread
    /// has no PNG decoder, so the payload is rejected and no image is stored.
    /// It documents *where* an unwired decoder kills `kitten icat`; the
    /// "accepted once wired" half is `a_fresh_process_accepts_a_kitty_png`.
    #[test]
    fn png_payload_is_rejected_without_a_decoder() {
        let mut term =
            Terminal::new(TerminalOptions { cols: 80, rows: 24, max_scrollback: 100 }).unwrap();
        // Print the pin's own default before overriding it: a non-zero value
        // means storage was already enabled and only the decoder was missing.
        println!(
            "kitty_image_storage_limit() before setter = {}",
            term.kitty_image_storage_limit().unwrap()
        );
        term.set_kitty_image_storage_limit(64 * 1024 * 1024).unwrap();
        assert!(
            term.kitty_image_storage_limit().unwrap() > 0,
            "storage must be enabled, or this control proves nothing"
        );

        term.vt_write(&kitty_png_apc(1));
        assert!(
            term.kitty_graphics().unwrap().image(1).is_none(),
            "a PNG was accepted on a thread with no decoder installed"
        );
    }

    /// The wiring test: a *fresh process* builds a pane through `TermPane::new`
    /// and must end up with the PNG stored. The decoder is process-global and
    /// one-way, so only a re-exec can tell "installed at pane construction"
    /// from "some earlier test in this process installed it".
    #[test]
    fn a_fresh_process_accepts_a_kitty_png() {
        const CHILD_ENV: &str = "GHOSTWAVE_KITTY_CHILD";

        if std::env::var_os(CHILD_ENV).is_some() {
            let cell = CellDims { w: 10.0, h: 26.0, baseline: 20.0 };
            // spawn=false: no shell is needed to exercise the ingest path.
            let mut pane = TermPane::new(80, 24, cell, None, &[], None, 0, 0, false, None)
                .expect("child: TermPane::new");
            pane.term.vt_write(&kitty_png_apc(1));
            let present = pane
                .term
                .kitty_graphics()
                .expect("child: kitty_graphics")
                .image(1)
                .is_some();
            println!("CHILD-IMAGE-PRESENT={present}");
            std::process::exit(if present { 0 } else { 1 });
        }

        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new(exe)
            .args([
                "--exact",
                "term::tests::a_fresh_process_accepts_a_kitty_png",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .expect("spawn child test process");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);

        assert!(out.status.success(), "a fresh process rejected a kitty PNG\nstdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("CHILD-IMAGE-PRESENT=true"),
            "child did not run or did not report a stored image\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    /// A `2×2` opaque PNG: red, green, blue, yellow, row-major.
    fn two_pixel_png_b64() -> String {
        let mut png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            writer
                .write_image_data(&[
                    255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
                ])
                .expect("png data");
        }
        base64(&png)
    }

    /// RED-first: `placement_boxes` did not exist when this test was written.
    ///
    /// A stored `2×2` PNG must become exactly one pane-local box carrying the
    /// image's own pixel size, and a second `a=p` placement for the same image
    /// must add a second box. Runs in a child process because
    /// `install_png_decoder` is a one-way thread-local: installing it on the
    /// test thread would poison `png_payload_is_rejected_without_a_decoder`.
    #[test]
    fn a_stored_placement_becomes_one_box() {
        const CHILD_ENV: &str = "GHOSTWAVE_KITTY_PLACEMENT_CHILD";

        let cell = CellDims {
            w: 10.0,
            h: 26.0,
            baseline: 20.0,
        };

        if std::env::var_os(CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("current_exe");
            let out = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "term::tests::a_stored_placement_becomes_one_box",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .output()
                .expect("spawn child test process");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "the child found no placement box\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            return;
        }

        let mut term =
            Terminal::new(TerminalOptions { cols: 80, rows: 24, max_scrollback: 100 }).unwrap();
        term.set_kitty_image_storage_limit(64 * 1024 * 1024).unwrap();
        // A terminal has no pixel size until a resize, and a zero cell width
        // makes every placement zero rows tall — i.e. invisible — so the pane's
        // own resize has to be here for the count to mean anything.
        term.resize(80, 24, cell.w as u32, cell.h as u32).unwrap();
        install_png_decoder().unwrap();

        let mut apc = format!("\x1b_Gi=7,a=T,f=100;{}\x1b\\", two_pixel_png_b64()).into_bytes();
        term.vt_write(&apc);
        let boxes = placement_boxes(&term, cell);
        println!("boxes after a=T: {boxes:?}");
        assert_eq!(boxes.len(), 1, "one stored placement must become one box");
        let b = &boxes[0];
        assert_eq!(b.image_id, 7, "the box carries the placement's image id");
        assert_eq!(
            (b.x, b.y),
            (0.0, 0.0),
            "no c/r on the write, so the placement sits at the cursor origin"
        );
        assert_eq!(
            (b.w, b.h),
            (2.0, 2.0),
            "native pixel size, in the same CSS px the pty was told about"
        );

        apc = b"\x1b_Gi=7,a=p,p=1;\x1b\\".to_vec();
        term.vt_write(&apc);
        let boxes = placement_boxes(&term, cell);
        println!("boxes after a=p: {boxes:?}");
        assert_eq!(
            boxes.len(),
            2,
            "a second placement of the same image adds a second box"
        );
        assert!(boxes.iter().all(|b| b.image_id == 7));

        // The renderer draws from this: the stored pixels must come back as
        // RGBA8 in the order the PNG was encoded, with a live generation stamp
        // so the texture cache can tell a retransmit from a redraw.
        let rgba = placement_rgba(&term, &boxes[0]).expect("the stored image is readable");
        assert_eq!((rgba.width, rgba.height), (2, 2));
        assert_eq!(
            rgba.pixels,
            vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255
            ],
            "row-major RGBA, red green blue yellow"
        );
        assert!(rgba.generation > 0, "a stored image has a content stamp");

        // A placement that shows only the right column gets a cropped texture.
        let cropped = PlacementBox {
            source: (1, 0, 1, 2),
            ..boxes[0]
        };
        let rgba = placement_rgba(&term, &cropped).expect("the crop is inside the image");
        assert_eq!((rgba.width, rgba.height), (1, 2));
        assert_eq!(
            rgba.pixels,
            vec![0, 255, 0, 255, 255, 255, 0, 255],
            "the crop takes the source rectangle, one pixel column"
        );
    }

    /// RED-first (C7): a source rectangle whose end coordinate wraps `u32` must
    /// be refused, not accepted and then indexed out of bounds.
    #[test]
    fn crop_rgba_rejects_u32_overflow() {
        let full = vec![0u8; 16];
        assert_eq!(
            crop_rgba(&full, 2, 2, (u32::MAX, 0, 1, 1)),
            None,
            "sx + sw overflows u32; the crop must be refused, not panic"
        );
        assert_eq!(
            crop_rgba(&full, 2, 2, (0, u32::MAX, 1, 1)),
            None,
            "sy + sh overflows u32; the crop must be refused, not panic"
        );
        assert_eq!(
            crop_rgba(&full[..15], 2, 2, (0, 0, 2, 2)),
            None,
            "a buffer shorter than w * h * 4 cannot be cropped"
        );
    }

    /// A `2×2` 8-bit grayscale PNG, rows `[0, 85]` and `[170, 255]`.
    fn grayscale_two_pixel_png_b64() -> String {
        let mut png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png, 2, 2);
            enc.set_color(png::ColorType::Grayscale);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            writer
                .write_image_data(&[0, 85, 170, 255])
                .expect("png data");
        }
        base64(&png)
    }

    /// RED-first (H9): a grayscale PNG decodes to one byte per pixel, but
    /// libghostty stores RGBA8 only, so the decoder must widen it. A child
    /// process keeps the thread-local decoder install out of this process.
    #[test]
    fn png_decoder_widens_grayscale_png_to_rgba8() {
        const CHILD_ENV: &str = "GHOSTWAVE_KITTY_GRAY_CHILD";
        let cell = CellDims {
            w: 10.0,
            h: 26.0,
            baseline: 20.0,
        };

        if std::env::var_os(CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("current_exe");
            let out = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "term::tests::png_decoder_widens_grayscale_png_to_rgba8",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .output()
                .expect("spawn child test process");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "a fresh process could not read a grayscale PNG as RGBA8\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            return;
        }

        let mut pane = TermPane::new(80, 24, cell, None, &[], None, 0, 0, false, None)
            .expect("child: TermPane::new");
        let apc = format!(
            "\x1b_Gi=3,a=T,f=100;{}\x1b\\",
            grayscale_two_pixel_png_b64()
        );
        pane.term.vt_write(apc.as_bytes());

        let image = pane
            .term
            .kitty_graphics()
            .expect("child: kitty_graphics")
            .image(3)
            .expect("child: the grayscale PNG was not stored");
        assert_eq!(
            (
                image.width().expect("width"),
                image.height().expect("height")
            ),
            (2, 2),
            "the stored image keeps the PNG's pixel size"
        );

        let boxes = placement_boxes(&pane.term, cell);
        assert_eq!(boxes.len(), 1, "one stored placement must become one box");
        let rgba = placement_rgba(&pane.term, &boxes[0]).expect("the stored image is readable");
        assert_eq!((rgba.width, rgba.height), (2, 2));
        assert_eq!(
            rgba.pixels,
            vec![
                0, 0, 0, 255, 85, 85, 85, 255, 170, 170, 170, 255, 255, 255, 255, 255
            ],
            "each gray sample widened to [g, g, g, 255]"
        );
        println!("CHILD-GRAY-RGBA={:?}", rgba.pixels);
    }

    /// Does the terminal core generate responses for the standard startup
    /// probes? Checks each probe type individually so a single response
    /// can't mask a missing handler.
    #[test]
    fn terminal_responds_to_probes() {
        let mut term =
            Terminal::new(TerminalOptions { cols: 80, rows: 24, max_scrollback: 100 }).unwrap();
        let resp: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let r = resp.clone();
        term.on_pty_write(move |_t, data| {
            r.lock().unwrap().extend_from_slice(data);
        })
        .unwrap();
        term.on_xtversion(|_t| Some("ghostwave")).unwrap();
        term.on_device_attributes(|_t| {
            Some(DeviceAttributes {
                primary: PrimaryDeviceAttributes::new(
                    ConformanceLevel::VT220,
                    &[
                        DeviceAttributeFeature::COLUMNS_132,
                        DeviceAttributeFeature::SELECTIVE_ERASE,
                        DeviceAttributeFeature::ANSI_COLOR,
                    ],
                ),
                secondary: SecondaryDeviceAttributes {
                    device_type: DeviceType::VT220,
                    firmware_version: 1,
                    rom_cartridge: 0,
                },
                tertiary: Default::default(),
            })
        })
        .unwrap();

        // Prime bg color: OSC 11 queries only get answered once a color has been set.
        let _ = term.vt_write(b"\x1b]11;rgb:1b/1e/28\x1b\\");

        // Fire each probe separately and assert its response shape, so we
        // verify the *right* handler fired, not just \"something happened\".
        // Kitty keyboard protocol query -> CSI ? <flags> u
        resp.lock().unwrap().clear();
        let _ = term.vt_write(b"\x1b[?u");
        assert!(!resp.lock().unwrap().is_empty(), "kitty query should get a response");

        // XTVERSION (CSI > q) -> DCS > |ghostwave ST
        resp.lock().unwrap().clear();
        let _ = term.vt_write(b"\x1b[>q");
        let got = String::from_utf8_lossy(&resp.lock().unwrap().clone()).into_owned();
        assert!(got.contains("ghostwave"), "XTVERSION should contain ghostwave, got {got:?}");

        // Device Attributes query (CSI c) -> CSI ? 62 ; ... c
        resp.lock().unwrap().clear();
        let _ = term.vt_write(b"\x1b[c");
        let got = String::from_utf8_lossy(&resp.lock().unwrap().clone()).into_owned();
        assert!(got.contains("\x1b["), "DA query should produce CSI response, got {got:?}");

        // OSC 11 query (after bg set) -> OSC 11;rgb:... ST
        resp.lock().unwrap().clear();
        let _ = term.vt_write(b"\x1b]11;?\x1b\\");
        assert!(!resp.lock().unwrap().is_empty(), "OSC 11 query should get a response after bg set");

        // Bulk: all four at once still produces all responses
        resp.lock().unwrap().clear();
        let _ = term.vt_write(
            b"\x1b]11;rgb:1b/1e/28\x1b\\\x1b[?u\x1b[>q\x1b[c\x1b]11;?\x1b\\",
        );
        assert!(!resp.lock().unwrap().is_empty(), "bulk probes should produce responses");
    }

    /// The prime drain must process the child's EARLY output synchronously
    /// during construction — this is what answers fish 4's startup terminal
    /// probes inside its read timeout. Probe with an OSC 0 title (a side
    /// effect we can read back via on_title_changed): the child prints it
    /// immediately, and if priming works the pane's title reflects it by
    /// the time the constructor returns.
    #[test]
    fn prime_drains_early_child_output() {
        let cell = CellDims { w: 10.0, h: 26.0, baseline: 20.0 };
        let pane = TermPane::new(
            80,
            24,
            cell,
            Some("/bin/sh"),
            &["-c", "printf '\\033]0;PRIME-TEST\\033\\\\'; sleep 2"],
            None,
            1000,
            1024 * 1024,
            true,
            None,
        )
        .expect("pane with early-output child");
        let title = pane.title();
        drop(pane);
        assert!(
            title.contains("PRIME-TEST"),
            "prime drain missed early child output (title={title:?})"
        );
    }

    /// A child that is slow to write its FIRST byte must still be drained.
    /// Under load a shell's fork/exec runs far longer than the 60ms idle
    /// break, and a drain that starts counting idle time before any output
    /// has arrived gives up there and loses exactly the startup burst the
    /// prime exists to catch (that is what made
    /// `prime_drains_early_child_output` fail on a loaded box). Deterministic
    /// by construction: the child sleeps 200ms before printing, an order of
    /// magnitude past the idle window whatever the box is doing.
    #[test]
    fn prime_drain_waits_out_a_slow_first_write() {
        let cell = CellDims { w: 10.0, h: 26.0, baseline: 20.0 };
        let pane = TermPane::new(
            80,
            24,
            cell,
            Some("/bin/sh"),
            &["-c", "sleep 0.2; printf '\\033]0;SLOW-PRIME\\033\\\\'"],
            None,
            1000,
            1024 * 1024,
            true,
            None,
        )
        .expect("pane with a slow-starting child");
        let title = pane.title();
        drop(pane);
        assert!(
            title.contains("SLOW-PRIME"),
            "prime drain gave up before the child's first write (title={title:?})"
        );
    }

    /// A font query arriving on the pane's inbound path is answered with the
    /// family the app is configured to use, in the terminator the query used.
    /// Feeds the same `scan_queries` entry point both live hook points
    /// (`TermPane::poll_pty`, `Pane::ingest`) call.
    #[test]
    fn pane_answers_the_font_query() {
        let cell = CellDims { w: 10.0, h: 26.0, baseline: 20.0 };
        let mut pane = TermPane::new(
            80,
            24,
            cell,
            None,
            &[],
            None,
            1000,
            1024 * 1024,
            false,
            None,
        )
        .expect("pane without a child");

        let family = crate::ui_fonts::active_family().to_string();
        pane.response.clear();
        pane.scan_queries(b"\x1b]50;?\x1b\\");

        let mut expected = b"\x1b]50;".to_vec();
        expected.extend_from_slice(family.as_bytes());
        expected.extend_from_slice(b"\x1b\\");
        assert_eq!(
            pane.response, expected,
            "font query should be answered with the configured family"
        );
        assert_eq!(pane.font_family, family, "pane captured the active family");
    }

    /// TideMail's graphics probe, byte for byte (`internal/termimage/probe.go`):
    /// a kitty `a=q` carrying one 24-bit RGB pixel, then DA1. Pins the engine's
    /// own answers in the handler set `TermPane::new` installs.
    #[test]
    fn engine_answers_the_tidemail_graphics_probe() {
        let mut term =
            Terminal::new(TerminalOptions { cols: 80, rows: 24, max_scrollback: 100 }).unwrap();
        term.set_kitty_image_storage_limit(64 * 1024 * 1024)
            .unwrap();
        let resp: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let r = resp.clone();
        term.on_pty_write(move |_t, data| {
            r.lock().unwrap().extend_from_slice(data);
        })
        .unwrap();
        term.on_device_attributes(|_t| {
            Some(DeviceAttributes {
                primary: PrimaryDeviceAttributes::new(
                    ConformanceLevel::VT220,
                    &[
                        DeviceAttributeFeature::COLUMNS_132,
                        DeviceAttributeFeature::SELECTIVE_ERASE,
                        DeviceAttributeFeature::ANSI_COLOR,
                    ],
                ),
                secondary: SecondaryDeviceAttributes {
                    device_type: DeviceType::VT220,
                    firmware_version: 1,
                    rom_cartridge: 0,
                },
                tertiary: Default::default(),
            })
        })
        .unwrap();

        term.vt_write(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c");
        assert_eq!(
            String::from_utf8_lossy(&resp.lock().unwrap().clone()),
            "\x1b_Gi=31;OK\x1b\\\x1b[?62;1;6;22c",
            "the probe must be answered, graphics reply first"
        );

        resp.lock().unwrap().clear();
        term.vt_write(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
        term.vt_write(b"\x1b[c");
        assert_eq!(
            String::from_utf8_lossy(&resp.lock().unwrap().clone()),
            "\x1b_Gi=31;OK\x1b\\\x1b[?62;1;6;22c",
            "a probe split across writes is answered once per half"
        );

        resp.lock().unwrap().clear();
        term.vt_write(b"\x1b[c");
        assert_eq!(
            String::from_utf8_lossy(&resp.lock().unwrap().clone()),
            "\x1b[?62;1;6;22c",
            "DA1 alone is VT220 with 132 columns, selective erase and ANSI colour"
        );

        resp.lock().unwrap().clear();
        term.vt_write(b"\x1b_Gi=31,a=t,f=24,s=1,v=1;AAAA\x1b\\");
        assert_eq!(
            String::from_utf8_lossy(&resp.lock().unwrap().clone()),
            "\x1b_Gi=31;OK\x1b\\",
            "a successful transmit is answered too"
        );

        resp.lock().unwrap().clear();
        term.vt_write(b"\x1b_Gi=31,a=t,f=24,s=1,v=1,q=1;AAAA\x1b\\");
        assert!(
            resp.lock().unwrap().is_empty(),
            "q=1 suppresses the success reply"
        );
    }

    #[test]
    fn page_keys_encode_to_the_bytes_a_program_reads() {
        let cell = CellDims { w: 10.0, h: 26.0, baseline: 20.0 };
        let mut pane = TermPane::new(
            80,
            24,
            cell,
            None,
            &[],
            None,
            1000,
            1024 * 1024,
            false,
            None,
        )
        .unwrap();

        pane.handle_key(
            Key::PageUp,
            Mods::empty(),
            Mods::empty(),
            '\0',
            None,
            key::Action::Press,
        )
        .unwrap();
        assert_eq!(pane.response, b"\x1b[5~", "PageUp reaches the program as CSI 5 ~");

        pane.response.clear();
        pane.handle_key(
            Key::PageDown,
            Mods::empty(),
            Mods::empty(),
            '\0',
            None,
            key::Action::Press,
        )
        .unwrap();
        assert_eq!(pane.response, b"\x1b[6~", "PageDown reaches the program as CSI 6 ~");
    }

    #[test]
    fn on_primary_screen_follows_the_alternate_screen_flag() {
        let cell = CellDims { w: 10.0, h: 26.0, baseline: 20.0 };
        let mut pane = TermPane::new(
            80,
            24,
            cell,
            None,
            &[],
            None,
            1000,
            1024 * 1024,
            false,
            None,
        )
        .unwrap();

        assert!(pane.on_primary_screen(), "a fresh terminal is on its primary screen");
        pane.term.vt_write(b"\x1b[?1049h");
        assert!(!pane.on_primary_screen(), "1049h switches a program to the alternate screen");
        pane.term.vt_write(b"\x1b[?1049l");
        assert!(pane.on_primary_screen(), "1049l returns it to the primary screen");
    }

    #[test]
    fn parse_cursor_style_variants() {
        use libghostty_vt::render::CursorVisualStyle;
        assert_eq!(TermPane::parse_cursor_style("block"), Some(CursorVisualStyle::Block));
        assert_eq!(TermPane::parse_cursor_style("BAR"), Some(CursorVisualStyle::Bar));
        assert_eq!(TermPane::parse_cursor_style("beam"), Some(CursorVisualStyle::Bar));
        assert_eq!(TermPane::parse_cursor_style("underline"), Some(CursorVisualStyle::Underline));
        assert_eq!(TermPane::parse_cursor_style("hollow"), Some(CursorVisualStyle::BlockHollow));
        assert_eq!(TermPane::parse_cursor_style("block_hollow"), Some(CursorVisualStyle::BlockHollow));
        assert_eq!(TermPane::parse_cursor_style("unknown"), None);
    }

    #[test]
    fn link_at_cell_detects_urls_and_files() {
        let cell = CellDims { w: 10.0, h: 26.0, baseline: 20.0 };
        let mut pane = TermPane::new(
            80,
            24,
            cell,
            None,
            &[],
            None,
            1000,
            1024 * 1024,
            false,
            None,
        )
        .unwrap();

        pane.term.vt_write(b"Check out https://github.com/ghostty-org and src/main.rs:12:4 for details\r\n");
        // Test URL detection
        let url_hit = pane.link_at_cell(0, 15);
        assert!(url_hit.is_some());
        let (url, start, end) = url_hit.unwrap();
        assert_eq!(url, "https://github.com/ghostty-org");
        assert_eq!(start, 10);
        assert_eq!(end, 40);

        // Test File path detection
        let file_hit = pane.link_at_cell(0, 48);
        assert!(file_hit.is_some());
        let (file, _, _) = file_hit.unwrap();
        assert_eq!(file, "src/main.rs:12:4");
    }

    #[test]
    fn selection_drag_autoscrolls_viewport() {
        let cell = CellDims { w: 10.0, h: 20.0, baseline: 15.0 };
        let mut pane = TermPane::new(
            40,
            10,
            cell,
            None,
            &[],
            None,
            100,
            1024 * 1024,
            false,
            None,
        )
        .unwrap();

        for i in 0..30 {
            pane.term.vt_write(format!("line {}\r\n", i).as_bytes());
        }

        let rect = Rect { x: 0.0, y: 0.0, w: 400.0, h: 200.0 };
        let padding = 5.0;

        pane.handle_mouse(
            rect,
            cell,
            padding,
            MouseEv {
                kind: MouseEvKind::Press(libghostty_vt::mouse::Button::Left),
                x: 50.0,
                y: 100.0,
                any_pressed: true,
                button_down: Some(libghostty_vt::mouse::Button::Left),
            },
            Mods::empty(),
        )
        .unwrap();

        pane.handle_mouse(
            rect,
            cell,
            padding,
            MouseEv {
                kind: MouseEvKind::Motion,
                x: 50.0,
                y: -30.0,
                any_pressed: true,
                button_down: Some(libghostty_vt::mouse::Button::Left),
            },
            Mods::empty(),
        )
        .unwrap();

        assert!(pane.scroll_active, "drag above pane top should activate scroll/autoscroll");
    }

    #[test]
    fn scroll_page_and_half_page_scroll_correct_direction() {
        let cell = CellDims { w: 10.0, h: 26.0, baseline: 20.0 };
        let mut pane = TermPane::new(
            80,
            24,
            cell,
            None,
            &[],
            None,
            10_000,
            1024 * 1024,
            false,
            None,
        )
        .unwrap();

        // Populate with lines so scrollback exists
        for i in 0..100 {
            let line = format!("line {}\r\n", i);
            let _ = pane.term.vt_write(line.as_bytes());
        }

        let sb_before = pane.term.scrollbar().unwrap();
        // Viewport should be at the bottom initially
        assert_eq!(sb_before.offset, sb_before.total - sb_before.len);

        // Page up should scroll upward (offset decreases)
        pane.scroll_page(-1);
        let sb_after_page_up = pane.term.scrollbar().unwrap();
        assert!(
            sb_after_page_up.offset < sb_before.offset,
            "page up must decrease scrollbar offset (scrolled upward)"
        );

        // Half page down should scroll downward (offset increases)
        let offset_before_half = sb_after_page_up.offset;
        pane.scroll_half_page(1);
        let sb_after_half_down = pane.term.scrollbar().unwrap();
        assert!(
            sb_after_half_down.offset > offset_before_half,
            "half page down must increase scrollbar offset (scrolled downward)"
        );
    }

    #[test]
    fn scrollback_line_count_converts_to_bytes_and_retains_history() {
        let cell = CellDims { w: 10.0, h: 26.0, baseline: 20.0 };
        // 10,000 lines should convert to at least 10MB byte budget
        let mut pane = TermPane::new(
            80,
            24,
            cell,
            None,
            &[],
            None,
            10_000,
            32 * 1024 * 1024,
            false,
            None,
        )
        .unwrap();

        // Write 2,000 lines (which previously exceeded the 10KB cap)
        for i in 0..2000 {
            let line = format!("line number {:04} with extra text payload\r\n", i);
            let _ = pane.term.vt_write(line.as_bytes());
        }

        let sb = pane.term.scrollbar().unwrap();
        assert!(
            sb.total >= 2000,
            "scrollbar total rows should retain all 2000 lines, got {}",
            sb.total
        );
    }

    /// A detached pane — no shell spawned — for the link tests.
    fn test_pane() -> TermPane {
        let cell = CellDims { w: 10.0, h: 26.0, baseline: 20.0 };
        TermPane::new(80, 24, cell, None, &[], None, 1000, 1024 * 1024, false, None).unwrap()
    }

    /// Every viewport row as text, top row first.
    fn viewport_text(term: &Terminal<'static, 'static>) -> Vec<String> {
        let mut render_state = RenderState::new().unwrap();
        let snapshot = render_state.update(term).unwrap();
        let mut row_it = RowIterator::new().unwrap();
        let mut rows = row_it.update(&snapshot).unwrap();
        let mut cells = CellIterator::new().unwrap();
        let mut buf = String::new();
        let mut out = Vec::new();
        while let Some(row) = rows.next() {
            let mut line = String::new();
            let mut iter = cells.update(row).unwrap();
            while let Some(cell) = iter.next() {
                buf.clear();
                if cell.graphemes_utf8(&mut buf).is_ok() {
                    line.push_str(&buf);
                } else {
                    line.push(' ');
                }
            }
            out.push(line.trim_end().to_string());
        }
        out
    }

    /// The 0.2.2 shape: an OSC 52 write with an empty payload carries no
    /// representations, and the crate must hand us an empty iterator instead of
    /// a zero-length slice over a NULL pointer (the 0.2.1 UB, upstream #74).
    ///
    /// This pins the behaviour. It cannot demonstrate the absence of UB — that
    /// needs Miri, which is not part of this toolchain.
    #[test]
    fn paste_of_empty_osc52_payload_does_not_panic() {
        let mut term =
            Terminal::new(TerminalOptions { cols: 80, rows: 24, max_scrollback: 100 }).unwrap();
        let writes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = writes.clone();
        term.on_clipboard_write(move |_term, clip| {
            for content in clip.contents() {
                sink.lock().unwrap().push(content.data.to_string());
            }
            Ok(())
        })
        .unwrap();

        term.vt_write(b"\x1b]52;c;\x07");

        assert!(
            writes.lock().unwrap().is_empty(),
            "an empty OSC 52 payload must not reach the clipboard"
        );
    }

    /// A normal OSC 52 write still arrives at the callback with its payload.
    #[test]
    fn osc52_text_write_still_reaches_the_sink() {
        let mut term =
            Terminal::new(TerminalOptions { cols: 80, rows: 24, max_scrollback: 100 }).unwrap();
        let writes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = writes.clone();
        term.on_clipboard_write(move |_term, clip| {
            for content in clip.contents() {
                sink.lock().unwrap().push(content.data.to_string());
            }
            Ok(())
        })
        .unwrap();

        // base64("hello")
        term.vt_write(b"\x1b]52;c;aGVsbG8=\x07");

        assert_eq!(writes.lock().unwrap().as_slice(), ["hello".to_string()]);
    }

    /// Compression is supported on this target and does not disturb the logical
    /// contents: the oldest surviving scrollback row and the newest row both
    /// read back unchanged after a full pass. This is the test that proves the
    /// feature works on this build instead of being silently unsupported.
    #[test]
    fn compression_returns_complete_and_keeps_scrollback() {
        let mut term = Terminal::new(TerminalOptions {
            cols: 40,
            rows: 6,
            max_scrollback: 32 * 1024,
        })
        .unwrap();
        // ~2x the scrollback budget, so there is real history to compress and
        // some of it is pruned.
        for i in 0..4000 {
            term.vt_write(format!("line {i:05} ....\r\n").as_bytes());
        }
        term.vt_write(b"NEWEST-MARKER\r\n");
        assert!(
            term.scrollback_rows().unwrap() > 0,
            "the writes must have left the primary screen"
        );

        term.scroll_viewport(ScrollViewport::Top);
        let oldest = viewport_text(&term)
            .into_iter()
            .find(|row| !row.is_empty())
            .expect("the top of the viewport must hold scrollback text");
        assert!(
            oldest.starts_with("line "),
            "the oldest row is scrollback text, got {oldest:?}"
        );

        assert_eq!(
            term.compress(CompressionMode::Full).unwrap(),
            CompressionResult::Complete,
            "aarch64 Linux reclaims retained mappings, so this build must not answer Unsupported"
        );

        term.scroll_viewport(ScrollViewport::Top);
        let oldest_after = viewport_text(&term)
            .into_iter()
            .find(|row| !row.is_empty())
            .expect("the top of the viewport must still hold scrollback text");
        assert_eq!(
            oldest_after, oldest,
            "compression changes storage only, never the logical contents"
        );

        term.scroll_viewport(ScrollViewport::Bottom);
        assert!(
            viewport_text(&term)
                .iter()
                .any(|row| row.contains("NEWEST-MARKER")),
            "the newest row must still be readable after compression"
        );
    }

    /// The scheduling contract the idle stepper relies on: the activity token
    /// moves when new output arrives and holds still when it does not. The token
    /// is opaque and may wrap, so only equality is asserted — never an ordering.
    #[test]
    fn compression_activity_is_a_token() {
        let mut term = Terminal::new(TerminalOptions {
            cols: 40,
            rows: 6,
            max_scrollback: 32 * 1024,
        })
        .unwrap();
        // Fill scrollback first: a short write may land without touching the
        // compression window, and then the token legitimately would not move.
        for i in 0..1000 {
            term.vt_write(format!("line {i:05} ....\r\n").as_bytes());
        }

        let first = term.compression_activity().unwrap();
        assert_eq!(
            term.compression_activity().unwrap(),
            first,
            "reading the token does not change it"
        );

        for i in 0..1000 {
            term.vt_write(format!("more {i:05} ....\r\n").as_bytes());
        }
        let second = term.compression_activity().unwrap();
        assert_ne!(
            second, first,
            "new output must move the activity token; an unchanged token means the idle \
             stepper would never run"
        );
    }

    #[test]
    fn link_at_cell_prefers_the_osc8_uri() {
        let mut pane = test_pane();
        // OSC 8 link over a label that is not the URI and would not match the
        // text scan on its own.
        pane.term
            .vt_write(b"\x1b]8;;https://example.com/x\x1b\\docs\x1b]8;;\x1b\\\r\n");

        let (target, start, end) = pane
            .link_at_cell(0, 0)
            .expect("the cell carries an OSC 8 hyperlink");
        assert_eq!(target, "https://example.com/x");
        assert_eq!((start, end), (0, 4), "the range covers the link's label");
    }

    #[test]
    fn link_at_cell_still_finds_a_bare_url() {
        let mut pane = test_pane();
        pane.term.vt_write(b"see https://example.com/plain now\r\n");

        let (target, start, end) = pane
            .link_at_cell(0, 10)
            .expect("a bare URL stays clickable");
        assert_eq!(target, "https://example.com/plain");
        assert_eq!((start, end), (4, 29));
    }

    /// A decimal or a version is not a path: a dot alone does not make one, the
    /// name has to exist on disk.
    #[test]
    fn link_at_cell_ignores_numbers_and_finds_urls() {
        let mut pane = test_pane();
        pane.term
            .vt_write(b"pi is 3.14 and release v1.2 ships\r\n");
        assert!(
            pane.link_at_cell(0, 7).is_none(),
            "a bare decimal is not a file: {:?}",
            pane.link_at_cell(0, 7)
        );
        assert!(
            pane.link_at_cell(0, 25).is_none(),
            "a bare version is not a file: {:?}",
            pane.link_at_cell(0, 25)
        );

        pane.term.vt_write(b"see https://example.com/x now\r\n");
        let (target, start, end) = pane.link_at_cell(1, 8).expect("a URL stays clickable");
        assert_eq!(target, "https://example.com/x");
        assert_eq!((start, end), (4, 25));
    }

    /// The shell's own OSC 7 report beats `/proc/{pid}/cwd`, which only knows
    /// this machine's view of the child — the one an ssh or container hop hides.
    #[test]
    fn pwd_prefers_osc7_over_proc_cwd() {
        let cell = CellDims {
            w: 10.0,
            h: 26.0,
            baseline: 20.0,
        };
        let spawn_dir = std::env::temp_dir();
        let mut pane = TermPane::new(
            80,
            24,
            cell,
            Some("/bin/sh"),
            &[],
            spawn_dir.to_str(),
            100,
            1024 * 1024,
            true,
            None,
        )
        .expect("a pane with a live child has a /proc entry");
        assert_eq!(
            pane.pwd(),
            spawn_dir.to_string_lossy(),
            "the child's own directory, before any OSC 7"
        );

        pane.term
            .vt_write(b"\x1b]7;file://localhost/tmp/osc7-elsewhere\x1b\\");
        assert_eq!(
            pane.pwd(),
            "/tmp/osc7-elsewhere",
            "the shell's OSC 7 report wins over /proc"
        );
    }

    /// A pane that never used kitty graphics must not walk the image storage; the
    /// gate has to survive `ESC _ G` split across two pty chunks.
    #[test]
    fn a_pane_without_graphics_does_no_placement_work() {
        let cell = CellDims {
            w: 8.0,
            h: 16.0,
            baseline: 12.0,
        };
        let mut pane = TermPane::new(80, 24, cell, None, &[], None, 100, 0, false, None)
            .expect("a term pane without a child");

        let boxes = pane_placement_boxes(&pane, cell);
        assert!(boxes.is_empty(), "no images, no placement boxes");
        assert_eq!(
            boxes.capacity(),
            0,
            "the empty answer must not allocate a Vec"
        );

        // Text alone never sets the gate.
        pane.term.vt_write(b"plain text, no images\r\n");
        pane.scan_queries(b"plain text, no images\r\n");
        assert!(!pane.saw_kitty_graphics, "text is not a graphics APC");
        assert_eq!(pane_placement_boxes(&pane, cell).capacity(), 0);

        // The introducer, split so that `ESC` ends the first chunk.
        pane.scan_queries(b"\x1b");
        assert!(!pane.saw_kitty_graphics, "half an introducer is not one");
        pane.scan_queries(b"_Gi=1,a=p;\x1b\\");
        assert!(
            pane.saw_kitty_graphics,
            "an introducer split across chunks must still open the gate"
        );
    }

    /// The APC that creates a *virtual* (unicode-placeholder) placement: a 2×2
    /// raw-RGB image declared over a 2-column, 1-row cell grid. Raw pixels need
    /// no PNG decoder, so this works on any test thread.
    fn kitty_virtual_apc(image_id: u32) -> Vec<u8> {
        let rgb = base64(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0]);
        format!("\x1b_Ga=T,f=24,s=2,v=2,i={image_id},U=1,c=2,r=1;{rgb}\x1b\\").into_bytes()
    }

    /// One placeholder cell: the codepoint, the row and column diacritics, and
    /// the optional high image-id byte diacritic.
    fn placeholder(row: usize, col: usize, high: Option<usize>) -> String {
        let mut s = String::from(KITTY_PLACEHOLDER);
        s.push(PLACEHOLDER_DIACRITICS[row]);
        s.push(PLACEHOLDER_DIACRITICS[col]);
        if let Some(h) = high {
            s.push(PLACEHOLDER_DIACRITICS[h]);
        }
        s
    }

    /// A terminal holding `image_id` as a virtual placement, with `text` printed
    /// after the cursor is moved to `row`/`col` (0-based) in `fg`.
    fn term_with_virtual_placement(
        image_id: u32,
        row: u16,
        col: u16,
        fg: &str,
        text: &str,
        cell: CellDims,
    ) -> Terminal<'static, 'static> {
        let mut term =
            Terminal::new(TerminalOptions { cols: 80, rows: 24, max_scrollback: 100 }).unwrap();
        term.set_kitty_image_storage_limit(64 * 1024 * 1024).unwrap();
        term.resize(80, 24, cell.w as u32, cell.h as u32).unwrap();
        term.vt_write(&kitty_virtual_apc(image_id));
        let seq = format!("\x1b[{};{}H{fg}{text}\x1b[39m", row + 1, col + 1);
        term.vt_write(seq.as_bytes());
        term
    }

    /// RED-first: `virtual_placement_boxes` did not exist when this test was
    /// written. A TUI places an image by printing U+10EEEE cells; the box must
    /// land on those cells, at the grid the placement declared.
    #[test]
    fn a_placeholder_run_becomes_a_placement_box() {
        let cell = CellDims {
            w: 10.0,
            h: 26.0,
            baseline: 20.0,
        };
        // Image id 42 as a true-colour foreground: 0x00002a.
        let text = format!("{}{}", placeholder(0, 0, None), placeholder(0, 1, None));
        let term = term_with_virtual_placement(42, 3, 5, "\x1b[38;2;0;0;42m", &text, cell);

        let mut state = RenderState::new().unwrap();
        let snapshot = state.update(&term).unwrap();

        let runs = placeholder_runs(&snapshot);
        assert_eq!(runs.len(), 1, "one row of placeholders is one run: {runs:?}");
        assert_eq!(
            (runs[0].screen_row, runs[0].screen_col, runs[0].width),
            (3, 5, 2),
            "the run starts on the cell it was printed at and spans both cells"
        );
        assert_eq!(runs[0].image_id(), 42, "the image id comes from the colour");

        let boxes = virtual_placement_boxes(&term, &snapshot, cell);
        assert_eq!(boxes.len(), 1, "one virtual placement is one box: {boxes:?}");
        let b = &boxes[0];
        assert_eq!(b.image_id, 42);
        assert_eq!(
            (b.x, b.y),
            (50.0, 81.0),
            "the box starts on the first placeholder cell, the image centred in the cell grid"
        );
        assert_eq!(
            (b.w, b.h),
            (20.0, 20.0),
            "a 2×2 image in a 2×1 cell grid keeps its aspect ratio: 20×20 px, \
             centred in the 20×26 box"
        );
        assert_eq!(b.source, (0, 0, 2, 2), "the whole image is the source");
        assert_eq!(b.layer, layer_of(0), "z=0 sits above the text");
    }

    /// A high byte in the third diacritic makes the id the full 32 bits, which
    /// is how clients with small ids avoid collisions.
    #[test]
    fn a_placeholder_high_byte_completes_the_image_id() {
        let cell = CellDims {
            w: 8.0,
            h: 16.0,
            baseline: 12.0,
        };
        let id = 42 + (2 << 24);
        let text = placeholder(0, 0, Some(2));
        let term = term_with_virtual_placement(id, 0, 0, "\x1b[38;2;0;0;42m", &text, cell);

        let mut state = RenderState::new().unwrap();
        let snapshot = state.update(&term).unwrap();
        let boxes = virtual_placement_boxes(&term, &snapshot, cell);
        assert_eq!(boxes.len(), 1, "{boxes:?}");
        assert_eq!(boxes[0].image_id, id, "the high diacritic names the id");
    }

    /// A placeholder that names no stored placement, and one carrying
    /// nonsense diacritics, both paint nothing — and must not panic.
    #[test]
    fn an_unmatched_or_malformed_placeholder_paints_nothing() {
        let cell = CellDims {
            w: 8.0,
            h: 16.0,
            baseline: 12.0,
        };

        // No placement for id 99: the cell is still suppressed from text, but
        // no box is invented.
        let text = placeholder(0, 0, None);
        let term = term_with_virtual_placement(7, 0, 0, "\x1b[38;2;0;0;99m", &text, cell);
        let mut state = RenderState::new().unwrap();
        let snapshot = state.update(&term).unwrap();
        assert!(
            virtual_placement_boxes(&term, &snapshot, cell).is_empty(),
            "a placeholder for an unknown image must paint nothing"
        );

        // Malformed: a placeholder followed by an ordinary combining mark. The
        // unknown mark is treated as absent, so the placement survives.
        let text = format!("{}\u{0301}", placeholder(0, 0, None));
        let term = term_with_virtual_placement(42, 0, 0, "\x1b[38;2;0;0;42m", &text, cell);
        let mut state = RenderState::new().unwrap();
        let snapshot = state.update(&term).unwrap();
        let boxes = virtual_placement_boxes(&term, &snapshot, cell);
        assert_eq!(
            boxes.len(),
            1,
            "an unparseable trailing mark must not lose the placement: {boxes:?}"
        );
    }

    /// The APC TideMail sends for one inline image: a PNG (`f=100`) transmitted
    /// and placed as a unicode placeholder (`U=1`) over a 4×2 cell grid, quiet
    /// (`q=2`). Byte-for-byte the sequence from `TideMail/termimage/kitty.go`.
    fn tidemail_virtual_apc(image_id: u32) -> Vec<u8> {
        format!(
            "\x1b_Ga=T,f=100,i={image_id},U=1,c=4,r=2,q=2;{}\x1b\\",
            two_pixel_png_b64()
        )
        .into_bytes()
    }

    /// TideMail's placeholder block: one SGR-prefixed row per image row, four
    /// cells wide, row/column/high-id diacritics per cell, `SGR 39` closing the
    /// row. `fg` is the whole SGR that carries the image id.
    fn tidemail_placeholder_rows(fg: &str, rows: usize, cols: usize, high: usize) -> String {
        (0..rows)
            .map(|r| {
                format!(
                    "\x1b[{};1H{fg}{}\x1b[39m",
                    r + 1,
                    (0..cols)
                        .map(|c| placeholder(r, c, Some(high)))
                        .collect::<String>()
                )
            })
            .collect()
    }

    /// RED-first: TideMail sends the id as SGR `38;5;7`, a palette *index*; the
    /// resolved colour loses it and the band stays blank. A child process, since
    /// the PNG decoder install is one-way and would poison the no-decoder test.
    #[test]
    fn tidemail_placeholder_cells_read_the_fg_index_as_the_image_id() {
        const CHILD_ENV: &str = "GHOSTWAVE_TIDEMAIL_PLACEHOLDER_CHILD";
        let cell = CellDims {
            w: 10.0,
            h: 26.0,
            baseline: 20.0,
        };

        if std::env::var_os(CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("current_exe");
            let out = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "term::tests::tidemail_placeholder_cells_read_the_fg_index_as_the_image_id",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .output()
                .expect("spawn child test process");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "TideMail's placeholder bytes produced no placement box\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(
                stdout.contains("TIDEMAIL-BOXES=1"),
                "the child did not report exactly one box\nstdout:\n{stdout}"
            );
            return;
        }

        let mut term = Terminal::new(TerminalOptions {
            cols: 80,
            rows: 24,
            max_scrollback: 100,
        })
        .unwrap();
        term.set_kitty_image_storage_limit(64 * 1024 * 1024)
            .unwrap();
        term.resize(80, 24, cell.w as u32, cell.h as u32).unwrap();
        install_png_decoder().unwrap();

        term.vt_write(&tidemail_virtual_apc(7));
        assert!(
            term.kitty_graphics().unwrap().image(7).is_some(),
            "the PNG must be stored before the placeholder decode can be judged"
        );
        term.vt_write(tidemail_placeholder_rows("\x1b[38;5;7m", 2, 4, 0).as_bytes());

        let mut state = RenderState::new().unwrap();
        let snapshot = state.update(&term).unwrap();
        let boxes = virtual_placement_boxes(&term, &snapshot, cell);
        println!("TIDEMAIL-BOXES={}", boxes.len());
        println!("TIDEMAIL-BOX={boxes:?}");
        assert_eq!(
            boxes.len(),
            1,
            "TideMail's 4×2 placeholder block is one placement: {boxes:?}"
        );
        let b = &boxes[0];
        assert_eq!(b.image_id, 7, "the 256-colour index 7 is the image id");
        assert_eq!(
            (b.x, b.y),
            (0.0, 6.0),
            "the box starts on the first placeholder cell, the 2×2 image centred in the 4×2 grid"
        );
        assert_eq!(
            (b.w, b.h),
            (40.0, 40.0),
            "four cells wide, and a square 2×2 image scaled to fill that width, centred in two rows"
        );
        assert_eq!(b.source, (0, 0, 2, 2), "the whole image is the source");
    }

    /// A terminal holding a `2×2` raw-RGB (`f=24`) virtual placement in a 4×2
    /// cell grid. Raw pixels need no PNG decoder, so this runs on any thread.
    fn term_with_rgb_virtual_placement(
        image_id: u32,
        cell: CellDims,
    ) -> Terminal<'static, 'static> {
        let rgb = base64(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0]);
        let apc = format!("\x1b_Ga=T,f=24,s=2,v=2,i={image_id},U=1,c=4,r=2;{rgb}\x1b\\");
        let mut term = Terminal::new(TerminalOptions {
            cols: 80,
            rows: 24,
            max_scrollback: 100,
        })
        .unwrap();
        term.set_kitty_image_storage_limit(64 * 1024 * 1024)
            .unwrap();
        term.resize(80, 24, cell.w as u32, cell.h as u32).unwrap();
        term.vt_write(apc.as_bytes());
        term
    }

    /// The true-colour form still works: `38;2;r;g;b` carries the id as the
    /// r/g/b triple.
    #[test]
    fn a_truecolour_placeholder_still_names_the_image_id() {
        let cell = CellDims {
            w: 10.0,
            h: 26.0,
            baseline: 20.0,
        };
        let mut term = term_with_rgb_virtual_placement(7, cell);
        term.vt_write(tidemail_placeholder_rows("\x1b[38;2;0;0;7m", 2, 4, 0).as_bytes());

        let mut state = RenderState::new().unwrap();
        let snapshot = state.update(&term).unwrap();
        let boxes = virtual_placement_boxes(&term, &snapshot, cell);
        assert_eq!(
            boxes.len(),
            1,
            "the true-colour id must still match: {boxes:?}"
        );
        assert_eq!(boxes[0].image_id, 7);
    }

    /// A placeholder whose colour names no stored image paints nothing, in
    /// either colour form, and must not panic.
    #[test]
    fn a_placeholder_naming_no_image_paints_nothing() {
        let cell = CellDims {
            w: 10.0,
            h: 26.0,
            baseline: 20.0,
        };
        let mut term = term_with_rgb_virtual_placement(7, cell);
        term.vt_write(tidemail_placeholder_rows("\x1b[38;5;99m", 2, 4, 0).as_bytes());
        term.vt_write(tidemail_placeholder_rows("\x1b[38;2;0;0;99m", 2, 4, 0).as_bytes());

        let mut state = RenderState::new().unwrap();
        let snapshot = state.update(&term).unwrap();
        assert!(
            virtual_placement_boxes(&term, &snapshot, cell).is_empty(),
            "a placeholder for an unknown image must paint nothing"
        );
    }

    /// Ends a frame the way `paint_pane` does: both dirty layers consumed.
    fn consume_dirty(snapshot: &libghostty_vt::render::Snapshot<'_, '_>) {
        let mut rows = RowIterator::new().expect("row iterator");
        let mut it = rows.update(snapshot).expect("row iteration");
        while let Some(row) = it.next() {
            let _ = row.set_dirty(false);
        }
        let _ = snapshot.set_dirty(libghostty_vt::render::Dirty::Clean);
    }

    /// The cache follows the image store: an added image appears, a moved
    /// placeholder block moves its box, a deleted image paints nothing.
    #[test]
    fn a_placement_cache_follows_the_image_store() {
        let cell = CellDims {
            w: 10.0,
            h: 26.0,
            baseline: 20.0,
        };
        let mut term = Terminal::new(TerminalOptions {
            cols: 80,
            rows: 24,
            max_scrollback: 100,
        })
        .unwrap();
        term.set_kitty_image_storage_limit(64 * 1024 * 1024)
            .unwrap();
        term.resize(80, 24, cell.w as u32, cell.h as u32).unwrap();
        let mut state = RenderState::new().unwrap();
        let mut rows = RowIterator::new().unwrap();
        let mut cache = VirtualPlacementCache::default();

        // Frame 1: nothing stored, nothing painted.
        let snapshot = state.update(&term).unwrap();
        assert!(
            cache.update(&term, &snapshot, &mut rows, cell).is_empty(),
            "an empty image store paints nothing"
        );
        consume_dirty(&snapshot);

        // Frame 2: the image arrives, its placeholder block appears at row 3.
        let text = format!("{}{}", placeholder(0, 0, None), placeholder(0, 1, None));
        term.vt_write(&kitty_virtual_apc(42));
        term.vt_write(format!("\x1b[4;6H\x1b[38;2;0;0;42m{text}").as_bytes());
        let snapshot = state.update(&term).unwrap();
        let added: Vec<PlacementBox> = cache.update(&term, &snapshot, &mut rows, cell).to_vec();
        assert_eq!(added.len(), 1, "an added image paints one box: {added:?}");
        assert_eq!(
            (added[0].x, added[0].y),
            (50.0, 3.0 * cell.h + 3.0),
            "the box sits on the placeholder cells, the 2x2 image centred in the cell row"
        );
        consume_dirty(&snapshot);
        let after_add = cache.stats();

        // Frame 3: nothing changed — the boxes are reused without a store walk.
        let snapshot = state.update(&term).unwrap();
        let unchanged = cache.update(&term, &snapshot, &mut rows, cell).to_vec();
        assert_eq!(unchanged, added, "an unchanged frame keeps the same boxes");
        let reused = cache.stats();
        assert_eq!(
            reused.reused,
            after_add.reused + 1,
            "an unchanged frame is answered from the cache"
        );
        assert_eq!(
            reused.descriptor_reads, after_add.descriptor_reads,
            "an unchanged frame must not walk the image store"
        );
        consume_dirty(&snapshot);

        // Frame 4: the block scrolls to another row — the box follows it,
        // without the store having changed.
        term.vt_write(b"\x1b[2J");
        term.vt_write(format!("\x1b[9;6H\x1b[38;2;0;0;42m{text}").as_bytes());
        let snapshot = state.update(&term).unwrap();
        let moved = cache.update(&term, &snapshot, &mut rows, cell).to_vec();
        assert_eq!(
            moved.len(),
            1,
            "the moved placement still paints: {moved:?}"
        );
        assert_eq!(
            moved[0].y,
            8.0 * cell.h + 3.0,
            "the box followed the placeholder cells"
        );
        assert_eq!(
            cache.stats().descriptor_reads,
            after_add.descriptor_reads,
            "a move is a text change, not a storage change"
        );
        consume_dirty(&snapshot);

        // Frame 5: the image is deleted — the box goes with it.
        term.vt_write(b"\x1b_Ga=d,d=I,i=42;\x1b\\");
        let snapshot = state.update(&term).unwrap();
        let deleted: Vec<PlacementBox> = cache.update(&term, &snapshot, &mut rows, cell).to_vec();
        assert!(
            deleted.is_empty(),
            "a deleted image paints nothing: {deleted:?}"
        );
        assert!(
            cache.stats().descriptor_reads > after_add.descriptor_reads,
            "a delete re-reads the store"
        );
    }
}
