//! Font stack for the iced front-end: bundled primary face + system fallbacks.
//!
//! iced builds its font system from an empty database, so system families are discovered with `fc-list` and scored into a preferred fallback order.

use std::collections::HashSet;
use std::fs;
use std::process::Command;
use std::sync::OnceLock;

/// The face the cell metrics are measured from and the primary text font.
pub const PRIMARY_BYTES: &[u8] = include_bytes!("../assets/JetBrainsMono-Medium.ttf");

static ACTIVE_FAMILY: OnceLock<String> = OnceLock::new();
static ACTIVE_BYTES: OnceLock<Option<&'static [u8]>> = OnceLock::new();
/// The iced [`Font`] the primary family resolves to, built once: a system
/// family name is leaked for iced's `&'static str`, so building it per call
/// would leak a copy per pane per frame.
static PRIMARY_FONT: OnceLock<iced::Font> = OnceLock::new();
/// The faces the painter may fall back to, one per codepoint, in preference
/// order. Set by [`register_fallbacks`] once the app has picked them.
static FALLBACK_FACES: OnceLock<Vec<FallbackFace>> = OnceLock::new();

/// A loaded fallback face: the iced font that draws with it, and its compact
/// Unicode coverage table used to answer "does this face have this codepoint".
struct FallbackFace {
    iced: iced::Font,
    coverage: CodepointSet,
}

/// Compact, sorted, coalesced inclusive `[start, end]` Unicode codepoint ranges.
///
/// Replaces keeping a full `fontdue::Font` (which pre-tessellates every glyph
/// outline and consumes tens to hundreds of MiB per large font) when we only
/// need cmap coverage.
#[derive(Debug, Default)]
pub struct CodepointSet {
    ranges: Vec<(u32, u32)>,
}

impl CodepointSet {
    fn from_face(face: &ttf_parser::Face<'_>) -> Self {
        let mut cps: Vec<u32> = Vec::new();
        if let Some(cmap) = face.tables().cmap {
            for subtable in cmap.subtables {
                if !subtable.is_unicode() {
                    continue;
                }
                subtable.codepoints(|cp| {
                    if subtable.glyph_index(cp).is_some_and(|g| g.0 != 0) {
                        cps.push(cp);
                    }
                });
            }
        }
        cps.sort_unstable();
        cps.dedup();
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        for cp in cps {
            if let Some((_, end)) = ranges.last_mut() {
                if cp == *end + 1 {
                    *end = cp;
                    continue;
                }
            }
            ranges.push((cp, cp));
        }
        ranges.shrink_to_fit();
        Self { ranges }
    }

    #[inline]
    pub fn contains(&self, ch: char) -> bool {
        let cp = ch as u32;
        self.ranges
            .binary_search_by(|&(start, end)| {
                if cp < start {
                    std::cmp::Ordering::Greater
                } else if cp > end {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok()
    }
}

/// Lightweight parsed metadata for a font face: compact cmap coverage plus
/// horizontal line metrics (`hhea`), with zero glyph-outline heap retention.
#[derive(Debug)]
pub struct FaceInfo {
    coverage: CodepointSet,
    units_per_em: f32,
    ascender: f32,
}

impl FaceInfo {
    /// Scaled ascender in pixels at `px`, matching `fontdue::Font::horizontal_line_metrics`.
    #[inline]
    pub fn ascent(&self, px: f32) -> f32 {
        self.ascender * (px / self.units_per_em)
    }
}

/// Initializes the primary font family and bytes: the configured family when
/// present, else fontconfig's `monospace`, else the bundled face. Logs one
/// `[ghostwave] font: <family>` line naming what it chose.
pub fn init(preferred_family: Option<&str>) {
    if let Some(target) = preferred_family {
        let target_clean = target.trim();
        if !target_clean.is_empty() {
            if let Some((family, bytes)) = resolve_family(target_clean) {
                activate(&family, Some(bytes), "");
                return;
            }
            eprintln!(
                "[ghostwave] font '{}' not found or unusable on system; using the system monospace or bundled JetBrains Mono",
                loggable(target_clean)
            );
        }
    }
    if let Some(mono) = fontconfig_monospace() {
        if let Some((family, bytes)) = resolve_family(&mono) {
            activate(&family, Some(bytes), " (fontconfig monospace)");
            return;
        }
    }
    activate("JetBrains Mono", None, " (bundled)");
}

/// Makes `family` the primary face and publishes the font iced measures with.
fn activate(family: &str, bytes: Option<Vec<u8>>, source: &str) {
    eprintln!("{}", font_line(family, source));
    let leaked_bytes: Option<&'static [u8]> = bytes.map(|b| &*Box::leak(b.into_boxed_slice()));
    let _ = ACTIVE_FAMILY.set(family.to_string());
    let _ = ACTIVE_BYTES.set(leaked_bytes);
    let _ = PRIMARY_FONT.set(font_for(active_family()));
}

/// The diagnostic naming the face the terminal draws with; the family is
/// external metadata, so it goes through [`loggable`].
fn font_line(family: &str, source: &str) -> String {
    format!("[ghostwave] font: {}{source}", loggable(family))
}

/// The family fontconfig answers for `monospace` (the first of a
/// comma-separated answer), or `None` when fontconfig or the query is
/// unavailable — the bundled face is then the last resort.
pub fn fontconfig_monospace() -> Option<String> {
    for bin in FC_MATCH_BINARIES {
        let Ok(out) = Command::new(bin)
            .args(["-f", "%{family}", "monospace"])
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let family = normalise_family(text.split(',').next().unwrap_or(""));
        if !family.is_empty() {
            return Some(family);
        }
    }
    None
}

/// Registers the faces the pane painter may draw a codepoint with; a face that
/// cannot be parsed is skipped. Call once, before the first frame.
pub fn register_fallbacks(faces: &[(String, Vec<u8>)]) {
    let parsed: Vec<FallbackFace> = faces
        .iter()
        .filter_map(|(family, bytes)| {
            let face = ttf_parser::Face::parse(bytes, 0).ok()?;
            if face.units_per_em() == 0 {
                return None;
            }
            Some(FallbackFace {
                iced: font_for(family),
                coverage: CodepointSet::from_face(&face),
            })
        })
        .collect();
    let _ = FALLBACK_FACES.set(parsed);
}

/// The family the cells are measured from and the primary text is drawn in — the answer to a font query.
///
/// Falls back to the bundled face's family when [`init`] has not run or found no configured family.
pub fn active_family() -> &'static str {
    ACTIVE_FAMILY.get().map(|s| s.as_str()).unwrap_or("JetBrains Mono")
}

/// Returns the active primary font for iced canvas and widget text.
///
/// The font is built once and handed out by value; `iced::Font` is `Copy`.
pub fn primary() -> iced::Font {
    *PRIMARY_FONT.get_or_init(|| font_for(active_family()))
}

/// The iced font for `family`: medium weight for the bundled face, normal for
/// a system one. Leaks a system name per call site, so only [`init`] and the
/// [`primary`] fallback may call it.
fn font_for(family: &str) -> iced::Font {
    if family == "JetBrains Mono" {
        iced::Font {
            family: iced::font::Family::Name("JetBrains Mono"),
            weight: iced::font::Weight::Medium,
            stretch: iced::font::Stretch::Normal,
            style: iced::font::Style::Normal,
        }
    } else {
        iced::Font {
            family: iced::font::Family::Name(Box::leak(family.to_string().into_boxed_str())),
            weight: iced::font::Weight::Normal,
            stretch: iced::font::Stretch::Normal,
            style: iced::font::Style::Normal,
        }
    }
}

/// Returns the bytes of the primary font for cell dimension calculation.
pub fn primary_bytes() -> &'static [u8] {
    ACTIVE_BYTES.get().copied().flatten().unwrap_or(PRIMARY_BYTES)
}

/// Returns custom font bytes if a non-bundled font was loaded, so iced can register it.
pub fn custom_bytes() -> Option<&'static [u8]> {
    ACTIVE_BYTES.get().copied().flatten()
}

/// Resolves a font family name against Fontconfig (`fc-match` fast path, then
/// `fc-list` fallback), matching case-insensitively. Italic and oblique faces
/// are never the primary face, and a regular/medium file wins over any other
/// style. A match `ttf-parser` cannot parse is skipped.
pub fn resolve_family(target: &str) -> Option<(String, Vec<u8>)> {
    let target_lower = target.to_lowercase();
    if let Some((path, family)) = fc_match_family(target, &target_lower)
        && let Some(bytes) = usable_font_bytes(&path)
    {
        return Some((family, bytes));
    }
    let fonts = discover_fonts();
    for exact in [true, false] {
        let Some((path, family)) = pick_family_candidate(&fonts, &target_lower, exact) else {
            continue;
        };
        if let Some(bytes) = usable_font_bytes(path) {
            return Some((family.clone(), bytes));
        }
    }
    None
}

/// Fast single-family Fontconfig lookup via `fc-match` (avoids scanning every
/// installed font with `fc-list` on startup).
fn fc_match_family(target: &str, target_lower: &str) -> Option<(String, String)> {
    let pattern = format!("{target}:slant=0:weight=regular");
    for bin in FC_MATCH_BINARIES {
        let Ok(out) = Command::new(bin)
            .args(["-f", "%{file}\t%{family}", &pattern])
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let Some((path, families)) = text.trim().split_once('\t') else {
            return None;
        };
        let path_l = path.to_lowercase();
        if path.is_empty() || path_l.contains("italic") || path_l.contains("oblique") {
            return None;
        }
        let family = normalise_family(families.split(',').next().unwrap_or(""));
        let fam_l = family.to_lowercase();
        if fam_l == target_lower || fam_l.starts_with(target_lower) || fam_l.contains(target_lower)
        {
            return Some((path.to_string(), family));
        }
        return None;
    }
    None
}

/// The face to load for one tier of matches: italic/oblique files are dropped, and
/// a regular or medium one is preferred over any other style of the same family.
fn pick_family_candidate<'a>(
    fonts: &'a [(String, String)],
    target_lower: &str,
    exact: bool,
) -> Option<&'a (String, String)> {
    fonts
        .iter()
        .filter(|(path, family)| {
            let fam = family.to_lowercase();
            let hit = if exact {
                fam == target_lower
            } else {
                fam.starts_with(target_lower) || fam.contains(target_lower)
            };
            let path = path.to_lowercase();
            hit && !path.contains("italic") && !path.contains("oblique")
        })
        .min_by_key(|(path, _)| !regularish(path))
}

/// Caps one file's size, bounding memory and parse time. A large variable or
/// collection font still passes it: iced/cosmic_text rasterises collections, so
/// CJK stays renderable at the cost of one face per collection.
const MAX_FONT_BYTES: u64 = 32 * 1024 * 1024;

/// `fc-list` locations, in probe order: `PATH` first, then the NixOS profile
/// paths.
const FC_LIST_BINARIES: [&str; 3] = [
    "fc-list",
    "/run/current-system/sw/bin/fc-list",
    "/usr/bin/fc-list",
];

/// `fc-match` locations, in the same probe order as [`FC_LIST_BINARIES`].
const FC_MATCH_BINARIES: [&str; 3] = [
    "fc-match",
    "/run/current-system/sw/bin/fc-match",
    "/usr/bin/fc-match",
];

/// Registered separately, so it must not also be loaded as a fallback.
const PRIMARY_FAMILY: &str = "jetbrains mono";

/// Loads at most `limit` system fallback faces, highest priority first.
///
/// De-duplicated by family; unreadable, >32 MiB, or non-TTF/OTF/TTC files are skipped. Logs one summary line to stderr.
pub fn fallback_bytes(limit: usize) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    if limit == 0 {
        eprintln!("[ghostwave] fallback fonts: 0");
        return out;
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    for (order, (path, family)) in discover_fonts().into_iter().enumerate() {
        let score = score_family(&family);
        if score <= 0 {
            continue;
        }
        let fam_lower = family.to_lowercase();
        if fam_lower == PRIMARY_FAMILY || ACTIVE_FAMILY.get().is_some_and(|a| a.to_lowercase() == fam_lower) {
            continue;
        }
        let path_l = path.to_lowercase();
        if path_l.contains("italic") || path_l.contains("oblique") {
            continue;
        }
        if !seen_paths.insert(path.clone()) {
            continue;
        }
        candidates.push(Candidate {
            score,
            order,
            family,
            path,
        });
    }

    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| is_collection(&a.path).cmp(&is_collection(&b.path)))
            .then_with(|| regularish(&b.path).cmp(&regularish(&a.path)))
            .then_with(|| a.order.cmp(&b.order))
    });

    let mut picked: Vec<&Candidate> = Vec::new();
    let mut picked_keys: HashSet<String> = HashSet::new();
    let mut picked_paths: HashSet<&str> = HashSet::new();
    for c in &candidates {
        if !picked_keys.insert(family_key(&c.family)) {
            continue;
        }
        if !picked_paths.insert(c.path.as_str()) {
            continue;
        }
        picked.push(c);
    }

    for c in picked {
        if out.len() >= limit {
            break;
        }
        let bytes = match load_font_bytes(&c.path) {
            Some(bytes) => bytes,
            None => continue,
        };
        if out.iter().any(|(_, seen): &(String, Vec<u8>)| seen == &bytes) {
            continue;
        }
        out.push((c.family.clone(), bytes));
    }

    let names: Vec<&str> = out.iter().map(|(f, _)| f.as_str()).collect();
    eprintln!("[ghostwave] fallback fonts: {}", fallback_summary(&names));
    out
}

/// Renders untrusted text safe for one terminal line: every control character (C0,
/// DEL, C1) and every bidirectional formatting control is replaced by its `\u{...}`
/// escape; printable text passes through unchanged.
fn loggable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() || is_bidi_control(ch) {
            out.push_str(&format!("\\u{{{:x}}}", ch as u32));
        } else {
            out.push(ch);
        }
    }
    out
}

/// Whether `ch` is a Unicode `Bidi_Control` property character.
///
/// These are category `Cf`, missed by [`char::is_control`], yet invisible and able to reorder a line — they must be escaped like any control.
fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}'                  // ARABIC LETTER MARK
            | '\u{200e}'            // LEFT-TO-RIGHT MARK
            | '\u{200f}'            // RIGHT-TO-LEFT MARK
            | '\u{202a}'..='\u{202e}' // LRE, RLE, PDF, LRO, RLO
            | '\u{2066}'..='\u{2069}' // LRI, RLI, FSI, PDI
    )
}

/// The fallback summary line, e.g. `3 (DejaVu Sans Mono, Noto Sans Symbols 2)`.
///
/// Family names come straight from `fc-list`, so they go through [`loggable`].
fn fallback_summary(names: &[&str]) -> String {
    let escaped: Vec<String> = names.iter().map(|n| loggable(n)).collect();
    format!("{} ({})", names.len(), escaped.join(", "))
}

/// Whether a face can draw a codepoint.
///
/// Implemented for a parsed face, and by tests that dictate coverage without carrying a real font.
pub(crate) trait GlyphCoverage {
    fn covers(&self, ch: char) -> bool;
}

impl GlyphCoverage for CodepointSet {
    fn covers(&self, ch: char) -> bool {
        self.contains(ch)
    }
}

impl GlyphCoverage for FaceInfo {
    fn covers(&self, ch: char) -> bool {
        self.coverage.contains(ch)
    }
}

/// The index of the first fallback face that draws `ch`, or `None` when the
/// primary does — `Frame::fill_text` takes one family per run, so a registered
/// fallback is only consulted when the painter picks it here.
pub(crate) fn pick_fallback<'a, C: GlyphCoverage + 'a>(
    ch: char,
    primary: &impl GlyphCoverage,
    fallbacks: impl IntoIterator<Item = &'a C>,
) -> Option<usize> {
    if primary.covers(ch) {
        return None;
    }
    fallbacks.into_iter().position(|f| f.covers(ch))
}

/// The primary face, parsed once, for codepoint coverage and baseline metrics.
///
/// `None` only when neither the active primary bytes nor the bundled face parse; [`face_for`] then draws with the primary family unchanged.
pub fn primary_face() -> Option<&'static FaceInfo> {
    static FACE: OnceLock<Option<FaceInfo>> = OnceLock::new();
    FACE.get_or_init(|| parse_primary(primary_bytes())).as_ref()
}

/// Parses the primary face from `bytes`, falling back to the bundled face. Both
/// callers that need a face — the painter's glyph coverage and the metric cache —
/// go through here, so neither has a panic path.
pub fn parse_primary(bytes: &[u8]) -> Option<FaceInfo> {
    parse_face(bytes).or_else(|| parse_face(PRIMARY_BYTES))
}

/// Parses `bytes` as a lightweight face, or `None` when `ttf-parser` cannot read them.
fn parse_face(bytes: &[u8]) -> Option<FaceInfo> {
    let face = ttf_parser::Face::parse(bytes, 0).ok()?;
    let upem = face.units_per_em();
    if upem == 0 {
        return None;
    }
    Some(FaceInfo {
        coverage: CodepointSet::from_face(&face),
        units_per_em: upem as f32,
        ascender: face.ascender() as f32,
    })
}

/// The font a cell's base codepoint must be drawn with: the primary when it
/// has the codepoint, else the first registered fallback that does. Printable
/// ASCII always takes the primary, without a cmap lookup.
pub fn face_for(ch: char) -> iced::Font {
    if matches!(ch, '\u{20}'..='\u{7e}') {
        return primary();
    }
    let (Some(faces), Some(primary_face)) = (FALLBACK_FACES.get(), primary_face()) else {
        return primary();
    };
    match pick_fallback(ch, primary_face, faces.iter().map(|f| &f.coverage)) {
        Some(i) => faces[i].iced,
        None => primary(),
    }
}

/// Priority score for a font family (higher = preferred fallback): colour
/// bitmap fonts (CBDT/CBLC) score -1000; an unrecognised outline face scores
/// [`UNKNOWN_FACE_SCORE`], not zero, since it may be all that has the codepoint.
fn score_family(family: &str) -> i32 {
    let f = family.to_lowercase();
    let has = |s: &str| f.contains(s);
    if has("color") {
        return -1000;
    }
    if f.starts_with("jetbrainsmono nerd font mono") {
        110
    } else if has("jetbrainsmono") && has("nerd") && has("mono") {
        105
    } else if has("dejavu sans mono") {
        100
    } else if has("noto sans mono") {
        90
    } else if has("liberation mono") {
        85
    } else if has("noto sans symbols 2") {
        80
    } else if has("noto sans symbols") {
        75
    } else if has("symbola") {
        70
    } else if has("noto emoji") {
        65
    } else if has("mono")
        || has("code")
        || has("iosevka")
        || has("hack")
        || has("inconsolata")
        || has("courier")
        || has("consolas")
    {
        50
    } else {
        UNKNOWN_FACE_SCORE
    }
}

/// Score of an outline face this table does not know: last in line, but in
/// line.
const UNKNOWN_FACE_SCORE: i32 = 10;

struct Candidate {
    score: i32,
    /// Position in `fc-list` output; the final tie-break so ordering is stable.
    order: usize,
    family: String,
    path: String,
}

/// Every `JetBrainsMono*` design collapses into one slot.
fn family_key(family: &str) -> String {
    let l = family.to_lowercase();
    if l.contains("jetbrainsmono") {
        "jetbrainsmono".to_string()
    } else {
        l
    }
}

/// The "normal" weight files, preferred on score ties.
fn regularish(path: &str) -> bool {
    let l = path.to_lowercase();
    l.contains("regular") || l.contains("-medium") || l.contains("book")
}

/// `.ttc` files lose score ties to single-face ones, keeping the cheap faces
/// ahead of the multi-face monsters.
fn is_collection(path: &str) -> bool {
    path.to_lowercase().ends_with(".ttc")
}

/// `None` unless it is a plausible TTF/OTF/TTC and within the size cap.
fn load_font_bytes(path: &str) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FONT_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if !is_font_bytes(&bytes) {
        return None;
    }
    Some(bytes)
}

/// [`load_font_bytes`] for a file that may become the primary face: the bytes
/// must also be a face fontdue can read, since the primary is parsed again for
/// coverage and cell metrics.
fn usable_font_bytes(path: &str) -> Option<Vec<u8>> {
    load_font_bytes(path).filter(|bytes| parse_face(bytes).is_some())
}

/// TrueType/OpenType outline magic, CFF outlines (`OTTO`), or a TrueType
/// collection (`ttcf`).
fn is_font_bytes(bytes: &[u8]) -> bool {
    match bytes.get(..4) {
        Some([0x00, 0x01, 0x00, 0x00]) => true,
        Some(head) => head == b"OTTO" || head == b"ttcf",
        None => false,
    }
}

fn discover_fonts() -> Vec<(String, String)> {
    for bin in FC_LIST_BINARIES {
        match Command::new(bin).output() {
            Ok(o) if o.status.success() => {
                return parse_fc_list(&String::from_utf8_lossy(&o.stdout));
            }
            _ => continue,
        }
    }
    Vec::new()
}

/// The default `fc-list` format is `"/path/font.ttf: Family:style=Regular"`,
/// where the family field may be a comma-separated list (`"Family,Family
/// Variant"`) and the style field may be absent (`"/path/font.ttf: Family"`).
fn parse_fc_list(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for line in text.lines() {
        let Some((path, rest)) = line.split_once(':') else {
            continue;
        };
        let path = path.trim();
        let rest = rest.split_once(":style=").map(|(f, _)| f).unwrap_or(rest);
        let family = rest.split(':').next().unwrap_or("").trim();
        let family = normalise_family(family.split(',').next().unwrap_or(""));
        if path.is_empty() || family.is_empty() {
            continue;
        }
        if !seen.insert(path.to_string()) {
            continue;
        }
        out.push((path.to_string(), family));
    }
    out
}

/// Trim and collapse internal whitespace, so `"Noto   Sans Mono "` matches the
/// families the scoring table looks for.
fn normalise_family(family: &str) -> String {
    family.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The primary font is built once and handed out by value: pointer equality on
    /// the leaked family name shows it was built once, not just that it compares
    /// equal.
    #[test]
    fn primary_font_is_cached() {
        let first = primary();
        for _ in 0..10_000 {
            let again = primary();
            match (first.family, again.family) {
                (
                    iced::font::Family::Name(a),
                    iced::font::Family::Name(b),
                ) => assert!(
                    std::ptr::eq(a, b),
                    "primary() rebuilt the family name on a later call"
                ),
                _ => panic!("the primary font must name a family"),
            }
            assert_eq!(first, again);
        }
    }

    #[test]
    fn parses_fc_list_styles_and_family_lists() {
        let out = parse_fc_list(
            "/x/NotoSansMono.ttf: Noto Sans Mono:style=Bold\n\
             /x/JetBrainsMonoNLNerdFontMono-Light.ttf: JetBrainsMonoNL Nerd Font Mono,JetBrainsMonoNL NFM,JetBrainsMonoNL NFM Light:style=Light,Regular\n\
             /x/Plain.ttf: Plain Family\n\
             : no path\n\
             /x/NotoSansMono.ttf: Noto Sans Mono:style=Regular\n",
        );
        assert_eq!(
            out,
            vec![
                (
                    "/x/NotoSansMono.ttf".to_string(),
                    "Noto Sans Mono".to_string()
                ),
                (
                    "/x/JetBrainsMonoNLNerdFontMono-Light.ttf".to_string(),
                    "JetBrainsMonoNL Nerd Font Mono".to_string()
                ),
                ("/x/Plain.ttf".to_string(), "Plain Family".to_string()),
            ]
        );
    }

    #[test]
    fn scores_match_the_expected_priority() {
        assert_eq!(score_family("JetBrainsMono Nerd Font Mono"), 110);
        assert_eq!(score_family("JetBrainsMonoNL Nerd Font Mono"), 105);
        assert_eq!(score_family("DejaVu Sans Mono"), 100);
        assert_eq!(score_family("Noto Sans Mono"), 90);
        assert_eq!(score_family("Liberation Mono"), 85);
        assert_eq!(score_family("Noto Sans Symbols 2"), 80);
        assert_eq!(score_family("Noto Sans Symbols"), 75);
        assert_eq!(score_family("Symbola"), 70);
        assert_eq!(score_family("Noto Emoji"), 65);
        assert_eq!(score_family("Fira Code"), 50);
        assert_eq!(score_family("Fira Sans"), UNKNOWN_FACE_SCORE);
        // An icon face nobody taught the table must survive: it is the only
        // face that can have a Font Awesome codepoint.
        assert!(score_family("Font Awesome 6 Free") > 0);
        assert!(
            score_family("Font Awesome 6 Free") < score_family("DejaVu Sans Mono"),
            "a symbol face must still rank below a real mono face"
        );
        assert!(score_family("Noto Color Emoji") <= 0);
    }

    /// A codepoint the primary lacks is drawn with the first fallback that has
    /// it; a codepoint the primary has never leaves the primary.
    #[test]
    fn pick_face_for_codepoint_falls_through_to_a_covering_face() {
        struct Stub(&'static [char]);
        impl GlyphCoverage for Stub {
            fn covers(&self, ch: char) -> bool {
                self.0.contains(&ch)
            }
        }

        let primary = Stub(&['a', 'b']);
        let symbols = Stub(&['\u{2713}']);
        let empty = Stub(&[]);
        let faces = [&symbols, &empty];

        assert_eq!(
            pick_fallback('\u{2713}', &primary, faces),
            Some(0),
            "a missing codepoint must fall through to the face that has it"
        );
        assert_eq!(
            pick_fallback('a', &primary, faces),
            None,
            "a covered codepoint must stay on the primary face"
        );
        assert_eq!(
            pick_fallback('\u{2603}', &primary, faces),
            None,
            "a codepoint no face has must stay on the primary (tofu, not a wrong face)"
        );
    }

    #[test]
    fn font_magic_is_checked() {
        assert!(is_font_bytes(&[0x00, 0x01, 0x00, 0x00, 0x00]));
        assert!(is_font_bytes(b"OTTO____"));
        assert!(is_font_bytes(b"ttcf____"));
        assert!(!is_font_bytes(b"wOFF____"));
        assert!(!is_font_bytes(b"ttf"));
        assert!(!is_font_bytes(&[]));
    }

    /// Bytes that claim TTF magic but carry no table directory — the shape of a
    /// malformed file Fontconfig can list.
    fn signature_valid_garbage() -> Vec<u8> {
        let mut bytes = vec![0x00, 0x01, 0x00, 0x00];
        bytes.extend_from_slice(&[0u8; 60]);
        assert!(
            is_font_bytes(&bytes),
            "the fixture must pass the magic check"
        );
        assert!(
            parse_face(&bytes).is_none(),
            "the fixture must fail fontdue"
        );
        bytes
    }

    /// The signature check alone lets such a file through; the primary path
    /// must reject it before it is activated.
    #[test]
    fn a_signature_valid_file_that_does_not_parse_is_not_activatable() {
        let dir = std::env::temp_dir().join(format!("ghostwave-font-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("broken.ttf");
        std::fs::write(&path, signature_valid_garbage()).unwrap();
        let path = path.to_str().unwrap();

        assert!(
            load_font_bytes(path).is_some(),
            "the fixture must pass the size and magic checks"
        );
        assert!(
            usable_font_bytes(path).is_none(),
            "a file fontdue cannot parse must never become the primary"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Codepoint coverage parses the primary bytes too, so malformed ones must
    /// fall back to the bundled face rather than abort the frame.
    #[test]
    fn malformed_primary_bytes_fall_back_to_the_bundled_face() {
        let face = parse_primary(&signature_valid_garbage())
            .expect("malformed primary bytes must fall back to the bundled face");
        assert!(face.covers('M'), "the fallback must be the bundled face");
    }

    /// ESC, BEL, DEL and C1 must not survive into a log line; plain text must.
    #[test]
    fn loggable_escapes_control_bytes() {
        let hostile = "Mono\u{1b}]0;pwned\u{7}\u{9b}2J\u{7f}\u{0}";
        assert_eq!(
            loggable(hostile),
            "Mono\\u{1b}]0;pwned\\u{7}\\u{9b}2J\\u{7f}\\u{0}"
        );
        assert_eq!(loggable("DejaVu Sans Mono"), "DejaVu Sans Mono");
    }

    /// Bidi formatting controls are `Cf`, so `char::is_control` misses them and
    /// they would otherwise reorder the line in a bidi-capable terminal.
    #[test]
    fn loggable_escapes_bidi_controls() {
        let hostile = "Mono\u{202e}emans\u{202d}\u{202c}\u{2066}\u{2069}\u{200f}\u{200e}\u{061c}";
        assert_eq!(
            loggable(hostile),
            "Mono\\u{202e}emans\\u{202d}\\u{202c}\\u{2066}\\u{2069}\\u{200f}\\u{200e}\\u{61c}"
        );
        assert_no_hostile_controls(&loggable(hostile));
        assert_eq!(loggable("Noto Sans Mono"), "Noto Sans Mono");
        assert_eq!(loggable("JetBrains Mono"), "JetBrains Mono");
    }

    /// The whole `fc-list` → scoring → summary path stays inert for hostile
    /// family metadata, while the selected name is still recognisable.
    #[test]
    fn fallback_summary_is_terminal_safe() {
        let parsed = parse_fc_list(
            "/x/evil.ttf: Mono\u{1b}[31m\u{7} Pwn Mono:style=Regular\n\
             /x/DejaVuSansMono.ttf: DejaVu Sans Mono:style=Regular\n",
        );
        let names: Vec<&str> = parsed.iter().map(|(_, f)| f.as_str()).collect();
        assert!(
            names.iter().any(|n| score_family(n) == 50),
            "hostile family must still score as a selectable fallback: {names:?}"
        );

        let summary = fallback_summary(&names);
        assert!(
            !summary.chars().any(char::is_control),
            "summary leaked a control character: {summary:?}"
        );
        assert!(summary.starts_with("2 ("), "{summary:?}");
        assert!(summary.contains("\\u{1b}[31m\\u{7}"), "{summary:?}");
        assert!(summary.contains("DejaVu Sans Mono"), "{summary:?}");
    }

    /// Bidi controls in an `fc-list` family reach neither `stderr` raw via the
    /// fallback summary nor move the neighbouring printable text.
    #[test]
    fn fallback_summary_escapes_bidi_controls() {
        let parsed = parse_fc_list(
            "/x/evil.ttf: Mono\u{202e}Pwn\u{2066}\u{2069} Mono:style=Regular\n\
             /x/DejaVuSansMono.ttf: DejaVu Sans Mono:style=Regular\n",
        );
        let names: Vec<&str> = parsed.iter().map(|(_, f)| f.as_str()).collect();
        assert_eq!(names.len(), 2, "{names:?}");

        let summary = fallback_summary(&names);
        assert_no_hostile_controls(&summary);
        assert!(summary.contains("\\u{202e}"), "{summary:?}");
        assert!(summary.contains("\\u{2066}\\u{2069}"), "{summary:?}");
        assert!(summary.contains("DejaVu Sans Mono"), "{summary:?}");
        let tail = summary.rsplit(", ").next().unwrap();
        assert_eq!(
            tail.trim_end_matches(')'),
            "DejaVu Sans Mono",
            "{summary:?}"
        );
    }

    /// The custom-font diagnostic takes the same treatment.
    #[test]
    fn font_line_is_terminal_safe() {
        let msg = font_line("Evil\u{1b}[2J\u{7} Mono", "");
        assert_eq!(
            msg,
            "[ghostwave] font: Evil\\u{1b}[2J\\u{7} Mono"
        );
        assert!(!msg.chars().any(char::is_control), "{msg:?}");
        assert_eq!(
            font_line("DejaVu Sans Mono", ""),
            "[ghostwave] font: DejaVu Sans Mono"
        );
        assert_eq!(
            font_line("IoskeleyMono Nerd Font Mono", " (fontconfig monospace)"),
            "[ghostwave] font: IoskeleyMono Nerd Font Mono (fontconfig monospace)"
        );
    }

    /// A family carrying a right-to-left override must be escaped in the same
    /// diagnostic, with ordinary family text left untouched.
    #[test]
    fn font_line_escapes_bidi_controls() {
        let msg = font_line("\u{202e}Mono\u{2067}\u{61c}", "");
        assert_eq!(
            msg,
            "[ghostwave] font: \\u{202e}Mono\\u{2067}\\u{61c}"
        );
        assert_no_hostile_controls(&msg);
        assert_eq!(
            font_line("Noto Sans Mono", ""),
            "[ghostwave] font: Noto Sans Mono"
        );
    }

    /// Asserts that no raw Cc, DEL/C1 or bidi formatting control survived.
    fn assert_no_hostile_controls(text: &str) {
        let raw: Vec<char> = text
            .chars()
            .filter(|c| c.is_control() || is_bidi_control(*c))
            .collect();
        assert!(
            raw.is_empty(),
            "raw control(s) {raw:?} survived in {text:?}"
        );
    }
}
