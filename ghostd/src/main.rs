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
        atomic::Ordering,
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
    bind_listener, clear_tombstone, daemonize, dcs_size_msg, die, fd_poll, fd_read, gdbg,
    install_term_handler, is_killed, kill_child_group, killed_path, log_path, marker_state, pid_gone,
    probe_session, read_pidfile, recover_session, remove_state_if_owned, replay_slices,
    replay_tail, set_nonblock, set_term_size, socket_path, spawn_child, state_dir, term_size,
    truncate_log_front, write_all_blocking, write_pidfile, write_tombstone, write_tombstone_none,
    ATTACH_ENDED, ATTACH_KILLED, ATTACH_NO_SESSION, ATTACH_WEDGED, Cleared, DEFAULT_FIRST_ATTACH_SECS,
    DEFAULT_LOG_CAP_MB, KILL_SUPERSEDED, MarkerState, Probe, REPLAY_TAIL_BYTES, TERM_REQUESTED,
    VERSION, DCS_SIZE_HEAD,
};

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
    !name.is_empty() && !name.contains('/')
}

/// Accept loop. `tx` is where pty output is published for the client.
fn accept_loop(listener: UnixListener, name: &str, log_cap: u64, first_attach_secs: u64) {
    let log_file = log_path(name);
    let (pty_fd, child_pid) = spawn_child(&[]);
    // Two-line pidfile (daemon, then the pty child), written atomically: `kill`
    // and `recover_session` both read it to decide whose state this is, and a
    // half-written file names no owner at all.
    write_pidfile(name, nix::unistd::getpid(), Some(child_pid));
    let mut log = OpenOptions::new().create(true).append(true).open(&log_file).unwrap_or_else(|e| die(&format!("log: {e}")));
    let mut log_bytes = fs::metadata(&log_file).map(|m| m.len()).unwrap_or(0);

    let client_tx: Arc<Mutex<Option<mpsc::Sender<Vec<u8>>>>> = Arc::new(Mutex::new(None));
    let started = Instant::now();
    let mut ever_attached = false;

    // Main loop: drain the pty (always — even with no client, so output is
    // logged and children never stall), accept clients.
    let mut pty_read_buf = [0u8; 32768];
    loop {
        if TERM_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        // First-attach safeguard: a session nobody ever joined goes away.
        if !ever_attached && started.elapsed().as_secs() >= first_attach_secs {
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
                    if ever_attached && client_tx.lock().unwrap().is_some() {
                        let _ = write_all_blocking(
                            stream.as_raw_fd(),
                            b"busy: another client is attached\n",
                        );
                    } else {
                        ever_attached = true;
                        let tx = client_tx.clone();
                        let log_file = log_file.clone();
                        let name_owned = name.to_string();
                        gdbg(
                            "daemon",
                            &format!("{name}: accepted client (ever_attached={ever_attached})"),
                        );
                        std::thread::spawn(move || {
                            handle_client(stream, &name_owned, &log_file, pty_fd, tx)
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
                    log_bytes += chunk.len() as u64;
                    if log_bytes > log_cap {
                        let _ = log.flush();
                        truncate_log_front(&log_file, log_cap);
                        log_bytes = log_cap;
                        log = OpenOptions::new().create(true).append(true).open(&log_file).unwrap_or(log);
                    }
                    let _ = log.write_all(chunk);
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

/// The client→pty byte machine: strips the `\x1bPgw-size <cols> <rows>\x1b\\` DCS
/// messages a client sends on resize (they are applied to the pty, never
/// forwarded) and passes every other byte — including any other escape sequence —
/// through unchanged.
///
/// It is a state machine, not a per-read transform: the introducer can be split
/// across two reads, so one instance must see a client's whole stream. That is why
/// the replay and the live relay of one client share a single `ClientInput`.
#[derive(Default)]
struct ClientInput {
    /// Bytes bound for the pty that have not been written yet.
    pty_out: Vec<u8>,
    /// An `ESC` has been seen; the byte after it decides whether a DCS follows.
    in_dcs: bool,
    /// The DCS received so far, its introducer included.
    dcs_buf: Vec<u8>,
}

impl ClientInput {
    /// Feed one client read into the machine, then write what it forwards to
    /// `pty_fd` in one call.
    ///
    /// Only `ESC P` starts a size message: any other escape sequence (arrows are
    /// `ESC [ A`) is input the program must receive, or an interactive TUI freezes
    /// on mangled keystrokes.
    fn feed(&mut self, bytes: &[u8], pty_fd: i32) {
        for &b in bytes {
            if self.in_dcs {
                if self.dcs_buf.len() == 1 && b != b'P' {
                    // ESC followed by anything but 'P': not a DCS — emit the ESC
                    // and re-handle `b`.
                    self.pty_out.push(0x1b);
                    self.in_dcs = false;
                    self.dcs_buf.clear();
                    if b == 0x1b {
                        self.in_dcs = true;
                        self.dcs_buf.push(b);
                    } else {
                        self.pty_out.push(b);
                    }
                } else {
                    self.dcs_buf.push(b);
                    if self.dcs_buf.len() > 64 {
                        // Too long to be a size message: drop what was collected.
                        self.in_dcs = false;
                        self.dcs_buf.clear();
                    } else if b == b'\\'
                        && self.dcs_buf.len() >= 2
                        && self.dcs_buf[self.dcs_buf.len() - 2] == 0x1b
                    {
                        // complete DCS: \x1bPgw-size <c> <r>\x1b\\
                        if let Some(rest) = self.dcs_buf.strip_prefix(DCS_SIZE_HEAD) {
                            // `dcs_buf` includes the introducer and ends with the
                            // two-byte ST (`ESC \`) that closed the DCS — neither
                            // belongs in the parameters.
                            let params = &rest[..rest.len().saturating_sub(2)];
                            let spec = String::from_utf8_lossy(params);
                            let mut it = spec.split_whitespace();
                            if let (Some(c), Some(r)) = (it.next(), it.next()) {
                                if let (Ok(c), Ok(r)) = (c.parse::<u16>(), r.parse::<u16>()) {
                                    set_term_size(pty_fd, c, r);
                                }
                            }
                        }
                        self.in_dcs = false;
                        self.dcs_buf.clear();
                    }
                }
            } else if b == 0x1b {
                self.in_dcs = true;
                self.dcs_buf.clear();
                self.dcs_buf.push(b);
            } else {
                self.pty_out.push(b);
            }
        }
        if !self.pty_out.is_empty() {
            // Flush to the pty (blocking fd: backpressure is fine).
            let _ = write_all_blocking(pty_fd, &self.pty_out);
            self.pty_out.clear();
        }
    }
}

/// Read what the client has already sent and feed it to the pty, returning at the
/// first `EAGAIN`: a bounded, non-blocking drain, with no sleep and no wait.
///
/// Called between two slices of the replay — and by the live relay — so a client's
/// input is never behind the whole tail.
fn service_client_input(stream: &UnixStream, input: &mut ClientInput, pty_fd: i32) {
    let mut buf = [0u8; 32768];
    loop {
        match fd_read(stream.as_raw_fd(), &mut buf) {
            Ok(0) | Err(Errno::EAGAIN) => break,
            Ok(n) => input.feed(&buf[..n], pty_fd),
            Err(Errno::EINTR) => continue,
            Err(_) => break,
        }
    }
}

/// One attached client: apply size, ack, replay the log, then live relay.
fn handle_client(
    mut stream: UnixStream,
    name: &str,
    log_file: &Path,
    pty_fd: i32,
    tx: Arc<Mutex<Option<mpsc::Sender<Vec<u8>>>>>,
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

    // 2. ACK so attach/probe know the daemon is alive. (New protocol:
    //    a wedged daemon never answers, which lets attach fail fast and
    //    `new` recover the session instead of hanging forever.)
    if write_all_blocking(stream.as_raw_fd(), b"OK\n").is_err() {
        return;
    }

    // 3. Replay a bounded tail of the log — history continuity without wedging
    //    the attach on a huge scrollback (or re-replaying it on every retry). It
    //    goes out in `REPLAY_SLICE_BYTES` slices and the client's own input is
    //    serviced between two of them: the replay is history, not a lock, so a
    //    keystroke that arrives during it reaches the program without waiting for
    //    a slow peer to accept the rest of the tail.
    let replay = replay_tail(log_file, REPLAY_TAIL_BYTES);
    let mut input = ClientInput::default();
    for slice in replay_slices(&replay) {
        if write_all_blocking(stream.as_raw_fd(), slice).is_err() {
            return;
        }
        service_client_input(&stream, &mut input, pty_write.as_raw_fd());
    }
    gdbg("daemon", &format!("{name}: client attached, relaying"));

    // 3. Live relay. Publish our sender for the main loop.
    let (txc, rxc) = mpsc::channel::<Vec<u8>>();
    *tx.lock().unwrap() = Some(txc);

    let mut client_out: Vec<u8> = Vec::new(); // pending bytes to the client
    let mut read_buf = [0u8; 32768];

    loop {
        let ready = match fd_poll(&mut [(stream.as_raw_fd(), true)], 100) {
            Ok(r) => r,
            Err(Errno::EINTR) => continue,
            Err(_) => break,
        };
        let stream_ready = ready.contains(&0);

        // Client -> pty, through the same machine the replay used: a size message
        // split across the replay/live boundary still completes there.
        if stream_ready {
            match fd_read(stream.as_raw_fd(), &mut read_buf) {
                Ok(0) | Err(Errno::EAGAIN) => {}
                Ok(n) => input.feed(&read_buf[..n], pty_write.as_raw_fd()),
                Err(_) => return,
            }
        }
        // Stream closed -> client gone; daemon keeps the session alive.
        if stream_ready
            && !fd_poll(&mut [(stream.as_raw_fd(), true)], 0)
                .map(|r| r.is_empty())
                .unwrap_or(false)
        {
            // POLLHUP/POLLERR without readable data: socket closed.
            let mut probe = [0u8; 1];
            if matches!(fd_read(stream.as_raw_fd(), &mut probe), Ok(0)) {
                break;
            }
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
            let _ = stream.write_all(&client_out);
            break;
        }
    }
    *tx.lock().unwrap() = None;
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
    accept_loop(listener, name, log_cap, first_attach_secs);
}

fn cmd_attach(name: &str) {
    let Some(mut stream) = ghostd::connect_with_retry(name) else {
        // A killed name is absent *and* blocked: report it as terminal instead of
        // the 1 that a caller may follow with `new`, or every reconnect would
        // rebuild the session the user just killed.
        if is_killed(name) {
            eprintln!("ghostd: session '{name}' was killed — 'ghostd unkill {name}' to create it again");
            std::process::exit(ATTACH_KILLED);
        }
        eprintln!("ghostd: no session '{name}'");
        std::process::exit(ATTACH_NO_SESSION);
    };
    // Send our terminal size; listen for SIGWINCH and re-send as DCS.
    // Always send a SIZE line (the daemon's handshake requires it) —
    // fall back to 80x24 when stdin isn't a tty.
    let stdin_fd = std::io::stdin().as_raw_fd();
    let size = term_size(stdin_fd).unwrap_or((80, 24));
    let _ = stream.write_all(format!("SIZE {} {}\n", size.0, size.1).as_bytes());
    // Raw-mode stdin: the ssh pty's line discipline must not eat control
    // bytes. In canonical mode Ctrl+C SIGINTs THIS process (dropping the
    // connection) and arrow keys get echo-buffered as ^[[A instead of
    // reaching the session's shell. cfmakeraw disables ICANON/ECHO/ISIG
    // so every byte (0x03, arrows, …) flows through to the daemon, which
    // writes it to the child pty (the shell there re-enables its own
    // signal handling).
    let mut t: nix::libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { nix::libc::tcgetattr(stdin_fd, &mut t) } == 0 {
        unsafe { nix::libc::cfmakeraw(&mut t) };
        unsafe { nix::libc::tcsetattr(stdin_fd, nix::libc::TCSANOW, &t) };
    }
    let mut last_size = term_size(stdin_fd);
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
    set_nonblock(stdin_fd);
    set_nonblock(stream.as_raw_fd());

    let mut in_buf = [0u8; 32768];
    let mut out_buf: Vec<u8> = Vec::new(); // pending bytes to stdout

    // Handshake: wait (bounded) for the daemon's "OK\n" ack. A healthy daemon
    // acks right after the SIZE line; a wedged one never answers — exit 3 so the
    // caller recovers the daemon instead of hanging forever with zero output. A
    // daemon that accepts and then closes before acking has ended the session:
    // exit 4, the code that says "do not recreate me".
    //
    // `ok_seen` is what the relay's own EOF is read against: a session that ends
    // *after* the ack ended while we were attached (4), while a connection that
    // closed without ever acking was never a session we had — that is the busy
    // shape, whose refusal text arrives as this first chunk (1).
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut ok_seen = false;
    loop {
        if fd_poll(&mut [(stream.as_raw_fd(), true)], 200)
            .map(|r| r.is_empty())
            .unwrap_or(true)
        {
            if Instant::now() >= deadline {
                eprintln!("ghostd: session '{name}' not responding — recovering");
                std::process::exit(ATTACH_WEDGED);
            }
            continue;
        }
        match fd_read(stream.as_raw_fd(), &mut in_buf) {
            Ok(0) => {
                eprintln!("ghostd: session '{name}' closed");
                std::process::exit(ATTACH_ENDED);
            }
            Ok(n) => {
                let data = &in_buf[..n];
                if out_buf.is_empty() && data.starts_with(b"OK\n") {
                    ok_seen = true;
                    out_buf.extend_from_slice(&data[3..]);
                } else {
                    out_buf.extend_from_slice(data);
                }
                break;
            }
            Err(Errno::EAGAIN) => {}
            Err(_) => std::process::exit(ATTACH_NO_SESSION),
        }
    }
    gdbg("attach", &format!("{name}: handshake ok, relaying"));

    loop {
        // SIGWINCH: resend the size.
        let now = term_size(stdin_fd);
        if now != last_size {
            last_size = now;
            if let Some((c, r)) = now {
                let _ = stream.write_all(dcs_size_msg(c, r).as_bytes());
            }
        }
        let ready = match fd_poll(&mut [(stdin_fd, true), (stream.as_raw_fd(), true)], 100) {
            Ok(r) => r,
            Err(Errno::EINTR) => continue,
            Err(_) => break,
        };
        if ready.contains(&0) {
            match fd_read(stdin_fd, &mut in_buf) {
                // stdin EOF/EIO: the ssh client is gone — exit instead of
                // spinning on POLLHUP at 100% CPU (was ignored before).
                Ok(0) | Err(Errno::EIO) => break,
                Ok(n) => {
                    if stream.write_all(&in_buf[..n]).is_err() {
                        break;
                    }
                }
                Err(Errno::EAGAIN) => {}
                Err(_) => break,
            }
        }
        if ready.contains(&1) {
            match fd_read(stream.as_raw_fd(), &mut in_buf) {
                // The daemon closed the connection. After the ack the session is
                // over (it ended, or was killed, while we were attached) — 4, so
                // a caller does not recreate it. Without an ack there was never a
                // session to have: a busy daemon refuses and drops the stream
                // before `OK\n`, and that must stay 1 so the pane retries.
                Ok(0) => std::process::exit(if ok_seen {
                    ATTACH_ENDED
                } else {
                    ATTACH_NO_SESSION
                }),
                Err(Errno::EAGAIN) => {}
                Ok(n) => out_buf.extend_from_slice(&in_buf[..n]),
                // A reset is the same event as an EOF — the daemon closed while
                // our SIZE line was still unread, which is exactly what the busy
                // refusal does — so it takes the same decision instead of a clean
                // exit that would leave the pane with zero retries.
                Err(_) => std::process::exit(if ok_seen {
                    ATTACH_ENDED
                } else {
                    ATTACH_NO_SESSION
                }),
            }
            // stdout is blocking: write as much as possible now.
            let mut i = 0;
            while i < out_buf.len() {
                let n = unsafe { nix::libc::write(1, out_buf[i..].as_ptr().cast(), out_buf.len() - i) };
                if n > 0 {
                    i += n as usize;
                } else {
                    break;
                }
            }
            out_buf.drain(..i);
        }
    }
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
            cmd_attach(name);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Seek as _};

    /// A blocking fd that records what `feed` writes to the pty, and the file the
    /// bytes land in. A regular file is written and read back exactly like the pty
    /// fd would be, and `set_term_size` on it fails harmlessly.
    fn pty_sink(tag: &str) -> (fs::File, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "ghostd-feed-{tag}-{}.bin",
            std::process::id()
        ));
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .expect("a pty sink is opened");
        (file, path)
    }

    /// What the sink received, once the sink is closed.
    fn drained(mut file: fs::File, path: &Path) -> Vec<u8> {
        let mut written = Vec::new();
        file.seek(std::io::SeekFrom::Start(0)).expect("rewind the sink");
        file.read_to_end(&mut written).expect("read the sink back");
        let _ = fs::remove_file(path);
        written
    }

    #[test]
    fn client_input_strips_a_size_message_split_across_reads() {
        let (file, path) = pty_sink("dcs");
        let mut input = ClientInput::default();
        // The introducer, the message and the input after it arrive in three reads,
        // which is what a socket does with a `SIZE` line and a command.
        input.feed(b"\x1bPgw-si", file.as_raw_fd());
        input.feed(b"ze 120 40\x1b\\", file.as_raw_fd());
        input.feed(b"ls\r", file.as_raw_fd());
        assert_eq!(
            drained(file, &path),
            b"ls\r",
            "the size message is stripped, never forwarded"
        );
    }

    #[test]
    fn client_input_applies_a_size_message_to_the_pty() {
        // A real pty pair: `feed` writes to the master and TIOCGWINSZ reads back the
        // window size the session's program would see. A regular file cannot observe
        // the ioctl, so the applied half of the DCS behaviour needs a pty.
        let ws = nix::pty::Winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
        let pty = nix::pty::openpty(Some(&ws), None).expect("a pty pair is opened");
        let mut input = ClientInput::default();
        input.feed(b"\x1bPgw-si", pty.master.as_raw_fd());
        input.feed(b"ze 120 40\x1b\\", pty.master.as_raw_fd());
        assert_eq!(
            term_size(pty.master.as_raw_fd()),
            Some((120, 40)),
            "a complete size message resizes the session's pty"
        );
    }

    #[test]
    fn client_input_passes_escapes_that_are_not_size_messages() {
        let (file, path) = pty_sink("esc");
        let mut input = ClientInput::default();
        // An arrow key is `ESC [ A`: an ESC that does not introduce a DCS must be
        // forwarded with the bytes that follow it, or a TUI freezes on mangled input.
        input.feed(b"\x1b[A\x1b", file.as_raw_fd());
        input.feed(b"[1;5C", file.as_raw_fd());
        assert_eq!(
            drained(file, &path),
            b"\x1b[A\x1b[1;5C",
            "every non-size escape sequence reaches the program"
        );
    }

    #[test]
    fn client_input_drops_an_overlong_dcs() {
        let (file, path) = pty_sink("overlong");
        let mut input = ClientInput::default();
        // `ESC P` plus 63 more bytes fills the 64-byte buffer with no terminator:
        // that is not a size message, so it is dropped and later bytes still pass.
        let mut bytes = b"\x1bP".to_vec();
        bytes.extend(std::iter::repeat(b'x').take(63));
        bytes.extend_from_slice(b"ok");
        input.feed(&bytes, file.as_raw_fd());
        assert_eq!(
            drained(file, &path),
            b"ok",
            "an overlong DCS is discarded, the input after it is not"
        );
    }
}
