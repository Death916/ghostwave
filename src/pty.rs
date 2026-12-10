//! PTY handling: forkpty + non-blocking master fd (adapted from ghostling-rs).

#![allow(unsafe_code)]

use std::{
    os::fd::{AsFd, AsRawFd, IntoRawFd, OwnedFd},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::Command,
    time::Duration,
};

use nix::{
    errno::Errno,
    fcntl::{self, OFlag},
    pty::ForkptyResult,
    sys::{signal, wait},
    unistd::{self, Pid},
};

#[derive(Clone, Copy, Debug, Default)]
pub struct WinSize {
    pub cols: u16,
    pub rows: u16,
    pub xpixel: u16,
    pub ypixel: u16,
}

impl WinSize {
    pub fn to_winsize(self) -> nix::pty::Winsize {
        nix::pty::Winsize {
            ws_col: self.cols,
            ws_row: self.rows,
            ws_xpixel: self.xpixel,
            ws_ypixel: self.ypixel,
        }
    }
}

#[derive(Debug)]
pub enum PtyMsg {
    Data(Vec<u8>),
    Eof,
    Error(String),
}

/// Handle to a pseudo-terminal master.
pub struct Pty(OwnedFd);

impl Pty {
    /// Spawn a program (default: user's shell) in a new pseudo-terminal.
    /// Master fd is set non-blocking so the app loop can poll it.
    pub fn new(
        size: WinSize,
        program: Option<&str>,
        args: &[&str],
        cwd: Option<&str>,
    ) -> std::io::Result<(Self, Child)> {
        match unsafe { nix::pty::forkpty(&size.to_winsize(), None)? } {
            ForkptyResult::Child => {
                let (shell, extra_args): (PathBuf, Vec<&str>) = match program {
                    Some(p) if !p.is_empty() => (PathBuf::from(p), args.to_vec()),
                    _ => {
                        // Prefer the passwd entry: $SHELL can be overridden by
                        // wrappers (nix-shell sets it to bash regardless of the
                        // user's real login shell). Real terminals use passwd.
                        let s = match unistd::User::from_uid(unistd::getuid()) {
                            Ok(Some(user)) if !user.shell.as_os_str().is_empty() => user.shell,
                            _ => match std::env::var_os("SHELL") {
                                Some(s) if !s.is_empty() => PathBuf::from(s),
                                _ => PathBuf::from("/bin/sh"),
                            },
                        };
                        (s, vec![])
                    }
                };
                let arg0 = shell.file_name().unwrap_or(shell.as_os_str());
                let mut cmd = Command::new(&shell);
                cmd.env("TERM", "xterm-256color").arg0(arg0);
                for a in &extra_args {
                    cmd.arg(a);
                }
                if let Some(c) = cwd {
                    if !c.is_empty() {
                        cmd.current_dir(c);
                    }
                }
                _ = cmd.exec();
                std::process::exit(127);
            }
            ForkptyResult::Parent { child, master: fd } => {
                let raw_flags = fcntl::fcntl(&fd, fcntl::F_GETFL)?;
                let flags = OFlag::from_bits_retain(raw_flags) | OFlag::O_NONBLOCK;
                _ = fcntl::fcntl(&fd, fcntl::F_SETFL(flags))?;
                Ok((Self(fd), Child::Active(child)))
            }
        }
    }

    /// Drain available output into `out` (caller reuses buffer to avoid allocation churn).
    /// Returns Err(EndOfStream) on EOF/EIO, Ok(()) otherwise.
    pub fn read_into(&self, out: &mut Vec<u8>) -> Result<(), PtyError> {
        let mut buf = [0u8; 65536];
        loop {
            match nix::unistd::read(&self.0, &mut buf) {
                Ok(0) => return Err(PtyError::EndOfStream),
                Ok(len) => out.extend_from_slice(&buf[..len]),
                Err(Errno::EAGAIN) => return Ok(()),
                Err(Errno::EINTR) => continue,
                Err(Errno::EIO) => return Err(PtyError::EndOfStream),
                Err(err) => return Err(PtyError::OtherError(err)),
            };
        }
    }

    /// Drain available output; returns the raw bytes read.
    /// Returns Err(EndOfStream) on EOF/EIO, Ok(bytes) otherwise.
    pub fn read(&self) -> Result<Vec<u8>, PtyError> {
        let mut out: Vec<u8> = Vec::with_capacity(65536);
        self.read_into(&mut out)?;
        Ok(out)
    }

    /// Spawns a dedicated background thread that polls and reads from the master PTY fd.
    /// This decouples PTY I/O throughput from the UI rendering/VSync frame rate.
    pub fn spawn_reader(&self) -> std::io::Result<std::sync::mpsc::Receiver<PtyMsg>> {
        let fd = self.0.try_clone()?;
        let (tx, rx) = std::sync::mpsc::sync_channel(512);
        std::thread::Builder::new()
            .name("ghostwave-pty-reader".into())
            .spawn(move || {
                use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
                let mut buf = [0u8; 65536];
                let mut poll_fds = [PollFd::new(fd.as_fd(), PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR)];
                loop {
                    match poll(&mut poll_fds, PollTimeout::NONE) {
                        Ok(_) => {
                            let revents = poll_fds[0].revents().unwrap_or(PollFlags::empty());
                            if revents.contains(PollFlags::POLLIN) {
                                match nix::unistd::read(&fd, &mut buf) {
                                    Ok(0) => {
                                        let _ = tx.send(PtyMsg::Eof);
                                        break;
                                    }
                                    Ok(len) => {
                                        if tx.send(PtyMsg::Data(buf[..len].to_vec())).is_err() {
                                            break;
                                        }
                                    }
                                    Err(Errno::EINTR) | Err(Errno::EAGAIN) => continue,
                                    Err(Errno::EIO) => {
                                        let _ = tx.send(PtyMsg::Eof);
                                        break;
                                    }
                                    Err(err) => {
                                        let _ = tx.send(PtyMsg::Error(err.to_string()));
                                        break;
                                    }
                                }
                            } else if revents.contains(PollFlags::POLLHUP) || revents.contains(PollFlags::POLLERR) {
                                let _ = tx.send(PtyMsg::Eof);
                                break;
                            }
                        }
                        Err(Errno::EINTR) => continue,
                        Err(_) => {
                            let _ = tx.send(PtyMsg::Eof);
                            break;
                        }
                    }
                }
            })?;
        Ok(rx)
    }

    /// Best-effort write; retries EINTR, advances past partial writes, drops
    /// the remainder on EAGAIN (back-pressure, like most terminals).
    pub fn write(&self, data: &[u8]) {
        let mut remaining = data;
        while !remaining.is_empty() {
            match nix::unistd::write(&self.0, remaining) {
                Ok(len) => remaining = &remaining[len..],
                Err(Errno::EINTR) => continue,
                Err(_) => break,
            }
        }
    }

    /// Duplicate the master fd as a raw int (for terminal effect callbacks
    /// that need to write responses, e.g. VT queries). Ownership transfers
    /// to the caller (the pane closes it on drop).
    pub fn dup_raw(&self) -> std::io::Result<i32> {
        let dup = nix::unistd::dup(&self.0)?;
        Ok(dup.into_raw_fd())
    }

    pub fn resize(&self, size: WinSize) {
        nix::ioctl_write_ptr_bad!(tiocswinsz, nix::libc::TIOCSWINSZ, nix::pty::Winsize);
        _ = unsafe { tiocswinsz(self.0.as_raw_fd(), &size.to_winsize()) };
    }

    pub fn as_raw_fd(&self) -> i32 {
        self.0.as_raw_fd()
    }
}

/// Child process state with reaping.
#[derive(Debug)]
pub enum Child {
    Active(Pid),
    Exited(Pid),
    Reaped(wait::WaitStatus),
}

impl Child {
    pub fn pid(&self) -> Option<Pid> {
        match *self {
            Child::Active(pid) | Child::Exited(pid) => Some(pid),
            Child::Reaped(_) => None,
        }
    }

    /// WNOHANG reap; transitions Active/Exited -> Reaped. Returns the child's exit
    /// code (128+signal for signal deaths) once it has actually exited.
    /// Call each frame.
    pub fn poll_reap(&mut self) -> Option<i32> {
        let pid = match *self {
            Child::Active(pid) | Child::Exited(pid) => pid,
            Child::Reaped(_) => return None,
        };

        match wait::waitpid(pid, Some(wait::WaitPidFlag::WNOHANG)) {
            Ok(wait::WaitStatus::Exited(_, c)) => {
                *self = Child::Reaped(wait::WaitStatus::Exited(pid, c));
                Some(c)
            }
            Ok(wait::WaitStatus::Signaled(_, sig, _)) => {
                let code = 128 + sig as i32;
                *self = Child::Reaped(wait::WaitStatus::Signaled(pid, sig, false));
                Some(code)
            }
            Ok(wait::WaitStatus::StillAlive) => None,
            Ok(wp) => {
                *self = Child::Reaped(wp);
                None
            }
            Err(Errno::ECHILD) => {
                *self = Child::Reaped(wait::WaitStatus::Exited(pid, 0));
                None
            }
            Err(_) => None,
        }
    }
}

/// Close out the child without ever blocking the caller.
///
/// SIGHUP is what a shell normally dies of, but a child is free to catch or
/// ignore it, and an unbounded `waitpid` here freezes whoever dropped the pane
/// — the whole app when a pane or session is closed, and the test worker when a
/// fixture is torn down. So the reap is polled with a deadline and escalated to
/// SIGKILL; a child that still refuses to die is left to the process's exit
/// rather than hanging the caller.
impl Drop for Child {
    fn drop(&mut self) {
        let pid = match *self {
            Child::Active(pid) | Child::Exited(pid) => pid,
            Child::Reaped(_) => return,
        };
        let _ = signal::kill(pid, signal::SIGHUP);
        if reap_within(pid, Duration::from_millis(500)) {
            return;
        }
        let _ = signal::kill(pid, signal::SIGKILL);
        let _ = reap_within(pid, Duration::from_millis(1500));
    }
}

/// Poll-reap `pid` until it is collected or `budget` runs out.
///
/// True once the child is gone (including the `ECHILD` case: something else
/// already reaped it). Never blocks longer than `budget`, never sleeps in a
/// tight loop.
fn reap_within(pid: Pid, budget: Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        match wait::waitpid(pid, Some(wait::WaitPidFlag::WNOHANG)) {
            Ok(wait::WaitStatus::StillAlive) => {}
            Ok(_) | Err(Errno::ECHILD) => return true,
            Err(_) => return false,
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[derive(Clone, Debug)]
pub enum PtyError {
    EndOfStream,
    OtherError(nix::errno::Errno),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size() -> WinSize {
        WinSize {
            cols: 80,
            rows: 24,
            xpixel: 800,
            ypixel: 600,
        }
    }

    /// Reads the master until the child closes its end (EOF/EIO), or 5s elapse.
    fn read_to_eof(pty: &Pty) -> Vec<u8> {
        let mut out = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match pty.read_into(&mut out) {
                Ok(()) => {
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
        out
    }

    fn fd_flags(fd: std::os::fd::BorrowedFd<'_>) -> i32 {
        fcntl::fcntl(fd, fcntl::FcntlArg::F_GETFD).expect("F_GETFD")
    }

    #[test]
    fn master_pty_has_cloexec_flag() {
        let (pty, child) = Pty::new(size(), Some("/bin/sh"), &["-c", "exit 0"], None)
            .expect("spawn shell should succeed");
        let master = fd_flags(pty.0.as_fd());
        assert_ne!(
            master & nix::libc::FD_CLOEXEC,
            0,
            "master pty fd must carry FD_CLOEXEC so children cannot inherit it"
        );
        let dup = pty.dup_raw().expect("dup_raw should succeed");
        let dup_flags = fd_flags(unsafe { std::os::fd::BorrowedFd::borrow_raw(dup) });
        unsafe { nix::libc::close(dup) };
        assert_ne!(
            dup_flags & nix::libc::FD_CLOEXEC,
            0,
            "dup_raw fd must carry FD_CLOEXEC so children cannot inherit it"
        );
        drop(child);
    }

    #[test]
    fn dropping_child_ignoring_sighup_does_not_block_caller() {
        let (pty, child) = Pty::new(
            size(),
            Some("/bin/sh"),
            &["-c", "trap '' HUP; echo ready; sleep 30"],
            None,
        )
        .expect("spawn shell should succeed");
        let mut out = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !out.windows(5).any(|w| w == b"ready") && std::time::Instant::now() < deadline {
            let _ = pty.read_into(&mut out);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            out.windows(5).any(|w| w == b"ready"),
            "child never reported that the SIGHUP trap was installed: {:?}",
            String::from_utf8_lossy(&out)
        );
        let start = std::time::Instant::now();
        drop(child);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(100),
            "Child::drop blocked the caller for {elapsed:?}; must return in under 100ms"
        );
        drop(pty);
    }

    #[test]
    fn child_gets_term_and_inherited_environment() {
        let (pty, mut child) = Pty::new(
            size(),
            Some("/bin/sh"),
            &["-c", "printf 'TERM=%s\\nPATH=%s\\n' \"$TERM\" \"$PATH\""],
            None,
        )
        .expect("spawn shell should succeed");
        let out = read_to_eof(&pty);
        let _ = child.poll_reap();
        let text = String::from_utf8_lossy(&out);
        let term = text
            .lines()
            .find_map(|l| l.strip_prefix("TERM="))
            .unwrap_or_default();
        let path = text
            .lines()
            .find_map(|l| l.strip_prefix("PATH="))
            .unwrap_or_default();
        assert_eq!(term, "xterm-256color", "child TERM was {text:?}");
        assert!(
            !path.is_empty(),
            "child PATH was empty; the environment was not inherited: {text:?}"
        );
    }

    #[test]
    fn child_starts_in_requested_cwd() {
        let (pty, child) = Pty::new(size(), Some("/bin/sh"), &["-c", "pwd"], Some("/tmp"))
            .expect("spawn shell should succeed");
        let out = read_to_eof(&pty);
        drop(child);
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.trim().ends_with("/tmp"),
            "child cwd output was {text:?}"
        );
    }

    #[test]
    fn child_poll_reap_captures_exit_code() {
        let size = WinSize {
            cols: 80,
            rows: 24,
            xpixel: 800,
            ypixel: 600,
        };
        let (pty, mut child) = Pty::new(size, Some("/bin/sh"), &["-c", "exit 42"], None)
            .expect("spawn shell should succeed");

        let rx = pty.spawn_reader().expect("reader thread should spawn");
        // Drain until EOF
        while let Ok(msg) = rx.recv() {
            if matches!(msg, PtyMsg::Eof) {
                break;
            }
        }

        // Poll reap until code is Some(42)
        let start = std::time::Instant::now();
        let mut exit_code = None;
        while start.elapsed() < std::time::Duration::from_secs(3) {
            if let Some(code) = child.poll_reap() {
                exit_code = Some(code);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        assert_eq!(exit_code, Some(42), "poll_reap should return exit code 42");
        assert!(matches!(child, Child::Reaped(_)), "child should transition to Reaped");
    }
}
