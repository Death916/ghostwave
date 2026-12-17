//! Durable sessions: every pane's pty output is tee'd to a log, sessions are
//! named and saved as JSON under `~/.local/share/ghostwave/sessions/<name>.json`,
//! and switching replays the saved logs to restore screen and scrollback.

use std::path::{Path, PathBuf};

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

/// A session name as a safe filename stem: every character outside
/// `[A-Za-z0-9_-]` becomes `_`, so a name can never escape the sessions dir.
pub fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

pub fn session_path(name: &str) -> PathBuf {
    sessions_dir().join(format!("{}.json", sanitize_name(name)))
}

/// Write `bytes` to `path` atomically: a sibling `<name>.tmp.<pid>` is synced
/// and renamed over the target, so a crash leaves the old file or the new one.
/// The temp file is removed when the write fails.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!("{name}.tmp.{}", std::process::id()));
    let written = std::fs::File::create(&tmp).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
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
    let _ = write_atomic(&last_session_path(), name.as_bytes());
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

/// Migrate the legacy single session.json -> sessions/default.json.
///
/// The legacy file is removed only once the new one is durably in place, so a failed migration never loses the only copy.
fn migrate_legacy() {
    let legacy = dir().join("session.json");
    if legacy.exists() && !session_path("default").exists() {
        let _ = std::fs::create_dir_all(sessions_dir());
        if let Ok(bytes) = std::fs::read(&legacy)
            && write_atomic(&session_path("default"), &bytes).is_ok()
        {
            let _ = std::fs::remove_file(&legacy);
        }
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
/// A durable pane wins over a plain one, so a session holding both is `Durable`; `None` when no pane is either, or the session does not load.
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

/// Every durable remote (host, daemon-session) pair across ALL saved sessions, in session-name order.
///
/// A host bound by several sessions appears once per session; the caller dedupes by host.
pub fn all_remote_specs() -> Vec<(String, String)> {
    let mut specs = Vec::new();
    for name in list_sessions() {
        specs.extend(remote_specs(&name));
    }
    specs
}

/// The saved session whose pane list holds a durable binding for `host`, by session name.
///
/// When several sessions bind the same host the first in name order wins; `None` when none binds `host`.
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

/// Writes the session under `name`. Pane logs are pruned only when a session is
/// deleted ([`delete`]): this runs every couple of seconds from the UI thread.
pub fn save(name: &str, state: &SessionState) {
    let _ = std::fs::create_dir_all(sessions_dir());
    match serde_json::to_string_pretty(state) {
        Ok(json) => {
            let _ = write_atomic(&session_path(name), json.as_bytes());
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

/// Rename the saved session `old` to `new`, preserving its pane log references.
/// Returns `false` and touches nothing for an empty stem, an existing target, or
/// the same file; renaming a session that was never saved reserves the new name.
pub fn rename(old: &str, new: &str) -> bool {
    let new_safe = sanitize_name(new);
    let old_path = session_path(old);
    let new_path = session_path(&new_safe);
    if new_safe.is_empty() || old_path == new_path {
        return false;
    }
    if new_path.exists() {
        return false;
    }
    match load(old) {
        Some(state) => save(&new_safe, &state),
        None if old_path.exists() => return false,
        None => {}
    }
    let _ = std::fs::remove_file(&old_path);
    if last_session() == old {
        set_last_session(&new_safe);
    }
    true
}

/// Delete pane logs not referenced by ANY saved session. Aborts without deleting
/// anything when a saved session fails to parse: an unreadable session file
/// cannot be told apart from one that owns the log.
fn prune_logs() {
    migrate_legacy();
    let panes_dir = dir().join("panes");
    let Ok(entries) = std::fs::read_dir(&panes_dir) else {
        return;
    };
    let mut live: std::collections::HashSet<String> = std::collections::HashSet::new();
    for name in list_sessions() {
        let Some(state) = load(&name) else {
            return;
        };
        for tab in &state.tabs {
            for p in &tab.panes {
                live.insert(p.log.clone());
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
    Flush,
    /// The worker flushes everything queued so far and then reports back on the
    /// enclosed channel, so the UI thread can wait for the bytes to reach the
    /// file without ever being asked to write them.
    FlushSync(std::sync::mpsc::SyncSender<()>),
}

/// Asynchronous background worker for durable session logging, off the UI thread.
///
/// [`write`](Self::write) only enqueues; the worker owns the byte count and size cap and truncates the log itself.
pub struct AsyncPaneLog {
    pub name: String,
    tx: Option<std::sync::mpsc::Sender<LogMsg>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl AsyncPaneLog {
    pub fn open(log_cap_bytes: u64) -> Option<Self> {
        let (name, file) = open_pane_log().ok()?;
        Self::from_file(name, file, 0, log_cap_bytes)
    }

    /// Reopens an existing pane log in append mode (used on session restore to
    /// avoid copying up to 32 MiB into a brand-new log file). Falls back to
    /// [`Self::open`] if `name` is invalid or does not exist.
    pub fn open_existing(name: &str, log_cap_bytes: u64) -> Option<Self> {
        let valid_name = !name.is_empty()
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains("..");
        if valid_name {
            let path = pane_log_path(name);
            if let Ok(meta) = std::fs::metadata(&path)
                && meta.is_file()
                && let Ok(file) = std::fs::OpenOptions::new().append(true).open(&path)
            {
                return Self::from_file(name.to_string(), file, meta.len(), log_cap_bytes);
            }
        }
        Self::open(log_cap_bytes)
    }

    fn from_file(
        name: String,
        file: std::fs::File,
        initial_written: u64,
        log_cap_bytes: u64,
    ) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        let path = pane_log_path(&name);
        let cap = log_cap_bytes.max(1024);

        let handle = std::thread::Builder::new()
            .name(format!("pane-log-{name}"))
            .spawn(move || write_worker(path, file, initial_written, cap, rx))
            .ok()?;

        Some(Self {
            name,
            tx: Some(tx),
            handle: Some(handle),
        })
    }

    #[inline]
    pub fn write(&mut self, data: &[u8]) {
        self.send(LogMsg::Write(data.to_vec()));
    }

    pub fn seed(&mut self, data: &[u8]) {
        self.send(LogMsg::Seed(data.to_vec()));
    }

    /// Asks the worker to flush what it has queued; returns without waiting.
    pub fn flush(&self) {
        self.send(LogMsg::Flush);
    }

    /// Flushes everything queued so far and waits up to `timeout` for the worker
    /// to confirm the bytes reached the file.
    pub fn flush_sync(&self, timeout: std::time::Duration) {
        let Some(tx) = &self.tx else {
            return;
        };
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        if tx.send(LogMsg::FlushSync(done)).is_ok() {
            let _ = wait.recv_timeout(timeout);
        }
    }

    /// The channel is unbounded, so this never blocks the UI thread and never
    /// drops a chunk mid-escape-sequence.
    fn send(&self, msg: LogMsg) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(msg);
        }
    }
}

impl Drop for AsyncPaneLog {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// How far past the cap the log may grow before the worker truncates it back, so
/// a busy pane pays for a rewrite once per this much output rather than per read.
const HYSTERESIS_BYTES: u64 = 2 * 1024 * 1024;

/// The log worker: appends every chunk, tracks the file's size, and truncates the
/// front of the log back to `cap` once it has grown past cap + hysteresis.
fn write_worker(
    path: PathBuf,
    file: std::fs::File,
    initial_written: u64,
    cap: u64,
    rx: std::sync::mpsc::Receiver<LogMsg>,
) {
    use std::io::Write as _;

    let mut writer = std::io::BufWriter::with_capacity(65536, file);
    let mut written: u64 = initial_written;

    while let Ok(msg) = rx.recv() {
        match msg {
            LogMsg::Write(data) => {
                if writer.write_all(&data).is_ok() {
                    written += data.len() as u64;
                }
            }
            LogMsg::Seed(data) => {
                if writer.write_all(&data).is_ok() {
                    written += data.len() as u64;
                }
                let _ = writer.flush();
            }
            LogMsg::Flush => {
                let _ = writer.flush();
            }
            LogMsg::FlushSync(done) => {
                let _ = writer.flush();
                let _ = done.try_send(());
            }
        }
        if written > cap.saturating_add(HYSTERESIS_BYTES) {
            let _ = writer.flush();
            truncate_log_front_in_place(&path, cap);
            if let Ok(file) = std::fs::OpenOptions::new().append(true).open(&path) {
                writer = std::io::BufWriter::with_capacity(65536, file);
            }
            written = cap;
        }
    }
    let _ = writer.flush();
}

/// Streams the last `keep` bytes of `path` (starting after the first newline at
/// or after that cut) into an atomic sibling temp file and renames it over
/// `path`, using a fixed 64 KiB buffer so a 32 MiB log never spikes the heap.
/// Returns `true` when the file was truncated and rewritten.
fn truncate_log_front_in_place(path: &Path, keep: u64) -> bool {
    use std::io::{Read, Seek, SeekFrom, Write};

    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let len = meta.len();
    if len <= keep {
        return false;
    }
    let Ok(mut src) = std::fs::File::open(path) else {
        return false;
    };
    let cut_origin = len - keep;
    if src.seek(SeekFrom::Start(cut_origin)).is_err() {
        return false;
    }

    // Scan for the first newline at or after `cut_origin` without loading the
    // whole tail into memory.
    let mut buf = [0u8; 64 * 1024];
    let mut scanned: u64 = 0;
    let mut start = cut_origin;
    loop {
        let Ok(n) = src.read(&mut buf) else {
            return false;
        };
        if n == 0 {
            break;
        }
        if let Some(pos) = buf[..n].iter().position(|&b| b == b'\n') {
            start = cut_origin + scanned + pos as u64 + 1;
            break;
        }
        scanned += n as u64;
    }

    if src.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }

    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!("{name}.tmp.{}", std::process::id()));
    let ok = std::fs::File::create(&tmp).and_then(|mut dst| {
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n])?;
        }
        dst.sync_all()?;
        drop(dst);
        std::fs::rename(&tmp, path)
    });
    if ok.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// Keep only the last `keep` bytes of a log, starting at the first newline at or
/// after that cut, and rewrite the file atomically. Returns the retained tail, or
/// empty when nothing was cut or the file could not be rewritten.
pub fn truncate_log_front(path: &PathBuf, keep: u64) -> Vec<u8> {
    if !truncate_log_front_in_place(path, keep) {
        return Vec::new();
    }
    std::fs::read(path).unwrap_or_default()
}

/// Maximum tail bytes replayed into `libghostty-vt` on session restore.
///
/// 4 MiB covers roughly 5,000–15,000 lines of terminal output while avoiding
/// multi-second synchronous VT parsing of 32 MiB logs at startup.
pub const RESTORE_REPLAY_CAP: u64 = 4 * 1024 * 1024;

/// Truncates `name` if it exceeds `cap_bytes` and reads at most the last
/// `replay_bytes` (aligned to a newline boundary when seeking past byte 0).
/// Pure file I/O, safe to run in parallel across worker threads before feeding
/// each buffer into `!Send` `libghostty_vt::Terminal` on the UI thread.
pub fn read_pane_log_tail(name: &str, cap_bytes: u64, replay_bytes: u64) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};

    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Vec::new();
    }
    let path = pane_log_path(name);
    let oversized = std::fs::metadata(&path).is_ok_and(|meta| meta.len() > cap_bytes);
    if oversized {
        truncate_log_front_in_place(&path, cap_bytes);
    }
    let Ok(mut file) = std::fs::File::open(&path) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return Vec::new();
    };
    let window = replay_bytes.min(cap_bytes);
    let start = len.saturating_sub(window);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity((len - start) as usize);
    if file.read_to_end(&mut out).is_err() {
        return Vec::new();
    }
    if start > 0
        && let Some(pos) = out.iter().position(|&b| b == b'\n')
    {
        out.drain(..=pos);
    }
    out
}

/// Streams the last `replay_bytes` (capped by `cap_bytes`) of a pane's log into
/// a fresh terminal using a fixed 64 KiB buffer, aligning to a newline boundary
/// when seeking past the start of the file.
pub fn replay_pane_log_tail(
    name: &str,
    term: &mut libghostty_vt::Terminal<'_, '_>,
    cap_bytes: u64,
    replay_bytes: u64,
) {
    use std::io::{Read, Seek, SeekFrom};

    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return;
    }
    let path = pane_log_path(name);
    let oversized = std::fs::metadata(&path).is_ok_and(|meta| meta.len() > cap_bytes);
    if oversized {
        truncate_log_front_in_place(&path, cap_bytes);
    }
    let Ok(mut file) = std::fs::File::open(&path) else {
        return;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return;
    };
    let window = replay_bytes.min(cap_bytes);
    let start = len.saturating_sub(window);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    let mut buf = [0u8; 64 * 1024];
    let mut first = start > 0;
    loop {
        let Ok(n) = file.read(&mut buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        let mut slice = &buf[..n];
        if first {
            first = false;
            if let Some(pos) = slice.iter().position(|&b| b == b'\n') {
                slice = &slice[pos + 1..];
            }
        }
        if !slice.is_empty() {
            let _ = term.vt_write(slice);
        }
    }
}

/// Replays a pane's logged pty output into a fresh terminal (screen and scrollback) and returns the bytes for the caller to seed the new log.
///
/// A log over `cap_bytes` is truncated at the front before it is read, so a capped log is never pulled into memory whole.
pub fn replay_pane_log(
    name: &str,
    term: &mut libghostty_vt::Terminal<'_, '_>,
    cap_bytes: u64,
) -> Vec<u8> {
    let path = pane_log_path(name);
    let oversized = std::fs::metadata(&path).is_ok_and(|meta| meta.len() > cap_bytes);
    if oversized {
        truncate_log_front_in_place(&path, cap_bytes);
    }
    let Ok(data) = std::fs::read(&path) else {
        return Vec::new();
    };
    for chunk in data.chunks(16384) {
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

    /// Serialises the tests that touch the shared data dir, and points the dir at
    /// a temp tree so a test run never reads or prunes the user's own sessions.
    fn test_env() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        isolate_data_dir();
        guard
    }

    /// Points `XDG_DATA_HOME` at a per-process temp dir, once, before any test
    /// reads a session.
    fn isolate_data_dir() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let dir = std::env::temp_dir().join(format!("ghostwave-test-{}", std::process::id()));
            if std::fs::create_dir_all(&dir).is_err() {
                eprintln!("ghostwave: tests could not create {}", dir.display());
                return;
            }
            // SAFETY: set once, before this process reads a session; every test
            // that touches the data dir holds the `test_env` guard first.
            unsafe { std::env::set_var("XDG_DATA_HOME", &dir) };
        });
    }

    #[test]
    fn save_load_roundtrip() {
        let _guard = test_env();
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
        let _guard = test_env();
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
        let _guard = test_env();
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
        let _guard = test_env();
        let name = unique_sess("does-not-exist-zzz");
        assert!(load(&name).is_none(), "missing session should be None");
    }

    #[test]
    fn rename_same_sanitized_stem_does_not_delete_session() {
        let _guard = test_env();
        let name = format!("a b {}", std::process::id());
        save_one_pane(&name, None, None);
        let sanitized = sanitize_name(&name);

        rename(&name, &sanitized);

        assert!(
            load(&sanitized).is_some(),
            "renaming onto the session's own sanitized stem keeps it, got {sanitized}"
        );
        delete(&sanitized);
    }

    #[test]
    fn prune_logs_aborts_when_any_session_json_is_corrupt() {
        let _guard = test_env();
        let name = unique_sess("prune-abort");
        save_one_pane(&name, None, None);
        let orphan = pane_log_path(&format!("{name}-orphan.log"));
        std::fs::create_dir_all(dir().join("panes")).unwrap();
        std::fs::write(&orphan, b"orphaned log").unwrap();
        let broken = sessions_dir().join(format!("broken-{}.json", std::process::id()));
        std::fs::write(&broken, b"{ not json").unwrap();

        prune_logs();

        assert!(
            orphan.exists(),
            "pruning aborts while any session file cannot be parsed"
        );
        let _ = std::fs::remove_file(&broken);
        delete(&name);
    }

    #[test]
    fn save_does_not_unlink_unreferenced_pane_log() {
        let _guard = test_env();
        let name = unique_sess("save-prune");
        save_one_pane(&name, None, None);
        let orphan = pane_log_path(&format!("{name}-unreferenced.log"));
        std::fs::create_dir_all(dir().join("panes")).unwrap();
        std::fs::write(&orphan, b"still here").unwrap();

        save_one_pane(&name, None, None);

        assert!(orphan.exists(), "a session save must not prune pane logs");
        let _ = std::fs::remove_file(&orphan);
        delete(&name);
    }

    #[test]
    fn truncate_log_front_aligns_to_newline_boundary() {
        let _guard = test_env();
        let dir = dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!(
            "trunc-nl-{}-{}.log",
            std::process::id(),
            SESS_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let mut written = Vec::new();
        for line in 0..2000 {
            written.extend_from_slice(format!("héllo-{line}-日本語\n").as_bytes());
        }
        std::fs::write(&path, &written).unwrap();

        let tail = truncate_log_front(&path, 4096);

        assert!(!tail.is_empty(), "an oversized log is truncated");
        assert!(
            written.ends_with(&tail),
            "the kept bytes are a suffix of the log"
        );
        let cut = written.len() - tail.len();
        assert_eq!(
            written[cut - 1],
            b'\n',
            "the log starts again after a newline"
        );
        assert!(std::str::from_utf8(&tail).is_ok(), "no UTF-8 char is split");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            tail,
            "the file holds exactly the kept tail"
        );
        let _ = std::fs::remove_file(&path);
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
        let _guard = test_env();
        let name = unique_sess("test-kind-durable");
        save_one_pane(&name, Some("ssh"), Some(durable_spec("prod")));
        assert_eq!(remote_kind(&name), Some(RemoteKind::Durable));
        assert!(has_remote(&name), "a durable pane is a remote binding");
        delete(&name);
    }

    #[test]
    fn a_plain_ssh_pane_is_ssh_and_not_durable() {
        let _guard = test_env();
        let name = unique_sess("test-kind-plain");
        save_one_pane(&name, Some("ssh"), None);
        assert_eq!(remote_kind(&name), Some(RemoteKind::PlainSsh));
        assert!(!has_remote(&name), "a plain ssh pane has no daemon binding");
        delete(&name);
    }

    #[test]
    fn neither_pane_kind_is_neither() {
        let _guard = test_env();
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
        let _guard = test_env();
        // Other tests share this temp data dir, so this asserts membership, never
        // list equality.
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
        let _guard = test_env();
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
        let _guard = test_env();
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
}
