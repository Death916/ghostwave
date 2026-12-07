//! ghostd — the ghostwave remote session daemon library.
//!
//! Headless, UI-less durable remote sessions (waveterm-style): a session
//! survives the ssh client dying; reattaching replays the ring log then
//! resumes live. This library exposes the shared machinery (state dirs,
//! fd/poll helpers, daemon plumbing, size protocol) so the CLI binary and
//! any embedding host (e.g. the ghostwave app itself) share one
//! implementation.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, IntoRawFd},
        unix::net::{UnixListener, UnixStream},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use nix::{
    errno::Errno,
    pty::{ForkptyResult, Winsize},
    sys::{
        signal::{self, SigAction, SigHandler, SaFlags, SigSet, Signal},
    },
    unistd::{self, Pid},
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_LOG_CAP_MB: u64 = 32;
pub const DEFAULT_FIRST_ATTACH_SECS: u64 = 300;
pub const ATTACH_RETRY_SECS: u64 = 5;

/// `ghostd attach` exit status: there is no session to attach to.
///
/// This is the pre-existing meaning, kept so a daemon that predates the code
/// still works: a caller may create the session. It is also what a session that
/// is *busy* — a client is already attached elsewhere — returns, because the
/// refusal arrives as the handshake's first bytes and never as an `OK\n` ack.
/// A caller must not treat 1 alone as "safe to recreate": it must let `new`'s
/// probe refuse a session that is merely in use.
pub const ATTACH_NO_SESSION: i32 = 1;

/// `ghostd attach` exit status: the daemon holds the session but never answered
/// the handshake (wedged). The caller recovers the daemon and attaches again.
pub const ATTACH_WEDGED: i32 = 3;

/// `ghostd attach` exit status: the session exists but is over — the daemon
/// closed the connection before acking, or the relay ended after the session
/// was acked. A caller must not recreate it: this is the code that stops a
/// duplicate pane from resurrecting a killed session.
pub const ATTACH_ENDED: i32 = 4;

/// `ghostd attach` exit status: the session is absent **and** its name carries a
/// kill tombstone.
///
/// Terminal: a caller must not create the session. Only `ghostd unkill <name>`
/// (or `ghostd new --force`) clears a tombstone, which is what keeps an
/// automatic reconnect path from resurrecting a session the user killed.
pub const ATTACH_KILLED: i32 = 5;

/// `ghostd kill` exit status: the daemon that was named is gone, but another
/// daemon now owns the name.
///
/// Not a failure. The caller must not sweep by pattern, because the daemon that
/// holds the name is the one the user just started. A daemon older than this
/// code never returns it, so nothing that predates it changes behaviour.
pub const KILL_SUPERSEDED: i32 = 6;

/// Set when SIGTERM arrives (ghostd kill); the accept loop cleans up.
pub static TERM_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Debug trace: eprintln + append to ~/.local/share/ghostwave/debug.log when
/// GHOSTD_DEBUG is set. The daemon's stderr is /dev/null after daemonize, so
/// the file is the only channel there; attach/new run over ssh -t so eprintln
/// also lands in the pane.
pub fn gdbg(tag: &str, msg: &str) {
    if std::env::var_os("GHOSTD_DEBUG").is_none() {
        return;
    }
    eprintln!("[ghostd:{tag}] {msg}");
    if let Ok(home) = std::env::var("HOME") {
        let p = PathBuf::from(home).join(".local/share/ghostwave/debug.log");
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .map(|mut f| {
                let _ = writeln!(f, "[{tag}] {msg}");
            });
    }
}

/// Outcome of probing an existing session's daemon before `new`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Probe {
    /// No reachable daemon (stale socket) — safe to rebind.
    NoSession,
    /// A live daemon answered the SIZE handshake — session is in use.
    Healthy,
    /// A daemon accepted the connection but never answered — wedged.
    Unresponsive,
}

/// Ask an existing session's daemon whether it is alive: send the SIZE
/// handshake and wait (bounded) for the daemon's "OK\n" ack. Daemons
/// before the ack protocol replay the log instead; any byte counts as
/// healthy. Unresponsive = accepted but silent (stuck daemon / dead
/// client-handler) — the caller kills it and rebinds.
pub fn probe_session(name: &str) -> Probe {
    let sock = socket_path(name);
    let Ok(mut s) = UnixStream::connect(&sock) else {
        return Probe::NoSession; // stale socket
    };
    let _ = s.write_all(b"SIZE 100 30\n");
    let _ = set_nonblock(s.as_raw_fd());
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buf = [0u8; 64];
    loop {
        if Instant::now() >= deadline {
            gdbg("probe", &format!("{name}: no response in 2s -> Unresponsive"));
            return Probe::Unresponsive;
        }
        match fd_poll(&mut [(s.as_raw_fd(), true)], 200) {
            Ok(r) if !r.is_empty() => match fd_read(s.as_raw_fd(), &mut buf) {
                Ok(0) => return Probe::NoSession,
                Ok(n) => {
                    if n > 0 {
                        return Probe::Healthy;
                    }
                }
                Err(Errno::EAGAIN) => {}
                Err(_) => return Probe::NoSession,
            },
            _ => {}
        }
    }
}

/// Terminate a wedged daemon and drop its state so `new` can rebind the session
/// fresh. Returns whether the old daemon is gone.
///
/// The pidfile is the only source of the victim: a session with no pidfile has
/// nothing that names an owner, so this returns `false` and the caller reports
/// it rather than guessing. SIGTERM, a 1 s grace, then SIGKILL, and the verdict
/// is a liveness check after the escalation — a daemon that survives both is
/// left alone, state and all, because binding a second daemon over a live one is
/// the failure this function exists to remove. The session's pty child is killed
/// with the daemon, so a recovered session does not orphan its program.
pub fn recover_session(name: &str) -> bool {
    let Some((daemon, child)) = read_pidfile(name) else {
        gdbg("recover", &format!("{name}: no pidfile names a daemon"));
        return false;
    };
    gdbg("recover", &format!("{name}: SIGTERM daemon {daemon}"));
    let _ = signal::kill(daemon, Signal::SIGTERM);
    for _ in 0..10 {
        if pid_gone(daemon) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !pid_gone(daemon) {
        // A stopped daemon (what a wedged one looks like) does not act on
        // SIGTERM until it is continued, so SIGKILL is the escalation that
        // actually ends it. Give the kernel and pid 1 a moment to finish.
        gdbg("recover", &format!("{name}: daemon {daemon} stuck, SIGKILL"));
        let _ = signal::kill(daemon, Signal::SIGKILL);
        for _ in 0..10 {
            if pid_gone(daemon) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if !pid_gone(daemon) {
        return false;
    }
    if let Some(child) = child {
        kill_child_group(child, Duration::from_secs(2));
    }
    remove_state_if_owned(name, daemon);
    true
}

/// The daemon and pty-child pids `<name>.pid` records.
///
/// The file is two lines (daemon, then the session's program) for every daemon
/// that writes it; a file from an older daemon holds one line, so the child is
/// `None`. `None` overall means there is no pidfile or its first line does not
/// parse as a pid — nothing that names an owner.
///
/// Both pids are strictly positive on the way out. A pid of `0` or below is not a
/// pid a signal may be aimed at: `kill(0, sig)` signals the caller's own process
/// group and `kill(-1, sig)` every process the caller may signal, so a stale or
/// corrupt line must never become a victim. An unusable daemon line therefore
/// names no owner at all, while an unusable child line only costs the child: the
/// daemon pid still names a real owner, so the session stays killable and
/// recoverable instead of being pinned by a file we refuse to read.
pub fn read_pidfile(name: &str) -> Option<(Pid, Option<Pid>)> {
    let text = fs::read_to_string(pid_path(name)).ok()?;
    let mut lines = text.lines();
    let daemon = parse_pid(lines.next()?)?;
    let child = lines.next().and_then(parse_pid);
    Some((daemon, child))
}

/// One pidfile line as a pid a signal may be aimed at: strictly positive.
///
/// Anything else — zero, a negative value, a non-number — is `None`.
fn parse_pid(line: &str) -> Option<Pid> {
    let raw = line.trim().parse::<i32>().ok()?;
    (raw > 0).then(|| Pid::from_raw(raw))
}

/// Whether `<name>.pid` still names `daemon` as the session's owner.
///
/// The ownership test every state removal goes through: a daemon may delete only
/// the state it wrote, so a dying daemon cannot unlink its successor's socket and
/// pidfile (which would leave a live daemon unreachable *and* unkillable).
pub fn pidfile_names(name: &str, daemon: Pid) -> bool {
    read_pidfile(name).is_some_and(|(owner, _)| owner == daemon)
}

/// Write `<name>.pid` through `<name>.pid.tmp` and a rename, so a concurrent
/// reader never sees a half-written file and concludes the session has no owner.
pub fn write_pidfile(name: &str, daemon: Pid, child: Option<Pid>) {
    let mut body = daemon.as_raw().to_string();
    if let Some(child) = child {
        body.push('\n');
        body.push_str(&child.as_raw().to_string());
    }
    let tmp = state_dir().join(format!("{name}.pid.tmp"));
    if fs::write(&tmp, body).is_ok() {
        let _ = fs::rename(&tmp, pid_path(name));
    }
}

/// Remove `<name>.sock` and `<name>.pid` only when the pidfile still names
/// `daemon`. Returns whether the state was removed (and therefore whether the
/// caller may also drop the log, which belongs to that same daemon).
pub fn remove_state_if_owned(name: &str, daemon: Pid) -> bool {
    if !pidfile_names(name, daemon) {
        gdbg("state", &format!("{name}: not owned by {daemon}, left alone"));
        return false;
    }
    let _ = fs::remove_file(socket_path(name));
    let _ = fs::remove_file(pid_path(name));
    true
}

/// Whether `pid` can no longer serve anything: gone, or killed and waiting to be
/// reaped. `kill(pid, 0)` alone counts a zombie as alive, which would make every
/// post-SIGKILL verdict wrong.
pub fn pid_gone(pid: Pid) -> bool {
    if !pid_alive(pid) {
        return true;
    }
    match fs::read_to_string(format!("/proc/{}/stat", pid.as_raw())) {
        Ok(stat) => stat
            .rsplit_once(')')
            .map(|(_, rest)| rest.trim_start().starts_with('Z'))
            .unwrap_or(false),
        Err(_) => true,
    }
}

pub fn die(msg: &str) -> ! {
    eprintln!("ghostd: {msg}");
    std::process::exit(1);
}

/// Daemon state dir: `$GHOSTWAVE_STATE_DIR` or `~/.local/share/ghostwave`.
pub fn state_dir() -> PathBuf {
    if let Ok(d) = std::env::var("GHOSTWAVE_STATE_DIR") {
        return PathBuf::from(d);
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".local/share/ghostwave")
}

pub fn socket_path(name: &str) -> PathBuf {
    state_dir().join(format!("{name}.sock"))
}
pub fn log_path(name: &str) -> PathBuf {
    state_dir().join(format!("{name}.log"))
}
pub fn pid_path(name: &str) -> PathBuf {
    state_dir().join(format!("{name}.pid"))
}

/// Where a killed name's tombstone lives: `<name>.killed` in the same state dir
/// as the socket, pidfile and log.
///
/// The app never reads this file — it only learns the state from `ghostd`'s exit
/// status [`ATTACH_KILLED`] — so the daemon is the single reader and the two can
/// never disagree about what a name means.
pub fn killed_path(name: &str) -> PathBuf {
    state_dir().join(format!("{name}.killed"))
}

/// What `name`'s `<name>.killed` marker path holds, read with `symlink_metadata`
/// so a symlink is classified as a symlink instead of being followed.
///
/// Only a regular file is a tombstone — that is exactly what [`write_tombstone`]
/// puts there with a rename. A directory, a symlink or any other object
/// squatting on the path is [`MarkerState::Foreign`] and does **not** kill the
/// name, so a stale or hostile object can never pin a session name forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerState {
    /// Nothing is at the marker path: the name is not killed.
    Absent,
    /// A regular tombstone file: the name is killed.
    Tombstone,
    /// A non-regular object that is not a tombstone. It never kills the name;
    /// the kind is named for the operator's message.
    Foreign(&'static str),
}

/// The kind of a non-regular marker object, for [`MarkerState::Foreign`].
fn foreign_kind(ft: fs::FileType) -> &'static str {
    if ft.is_dir() {
        "directory"
    } else if ft.is_symlink() {
        "symlink"
    } else {
        "special file"
    }
}

/// See [`MarkerState`]. Unreadable-or-absent both report [`MarkerState::Absent`]:
/// a marker this process cannot stat is a marker no `is_killed` call may turn
/// into a refusal.
pub fn marker_state(name: &str) -> MarkerState {
    match fs::symlink_metadata(killed_path(name)) {
        Ok(meta) if meta.file_type().is_file() => MarkerState::Tombstone,
        Ok(meta) => MarkerState::Foreign(foreign_kind(meta.file_type())),
        Err(_) => MarkerState::Absent,
    }
}

/// Whether `name` was killed and has not been explicitly un-killed.
///
/// A regular tombstone file is the whole semantic; its body is diagnostic only.
/// A directory or symlink on the path is not a tombstone (see [`MarkerState`]), so
/// a name whose marker path holds one stays creatable.
pub fn is_killed(name: &str) -> bool {
    marker_state(name) == MarkerState::Tombstone
}

/// Records that `name` was killed by `daemon`, so nothing recreates it until
/// `clear_tombstone` runs.
///
/// Written through `<name>.killed.tmp` and a rename, the rule [`write_pidfile`]
/// already uses: a concurrent reader never sees a half-written tombstone and
/// concludes the name is free. The state dir is created if it does not exist yet
/// (a host that never ran `new`), so a kill is recorded on every host.
///
/// Returns the I/O error when the tombstone could not be made durable — a full
/// disk, a read-only state dir. A kill path **must not** report the kill as final
/// in that case: a name with no tombstone behind it is a name `new` will happily
/// recreate.
pub fn write_tombstone(name: &str, daemon: Pid) -> std::io::Result<()> {
    let body = format!(
        "killed {} {}\n",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        daemon.as_raw()
    );
    write_tombstone_body(name, &body)
}

/// The same tombstone for a name no daemon ever owned — `kill <name>` with no
/// pidfile left. Pid `0` is written, which no signal path can mistake for an
/// owner ([`parse_pid`] refuses it).
///
/// Fails exactly like [`write_tombstone`], and for the same reason.
pub fn write_tombstone_none(name: &str) -> std::io::Result<()> {
    write_tombstone_body(name, "killed 0 0\n")
}

fn write_tombstone_body(name: &str, body: &str) -> std::io::Result<()> {
    let dir = state_dir();
    fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!("{name}.killed.tmp"));
    // A temp file left by an interrupted writer is ours to replace, and unlinking
    // it never follows it. The create then refuses anything else already at the
    // path (O_EXCL) and refuses a symlink outright (O_NOFOLLOW), so a planted
    // link can never make this write land outside the state dir.
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&tmp)?;
        file.write_all(body.as_bytes())?;
    }
    // `rename` replaces whatever is at the destination (including a symlink)
    // rather than writing through it.
    fs::rename(&tmp, killed_path(name))
}

/// What [`clear_tombstone`] found and did at the marker path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cleared {
    /// Nothing was there: the name was never killed (or was already cleared).
    Absent,
    /// The regular tombstone was unlinked.
    Tombstone,
    /// A non-tombstone object squatted on the path and was removed: a symlink is
    /// unlinked (never followed), a directory is removed only if empty (never
    /// recursed into), any other object is unlinked.
    Foreign(&'static str),
}

/// Clears `name`'s kill marker, so it may be created again.
///
/// A regular tombstone is unlinked, which makes the name creatable. A
/// non-tombstone object on the path ([`MarkerState::Foreign`]) never killed the
/// name; this removes it the only safe way — a symlink is unlinked without being
/// followed, a directory is removed only when empty — and reports which kind it
/// was. Idempotent: a name that was never killed is left with no file, and no
/// file is created here — only the tombstone writer touches `<name>.killed.tmp`.
///
/// Returns the I/O error when something is still at the path afterwards: a
/// tombstone that could not be unlinked, or a foreign object that could not be
/// removed (a non-empty directory, an object in a read-only state dir). The
/// caller must say so rather than report the marker clear. The name's killed
/// state is [`is_killed`]'s answer throughout — a failed clear of a foreign
/// object leaves a name that is not killed.
pub fn clear_tombstone(name: &str) -> std::io::Result<Cleared> {
    let path = killed_path(name);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Cleared::Absent),
        Err(e) => return Err(e),
    };
    let ft = meta.file_type();
    if ft.is_file() {
        fs::remove_file(&path)?;
        return Ok(Cleared::Tombstone);
    }
    if ft.is_dir() {
        fs::remove_dir(&path)?;
        return Ok(Cleared::Foreign("directory"));
    }
    // `remove_file` unlinks the object itself, so a symlink is removed without
    // ever being followed to its target.
    fs::remove_file(&path)?;
    Ok(Cleared::Foreign(foreign_kind(ft)))
}

/// Returns (cols, rows) of the terminal on `fd` (TIOCGWINSZ).
pub fn term_size(fd: i32) -> Option<(u16, u16)> {
    nix::ioctl_read_bad!(tiocgwinsz, nix::libc::TIOCGWINSZ, Winsize);
    let mut ws = Winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    unsafe { tiocgwinsz(fd, &mut ws) }.ok()?;
    Some((ws.ws_col, ws.ws_row))
}

pub fn set_term_size(fd: i32, cols: u16, rows: u16) {
    nix::ioctl_write_ptr_bad!(tiocswinsz, nix::libc::TIOCSWINSZ, Winsize);
    let ws = Winsize { ws_col: cols, ws_row: rows, ws_xpixel: 0, ws_ypixel: 0 };
    unsafe { tiocswinsz(fd, &ws) }.ok();
}

pub fn set_nonblock(fd: i32) {
    let flags = unsafe { nix::libc::fcntl(fd, nix::libc::F_GETFL) };
    if flags >= 0 {
        unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFL, flags | nix::libc::O_NONBLOCK) };
    }
}

pub fn fd_read(fd: i32, buf: &mut [u8]) -> Result<usize, Errno> {
    let n = unsafe { nix::libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(Errno::last())
    } else {
        Ok(n as usize)
    }
}

pub fn fd_write(fd: i32, buf: &[u8]) -> Result<usize, Errno> {
    let n = unsafe { nix::libc::write(fd, buf.as_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(Errno::last())
    } else {
        Ok(n as usize)
    }
}

/// poll() over (fd, want_read) pairs; returns the indices that are ready.
pub fn fd_poll(pairs: &mut [(i32, bool)], timeout_ms: i32) -> Result<Vec<usize>, Errno> {
    let mut fds: Vec<nix::libc::pollfd> = pairs
        .iter()
        .map(|(fd, r)| nix::libc::pollfd {
            fd: *fd,
            events: if *r { nix::libc::POLLIN } else { 0 },
            revents: 0,
        })
        .collect();
    let rc = unsafe { nix::libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout_ms) };
    if rc < 0 {
        return Err(Errno::last());
    }
    Ok(fds
        .iter()
        .enumerate()
        .filter(|(_, f)| f.revents & (nix::libc::POLLIN | nix::libc::POLLHUP | nix::libc::POLLERR) != 0)
        .map(|(i, _)| i)
        .collect())
}

pub fn write_all_blocking(fd: i32, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        match fd_write(fd, data) {
            Ok(0) => break,
            Ok(n) => data = &data[n..],
            Err(Errno::EINTR) => continue,
            Err(Errno::EAGAIN) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => return Err(std::io::Error::from(e)),
        }
    }
    Ok(())
}

pub fn pid_alive(pid: Pid) -> bool {
    signal::kill(pid, None).is_ok()
}

/// Kill the pty child and its whole process group (the child is a session
/// leader, so pgid == pid): SIGTERM, escalate to SIGKILL after `grace`.
///
/// A nonpositive `child` names no group this may signal, and the call returns
/// without touching any process: the group is `-child`, so `Pid(0)` would
/// become `kill(0, ..)` — the caller's own process group — and a negative
/// `child` would be inverted into a positive pid belonging to an unrelated
/// process. (`Pid(i32::MIN)` would also overflow the negation.)
///
/// Safe to call on a dead pid — errors are ignored. Used by the daemon's
/// own cleanup AND by `ghostd kill` so a wedged daemon can't orphan the
/// session's program.
pub fn kill_child_group(child: Pid, grace: Duration) {
    if child.as_raw() <= 0 {
        return;
    }
    let group = Pid::from_raw(-child.as_raw());
    let _ = signal::kill(group, Signal::SIGTERM);
    let deadline = std::time::Instant::now() + grace;
    while std::time::Instant::now() < deadline {
        if !pid_alive(child) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if pid_alive(child) {
        gdbg("kill", &format!("child {} stuck, SIGKILL group", child.as_raw()));
        let _ = signal::kill(group, Signal::SIGKILL);
    }
}

// ---------------------------------------------------------------------------
// daemon plumbing

/// Spawn the pty child (the session's program). Returns the non-blocking
/// master fd and the child's pid (== its process group: forkpty makes the
/// child a session leader, so a negative-pid kill reaches its whole group).
pub fn spawn_child(cmd: &[String]) -> (i32, Pid) {
    let (shell, args): (PathBuf, Vec<String>) = if !cmd.is_empty() {
        (PathBuf::from(&cmd[0]), cmd[1..].to_vec())
    } else {
        // Login shell via passwd (same policy as the ghostwave pane).
        let s = match unistd::User::from_uid(unistd::getuid()) {
            Ok(Some(u)) if !u.shell.as_os_str().is_empty() => u.shell,
            _ => PathBuf::from("/bin/sh"),
        };
        (s, vec![])
    };
    let ws = Winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
    match unsafe { nix::pty::forkpty(&ws, None) } {
        Ok(ForkptyResult::Child) => {
            let arg0 = shell.file_name().unwrap_or(shell.as_os_str()).to_os_string();
            let mut c = Command::new(&shell);
            c.env("TERM", "xterm-256color").arg0(arg0);
            for a in &args {
                c.arg(a);
            }
            _ = c.exec();
            std::process::exit(127);
        }
        Ok(ForkptyResult::Parent { master, child }) => {
            set_nonblock(master.as_raw_fd());
            (master.into_raw_fd(), child)
        }
        Err(e) => {
            eprintln!("ghostd: forkpty failed: {e}");
            std::process::exit(1);
        }
    }
}

/// Double-fork + setsid + stdio detach + SIGHUP-immune, so the daemon
/// survives the ssh session teardown.
pub fn daemonize() {
    match unsafe { unistd::fork() } {
        Ok(unistd::ForkResult::Parent { .. }) => std::process::exit(0),
        Ok(unistd::ForkResult::Child) => {}
        Err(e) => {
            eprintln!("ghostd: fork failed: {e}");
            std::process::exit(1);
        }
    }
    _ = unistd::setsid();
    match unsafe { unistd::fork() } {
        Ok(unistd::ForkResult::Parent { .. }) => std::process::exit(0),
        Ok(unistd::ForkResult::Child) => {}
        Err(_) => std::process::exit(1),
    }
    // Detach stdio.
    if let Ok(null) = OpenOptions::new().read(true).write(true).open("/dev/null") {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&null);
        unsafe {
            nix::libc::dup2(fd, 0);
            nix::libc::dup2(fd, 1);
            nix::libc::dup2(fd, 2);
        }
    }
    // Survive the ssh session teardown.
    unsafe {
        signal::sigaction(
            Signal::SIGHUP,
            &SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty()),
        )
        .ok();
    }
}

pub fn install_term_handler() {
    extern "C" fn on_term(_: i32) {
        TERM_REQUESTED.store(true, Ordering::SeqCst);
    }
    unsafe {
        signal::sigaction(
            Signal::SIGTERM,
            &SigAction::new(SigHandler::Handler(on_term), SaFlags::empty(), SigSet::empty()),
        )
        .ok();
    }
}

/// Front-truncate `path` to keep at most `cap` trailing bytes (ring log).
pub fn truncate_log_front(path: &Path, cap: u64) {
    let Ok(meta) = fs::metadata(path) else { return };
    if meta.len() <= cap {
        return;
    }
    let Ok(mut f) = File::open(path) else { return };
    let skip = meta.len() - cap;
    use std::io::Seek;
    if f.seek(std::io::SeekFrom::Start(skip)).is_err() {
        return;
    }
    let mut tail = Vec::with_capacity(cap as usize);
    if f.read_to_end(&mut tail).is_err() {
        return;
    }
    let _ = fs::write(path, &tail);
}

/// Most log bytes a freshly attached client is replayed. The ring log can hold far
/// more; showing the tail is what a terminal attach is for.
pub const REPLAY_TAIL_BYTES: u64 = 256 * 1024;

/// Most replay bytes written to a newly attached client between two visits to that
/// client's own input. A replay is history, not a lock: a keystroke that arrives
/// during it must reach the session's program without waiting for the rest of the
/// tail, which a slow peer may take seconds to accept.
pub const REPLAY_SLICE_BYTES: usize = 8 * 1024;

/// `replay` in `REPLAY_SLICE_BYTES` slices, in order, covering it exactly once.
///
/// The last slice is short when the length is not a multiple of the constant; an
/// empty replay yields no slices at all.
pub fn replay_slices(replay: &[u8]) -> impl Iterator<Item = &[u8]> + '_ {
    replay.chunks(REPLAY_SLICE_BYTES)
}

/// The bytes to replay to a newly attached client: at most `cap` trailing bytes of
/// the log, started just after the first line break inside that window so the
/// replay does not begin mid-line.
///
/// A log no larger than `cap` is returned whole and unsnapped — there is no byte to
/// drop. A window with no line break at all is returned as-is: it is still bounded,
/// and a single line longer than the bound has no boundary to snap to.
///
/// Best-effort: an unreadable log replays nothing.
pub fn replay_tail(path: &Path, cap: u64) -> Vec<u8> {
    let Ok(meta) = fs::metadata(path) else {
        return Vec::new();
    };
    let oversized = meta.len() > cap;
    let Ok(mut f) = File::open(path) else {
        return Vec::new();
    };
    if oversized {
        use std::io::Seek;
        if f.seek(std::io::SeekFrom::Start(meta.len() - cap)).is_err() {
            return Vec::new();
        }
    }
    // `take(cap)` is the guarantee, not the metadata: the accept loop can append to
    // the log between the `metadata` call above and this read.
    let mut buf = Vec::new();
    if f.take(cap).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    // Only an oversized log is snapped: a log that fits the bound has no byte to
    // drop, and dropping its first line would be a behaviour change for small logs.
    let snap = if oversized {
        buf.iter().position(|&b| b == b'\n')
    } else {
        None
    };
    if let Some(i) = snap {
        buf.drain(..=i);
    }
    buf
}

/// Connect to a session socket, retrying briefly (the daemon may still be
/// binding right after `new`).
pub fn connect_with_retry(name: &str) -> Option<UnixStream> {
    let sock = socket_path(name);
    let deadline = Instant::now() + Duration::from_secs(ATTACH_RETRY_SECS);
    while Instant::now() < deadline {
        match UnixStream::connect(&sock) {
            Ok(s) => return Some(s),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    None
}

/// The DCS size message used for mid-session resize (client -> daemon).
/// `\x1bPgw-size <cols> <rows>\x1b\\`
pub fn dcs_size_msg(cols: u16, rows: u16) -> String {
    format!("\x1bPgw-size {cols} {rows}\x1b\\")
}

/// The introducer and command of the DCS size message used for mid-session
/// resize: `\x1bPgw-size <cols> <rows>\x1b\\` starts with this.
pub const DCS_SIZE_HEAD: &[u8] = b"\x1bPgw-size ";

/// Strip `\x1bPgw-size <c> <r>\x1b\\` sequences from a client→pty byte
/// stream, applying each size to `pty_fd`. Returns the cleaned bytes.
pub fn strip_dcs_sizes(buf: &[u8], pty_fd: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0;
    while i < buf.len() {
        if buf[i..].starts_with(DCS_SIZE_HEAD) {
            // find the terminator ST (ESC \)
            if let Some(rel) = find_seq(&buf[i + DCS_SIZE_HEAD.len()..], b"\x1b\\") {
                let params = &buf[i + DCS_SIZE_HEAD.len()..i + DCS_SIZE_HEAD.len() + rel];
                let spec: String = params.iter().map(|&b| b as char).collect();
                let mut it = spec.split_whitespace();
                if let (Some(c), Some(r)) = (it.next(), it.next()) {
                    if let (Ok(c), Ok(r)) = (c.parse::<u16>(), r.parse::<u16>()) {
                        set_term_size(pty_fd, c, r);
                    }
                }
                i += DCS_SIZE_HEAD.len() + rel + 2; // skip past ST
                continue;
            }
        }
        out.push(buf[i]);
        i += 1;
    }
    out
}

fn find_seq(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Bind the session listener, cleaning up stale files first.
pub fn bind_listener(name: &str) -> std::io::Result<UnixListener> {
    let dir = state_dir();
    fs::create_dir_all(&dir).ok();
    let sock = socket_path(name);
    if sock.exists() {
        // Stale socket from a crashed daemon? If a live daemon holds it,
        // binding fails and the caller reports "session exists".
        if UnixStream::connect(&sock).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("session '{name}' already exists"),
            ));
        }
        fs::remove_file(&sock).ok();
    }
    UnixListener::bind(&sock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// The tests point `GHOSTWAVE_STATE_DIR` at their own directory, so they hold
    /// this lock for their whole run: the variable is process-wide, and a second
    /// test setting it mid-run would aim one test's writes at another's dir.
    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A private state dir with `GHOSTWAVE_STATE_DIR` pointed at it; the returned
    /// guard must outlive everything that touches the state.
    fn state_dir_for(tag: &str) -> (MutexGuard<'static, ()>, PathBuf) {
        let guard = env_lock();
        let dir = std::env::temp_dir().join(format!("ghostd-lib-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a state dir is created");
        // SAFETY: `set_var` is unsafe in edition 2024 because it races any other
        // thread that reads the environment. The caller holds `env_lock` for the
        // rest of the test, and no other thread in this binary reads the variable.
        unsafe { std::env::set_var("GHOSTWAVE_STATE_DIR", &dir) };
        (guard, dir)
    }

    #[test]
    fn pidfile_names_reads_the_two_line_file() {
        let (_guard, dir) = state_dir_for("read");
        let daemon = Pid::from_raw(100);
        let child = Pid::from_raw(200);

        write_pidfile("s", daemon, Some(child));
        assert_eq!(read_pidfile("s"), Some((daemon, Some(child))));
        assert_eq!(
            fs::read_to_string(dir.join("s.pid")).expect("the pidfile is written"),
            "100\n200",
            "daemon first, then the session's program"
        );
        assert!(pidfile_names("s", daemon));
        assert!(!pidfile_names("s", child), "the child is never the owner");

        fs::write(dir.join("s.pid"), "101\n").expect("a one-line file is written");
        assert_eq!(
            read_pidfile("s"),
            Some((Pid::from_raw(101), None)),
            "a file from a daemon that predates the child pid still names its owner"
        );

        fs::write(dir.join("s.pid"), "not a pid\n").expect("a garbage file is written");
        assert_eq!(read_pidfile("s"), None, "garbage names no owner");
        assert!(!pidfile_names("s", Pid::from_raw(101)));
        assert_eq!(read_pidfile("absent"), None, "no pidfile names no owner");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pidfile_with_a_nonpositive_daemon_names_no_owner() {
        let (_guard, dir) = state_dir_for("bad-daemon");
        // kill(0, ..) signals the caller's own process group and kill(-1, ..)
        // signals everything the caller may signal, so neither may ever come out
        // of the parser as a daemon.
        for raw in ["0", "-1", "-4242"] {
            fs::write(dir.join("s.pid"), format!("{raw}\n200")).expect("a pidfile is written");
            fs::write(dir.join("s.sock"), b"").expect("a socket file is written");

            assert_eq!(
                read_pidfile("s"),
                None,
                "pidfile daemon {raw} names no owner"
            );
            let named = Pid::from_raw(raw.parse::<i32>().expect("the test wrote an i32"));
            assert!(!pidfile_names("s", named), "and does not own the name");
            assert!(
                !remove_state_if_owned("s", named),
                "so no state removal runs for daemon {raw}"
            );
            assert!(
                dir.join("s.sock").exists() && dir.join("s.pid").exists(),
                "the files of an unparseable pidfile are left alone"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pidfile_with_a_nonpositive_child_drops_the_child() {
        let (_guard, dir) = state_dir_for("bad-child");
        // The daemon pid is still a real owner, so the session stays recoverable;
        // the child is what must not survive, because kill_child_group would turn
        // it into kill(0, ..) / kill(-1, ..).
        for raw in ["0", "-1", "-4242"] {
            fs::write(dir.join("s.pid"), format!("100\n{raw}")).expect("a pidfile is written");

            assert_eq!(
                read_pidfile("s"),
                Some((Pid::from_raw(100), None)),
                "child {raw} is dropped, the daemon kept"
            );
            assert!(
                pidfile_names("s", Pid::from_raw(100)),
                "the daemon still owns the name"
            );
        }

        fs::write(dir.join("s.pid"), "100\nnot a pid").expect("a garbage child is written");
        assert_eq!(
            read_pidfile("s"),
            Some((Pid::from_raw(100), None)),
            "a malformed child line is not a child"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_pidfile_drives_no_signal_or_state_removal() {
        let (_guard, dir) = state_dir_for("no-signal");
        fs::write(dir.join("s.pid"), "0\n0").expect("a pidfile is written");
        fs::write(dir.join("s.sock"), b"").expect("a socket file is written");

        // recover_session is the path that SIGTERMs a daemon and then the child's
        // process group: with no owner named it must not reach either.
        assert!(
            !recover_session("s"),
            "a pidfile with no owner recovers nothing"
        );
        assert!(
            dir.join("s.sock").exists() && dir.join("s.pid").exists(),
            "and removes no state"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_files_are_removed_only_by_their_owner() {
        let (_guard, dir) = state_dir_for("own");
        let owner = Pid::from_raw(100);
        write_pidfile("s", owner, None);
        fs::write(dir.join("s.sock"), b"").expect("a socket file is written");

        assert!(
            !remove_state_if_owned("s", Pid::from_raw(200)),
            "a daemon that does not own the name removes nothing"
        );
        assert!(dir.join("s.sock").exists() && dir.join("s.pid").exists());

        assert!(
            remove_state_if_owned("s", owner),
            "the owner removes its own state"
        );
        assert!(!dir.join("s.sock").exists() && !dir.join("s.pid").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tombstone_marks_a_name_killed_until_it_is_cleared() {
        let (_guard, dir) = state_dir_for("tombstone");
        assert!(!is_killed("s"), "a name nobody killed is not killed");

        write_tombstone("s", Pid::from_raw(4242)).expect("the tombstone is written");
        assert!(is_killed("s"), "the tombstone exists");
        assert!(dir.join("s.killed").exists(), "in the state dir, beside the pidfile");
        assert!(!dir.join("s.killed.tmp").exists(), "written through a rename, not left half-written");
        let body = fs::read_to_string(dir.join("s.killed")).expect("the tombstone is readable");
        let mut fields = body.split_whitespace();
        assert_eq!(fields.next(), Some("killed"), "body: {body:?}");
        assert!(
            fields.next().and_then(|s| s.parse::<u64>().ok()).is_some(),
            "the kill time is a number: {body:?}"
        );
        assert_eq!(fields.next(), Some("4242"), "the daemon that was killed: {body:?}");

        clear_tombstone("s").expect("the tombstone is removed");
        assert!(!is_killed("s"), "clearing makes the name creatable again");
        assert!(!dir.join("s.killed").exists());

        clear_tombstone("never-killed").expect("clearing a missing tombstone is a no-op");
        assert!(
            !is_killed("never-killed") && !dir.join("never-killed.killed").exists(),
            "clearing a name that was never killed creates nothing"
        );

        write_tombstone_none("orphan").expect("the daemon-less tombstone is written");
        let body = fs::read_to_string(dir.join("orphan.killed")).expect("the tombstone is written");
        assert_eq!(
            body.split_whitespace().last(),
            Some("0"),
            "a daemon-less tombstone names no owner: {body:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tombstone_creates_a_state_dir_that_does_not_exist_yet() {
        let (_guard, dir) = state_dir_for("tombstone-missing-dir");
        fs::remove_dir_all(&dir).expect("the state dir starts absent");

        write_tombstone_none("s").expect("the writer creates the dir it writes into");
        assert!(dir.join("s.killed").exists(), "so the kill is recorded after all");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A regular tombstone that cannot be unlinked (its state dir is read-only for
    /// this non-owner user) is still a kill the name cannot escape: the clear
    /// reports the failure instead of the name as creatable.
    #[test]
    fn a_tombstone_that_cannot_be_unlinked_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            // Root ignores the directory's write bit, so there is no failure to
            // observe and the assertion below would be meaningless.
            eprintln!("skipped: a root process can unlink from a read-only directory");
            return;
        }
        let (_guard, dir) = state_dir_for("tombstone-unreadable");
        write_tombstone_none("busy").expect("the tombstone is written");
        assert!(is_killed("busy"), "a regular file is a tombstone");

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500))
            .expect("the state dir loses its write bit");
        let cleared = clear_tombstone("busy");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .expect("the write bit is restored so the sandbox can be removed");

        assert!(
            cleared.is_err(),
            "a removal that failed is not reported as success: {cleared:?}"
        );
        assert!(is_killed("busy"), "and the name stays killed");
    }

    /// A directory squatting on `<name>.killed` is not a tombstone: the name was
    /// never killed by it, so it must stay creatable, and clearing the path must
    /// not recurse into it.
    #[test]
    fn a_directory_marker_does_not_kill_a_name_and_is_removed_without_recursing() {
        let (_guard, dir) = state_dir_for("marker-dir");
        fs::create_dir(dir.join("d.killed")).expect("the obstruction exists");
        assert_eq!(
            marker_state("d"),
            MarkerState::Foreign("directory"),
            "a directory is not a regular tombstone"
        );
        assert!(!is_killed("d"), "so the name is not killed by it");

        assert_eq!(
            clear_tombstone("d").expect("an empty directory is removed"),
            Cleared::Foreign("directory")
        );
        assert!(!dir.join("d.killed").exists(), "and the path is clear again");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A non-empty directory cannot be removed by a non-recursive clear, and that
    /// failure leaves the name creatable: the obstruction is reported, never
    /// recursed into, and never treated as a kill.
    #[test]
    fn a_foreign_marker_that_cannot_be_removed_is_reported_and_never_kills() {
        let (_guard, dir) = state_dir_for("marker-dir-nonempty");
        fs::create_dir_all(dir.join("n.killed")).expect("the obstruction exists");
        fs::write(dir.join("n.killed").join("inside"), b"x").expect("a file in the directory");

        assert!(!is_killed("n"), "the object does not pin the name");
        let cleared = clear_tombstone("n");
        assert!(
            cleared.is_err(),
            "a non-empty directory is not removed: {cleared:?}"
        );
        assert!(
            dir.join("n.killed").join("inside").exists(),
            "and nothing inside it was touched"
        );
        assert!(!is_killed("n"), "the name stays creatable regardless");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A symlink on the marker path is read as a symlink, not followed: it kills
    /// nothing, and clearing it unlinks the link while leaving its target alone.
    #[test]
    fn a_symlink_marker_does_not_kill_a_name_and_is_unlinked_not_followed() {
        let (_guard, dir) = state_dir_for("marker-symlink");
        let target = dir.join("sibling");
        fs::write(&target, b"keep me").expect("the target is written");
        std::os::unix::fs::symlink(&target, dir.join("s.killed")).expect("the link exists");

        assert_eq!(marker_state("s"), MarkerState::Foreign("symlink"));
        assert!(!is_killed("s"), "a link to a file is not a tombstone");

        assert_eq!(
            clear_tombstone("s").expect("the link is unlinked"),
            Cleared::Foreign("symlink")
        );
        assert!(!dir.join("s.killed").exists(), "the link is gone");
        assert!(
            target.exists() && fs::read_to_string(&target).unwrap() == "keep me",
            "and its target was neither removed nor written through"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The tombstone writer's temp file is created no-follow: a link planted at
    /// `<name>.killed.tmp` must not become the write's destination.
    #[test]
    fn a_temporary_marker_write_does_not_follow_a_planted_symlink() {
        let (_guard, dir) = state_dir_for("marker-tmp");
        let victim = dir.join("victim");
        fs::write(&victim, b"original").expect("the victim file is written");
        std::os::unix::fs::symlink(&victim, dir.join("s.killed.tmp")).expect("the link exists");

        write_tombstone_none("s").expect("the tombstone is written");

        assert_eq!(
            fs::read_to_string(&victim).expect("the victim is still readable"),
            "original",
            "the planted link was not written through"
        );
        assert!(is_killed("s"), "and the tombstone landed where it belongs");
        assert!(
            fs::symlink_metadata(dir.join("s.killed"))
                .expect("the tombstone exists")
                .file_type()
                .is_file(),
            "as a regular file, not a link"
        );
        assert!(
            !dir.join("s.killed.tmp").exists(),
            "and the temp file was renamed away"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Pipe end the probe's SIGTERM handler writes to (`-1` until installed).
    static PROBE_WITNESS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

    /// Async-signal-safe witness: one byte per SIGTERM that reaches the probe.
    extern "C" fn probe_on_term(_: i32) {
        let fd = PROBE_WITNESS.load(Ordering::SeqCst);
        if fd >= 0 {
            // SAFETY: the probe owns this pipe end until it exits, and write(2)
            // is async-signal-safe.
            unsafe { nix::libc::write(fd, b"!".as_ptr().cast(), 1) };
        }
    }

    /// Fork a probe that leads its own process group, records every SIGTERM it
    /// receives on a pipe, runs `body` and then exits 0.
    ///
    /// Returns only once the probe is ready to be signalled: it has called
    /// `setsid` (so its process group holds nothing but the probe, and a
    /// `kill(0, ..)` inside it can never reach the test harness) and has its
    /// SIGTERM handler in place. Signalling earlier would land on a group that
    /// does not exist yet, or kill the probe before it could witness anything.
    ///
    /// Returns the probe's pid and the read end of its witness pipe.
    fn signal_probe(body: impl FnOnce()) -> (Pid, i32) {
        let mut witness = [0i32; 2];
        let mut ready = [0i32; 2];
        assert_eq!(
            unsafe { nix::libc::pipe(witness.as_mut_ptr()) },
            0,
            "the witness pipe is created"
        );
        assert_eq!(
            unsafe { nix::libc::pipe(ready.as_mut_ptr()) },
            0,
            "the ready pipe is created"
        );
        match unsafe { unistd::fork() }.expect("the probe forks") {
            unistd::ForkResult::Parent { child } => {
                let _ = unsafe { nix::libc::close(witness[1]) };
                let _ = unsafe { nix::libc::close(ready[1]) };
                let mut byte = [0u8; 1];
                let n = unsafe { nix::libc::read(ready[0], byte.as_mut_ptr().cast(), 1) };
                let _ = unsafe { nix::libc::close(ready[0]) };
                assert!(
                    n == 1 && byte[0] == b'r',
                    "the probe is ready with its SIGTERM handler in place: {byte:?}"
                );
                (child, witness[0])
            }
            unistd::ForkResult::Child => {
                let _ = unsafe { nix::libc::close(witness[0]) };
                let _ = unsafe { nix::libc::close(ready[0]) };
                let _ = unistd::setsid();
                PROBE_WITNESS.store(witness[1], Ordering::SeqCst);
                let installed = unsafe {
                    signal::sigaction(
                        Signal::SIGTERM,
                        &SigAction::new(
                            SigHandler::Handler(probe_on_term),
                            SaFlags::empty(),
                            SigSet::empty(),
                        ),
                    )
                };
                let flag = if installed.is_ok() { b"r" } else { b"e" };
                let _ = unsafe { nix::libc::write(ready[1], flag.as_ptr().cast(), 1) };
                let _ = unsafe { nix::libc::close(ready[1]) };
                body();
                unsafe { nix::libc::_exit(0) };
            }
        }
    }

    /// Bytes the probe wrote to its witness pipe. Only called after the probe
    /// was reaped, so a signal that never arrived reads as end-of-file (`0`).
    fn witness_bytes(read_fd: i32) -> usize {
        let mut seen = 0;
        let mut buf = [0u8; 8];
        loop {
            let n = unsafe { nix::libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            seen += n as usize;
        }
        seen
    }

    #[test]
    fn nonpositive_child_is_never_signalled() {
        // Each of these, without the guard, aims a signal at something the
        // caller never named: 0 at the caller's own process group, -own at the
        // caller itself, -1 at every process it may signal, and i32::MIN at
        // both an unrelated pid and an overflow of the negation. (An arbitrary
        // negative value is the same negation as -own, so it is not repeated
        // here: on a regression it could signal a stranger.)
        let (probe, witness) = signal_probe(|| {
            let own = unistd::getpid();
            for raw in [0, -own.as_raw(), -1, i32::MIN] {
                kill_child_group(Pid::from_raw(raw), Duration::from_millis(100));
            }
        });

        let status = nix::sys::wait::waitpid(probe, None).expect("the probe is reaped");
        let seen = witness_bytes(witness);
        let _ = unsafe { nix::libc::close(witness) };
        assert_eq!(
            seen, 0,
            "no signalled process group or pid reached the probe"
        );
        assert!(
            matches!(status, nix::sys::wait::WaitStatus::Exited(_, 0)),
            "the probe ran to the end of its body: {status:?}"
        );
    }

    #[test]
    fn positive_child_is_still_signalled_with_its_group() {
        // The guard must not change the live path: SIGTERM to the child's group
        // (the probe witnesses it), then SIGKILL when the grace runs out with
        // the child still up.
        let (probe, witness) = signal_probe(|| {
            std::thread::sleep(Duration::from_secs(30));
        });

        kill_child_group(probe, Duration::from_millis(150));

        let status = nix::sys::wait::waitpid(probe, None).expect("the probe is reaped");
        let seen = witness_bytes(witness);
        let _ = unsafe { nix::libc::close(witness) };
        assert_eq!(seen, 1, "the child's process group received the SIGTERM");
        assert!(
            matches!(
                status,
                nix::sys::wait::WaitStatus::Signaled(_, Signal::SIGKILL, _)
            ),
            "and the grace ran out into a SIGKILL of the same group: {status:?}"
        );
    }

    #[test]
    fn a_log_smaller_than_the_bound_is_replayed_whole() {
        let (_guard, dir) = state_dir_for("replay-small");
        let path = dir.join("small.log");
        let whole = b"one\r\ntwo\r\nthree\r\n";
        fs::write(&path, whole).expect("the log is written");

        assert_eq!(
            replay_tail(&path, REPLAY_TAIL_BYTES),
            whole.to_vec(),
            "a log under the bound is replayed in full, unsnapped"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_oversized_log_replays_at_most_the_bound_and_starts_on_a_line() {
        let (_guard, dir) = state_dir_for("replay-big");
        let path = dir.join("big.log");
        let mut log = Vec::new();
        for n in 0..1000u32 {
            log.extend_from_slice(format!("{n:07}\r\n").as_bytes());
        }
        fs::write(&path, &log).expect("the log is written");
        let cap = 100;

        let tail = replay_tail(&path, cap);
        assert!(
            tail.len() as u64 <= cap,
            "the replay is bounded: {} bytes",
            tail.len()
        );
        assert!(log.ends_with(&tail), "the replay is the log's newest bytes");
        let nl = tail
            .iter()
            .position(|&b| b == b'\n')
            .expect("the window holds a line break");
        let mut first = &tail[..nl];
        if first.last() == Some(&b'\r') {
            first = &first[..first.len() - 1];
        }
        assert!(
            first.iter().all(|b| b.is_ascii_digit()),
            "the replay starts on a whole line, not mid-number: {:?}",
            String::from_utf8_lossy(first)
        );
        assert_eq!(first.len(), 7, "and on that line's own start");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tail_with_no_line_break_is_still_bounded() {
        let (_guard, dir) = state_dir_for("replay-nonl");
        let path = dir.join("nonl.log");
        let log = vec![b'x'; 500];
        fs::write(&path, &log).expect("the log is written");

        let tail = replay_tail(&path, 100);
        assert_eq!(tail.len(), 100, "an unsnappable tail is bounded anyway");
        assert_eq!(tail, log[log.len() - 100..], "and is the log's last bytes");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_slices_covers_the_input_exactly() {
        assert_eq!(
            replay_slices(b"").count(),
            0,
            "an empty replay yields no slices"
        );
        for len in [1usize, REPLAY_SLICE_BYTES, REPLAY_SLICE_BYTES + 1, 201_593] {
            let replay: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let slices: Vec<&[u8]> = replay_slices(&replay).collect();
            assert!(
                slices.iter().all(|slice| slice.len() <= REPLAY_SLICE_BYTES),
                "{len} bytes: every slice is within the bound"
            );
            assert_eq!(
                slices.len(),
                len.div_ceil(REPLAY_SLICE_BYTES),
                "{len} bytes: one slice per full window"
            );
            assert_eq!(
                slices.concat(),
                replay,
                "{len} bytes: covered byte for byte, in order"
            );
        }
    }

    #[test]
    fn an_empty_log_replays_nothing() {
        let (_guard, dir) = state_dir_for("replay-empty");
        let path = dir.join("empty.log");
        fs::write(&path, b"").expect("the empty log is written");

        assert!(replay_tail(&path, REPLAY_TAIL_BYTES).is_empty());
        assert!(
            replay_tail(&dir.join("absent.log"), REPLAY_TAIL_BYTES).is_empty(),
            "a log that is not there replays nothing"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
