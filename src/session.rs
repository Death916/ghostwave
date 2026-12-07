//! Durable sessions (waveterm/zellij-style): every pane's pty output is
//! tee'd to a log file; sessions are NAMED and saved as JSON under
//! ~/.local/share/ghostwave/sessions/<name>.json. The app runs inside one
//! session (default: "default"); Ctrl+o → session mode → `w` opens the
//! session manager (switch/new/rename/delete). Switching sessions replaces
//! the current tabs and replays the saved pane logs, restoring screen AND
//! scrollback.
//!
//! Design decisions:
//! - ALL panes log (cheap; the whole session is saved, no per-tab opt-in).
//! - Logs are raw pty bytes, replayed with vt_write. Exact restoration.
//! - Log cap: config max_log_mb per pane; when exceeded the log is truncated
//!   at the front — the restored terminal then shows the tail, and the screen
//!   may start mid-state. (Checkpointing the screen state would require
//!   Format::Full which libghostty-vt 0.2.1 does not expose.)
//! - Old logs (panes that no longer exist in ANY session) are pruned at save.
//! - Legacy single session.json is migrated to sessions/default.json.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct SessionState {
    pub tabs: Vec<TabState>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct TabState {
    pub name: String,
    pub panes: Vec<PaneState>,
    /// Layout tree (pane ids reference `panes`). Absent in old files →
    /// single-pane layout on restore.
    pub root: Option<crate::layout::Node>,
    /// Floating panes (zellij style). Absent in old files → none.
    #[serde(default)]
    pub floating: Vec<FloatingPaneState>,
}

/// A floating pane's persisted state: pane id (remapped at save), overlay
/// position/size in CELLS (grid-independent), its tree origin, and whether
/// it is hidden (bg pane).
#[derive(Serialize, Deserialize, Clone)]
pub struct FloatingPaneState {
    pub pane: usize,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    #[serde(default)]
    pub origin: Option<crate::layout::FloatOrigin>,
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct PaneState {
    pub program: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    /// Durable remote binding (ssh+ghostd). Present = restore the pane
    /// DISCONNECTED (no auto-connect; the user connects or reconnects).
    #[serde(default)]
    pub remote: Option<crate::term::RemoteSpec>,
    /// Log filename (relative to the session dir).
    pub log: String,
}

/// ~/.local/share/ghostwave (XDG_DATA_HOME aware).
pub fn dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME").unwrap_or_default();
            PathBuf::from(home).join(".local/share")
        });
    base.join("ghostwave")
}

pub fn sessions_dir() -> PathBuf {
    dir().join("sessions")
}

pub fn session_path(name: &str) -> PathBuf {
    // Names come from user input; sanitize to a safe filename.
    let safe: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    sessions_dir().join(format!("{safe}.json"))
}

/// Last-used session name marker.
pub fn last_session_path() -> PathBuf {
    dir().join("last_session")
}

pub fn last_session() -> String {
    std::fs::read_to_string(last_session_path())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".into())
}

pub fn set_last_session(name: &str) {
    let _ = std::fs::create_dir_all(dir());
    let _ = std::fs::write(last_session_path(), name);
}

/// Sorted names of saved sessions (excluding empty).
pub fn list_sessions() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(sessions_dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".json") {
                out.push(stem.to_string());
            }
        }
    }
    out.sort();
    out
}

pub fn pane_log_path(name: &str) -> PathBuf {
    dir().join("panes").join(name)
}

/// Migrate the legacy single session.json → sessions/default.json.
fn migrate_legacy() {
    let legacy = dir().join("session.json");
    if legacy.exists() && !session_path("default").exists() {
        let _ = std::fs::create_dir_all(sessions_dir());
        if let Ok(bytes) = std::fs::read(&legacy) {
            let _ = std::fs::write(session_path("default"), bytes);
        }
        let _ = std::fs::remove_file(&legacy);
    }
}

pub fn load(name: &str) -> Option<SessionState> {
    migrate_legacy();
    let bytes = std::fs::read(session_path(name)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// What a saved session's panes say about how its connection was made: a
/// durable (ghostd-bound) remote pane, a plain `ssh` one, or neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteKind {
    /// At least one pane carries a [`RemoteSpec`](crate::term::RemoteSpec).
    Durable,
    /// No durable pane, but some pane runs the `ssh` program (what a plain
    /// `ssh <host>` connection spawns).
    PlainSsh,
}

/// The remote kind of the session saved under `name`.
///
/// A durable pane wins over a plain one, so a session that holds both is
/// `Durable`. `None` when no pane is either, and for a session that does not
/// load.
pub fn remote_kind(name: &str) -> Option<RemoteKind> {
    let session = load(name)?;
    let mut plain = false;
    for tab in &session.tabs {
        for pane in &tab.panes {
            if pane.remote.is_some() {
                return Some(RemoteKind::Durable);
            }
            if pane.program.as_deref() == Some("ssh") {
                plain = true;
            }
        }
    }
    if plain {
        Some(RemoteKind::PlainSsh)
    } else {
        None
    }
}

/// Whether any pane in the session is a durable remote (ssh) connection —
/// used by the session manager to show a durable marker.
pub fn has_remote(name: &str) -> bool {
    remote_kind(name) == Some(RemoteKind::Durable)
}

/// All durable remote (host, daemon-session) pairs in a saved session —
/// used by the session manager's kill action.
pub fn remote_specs(name: &str) -> Vec<(String, String)> {
    let Some(s) = load(name) else { return vec![] };
    let mut v = Vec::new();
    for t in &s.tabs {
        for p in &t.panes {
            if let Some(r) = &p.remote {
                v.push((r.host.clone(), r.session.clone()));
            }
        }
    }
    v
}

/// Every durable remote (host, daemon-session) pair across ALL saved sessions,
/// in session-name order — the palette's inventory of durable targets.
///
/// A host bound by several sessions appears once per session; the caller
/// dedupes by host the way the session manager's kill path does.
pub fn all_remote_specs() -> Vec<(String, String)> {
    let mut specs = Vec::new();
    for name in list_sessions() {
        specs.extend(remote_specs(&name));
    }
    specs
}

/// The saved session whose pane list holds a durable binding for `host`, by
/// session name.
///
/// Built on [`list_sessions`] + [`remote_specs`], so the evidence is the saved
/// session file: a session that is parked or closed still counts as bound,
/// because there is no cross-window live pane registry. When several saved
/// sessions bind the same host, the first in name order wins — the same order
/// [`all_remote_specs`] reports. `None` when no saved session binds `host`.
pub fn session_of_host(host: &str) -> Option<String> {
    list_sessions()
        .into_iter()
        .find(|name| remote_specs(name).iter().any(|(bound, _)| bound == host))
}

/// True when EVERY pane in the saved session is a durable remote pane —
/// a pure `ds` session, safe to delete wholesale after killing its
/// daemons (mixed sessions keep their local tabs).
pub fn is_pure_remote(name: &str) -> bool {
    load(name).is_some_and(|s| {
        !s.tabs.is_empty()
            && s.tabs.iter().all(|t| {
                !t.panes.is_empty() && t.panes.iter().all(|p| p.remote.is_some())
            })
    })
}

pub fn save(name: &str, state: &SessionState) {
    let _ = std::fs::create_dir_all(sessions_dir());
    match serde_json::to_string_pretty(state) {
        Ok(json) => {
            let _ = std::fs::write(session_path(name), json);
            prune_logs();
        }
        Err(e) => eprintln!("ghostwave: session save failed: {e}"),
    }
}

pub fn delete(name: &str) {
    let _ = std::fs::remove_file(session_path(name));
    if last_session() == name {
        let _ = std::fs::remove_file(last_session_path());
    }
    prune_logs();
}

/// Rename a saved session (preserving its pane log references).
pub fn rename(old: &str, new: &str) {
    if old == new {
        return;
    }
    if let Some(state) = load(old) {
        save(new, &state);
    }
    let _ = std::fs::remove_file(session_path(old));
    if last_session() == old {
        set_last_session(new);
    }
}

/// Delete pane logs not referenced by ANY saved session.
fn prune_logs() {
    migrate_legacy();
    let panes_dir = dir().join("panes");
    let Ok(entries) = std::fs::read_dir(&panes_dir) else {
        return;
    };
    let mut live: std::collections::HashSet<String> = std::collections::HashSet::new();
    for name in list_sessions() {
        if let Some(state) = load(&name) {
            for tab in &state.tabs {
                for p in &tab.panes {
                    live.insert(p.log.clone());
                }
            }
        }
    }
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str().map(String::from) {
            if !live.contains(&name) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Open (create) a pane log file with a unique name.
pub fn open_pane_log() -> std::io::Result<(String, std::fs::File)> {
    let panes_dir = dir().join("panes");
    std::fs::create_dir_all(&panes_dir)?;
    for _ in 0..100 {
        let name = format!(
            "pane-{}-{}.log",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let path = panes_dir.join(&name);
        match std::fs::OpenOptions::new().create_new(true).append(true).open(&path) {
            Ok(f) => return Ok((name, f)),
            Err(_) => continue, // collision; retry
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate pane log name",
    ))
}

#[derive(Debug)]
enum LogMsg {
    Write(Vec<u8>),
    Seed(Vec<u8>),
    Truncate(u64),
    Flush,
}

/// Asynchronous background worker for durable session logging.
/// Eliminates all disk write and truncation latency from the terminal UI thread.
pub struct AsyncPaneLog {
    pub name: String,
    tx: std::sync::mpsc::SyncSender<LogMsg>,
    cap: u64,
    written_bytes: u64,
}

impl AsyncPaneLog {
    pub fn open(log_cap_bytes: u64) -> Option<Self> {
        let (name, file) = open_pane_log().ok()?;
        let (tx, rx) = std::sync::mpsc::sync_channel(512);
        let path = pane_log_path(&name);

        std::thread::Builder::new()
            .name(format!("pane-log-{}", name))
            .spawn(move || {
                use std::io::Write;
                let mut writer = std::io::BufWriter::with_capacity(65536, file);

                while let Ok(msg) = rx.recv() {
                    match msg {
                        LogMsg::Write(data) => {
                            let _ = writer.write_all(&data);
                        }
                        LogMsg::Seed(data) => {
                            let _ = writer.write_all(&data);
                            let _ = writer.flush();
                        }
                        LogMsg::Truncate(cap) => {
                            let _ = writer.flush();
                            truncate_log_front(&path, cap);
                            if let Ok(f) = std::fs::OpenOptions::new().append(true).open(&path) {
                                writer = std::io::BufWriter::with_capacity(65536, f);
                            }
                        }
                        LogMsg::Flush => {
                            let _ = writer.flush();
                        }
                    }
                }
                let _ = writer.flush();
            })
            .ok()?;

        Some(Self {
            name,
            tx,
            cap: log_cap_bytes.max(1024),
            written_bytes: 0,
        })
    }

    #[inline]
    pub fn write(&mut self, data: &[u8]) {
        self.written_bytes += data.len() as u64;
        let _ = self.tx.try_send(LogMsg::Write(data.to_vec()));
        const HYSTERESIS_BYTES: u64 = 2 * 1024 * 1024;
        if self.written_bytes > self.cap.saturating_add(HYSTERESIS_BYTES) {
            let _ = self.tx.send(LogMsg::Truncate(self.cap));
            self.written_bytes = self.cap;
        }
    }

    pub fn seed(&mut self, data: &[u8]) {
        self.written_bytes += data.len() as u64;
        let _ = self.tx.send(LogMsg::Seed(data.to_vec()));
    }

    pub fn flush(&self) {
        let _ = self.tx.send(LogMsg::Flush);
    }
}

/// Truncate a log from the front (keeps only the last `keep` bytes).
/// Returns the bytes to replay (the retained tail).
pub fn truncate_log_front(path: &PathBuf, keep: u64) -> Vec<u8> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Vec::new();
    };
    let len = meta.len();
    if len <= keep {
        return Vec::new();
    }
    // Read the tail, rewrite the file with just the tail.
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    use std::io::{Read, Seek, SeekFrom};
    let _ = f.seek(SeekFrom::Start(len - keep));
    let mut tail = Vec::with_capacity(keep as usize);
    let _ = f.read_to_end(&mut tail);
    let _ = std::fs::write(path, &tail);
    tail
}

/// Most bytes of a pane's saved log that a restore paints into the terminal.
///
/// A remote pane's daemon can never replay more than `ghostd::REPLAY_TAIL_BYTES`
/// (256 KiB), and the pane log holds a copy of that replay per reconnect, so
/// painting more of it is redundant screen updates on the UI thread.
pub const RESTORE_REPLAY_BYTES: u64 = 256 * 1024;

/// Replay a pane's logged pty output into a fresh terminal (restores the
/// screen AND scrollback). Oversized logs are truncated at the front first
/// (cap in bytes) — that is retention, and it is unchanged. At most the last
/// `replay_cap_bytes` of the retained data is painted, so one restore can never
/// push more screen updates than one daemon replay can carry. Returns the whole
/// retained data (caller seeds the new pane's log with them so history survives
/// further restarts).
///
/// The paint starts at an arbitrary byte when the log is larger than the window;
/// a sequence cut in half there is one ignored escape, the same trade
/// `ghostd::replay_tail` makes.
pub fn replay_pane_log(
    name: &str,
    term: &mut libghostty_vt::Terminal<'_, '_>,
    cap_bytes: u64,
    replay_cap_bytes: u64,
) -> Vec<u8> {
    let path = pane_log_path(name);
    let data = match std::fs::read(&path) {
        Ok(d) if d.len() as u64 > cap_bytes => truncate_log_front(&path, cap_bytes),
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let window = data.len().saturating_sub(replay_cap_bytes as usize);
    for chunk in data[window..].chunks(16384) {
        let _ = term.vt_write(chunk);
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SESS_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn unique_sess(prefix: &str) -> String {
        let n = SESS_COUNTER.fetch_add(1, Ordering::SeqCst);
        format!("{prefix}-{}-{}", std::process::id(), n)
    }

    #[test]
    fn save_load_roundtrip() {
        let name = unique_sess("test-sess-rt");
        let state = SessionState {
            tabs: vec![TabState {
                name: "work".into(),
                panes: vec![PaneState {
                    program: None,
                    args: vec![],
                    cwd: Some("/home/user".into()),
                    remote: None,
                    log: "pane-test.log".into(),
                }],
                root: Some(crate::layout::Node::Leaf { pane: 0 }),
                floating: vec![],
            }],
        };
        save(&name, &state);
        let loaded = load(&name).expect("session should reload");
        assert_eq!(loaded.tabs.len(), 1);
        assert_eq!(loaded.tabs[0].name, "work");
        assert_eq!(loaded.tabs[0].panes[0].cwd.as_deref(), Some("/home/user"));
        assert_eq!(loaded.tabs[0].panes[0].log, "pane-test.log");
        assert!(loaded.tabs[0].root.is_some(), "layout root should survive roundtrip");
        assert!(list_sessions().iter().any(|s| s == &name), "saved session should appear in list");
        // multi-tab roundtrip
        let name2 = unique_sess("test-sess-multi");
        let state2 = SessionState {
            tabs: vec![
                TabState { name: "a".into(), panes: vec![PaneState { program: Some("/bin/sh".into()), args: vec!["-c".into()], cwd: None, remote: None, log: "l1".into() }], root: None, floating: vec![] },
                TabState { name: "b".into(), panes: vec![PaneState { program: None, args: vec![], cwd: None, remote: None, log: "l2".into() }], root: None, floating: vec![] },
            ],
        };
        save(&name2, &state2);
        let loaded2 = load(&name2).unwrap();
        assert_eq!(loaded2.tabs.len(), 2);
        assert_eq!(loaded2.tabs[1].name, "b");
        delete(&name);
        delete(&name2);
        assert!(!session_path(&name).exists(), "deleted session file should be gone");
        assert!(!session_path(&name2).exists());
    }

    #[test]
    fn truncate_keeps_tail() {
        let dir = dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("trunc-test-{}-{}.log", std::process::id(), SESS_COUNTER.fetch_add(1, Ordering::SeqCst)));
        let big = vec![b'x'; 100_000];
        std::fs::write(&path, &big).unwrap();
        let tail = truncate_log_front(&path, 10_000);
        assert_eq!(tail.len(), 10_000);
        assert!(tail.iter().all(|&b| b == b'x'), "tail should be all x's");
        assert!(std::fs::metadata(&path).unwrap().len() <= 10_000);
        assert_eq!(std::fs::read(&path).unwrap(), tail, "file should now equal the returned tail");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn truncate_under_cap_is_noop() {
        let dir = dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("trunc-noop-{}-{}.log", std::process::id(), SESS_COUNTER.fetch_add(1, Ordering::SeqCst)));
        let small = b"hello".to_vec();
        std::fs::write(&path, &small).unwrap();
        let tail = truncate_log_front(&path, 10_000);
        assert!(tail.is_empty(), "under-cap should return empty (no truncation needed)");
        assert_eq!(std::fs::read(&path).unwrap(), small, "file should be untouched");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn session_path_sanitizes() {
        // Slashes and dots become underscores, so path traversal is blocked
        let p2 = session_path("a/b");
        assert!(p2.file_name().unwrap().to_string_lossy().contains("a_b"), "slash should become underscore, got {:?}", p2);
        assert!(p2.to_string_lossy().ends_with(".json"));
        let p3 = session_path("../../etc/passwd");
        let fname = p3.file_name().unwrap().to_string_lossy();
        assert!(!fname.contains('/'), "filename should not contain slash, got {fname:?}");
        assert!(!fname.contains(".."), "filename should not contain .. traversal");
        // stays under sessions_dir
        assert!(p3.starts_with(sessions_dir()), "sanitized path should stay under sessions dir, got {p3:?}");
    }

    #[test]
    fn load_missing_returns_none() {
        let name = unique_sess("does-not-exist-zzz");
        assert!(load(&name).is_none(), "missing session should be None");
    }

    /// Saves a one-pane session under `name`; the caller deletes it.
    fn save_one_pane(name: &str, program: Option<&str>, remote: Option<crate::term::RemoteSpec>) {
        let state = SessionState {
            tabs: vec![TabState {
                name: "remote".into(),
                panes: vec![PaneState {
                    program: program.map(String::from),
                    args: vec![],
                    cwd: None,
                    remote,
                    log: format!("{name}.log"),
                }],
                root: None,
                floating: vec![],
            }],
        };
        save(name, &state);
    }

    fn durable_spec(host: &str) -> crate::term::RemoteSpec {
        crate::term::RemoteSpec {
            host: host.to_string(),
            session: format!("ghostwave-{host}"),
        }
    }

    #[test]
    fn a_durable_pane_makes_the_session_durable() {
        let name = unique_sess("test-kind-durable");
        save_one_pane(&name, Some("ssh"), Some(durable_spec("prod")));
        assert_eq!(remote_kind(&name), Some(RemoteKind::Durable));
        assert!(has_remote(&name), "a durable pane is a remote binding");
        delete(&name);
    }

    #[test]
    fn a_plain_ssh_pane_is_ssh_and_not_durable() {
        let name = unique_sess("test-kind-plain");
        save_one_pane(&name, Some("ssh"), None);
        assert_eq!(remote_kind(&name), Some(RemoteKind::PlainSsh));
        assert!(!has_remote(&name), "a plain ssh pane has no daemon binding");
        delete(&name);
    }

    #[test]
    fn neither_pane_kind_is_neither() {
        let name = unique_sess("test-kind-none");
        save_one_pane(&name, None, None);
        assert_eq!(remote_kind(&name), None, "a local shell is neither kind");
        assert!(!has_remote(&name));
        let missing = unique_sess("test-kind-missing");
        assert_eq!(remote_kind(&missing), None, "a session that does not load is neither");
        delete(&name);
    }

    #[test]
    fn all_remote_specs_lists_a_durable_binding() {
        // The real data dir may hold the owner's sessions, so this asserts
        // membership, never list equality.
        let name = unique_sess("test-all-specs");
        save_one_pane(&name, Some("ssh"), Some(durable_spec("all-specs-host")));
        assert!(
            all_remote_specs().contains(&("all-specs-host".to_string(), "ghostwave-all-specs-host".to_string())),
            "the durable binding of a saved session is listed"
        );
        delete(&name);
        assert!(
            !all_remote_specs().contains(&("all-specs-host".to_string(), "ghostwave-all-specs-host".to_string())),
            "the binding is gone once the session is deleted"
        );
    }

    #[test]
    fn a_saved_session_is_found_by_the_host_it_binds() {
        let host = unique_sess("bound-host");
        let name = unique_sess("test-session-of-host");
        let unbound = unique_sess("test-unbound-host");
        save_one_pane(&name, Some("ssh"), Some(durable_spec(&host)));
        assert_eq!(
            session_of_host(&host).as_deref(),
            Some(name.as_str()),
            "the session whose saved pane list binds the host is named"
        );
        assert_eq!(
            session_of_host(&unbound),
            None,
            "a host no saved session binds belongs to nobody"
        );
        delete(&name);
        assert_eq!(
            session_of_host(&host),
            None,
            "a deleted session no longer holds its binding"
        );
    }

    #[test]
    fn a_mixed_session_is_not_pure_remote() {
        let name = unique_sess("test-mixed-purity");
        let host = unique_sess("mixed-host");
        let pane = |remote: Option<crate::term::RemoteSpec>, program: Option<&str>, log: String| PaneState {
            program: program.map(String::from),
            args: vec![],
            cwd: None,
            remote,
            log,
        };
        let state = SessionState {
            tabs: vec![TabState {
                name: "mixed".into(),
                panes: vec![
                    pane(Some(durable_spec(&host)), Some("ssh"), format!("{name}-0.log")),
                    pane(None, None, format!("{name}-1.log")),
                ],
                root: None,
                floating: vec![],
            }],
        };
        save(&name, &state);
        assert_eq!(
            remote_kind(&name),
            Some(RemoteKind::Durable),
            "the durable pane still badges the session"
        );
        assert!(
            !is_pure_remote(&name),
            "a session holding a durable pane and a local pane is not pure-remote, so k cannot delete it"
        );
        assert_eq!(
            remote_specs(&name),
            vec![(host.clone(), format!("ghostwave-{host}"))],
            "only the durable pane is a binding, and the kill path still sees it"
        );
        delete(&name);
        assert!(!is_pure_remote(&name), "no file is neither pure nor deletable");
    }

    /// Everything the terminal currently holds, read back as text.
    fn painted_text(term: &mut libghostty_vt::Terminal<'_, '_>) -> String {
        let selection = term
            .select_all()
            .expect("select_all")
            .expect("a terminal with content has a selection");
        term.set_selection(Some(&selection))
            .expect("the selection is installed");
        let opts = libghostty_vt::selection::FormatOptions::new()
            .with_trim(true)
            .with_unwrap(true);
        let bytes = term
            .format_selection_alloc(None, opts)
            .expect("the selection formats")
            .expect("the selection is not empty");
        String::from_utf8_lossy(bytes.as_ref()).into_owned()
    }

    /// A pane log of `blocks` blocks of exactly 256 KiB, each closed by
    /// `BLOCK-<n>-END` and otherwise filled with an SGR sequence that paints no
    /// cells. Returns its path; the caller deletes it.
    ///
    /// The filler is why this fixture can see the cap at all: libghostty-vt keeps a
    /// fixed budget of historical rows (measured on 0.2.2 at 80x24: ~890 rows,
    /// whatever `max_scrollback` asks for), so a text-filled 1 MiB log loses its
    /// oldest block to scrollback retention and "the oldest block is not painted"
    /// would hold whether or not the cap exists. SGR costs no cells, so the whole
    /// log stays readable and the assertion measures the paint.
    fn write_blocked_pane_log(name: &str, blocks: u32) -> std::path::PathBuf {
        let path = pane_log_path(name);
        std::fs::create_dir_all(path.parent().expect("panes/")).expect("the panes dir is created");
        let sgr = b"\x1b[38;5;214m"; // 10 bytes, paints nothing
        let mut log: Vec<u8> = Vec::with_capacity(blocks as usize * 256 * 1024);
        for block in 0..blocks {
            let target = log.len() + 256 * 1024;
            let marker = format!("BLOCK-{block}-END\r\n");
            let body = target - marker.len();
            while log.len() + sgr.len() <= body {
                log.extend_from_slice(sgr);
            }
            while log.len() < body {
                log.push(b' '); // fewer than 10 cells: keeps the block exactly 256 KiB
            }
            log.extend_from_slice(marker.as_bytes());
            assert_eq!(log.len(), target, "each block is exactly 256 KiB");
        }
        std::fs::write(&path, &log).expect("the pane log is written");
        path
    }

    #[test]
    fn a_restore_paints_at_most_the_daemon_window() {
        let name = unique_sess("test-restore-replay");
        let log_name = format!("{name}.log");
        // The panes dir is shared with every other test in this module, and `save` and
        // `delete` prune any log no saved session references. A session that names the
        // log keeps a concurrent prune away from it.
        save_one_pane(&name, None, None);
        let path = write_blocked_pane_log(&log_name, 4);

        // `max_scrollback` is a byte budget (~890 rows at 80x24 on libghostty-vt 0.2.2),
        // not a row count — but the SGR filler paints no cells, so the whole log stays
        // readable and a missing marker means "not painted", never "scrolled out".
        let mut term = libghostty_vt::Terminal::new(libghostty_vt::TerminalOptions {
            cols: 80,
            rows: 24,
            max_scrollback: 40_000,
        })
        .expect("a terminal");

        let seed = replay_pane_log(&log_name, &mut term, 32 * 1024 * 1024, RESTORE_REPLAY_BYTES);
        assert_eq!(
            seed.len(),
            1024 * 1024,
            "the whole log is still retained, only the paint is capped"
        );
        let text = painted_text(&mut term);
        let _ = std::fs::remove_file(&path);
        delete(&name);

        assert!(
            text.contains("BLOCK-3-END"),
            "the newest window is painted ({} chars painted)",
            text.len()
        );
        assert!(
            !text.contains("BLOCK-2-END"),
            "only the last {RESTORE_REPLAY_BYTES} bytes are painted"
        );
        assert!(
            !text.contains("BLOCK-1-END"),
            "nor the second block: uncapped, this paint is 4x one daemon replay"
        );
        assert!(!text.contains("BLOCK-0-END"), "nor the oldest block");
    }

    #[test]
    fn a_paint_of_the_measured_shape_is_accepted() {
        // The shape of the owner's real log (PLAN.md S0): ~1 escape per 10 bytes, most
        // of them SGR, plus absolute cursor moves, erase-line, CR without LF, and one
        // very long line — the parser must swallow it, not just the filler text.
        let name = unique_sess("test-restore-shape");
        let log_name = format!("{name}.log");
        save_one_pane(&name, None, None); // keeps a concurrent prune off the log
        let path = pane_log_path(&log_name);
        std::fs::create_dir_all(path.parent().expect("panes/")).expect("the panes dir is created");
        let mut log: Vec<u8> = Vec::with_capacity(220 * 1024);
        let mut csi = 0usize;
        for row in 0..888 {
            log.extend_from_slice(b"\x1b[H\x1b[2K"); // cursor home, erase line
            csi += 2;
            for slot in 0..20 {
                log.extend_from_slice(format!("\x1b[38;5;{}m", 16 + slot).as_bytes());
                csi += 1;
            }
            log.extend_from_slice(b"0123456789abcdef\r"); // a CR without a LF
            log.extend_from_slice(b"\x1b[0m");
            csi += 1;
            if row == 400 {
                // the measured log's longest line is 23.5 KB
                for _ in 0..(23 * 1024 / 8) {
                    log.extend_from_slice(b"longline");
                }
            }
            log.push(b'\n');
        }
        assert!(
            csi > 20_000,
            "the shape carries the measured log's ~20,280 CSI: {csi}"
        );
        std::fs::write(&path, &log).expect("the synthetic pane log is written");

        let mut term = libghostty_vt::Terminal::new(libghostty_vt::TerminalOptions {
            cols: 80,
            rows: 24,
            max_scrollback: 40_000,
        })
        .expect("a terminal");
        let seed = replay_pane_log(&log_name, &mut term, 32 * 1024 * 1024, RESTORE_REPLAY_BYTES);
        let text = painted_text(&mut term);
        let _ = std::fs::remove_file(&path);
        delete(&name);

        assert_eq!(seed.len(), log.len(), "the whole log is still retained");
        assert!(
            log.len() as u64 <= RESTORE_REPLAY_BYTES,
            "the synthetic log fits in one window ({} bytes)",
            log.len()
        );
        assert!(
            text.contains("0123456789abcdef"),
            "the parser accepted every sequence ({} chars painted)",
            text.len()
        );
    }
}
