//! ghostd CLI — ghostwave remote session daemon.
//!
//! See the `ghostd` library for the shared machinery.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use nix::{
    errno::Errno,
    sys::{
        signal::{self, Signal},
        wait::{self, WaitPidFlag},
    },
    unistd::Pid,
};

use ghostd::{
    bind_listener, clear_tombstone, daemonize, dcs_size_msg, die, fd_poll, fd_poll_write, fd_read,
    gdbg, install_term_handler, is_killed, kill_child_group, killed_path, log_path, marker_state,
    pid_gone, probe_session, read_pidfile, recover_session, remove_state_if_owned, replay_tail,
    set_nonblock, set_term_size, socket_path, spawn_child, state_dir, term_size,
    truncate_log_front, write_all_blocking, write_pidfile, write_tombstone, write_tombstone_none,
    ATTACH_ENDED, ATTACH_KILLED, ATTACH_NO_SESSION, ATTACH_WEDGED, Cleared, DEFAULT_FIRST_ATTACH_SECS,
    DEFAULT_LOG_CAP_MB, KILL_SUPERSEDED, MarkerState, Probe, REPLAY_TAIL_BYTES, TERM_REQUESTED, VERSION,
};

/// How far past `--log-cap-mb` the ring log may grow before it is truncated, and
/// the low-water mark it is truncated to: a cap that truncates per read rewrites
/// tens of MiB per keystroke, so the write between two truncations is amortised.
const LOG_TRUNCATE_SLACK: u64 = 2 * 1024 * 1024;

/// The DCS introducer a ghostwave client sends to resize: `ESC P gw-size `.
const GW_SIZE_HEAD: &[u8] = b"\x1bPgw-size ";

/// Longest DCS the relay buffers; a `gw-size` message is far shorter.
const DCS_MAX: usize = 64;

/// How long a buffered DCS waits for its next byte before a lone Esc is sent on.
const DCS_WAIT_MS: i32 = 15;

fn eprintln_exit(msg: &str) -> ! {
    eprintln!("ghostd: {msg}");
    std::process::exit(1);
}

/// Whether `name` is a session name this CLI may derive a state path from.
///
/// Every command that *changes* state through a name-derived path (`new`, `kill`,
/// `unkill`) answers to this first, as does `kill-all` for each name it reads back
/// out of the state dir: the socket, pidfile, log and tombstone are all
/// `<state dir>/<name>.*`, so a name carrying a path separator — `../victim` —
/// would name a file outside the state dir and let a kill remove, tombstone or
/// signal another session's state.
fn valid_session_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.contains('\0') && name != "." && name != ".."
}

/// Accept loop. `tx` is where pty output is published for the client.
fn accept_loop(
    listener: UnixListener,
    name: &str,
    cmd: &[String],
    log_cap: u64,
    first_attach_secs: u64,
) {
    let log_file = log_path(name);
    let (pty_fd, child_pid) = spawn_child(cmd);
    // Two-line pidfile (daemon, then the pty child), written atomically: `kill`
    // and `recover_session` both read it to decide whose state this is, and a
    // half-written file names no owner at all.
    write_pidfile(name, nix::unistd::getpid(), Some(child_pid));
    let mut log = OpenOptions::new().create(true).append(true).open(&log_file).unwrap_or_else(|e| die(&format!("log: {e}")));
    let mut log_bytes = fs::metadata(&log_file).map(|m| m.len()).unwrap_or(0);

    let client_tx: Arc<Mutex<Option<mpsc::Sender<Vec<u8>>>>> = Arc::new(Mutex::new(None));
    let started = Instant::now();
    // Only a real attach sets this: a probe (`new`, `attach`'s liveness check)
    // must not keep a session alive or count as the client that joined it.
    let ever_attached = Arc::new(AtomicBool::new(false));

    // Main loop: drain the pty (always — even with no client, so output is
    // logged and children never stall), accept clients.
    let mut pty_read_buf = [0u8; 32768];
    loop {
        if TERM_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        // First-attach safeguard: a session nobody ever joined goes away.
        let unattached = !ever_attached.load(Ordering::SeqCst);
        if unattached && started.elapsed().as_secs() >= first_attach_secs {
            break;
        }
        let ready = match fd_poll(&mut [(pty_fd, true), (listener.as_raw_fd(), true)], 200) {
            Ok(r) => r,
            Err(Errno::EINTR) => continue,
            Err(_) => break,
        };
        if ready.contains(&1) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if ever_attached.load(Ordering::SeqCst) && client_tx.lock().unwrap().is_some() {
                        let _ = write_all_blocking(
                            stream.as_raw_fd(),
                            b"busy: another client is attached\n",
                        );
                    } else {
                        let tx = client_tx.clone();
                        let log_file = log_file.clone();
                        let name_owned = name.to_string();
                        let attached = Arc::clone(&ever_attached);
                        gdbg("daemon", &format!("{name}: accepted client"));
                        std::thread::spawn(move || {
                            handle_client(stream, &name_owned, &log_file, pty_fd, tx, &attached)
                        });
                    }
                }
                Err(_) => {}
            }
        }
        if ready.contains(&0) {
            match fd_read(pty_fd, &mut pty_read_buf) {
                Ok(0) | Err(Errno::EIO) => {
                    // Session program exited: session is over.
                    break;
                }
                Ok(n) => {
                    let chunk = &pty_read_buf[..n];
                    if log_bytes + chunk.len() as u64 > log_cap + LOG_TRUNCATE_SLACK {
                        let _ = log.flush();
                        truncate_log_front(&log_file, log_cap * 3 / 4);
                        log = OpenOptions::new().create(true).append(true).open(&log_file).unwrap_or(log);
                        log_bytes = fs::metadata(&log_file).map(|m| m.len()).unwrap_or(0);
                    }
                    let _ = log.write_all(chunk);
                    log_bytes += chunk.len() as u64;
                    if let Some(tx) = client_tx.lock().unwrap().as_ref() {
                        let _ = tx.send(chunk.to_vec());
                    }
                }
                Err(Errno::EAGAIN) => {}
                Err(_) => break,
            }
        }
        // Reap the child.
        _ = wait::waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG));
    }

    // Cleanup: kill the pty child's process group (TERM, then KILL if it
    // ignores), remove state. Never kill(-1) — that broadcasts SIGTERM to
    // every process this user owns on the host.
    kill_child_group(child_pid, Duration::from_secs(2));
    let _ = wait::waitpid(Pid::from_raw(-1), None);
    // Our own state only: a daemon that took the name over meanwhile owns those
    // files now, and deleting them would leave it unreachable and unkillable. The
    // log goes with them — replay is only ever the history of the daemon that is
    // attached to, and this one is done.
    if remove_state_if_owned(name, nix::unistd::getpid()) {
        let _ = fs::remove_file(&log_file);
    }
}

/// One attached client: apply size, ack, replay the log, then live relay.
fn handle_client(
    mut stream: UnixStream,
    name: &str,
    log_file: &Path,
    pty_fd: i32,
    tx: Arc<Mutex<Option<mpsc::Sender<Vec<u8>>>>>,
    ever_attached: &AtomicBool,
) {
    set_nonblock(stream.as_raw_fd());
    // Blocking dup for writes to the pty (client thread only; auto-closes on drop).
    let pty_write_raw = unsafe { nix::libc::dup(pty_fd) };
    if pty_write_raw < 0 {
        return;
    }
    let pty_write = unsafe { OwnedFd::from_raw_fd(pty_write_raw) };

    // 1. SIZE line, WAITED for. The original code read nonblocking and
    //    bailed on EAGAIN — if the client's handshake hadn't landed yet,
    //    the thread died silently and the attach hung forever with zero
    //    output (the reported `ds` symptom).
    let mut first_line = Vec::new();
    let mut byte = [0u8; 1];
    let mut got_size = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while first_line.len() < 128 && Instant::now() < deadline {
        if fd_poll(&mut [(stream.as_raw_fd(), true)], 200)
            .map(|r| r.is_empty())
            .unwrap_or(true)
        {
            continue;
        }
        match fd_read(stream.as_raw_fd(), &mut byte) {
            Ok(0) => break,
            Ok(_) => {
                first_line.push(byte[0]);
                if byte[0] == b'\n' {
                    got_size = true;
                    break;
                }
            }
            Err(Errno::EAGAIN) => {}
            Err(_) => break,
        }
    }
    if !got_size {
        gdbg("daemon", &format!("{name}: client left without SIZE"));
        return;
    }
    let line = String::from_utf8_lossy(&first_line);
    if line.trim() == "PING" {
        let _ = write_all_blocking(stream.as_raw_fd(), b"OK\n");
        return;
    }
    if let Some(rest) = line.strip_prefix("SIZE ") {
        let mut it = rest.trim().split(' ');
        if let (Some(c), Some(r)) = (it.next(), it.next()) {
            if let (Ok(c), Ok(r)) = (c.parse::<u16>(), r.parse::<u16>()) {
                set_term_size(pty_write.as_raw_fd(), c, r);
            }
        }
    } else {
        gdbg("daemon", &format!("{name}: bad SIZE line {line:?}"));
        return;
    }
    ever_attached.store(true, Ordering::SeqCst);

    // 2. ACK so attach/probe know the daemon is alive. (New protocol:
    //    a wedged daemon never answers, which lets attach fail fast and
    //    `new` recover the session instead of hanging forever.)
    if write_all_blocking(stream.as_raw_fd(), b"OK\n").is_err() {
        return;
    }

    // 3. Replay a bounded tail of the log — history continuity without wedging
    //    the attach on a huge scrollback (or re-replaying it on every retry).
    let replay = replay_tail(log_file, REPLAY_TAIL_BYTES);
    if !replay.is_empty() && write_all_blocking(stream.as_raw_fd(), &replay).is_err() {
        return;
    }
    gdbg("daemon", &format!("{name}: client attached, relaying"));

    // 3. Live relay. Publish our sender for the main loop.
    let (txc, rxc) = mpsc::channel::<Vec<u8>>();
    *tx.lock().unwrap() = Some(txc);

    let mut pty_out: Vec<u8> = Vec::new(); // pending bytes to the pty (DCS-stripped)
    let mut client_out: Vec<u8> = Vec::new(); // pending bytes to the client
    let mut in_dcs = false;
    let mut dcs_buf: Vec<u8> = Vec::new();
    let mut read_buf = [0u8; 32768];

    loop {
        let timeout_ms = if in_dcs { DCS_WAIT_MS } else { 100 };
        let ready = match fd_poll(&mut [(stream.as_raw_fd(), true)], timeout_ms) {
            Ok(r) => r,
            Err(Errno::EINTR) => continue,
            Err(_) => break,
        };
        if ready.is_empty() && in_dcs && dcs_buf.len() == 1 && dcs_buf[0] == 0x1b {
            pty_out.push(0x1b);
            in_dcs = false;
            dcs_buf.clear();
        }
        if ready.contains(&0) {
            match fd_read(stream.as_raw_fd(), &mut read_buf) {
                Ok(0) => break,
                Ok(n) => {
                    for &b in &read_buf[..n] {
                        if in_dcs {
                            dcs_buf.push(b);
                            let complete = dcs_buf.len() >= 2
                                && b == b'\\'
                                && dcs_buf[dcs_buf.len() - 2] == 0x1b;
                            if complete {
                                if !apply_size_message(&dcs_buf, pty_write.as_raw_fd()) {
                                    pty_out.extend_from_slice(&dcs_buf);
                                }
                                in_dcs = false;
                                dcs_buf.clear();
                            } else if dcs_buf.len() > DCS_MAX || !could_be_gw_size(&dcs_buf) {
                                pty_out.extend_from_slice(&dcs_buf);
                                in_dcs = false;
                                dcs_buf.clear();
                            }
                        } else if b == 0x1b {
                            in_dcs = true;
                            dcs_buf.clear();
                            dcs_buf.push(b);
                        } else {
                            pty_out.push(b);
                        }
                    }
                }
                Err(Errno::EAGAIN) => {}
                Err(_) => break,
            }
        }
        if !pty_out.is_empty() {
            let _ = write_all_blocking(pty_write.as_raw_fd(), &pty_out);
            pty_out.clear();
        }

        // Pty -> client (drain the channel; the main loop feeds it).
        while let Ok(chunk) = rxc.try_recv() {
            client_out.extend_from_slice(&chunk);
        }
        if !client_out.is_empty() {
            match stream.write(&client_out) {
                Ok(n) => {
                    client_out.drain(..n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        }
        // Session ended (pty EOF): send the tail, close.
        if tx.lock().unwrap().is_none() {
            while let Ok(chunk) = rxc.try_recv() {
                client_out.extend_from_slice(&chunk);
            }
            let _ = write_all_blocking(stream.as_raw_fd(), &client_out);
            break;
        }
    }
    *tx.lock().unwrap() = None;
}

/// Whether `buf` can still grow into a `gw-size` message; false means junk that
/// belongs on the pty.
fn could_be_gw_size(buf: &[u8]) -> bool {
    if buf.len() <= GW_SIZE_HEAD.len() {
        GW_SIZE_HEAD.starts_with(buf)
    } else {
        buf.starts_with(GW_SIZE_HEAD)
    }
}

/// Apply `ESC P gw-size <cols> <rows> ESC \` to `pty_fd`; whether `bytes` was one.
fn apply_size_message(bytes: &[u8], pty_fd: i32) -> bool {
    let Some(params) = bytes.strip_prefix(GW_SIZE_HEAD) else {
        return false;
    };
    let Some(params) = params.strip_suffix(b"\x1b\\") else {
        return false;
    };
    let text = String::from_utf8_lossy(params);
    let mut it = text.split_whitespace();
    match (it.next(), it.next(), it.next()) {
        (Some(c), Some(r), None) => match (c.parse::<u16>(), r.parse::<u16>()) {
            (Ok(c), Ok(r)) => {
                set_term_size(pty_fd, c, r);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// commands

/// Create a session and hand it to a daemon.
///
/// The order is the guarantee: probe first (a healthy session is never touched,
/// and a busy one is never created over), then recover a wedged daemon or refuse
/// to bind over it, then discard the previous daemon's log — replay is only ever
/// the history of the daemon that is attached to, and a session no daemon holds
/// has nothing to replay — then bind **before** daemonizing, so a stale socket is
/// cleared and a bind failure reaches the caller with a real exit status instead
/// of vanishing into `/dev/null`.
///
/// A killed name is refused before the probe unless `force` says otherwise, so a
/// session the user killed is never recreated by an automatic path. `force`
/// clears the tombstone only after the listener is bound, so a failed bind
/// leaves the name killed instead of quietly un-killing it.
fn cmd_new(name: &str, cmd: &[String], log_cap: u64, first_attach_secs: u64, force: bool) {
    if !valid_session_name(name) {
        die("bad session name");
    }
    if is_killed(name) && !force {
        die(&format!(
            "session '{name}' was killed — 'ghostd unkill {name}' to create it again (or 'ghostd new --force')"
        ));
    }
    let _ = fs::create_dir_all(state_dir());
    // Liveness check with RECOVERY: a socket that refuses connections is
    // stale (rebind); a daemon that accepts but never answers the SIZE
    // handshake is wedged — kill it and rebind fresh. Only a live,
    // answering daemon refuses the new session.
    match probe_session(name) {
        Probe::Healthy => die(&format!("session '{name}' already exists (attach instead)")),
        Probe::Unresponsive => {
            gdbg("new", &format!("{name}: wedged daemon — recovering"));
            if !recover_session(name) {
                die(&format!(
                    "'{name}' is held by a wedged daemon that will not die — kill it by hand"
                ));
            }
        }
        Probe::NoSession => {}
    }
    let log = log_path(name);
    if fs::metadata(&log).map(|m| m.len() > 0).unwrap_or(false) {
        eprintln!("ghostd: '{name}': discarding the previous session's log");
    }
    let _ = fs::write(&log, b"");
    let listener = bind_listener(name).unwrap_or_else(|e| die(&format!("{e}")));
    if force {
        // After the bind: a name this process cannot actually take stays killed.
        // A marker path that will not clear is that case — the daemon is up but
        // the name still reads killed (or something squats the marker path that
        // the next kill's tombstone could not be renamed over), so say so instead
        // of daemonizing.
        match clear_tombstone(name) {
            Err(e) => die(&format!(
                "'{name}' is bound, but its kill marker could not be cleared ({e}) — the name {}; remove {} by hand",
                if is_killed(name) { "still reads killed" } else { "cannot be recorded as killed" },
                killed_path(name).display()
            )),
            Ok(Cleared::Foreign(kind)) => eprintln!(
                "ghostd: '{name}': removed a {kind} at {} that was not a kill tombstone",
                killed_path(name).display()
            ),
            Ok(Cleared::Tombstone) | Ok(Cleared::Absent) => {}
        }
    }
    daemonize();
    install_term_handler();
    set_nonblock(listener.as_raw_fd());
    gdbg(
        "new",
        &format!("{name}: daemon up (pid {})", nix::unistd::getpid()),
    );
    accept_loop(listener, name, cmd, log_cap, first_attach_secs);
}

fn cmd_attach(name: &str) -> i32 {
    if !valid_session_name(name) {
        eprintln!("ghostd: bad session name");
        return 1;
    }
    let Some(mut stream) = ghostd::connect_with_retry(name) else {
        if is_killed(name) {
            eprintln!("ghostd: session '{name}' was killed — 'ghostd unkill {name}' to create it again");
            return ATTACH_KILLED;
        }
        eprintln!("ghostd: no session '{name}'");
        return ATTACH_NO_SESSION;
    };
    let stdin_fd = std::io::stdin().as_raw_fd();
    let size = term_size(stdin_fd).unwrap_or((80, 24));
    let _ = write_all_blocking(
        stream.as_raw_fd(),
        format!("SIZE {} {}\n", size.0, size.1).as_bytes(),
    );
    let _term = RawTerminal::new(stdin_fd);
    extern "C" fn on_winch(_: i32) {}
    unsafe {
        nix::sys::signal::sigaction(
            nix::sys::signal::Signal::SIGWINCH,
            &nix::sys::signal::SigAction::new(
                nix::sys::signal::SigHandler::Handler(on_winch),
                nix::sys::signal::SaFlags::empty(),
                nix::sys::signal::SigSet::empty(),
            ),
        )
        .ok();
    }
    set_nonblock(stream.as_raw_fd());

    let mut out_buf: Vec<u8> = Vec::new();
    let code = relay_attach(&mut stream, name, stdin_fd, &mut out_buf);
    flush_stdout(&mut out_buf);
    code
}

/// Restores the ssh pty an attach borrowed: its termios and its file flags.
///
/// Dropped on every exit path, so a failed attach never leaves the terminal raw.
struct RawTerminal {
    fd: i32,
    termios: Option<nix::libc::termios>,
    flags: Option<i32>,
}

impl RawTerminal {
    fn new(fd: i32) -> Self {
        let mut saved: Option<nix::libc::termios> = None;
        let mut t: nix::libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { nix::libc::tcgetattr(fd, &mut t) } == 0 {
            saved = Some(t);
            let mut raw = t;
            unsafe { nix::libc::cfmakeraw(&mut raw) };
            unsafe { nix::libc::tcsetattr(fd, nix::libc::TCSANOW, &raw) };
        }
        let flags = unsafe { nix::libc::fcntl(fd, nix::libc::F_GETFL) };
        set_nonblock(fd);
        Self {
            fd,
            termios: saved,
            flags: (flags >= 0).then_some(flags),
        }
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        if let Some(t) = self.termios {
            unsafe { nix::libc::tcsetattr(self.fd, nix::libc::TCSANOW, &t) };
        }
        if let Some(f) = self.flags {
            unsafe { nix::libc::fcntl(self.fd, nix::libc::F_SETFL, f) };
        }
    }
}

/// Write as much of `buf` to stdout as the terminal takes now; `buf` keeps the rest.
///
/// stdout shares stdin's non-blocking flags, so a full tty is waited on with POLLOUT.
fn flush_stdout(buf: &mut Vec<u8>) {
    while !buf.is_empty() {
        let n = unsafe { nix::libc::write(1, buf.as_ptr().cast(), buf.len()) };
        if n > 0 {
            buf.drain(..n as usize);
            continue;
        }
        match (n < 0).then(Errno::last) {
            Some(Errno::EINTR) => continue,
            Some(Errno::EAGAIN) => {
                if !fd_poll_write(1, 100) {
                    return;
                }
            }
            _ => return,
        }
    }
}

/// Handshake, then relay both ways until the session or the tty ends.
///
/// Returns the attach exit status; bytes stdout has not taken stay in `out_buf`.
fn relay_attach(stream: &mut UnixStream, name: &str, stdin_fd: i32, out_buf: &mut Vec<u8>) -> i32 {
    let mut in_buf = [0u8; 32768];

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut handshake: Vec<u8> = Vec::new();
    loop {
        if fd_poll(&mut [(stream.as_raw_fd(), true)], 200)
            .map(|r| r.is_empty())
            .unwrap_or(true)
        {
            if Instant::now() >= deadline {
                eprintln!("ghostd: session '{name}' not responding — recovering");
                return ATTACH_WEDGED;
            }
            continue;
        }
        match fd_read(stream.as_raw_fd(), &mut in_buf) {
            Ok(0) => {
                eprintln!("ghostd: session '{name}' closed");
                return ATTACH_ENDED;
            }
            Ok(n) => {
                handshake.extend_from_slice(&in_buf[..n]);
                if handshake.contains(&b'\n') || handshake.len() >= 3 {
                    break;
                }
            }
            Err(Errno::EAGAIN) => {}
            Err(_) => return ATTACH_NO_SESSION,
        }
    }
    let ok_seen = handshake.starts_with(b"OK\n");
    let rest = if ok_seen { &handshake[3..] } else { &handshake[..] };
    out_buf.extend_from_slice(rest);
    flush_stdout(out_buf);
    gdbg("attach", &format!("{name}: handshake ok, relaying"));

    let end_status = if ok_seen { ATTACH_ENDED } else { ATTACH_NO_SESSION };
    let mut last_size = term_size(stdin_fd);
    loop {
        let now = term_size(stdin_fd);
        if now != last_size {
            last_size = now;
            if let Some((c, r)) = now {
                let _ = write_all_blocking(stream.as_raw_fd(), dcs_size_msg(c, r).as_bytes());
            }
        }
        let ready = match fd_poll(&mut [(stdin_fd, true), (stream.as_raw_fd(), true)], 100) {
            Ok(r) => r,
            Err(Errno::EINTR) => continue,
            Err(_) => break,
        };
        if ready.contains(&0) {
            match fd_read(stdin_fd, &mut in_buf) {
                Ok(0) | Err(Errno::EIO) => break,
                Ok(n) => {
                    if write_all_blocking(stream.as_raw_fd(), &in_buf[..n]).is_err() {
                        break;
                    }
                }
                Err(Errno::EAGAIN) => {}
                Err(_) => break,
            }
        }
        if ready.contains(&1) {
            match fd_read(stream.as_raw_fd(), &mut in_buf) {
                Ok(0) => return end_status,
                Err(Errno::EAGAIN) => {}
                Ok(n) => {
                    out_buf.extend_from_slice(&in_buf[..n]);
                    flush_stdout(out_buf);
                }
                Err(_) => return end_status,
            }
        }
    }
    0
}

fn cmd_list() {
    let dir = state_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if let Some(base) = name.strip_suffix(".pid") {
            let pid = fs::read_to_string(e.path()).unwrap_or_default();
            let age = fs::metadata(socket_path(base))
                .and_then(|m| m.modified())
                .ok()
                .map(|t| t.elapsed().map(|d| d.as_secs()).unwrap_or(0));
            let log = fs::metadata(log_path(base)).map(|m| m.len()).unwrap_or(0);
            println!(
                "{base:<24} pid={} age={}s log={}B",
                pid.trim(),
                age.unwrap_or(0),
                log
            );
        }
    }
}

/// Kill a session's daemon, verify that it died, and leave a tombstone so
/// nothing recreates the name.
///
/// The pidfile names the victim; without one there is no owner to signal, so a
/// socket that still answers means a live daemon we must not delete out from
/// under (report it, and tombstone nothing — a daemon we cannot name is not a
/// daemon we may declare dead), while a refused socket is stale state we clear
/// and tombstone. State is removed only after the daemon is confirmed dead *and*
/// the pidfile still names it, so a daemon that took the name over meanwhile
/// keeps its own files; that case exits [`KILL_SUPERSEDED`] and writes no
/// tombstone, because the name now belongs to a live session. The log goes with
/// the dead daemon: replay is only ever the history of the daemon that is
/// attached to.
fn cmd_kill(name: &str) {
    // Before any path is derived from it: the socket, pidfile, log and tombstone
    // are all `<state dir>/<name>.*`, so a separator here would point the connect,
    // the removal and the tombstone at another session's files.
    if !valid_session_name(name) {
        die("bad session name");
    }
    let Some((daemon, child)) = read_pidfile(name) else {
        let sock = socket_path(name);
        if UnixStream::connect(&sock).is_ok() {
            eprintln!("ghostd: '{name}' has no pidfile but its daemon answers — kill it by hand");
            std::process::exit(1);
        }
        let _ = fs::remove_file(&sock);
        // No daemon to protect, so an orphan hunt is exactly right here — and the
        // tombstone is what keeps the next automatic attach from rebuilding it.
        // Without the tombstone there is nothing behind the claim, so a failed
        // write is reported instead of announced as a kill.
        if let Err(e) = write_tombstone_none(name) {
            eprintln!(
                "ghostd: no live session '{name}', but the kill could not be recorded ({e}) — '{name}' may be recreated"
            );
            std::process::exit(1);
        }
        println!("ghostd: no live session '{name}'; it stays killed until 'ghostd unkill {name}'");
        return;
    };
    // SIGTERM the daemon; its handler cleans up its own files. If it's
    // wedged, escalate: SIGKILL it and kill the session's process group
    // directly so a stuck daemon can't orphan the running program.
    let _ = signal::kill(daemon, Signal::SIGTERM);
    for _ in 0..30 {
        if pid_gone(daemon) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !pid_gone(daemon) {
        gdbg("kill", &format!("{name}: daemon {daemon} stuck, SIGKILL"));
        let _ = signal::kill(daemon, Signal::SIGKILL);
        for _ in 0..10 {
            if pid_gone(daemon) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if let Some(c) = child {
        kill_child_group(c, Duration::from_secs(2));
    }
    if !pid_gone(daemon) {
        // Say what happened rather than claiming a kill that did not happen. A
        // live session must never be marked dead, so no tombstone here either.
        eprintln!("ghostd: daemon {daemon} for '{name}' survived SIGKILL");
        std::process::exit(1);
    }
    // The daemon removes its own socket and pidfile as it exits, so "no pidfile
    // left" is the normal death path and not a successor. A pidfile that still
    // exists names a daemon that took the name over meanwhile — that one's state
    // and log are not ours to delete.
    let mut successor = !remove_state_if_owned(name, daemon) && read_pidfile(name).is_some();
    // Read once more, immediately before the tombstone: a `new` can bind in the
    // gap between the removal above and the write below. Reported, not prevented
    // — closing that gap for good needs a lock file, which this change does not
    // add.
    if !successor && read_pidfile(name).is_some_and(|(owner, _)| owner != daemon) {
        successor = true;
    }
    if successor {
        println!("ghostd: '{name}' was killed; another daemon now owns it");
        std::process::exit(KILL_SUPERSEDED);
    }
    let _ = fs::remove_file(log_path(name));
    // The name is only final once its tombstone is on disk: the state above is
    // already gone, so a failure here is reported as "the kill did not stick"
    // rather than as a kill.
    if let Err(e) = write_tombstone(name, daemon) {
        eprintln!(
            "ghostd: the daemon for '{name}' is dead, but the kill could not be recorded ({e}) — '{name}' may be recreated"
        );
        std::process::exit(1);
    }
    println!("ghostd: killed '{name}'");
}

/// Clear a name's kill marker, so it may be created again.
///
/// Idempotent: a name that was never killed exits 0 and creates nothing, which is
/// what lets the explicit-connect script call it blindly. A regular tombstone
/// that is there and cannot be removed is a failure: the name is still killed, so
/// the command must not claim otherwise. A *non*-tombstone object on the path (a
/// directory, a symlink) never killed the name: it is removed the safe way and
/// reported, or — when it cannot be removed — the command says the name is not
/// killed but the path is still occupied, instead of calling an untouched
/// obstruction a successful clear.
fn cmd_unkill(name: &str) {
    if !valid_session_name(name) {
        die("bad session name");
    }
    let marker = marker_state(name);
    match clear_tombstone(name) {
        Err(e) => match marker {
            MarkerState::Tombstone => die(&format!(
                "'{name}' is still killed: its tombstone could not be removed ({e})"
            )),
            _ => die(&format!(
                "'{name}' is not killed, but {} could not be removed ({e})",
                killed_path(name).display()
            )),
        },
        Ok(Cleared::Foreign(kind)) => println!(
            "ghostd: '{name}' may be created again (removed a {kind} at {} that was not a kill tombstone)",
            killed_path(name).display()
        ),
        Ok(Cleared::Tombstone) | Ok(Cleared::Absent) => {
            println!("ghostd: '{name}' may be created again")
        }
    }
}

fn cmd_kill_all() {
    let dir = state_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let mut any = false;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if let Some(base) = name.strip_suffix(".pid") {
            if !valid_session_name(base) {
                continue;
            }
            cmd_kill(base);
            any = true;
        }
    }
    if !any {
        println!("ghostd: no sessions");
    }
}

fn usage() -> ! {
    eprintln!(
        "ghostd {VERSION} — ghostwave remote session daemon\n\
         \n\
         usage:\n\
         \x20 ghostd new [--force] <name> [cmd...]  create a session (daemonizes)\n\
         \x20 ghostd attach <name>            attach to a session\n\
         \x20 ghostd unkill <name>            allow a killed name to be created again\n\
         \x20 ghostd list                     list sessions\n\
         \x20 ghostd kill <name>              kill a session (final until unkill)\n\
         \x20 ghostd kill-all                 kill all sessions\n\
         \x20 ghostd --version\n\
         \n\
         options (new):\n\
         \x20 --force                    create a name that was killed\n\
         \x20 --first-attach-secs <n>   exit if no client attaches within n secs (default {DEFAULT_FIRST_ATTACH_SECS})\n\
         \x20 --log-cap-mb <n>          ring log cap in MiB (default {DEFAULT_LOG_CAP_MB})\n\
         \n\
         exit status:\n\
         \x20 attach 1 no session (or busy)  3 wedged  4 ended  5 killed — do not create\n\
         \x20 kill   6 another daemon now owns the name — do not sweep for it\n\
         \n\
         state: {:?}",
        state_dir()
    );
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
    }
    match args[0].as_str() {
        "--version" | "version" => println!("ghostd {VERSION}"),
        "new" => {
            let mut log_cap = DEFAULT_LOG_CAP_MB * 1024 * 1024;
            let mut first_attach = DEFAULT_FIRST_ATTACH_SECS;
            let mut force = false;
            let mut name: Option<String> = None;
            let mut cmd: Vec<String> = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--force" => force = true,
                    "--log-cap-mb" => {
                        i += 1;
                        log_cap = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_LOG_CAP_MB) * 1024 * 1024;
                    }
                    "--first-attach-secs" => {
                        i += 1;
                        first_attach = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_FIRST_ATTACH_SECS);
                    }
                    a if name.is_none() => name = Some(a.to_string()),
                    a => cmd.push(a.to_string()),
                }
                i += 1;
            }
            let Some(name) = name else { usage() };
            cmd_new(&name, &cmd, log_cap, first_attach, force);
        }
        "attach" => {
            let Some(name) = args.get(1) else { usage() };
            std::process::exit(cmd_attach(name));
        }
        "unkill" => {
            let Some(name) = args.get(1) else { usage() };
            cmd_unkill(name);
        }
        "list" => cmd_list(),
        "kill" => {
            let Some(name) = args.get(1) else { usage() };
            cmd_kill(name);
        }
        "kill-all" => cmd_kill_all(),
        "--help" | "-h" | "help" => usage(),
        other => eprintln_exit(&format!("unknown command: {other}")),
    }
}
