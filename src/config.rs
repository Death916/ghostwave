//! Configuration loading from ~/.config/ghostwave/config.toml

use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Font family to use for terminal panes (defaults to bundled JetBrains Mono).
    pub font_family: Option<String>,
    /// Font size in points (scaled by DPI at runtime), clamped to 6..=72.
    #[serde(deserialize_with = "clamp_font_size")]
    pub font_size: f32,
    /// Built-in theme name, see theme.rs
    pub theme: String,
    /// Terminal scrollback lines per pane (or bytes if >= 1,000,000).
    pub scrollback: usize,
    /// Shell to spawn (defaults to $SHELL).
    pub shell: Option<String>,
    /// Padding around terminal cells in logical px, clamped to 0..=64.
    #[serde(deserialize_with = "clamp_spacing")]
    pub padding: f32,
    /// Row gap in px between terminal lines, clamped to 0..=64.
    #[serde(deserialize_with = "clamp_spacing")]
    pub row_gap: f32,
    /// Per-pane durable-session log cap in MiB, clamped to 0..=65536. Logs are
    /// front-truncated when they exceed this; raise it to keep more history,
    /// lower it to bound disk usage.
    #[serde(deserialize_with = "clamp_max_log_mb")]
    pub max_log_mb: u64,
    /// Terminal cursor visual style ("block", "bar", "beam", "underline", "hollow").
    pub cursor_style: Option<String>,
    /// Mode for dynamic pane and window title generation.
    pub dynamic_title: DynamicTitleMode,
    /// Formatting style for the pane's title band.
    pub pane_title_format: PaneTitleFormat,
    /// Living reactive sine-wave visualizer in the status bar.
    pub visual_wave: bool,
    /// Wave animation speed multiplier (default 1.0).
    pub wave_speed: f32,
    /// Wave amplitude multiplier (default 1.0).
    pub wave_amplitude: f32,
    /// AI assistant pane configuration (OpenAI-compatible chat completions).
    pub ai: AiConfig,
    /// Durable remote sessions (ghostd).
    pub remote: RemoteConfig,
}

/// Upper bound on [`Config::max_log_mb`]: 64 GiB per pane log, which keeps the
/// MiB-to-bytes conversion every caller does inside `u64`.
pub const MAX_LOG_MB: u64 = 64 * 1024;

/// Reads a number and holds it inside `lo..=hi`, so a nonsense value costs the
/// user that setting rather than the start (`NaN` clamps to `lo`).
fn clamped<'de, D, T>(deserializer: D, lo: T, hi: T) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + PartialOrd,
{
    let value = T::deserialize(deserializer)?;
    if value.partial_cmp(&lo).is_none_or(|o| o == std::cmp::Ordering::Less) {
        return Ok(lo);
    }
    if value.partial_cmp(&hi).is_some_and(|o| o == std::cmp::Ordering::Greater) {
        return Ok(hi);
    }
    Ok(value)
}

fn clamp_font_size<'de, D>(deserializer: D) -> std::result::Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    clamped(deserializer, 6.0, 72.0)
}

fn clamp_spacing<'de, D>(deserializer: D) -> std::result::Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    clamped(deserializer, 0.0, 64.0)
}

fn clamp_max_log_mb<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    clamped(deserializer, 0, MAX_LOG_MB)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    /// Auto-reconnect a dropped remote pane (bounded by the attempts below).
    pub auto_reconnect: bool,
    /// Max consecutive auto-reconnect attempts before dropping to manual.
    pub reconnect_attempts: u32,
    /// Initial reconnect delay in seconds (backoff caps at 15s).
    pub reconnect_delay_secs: u64,
    /// Where `ds <host>` opens: "own-session" (default) or "pane".
    pub durable_ssh_placement: DurablePlacement,
}

/// Where a durable `ds <host>` connection opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DurablePlacement {
    /// Today's behaviour: switch to (or create) the host's own `ssh-<host>` session.
    #[default]
    OwnSession,
    /// Stay in the session the workspace is in and add the attach tab there.
    Pane,
}

impl DurablePlacement {
    /// Parses the config spelling; anything unrecognised is `OwnSession`, so a
    /// typo in config.toml cannot stop the app from starting.
    pub fn from_config(raw: &str) -> Self {
        if raw == "pane" {
            Self::Pane
        } else {
            Self::OwnSession
        }
    }

    /// The config.toml / README spelling.
    pub fn config_name(self) -> &'static str {
        match self {
            Self::Pane => "pane",
            Self::OwnSession => "own-session",
        }
    }

    /// The palette spelling, e.g. `Durable SSH (ghostd, new pane): orac`.
    pub fn palette_label(self) -> &'static str {
        match self {
            Self::Pane => "new pane",
            Self::OwnSession => "own session",
        }
    }
}

impl<'de> Deserialize<'de> for DurablePlacement {
    /// Any string that is not exactly `"pane"` is `OwnSession`: the contract is
    /// that a typo in config.toml costs the user their placement, never the start.
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(DurablePlacement::from_config(&String::deserialize(deserializer)?))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    /// OpenAI-compatible API base URL, e.g. https://api.minimax.chat/v1
    pub base_url: String,
    /// Model name, e.g. MiniMax-M2
    pub model: String,
    /// Environment variable holding the API key.
    pub api_key_env: String,
    /// System prompt for the assistant.
    pub system_prompt: String,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.minimax.chat/v1".into(),
            model: "MiniMax-M2".into(),
            api_key_env: "MINIMAX_API_KEY".into(),
            system_prompt: "You are a helpful assistant embedded in a terminal app (ghostwave). Be concise; prefer short answers and code snippets.".into(),
        }
    }
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            auto_reconnect: true,
            reconnect_attempts: 5,
            reconnect_delay_secs: 3,
            durable_ssh_placement: DurablePlacement::OwnSession,
        }
    }
}

/// Mode for dynamic pane and window title generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DynamicTitleMode {
    /// Tracks foreground process and falls back to directory or OSC title.
    #[default]
    Process,
    /// Ignores foreground process inspection; honors only OSC escape sequences.
    OscOnly,
    /// Disables dynamic titles; preserves static index/name formatting.
    Off,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DynamicTitleValue {
    Bool(bool),
    Str(String),
}

impl<'de> Deserialize<'de> for DynamicTitleMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match DynamicTitleValue::deserialize(deserializer)? {
            DynamicTitleValue::Bool(true) => Ok(DynamicTitleMode::Process),
            DynamicTitleValue::Bool(false) => Ok(DynamicTitleMode::Off),
            DynamicTitleValue::Str(s) => match s.to_ascii_lowercase().as_str() {
                "process" => Ok(DynamicTitleMode::Process),
                "osc" | "osc_only" | "osc-only" => Ok(DynamicTitleMode::OscOnly),
                "off" | "false" | "none" => Ok(DynamicTitleMode::Off),
                _ => Ok(DynamicTitleMode::Process),
            },
        }
    }
}

/// Formatting style for the pane's title band.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PaneTitleFormat {
    /// Displays command name when running, directory or OSC title when idle.
    #[default]
    Process,
    /// Prioritizes current working directory over process name.
    Pwd,
    /// Combines process and working directory (`cmd (~/dir)`).
    Both,
}

impl<'de> Deserialize<'de> for PaneTitleFormat {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.to_ascii_lowercase().as_str() {
            "pwd" | "cwd" | "dir" => Ok(PaneTitleFormat::Pwd),
            "both" => Ok(PaneTitleFormat::Both),
            _ => Ok(PaneTitleFormat::Process),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            font_family: None,
            font_size: 12.0,
            theme: "tokyonight".into(),
            scrollback: 10_000,
            shell: None,
            padding: 6.0,
            row_gap: 4.0,
            max_log_mb: 32,
            cursor_style: None,
            dynamic_title: DynamicTitleMode::Process,
            pane_title_format: PaneTitleFormat::Process,
            visual_wave: true,
            wave_speed: 1.0,
            wave_amplitude: 1.0,
            ai: AiConfig::default(),
            remote: RemoteConfig::default(),
        }
    }
}

impl Config {
    /// Loads `config.toml`, writing a commented default file the first time.
    ///
    /// A file that will not parse costs the user their settings, not the start:
    /// the defaults are used and the error is reported on stderr.
    pub fn load() -> Self {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(contents) => match toml::from_str(&contents) {
                Ok(cfg) => cfg,
                Err(e) => {
                    eprintln!("ghostwave: failed to parse {}: {e}", path.display());
                    Self::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Self::write_default(&path);
                Self::default()
            }
            Err(_) => Self::default(),
        }
    }

    /// Writes [`DEFAULT_CONFIG`] to `path`, creating the directory, and reports
    /// a failure without failing the start.
    fn write_default(path: &std::path::Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(path, DEFAULT_CONFIG) {
            eprintln!("ghostwave: could not create {}: {e}", path.display());
        }
    }

    pub fn path() -> PathBuf {
        let base = std::env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                std::env::var("HOME")
                    .map(|h| PathBuf::from(h).join(".config"))
                    .unwrap_or_default()
            });
        base.join("ghostwave").join("config.toml")
    }
}

/// What a first run writes to `config.toml`: every field this build reads, at
/// its default, with the values that are worth explaining commented above them.
pub const DEFAULT_CONFIG: &str = r#"# ghostwave configuration. Every key is optional; this file is written with the
# defaults on first run, and unknown keys are ignored.

# font_family = "JetBrains Mono"   # any system font; defaults to the bundled face
font_size = 12.0                   # points, clamped to 6..=72
theme = "tokyonight"
scrollback = 10000                 # lines per pane
max_log_mb = 32                    # per-pane session log cap, clamped to 65536
padding = 6.0                      # cell padding, clamped to 0..=64
row_gap = 4.0                      # row gap, clamped to 0..=64
# shell = "/bin/fish"              # defaults to $SHELL
# cursor_style = "block"           # "block", "bar", "beam", "underline", "hollow"

visual_wave = true
wave_speed = 1.0
wave_amplitude = 1.0

[ai]
base_url = "https://api.minimax.chat/v1"
model = "MiniMax-M2"
api_key_env = "MINIMAX_API_KEY"

[remote]
auto_reconnect = true
reconnect_attempts = 5
reconnect_delay_secs = 3
durable_ssh_placement = "own-session"   # or "pane"
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_toml(s: &str) -> Config {
        toml::from_str(s).expect("test toml should parse")
    }

    #[test]
    fn defaults_when_empty() {
        let cfg: Config = parse_toml("");
        assert!((cfg.font_size - 12.0).abs() < 1e-6);
        assert_eq!(cfg.theme, "tokyonight");
        assert_eq!(cfg.scrollback, 10_000);
        assert_eq!(cfg.padding, 6.0);
        assert_eq!(cfg.row_gap, 4.0);
        assert_eq!(cfg.max_log_mb, 32);
        assert!(cfg.visual_wave);
        assert!((cfg.wave_speed - 1.0).abs() < 1e-6);
        assert!((cfg.wave_amplitude - 1.0).abs() < 1e-6);
        assert!(cfg.shell.is_none());
        assert!(cfg.font_family.is_none());
    }

    #[test]
    fn partial_override_keeps_defaults() {
        let cfg = parse_toml("font_size = 15.0\ntheme = \"dracula\"\n");
        assert!((cfg.font_size - 15.0).abs() < 1e-6);
        assert_eq!(cfg.theme, "dracula");
        assert_eq!(cfg.scrollback, 10_000, "unspecified field keeps default");
        assert_eq!(cfg.max_log_mb, 32);
        assert!(cfg.visual_wave);
    }

    #[test]
    fn bad_toml_falls_back_to_default_via_load_path() {
        let res: Result<Config, _> = toml::from_str("font_size = \"not-a-number\"");
        assert!(res.is_err(), "invalid type should fail to parse: {res:?}");
        assert!(res.unwrap_err().to_string().contains("font_size"), "error should mention the bad field");
        // Config::load's fallback is Default — verify defaults are sane independently
        let def = Config::default();
        assert!((def.font_size - 12.0).abs() < 1e-6);
        assert_eq!(def.scrollback, 10_000);
        assert_eq!(def.theme, "tokyonight");
        assert!(def.visual_wave);
    }

    #[test]
    fn all_fields_parse() {
        let cfg = parse_toml(
            r#"
            font_family = "Fira Code"
            font_size = 13.5
            theme = "nord"
            scrollback = 5000
            shell = "/bin/fish"
            padding = 8.0
            row_gap = 2.0
            max_log_mb = 64
            cursor_style = "beam"
            visual_wave = false
            wave_speed = 1.5
            wave_amplitude = 0.8
            [remote]
            auto_reconnect = false
            reconnect_attempts = 2
            reconnect_delay_secs = 10
            [ai]
            base_url = "https://example.com/v1"
            model = "test-model"
            api_key_env = "TEST_KEY"
            system_prompt = "hello"
        "#,
        );
        assert_eq!(cfg.font_family.as_deref(), Some("Fira Code"));
        assert!((cfg.font_size - 13.5).abs() < 1e-6);
        assert_eq!(cfg.theme, "nord");
        assert_eq!(cfg.scrollback, 5000);
        assert_eq!(cfg.shell.as_deref(), Some("/bin/fish"));
        assert!((cfg.padding - 8.0).abs() < 1e-6);
        assert!((cfg.row_gap - 2.0).abs() < 1e-6);
        assert_eq!(cfg.max_log_mb, 64);
        assert_eq!(cfg.cursor_style.as_deref(), Some("beam"));
        assert!(!cfg.visual_wave);
        assert!((cfg.wave_speed - 1.5).abs() < 1e-6);
        assert!((cfg.wave_amplitude - 0.8).abs() < 1e-6);
        assert!(!cfg.remote.auto_reconnect);
        assert_eq!(cfg.remote.reconnect_attempts, 2);
        assert_eq!(cfg.remote.reconnect_delay_secs, 10);
        assert_eq!(cfg.ai.base_url, "https://example.com/v1");
        assert_eq!(cfg.ai.model, "test-model");
        assert_eq!(cfg.ai.api_key_env, "TEST_KEY");
        assert_eq!(cfg.ai.system_prompt, "hello");
    }

    #[test]
    fn config_clamps_invalid_numeric_fields() {
        let cfg = parse_toml(
            "font_size = -5.0\npadding = 400.0\nrow_gap = -2.0\nmax_log_mb = 99999999999999999\n",
        );
        assert_eq!(cfg.font_size, 6.0, "the font size is clamped up to its floor");
        assert_eq!(cfg.padding, 64.0, "padding is clamped down to its ceiling");
        assert_eq!(cfg.row_gap, 0.0, "the row gap is clamped up to zero");
        assert_eq!(cfg.max_log_mb, 64 * 1024, "the log cap is bounded");
        assert!(
            cfg.max_log_mb.checked_mul(1024 * 1024).is_some(),
            "and its byte count cannot overflow"
        );
    }

    #[test]
    fn durable_ssh_placement_defaults_to_own_session() {
        let empty = parse_toml("");
        assert_eq!(empty.remote.durable_ssh_placement, DurablePlacement::OwnSession);
        assert_eq!(RemoteConfig::default().durable_ssh_placement, DurablePlacement::OwnSession);

        let existing_block = parse_toml("[remote]\nauto_reconnect = false\n");
        assert_eq!(
            existing_block.remote.durable_ssh_placement,
            DurablePlacement::OwnSession,
            "a [remote] block written before the key existed keeps today's behaviour"
        );
        assert!(!existing_block.remote.auto_reconnect, "and its other keys still apply");
    }

    #[test]
    fn durable_ssh_placement_parses_pane() {
        let cfg = parse_toml("[remote]\ndurable_ssh_placement = \"pane\"\n");
        assert_eq!(cfg.remote.durable_ssh_placement, DurablePlacement::Pane);
        assert_eq!(DurablePlacement::Pane.config_name(), "pane");
        assert_eq!(DurablePlacement::OwnSession.config_name(), "own-session");
    }

    #[test]
    fn an_unknown_durable_ssh_placement_falls_back() {
        let parsed: Result<Config, _> = toml::from_str("[remote]\ndurable_ssh_placement = \"sideways\"");
        let cfg = parsed.expect("an unknown placement must not fail the whole config");
        assert_eq!(cfg.remote.durable_ssh_placement, DurablePlacement::OwnSession);
    }

    #[test]
    fn path_respects_xdg_config_home() {
        // Directly test the path-resolution logic without relying on process-global
        // env mutation (which races under parallel test execution). Reproduce
        // Config::path's logic with explicit inputs.
        fn path_for(xdg: Option<&str>, home: Option<&str>) -> PathBuf {
            let base = xdg
                .map(PathBuf::from)
                .unwrap_or_else(|| home.map(|h| PathBuf::from(h).join(".config")).unwrap_or_default());
            base.join("ghostwave").join("config.toml")
        }
        assert_eq!(path_for(Some("/tmp/xdg-test-123"), Some("/tmp/home")), PathBuf::from("/tmp/xdg-test-123/ghostwave/config.toml"));
        assert_eq!(path_for(None, Some("/tmp/home-test-456")), PathBuf::from("/tmp/home-test-456/.config/ghostwave/config.toml"));
        assert_eq!(path_for(None, None), PathBuf::from("ghostwave/config.toml"));
        // And the real Config::path agrees when XDG_CONFIG_HOME is set (best-effort, no mutation)
        if std::env::var("XDG_CONFIG_HOME").is_ok() {
            let p = Config::path();
            assert!(p.ends_with("ghostwave/config.toml"), "Config::path should end with ghostwave/config.toml, got {p:?}");
        }
    }
}
