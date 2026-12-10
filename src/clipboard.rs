//! Native in-process clipboard access via arboard (Wayland + X11) with CLI tool fallback.
//!
//! All `arboard` calls run on one dedicated worker thread that owns the sole [`Clipboard`];
//! callers hand work over a channel and wait at most [`READ_TIMEOUT`] for a read reply, so a
//! stalled clipboard owner can neither block nor deadlock the UI thread.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, channel, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use arboard::{Clipboard, GetExtLinux, LinuxClipboardKind, SetExtLinux};

/// How long a caller waits for the clipboard worker before falling back to the CLI tools.
const READ_TIMEOUT: Duration = Duration::from_millis(50);

/// How long the CLI read fallback waits for a helper tool before killing and reaping it.
const CLI_READ_TIMEOUT: Duration = Duration::from_millis(500);

static LAST_COPIED: Mutex<Option<String>> = Mutex::new(None);
static LAST_PRIMARY: Mutex<Option<String>> = Mutex::new(None);

/// A clipboard request processed by the worker thread.
enum ClipReq {
    Write {
        text: String,
        primary: bool,
    },
    Read {
        primary: bool,
        reply_tx: Sender<Option<String>>,
    },
}

/// Returns the process-wide worker channel, spawning the clipboard worker on first use.
fn sender() -> &'static Sender<ClipReq> {
    static TX: OnceLock<Sender<ClipReq>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || clipboard_worker(rx));
        tx
    })
}

fn clipboard_worker(rx: Receiver<ClipReq>) {
    let mut clipboard: Option<Clipboard> = None;
    while let Ok(req) = rx.recv() {
        if clipboard.is_none() {
            clipboard = Clipboard::new().ok();
        }
        match req {
            ClipReq::Write { text, primary } => {
                let written = match clipboard.as_mut() {
                    Some(cb) if primary => cb
                        .set()
                        .clipboard(LinuxClipboardKind::Primary)
                        .text(text.clone())
                        .is_ok(),
                    Some(cb) => cb.set_text(text.clone()).is_ok(),
                    None => false,
                };
                if !written {
                    write_text_cli(&text, primary);
                }
            }
            ClipReq::Read { primary, reply_tx } => {
                let text = match clipboard.as_mut() {
                    Some(cb) if primary => {
                        cb.get().clipboard(LinuxClipboardKind::Primary).text().ok()
                    }
                    Some(cb) => cb.get_text().ok(),
                    None => None,
                };
                let _ = reply_tx.send(text);
            }
        }
    }
}

fn remember(slot: &Mutex<Option<String>>, text: &str) {
    if let Ok(mut cached) = slot.lock() {
        *cached = Some(text.to_string());
    }
}

fn cached(slot: &Mutex<Option<String>>) -> Option<String> {
    slot.lock()
        .ok()
        .and_then(|cached| cached.clone())
        .filter(|text| !text.is_empty())
}

/// Queues `text` for the system clipboard and returns whether the request was accepted.
pub fn write_text(text: &str) -> bool {
    remember(&LAST_COPIED, text);
    let req = ClipReq::Write {
        text: text.to_string(),
        primary: false,
    };
    if sender().send(req).is_ok() {
        true
    } else {
        write_text_cli(text, false)
    }
}

/// Queues `text` for the PRIMARY selection and returns whether the request was accepted.
pub fn write_primary_text(text: &str) -> bool {
    remember(&LAST_PRIMARY, text);
    let req = ClipReq::Write {
        text: text.to_string(),
        primary: true,
    };
    if sender().send(req).is_ok() {
        true
    } else {
        write_text_cli(text, true)
    }
}

/// Reads the system clipboard, falling back to CLI tools and then the last in-app copy.
pub fn read_text() -> Option<String> {
    if let Some(text) = read_via_worker(false).filter(|t| !t.is_empty()) {
        return Some(text);
    }
    if let Some(text) = read_text_cli(false).filter(|t| !t.is_empty()) {
        return Some(text);
    }
    cached(&LAST_COPIED)
}

/// Reads the PRIMARY selection, falling back to CLI tools and then the last in-app copy.
pub fn read_primary_text() -> Option<String> {
    if let Some(text) = read_via_worker(true).filter(|t| !t.is_empty()) {
        return Some(text);
    }
    if let Some(text) = read_text_cli(true).filter(|t| !t.is_empty()) {
        return Some(text);
    }
    cached(&LAST_PRIMARY).or_else(|| cached(&LAST_COPIED))
}

fn read_via_worker(primary: bool) -> Option<String> {
    let (reply_tx, reply_rx) = channel();
    sender().send(ClipReq::Read { primary, reply_tx }).ok()?;
    reply_rx.recv_timeout(READ_TIMEOUT).ok().flatten()
}

// ---- CLI tool fallbacks ---------------------------------------------------

fn tool_candidates(is_copy: bool) -> Vec<&'static str> {
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    if is_copy {
        if has_wayland {
            vec!["wl-copy", "xclip", "xsel"]
        } else {
            vec!["xclip", "xsel", "wl-copy"]
        }
    } else {
        if has_wayland {
            vec!["wl-paste", "xclip", "xsel"]
        } else {
            vec!["xclip", "xsel", "wl-paste"]
        }
    }
}

fn find_cmd(names: &[&'static str]) -> Option<PathBuf> {
    let mut search_dirs = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            search_dirs.push(d);
        }
    }
    for fallback in [
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/run/current-system/sw/bin",
    ] {
        let p = PathBuf::from(fallback);
        if !search_dirs.contains(&p) {
            search_dirs.push(p);
        }
    }

    for &name in names {
        for dir in &search_dirs {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn write_text_cli(text: &str, primary: bool) -> bool {
    let candidates = tool_candidates(true);
    let Some(bin) = find_cmd(&candidates) else {
        return false;
    };
    let bin_name = bin.file_name().and_then(|f| f.to_str()).unwrap_or("");
    let mut c = Command::new(&bin);
    c.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());

    if bin_name == "wl-copy" {
        if primary {
            c.arg("--primary");
        }
    } else if bin_name == "xclip" {
        c.arg("-selection").arg(if primary { "primary" } else { "clipboard" });
    } else if bin_name == "xsel" {
        if primary {
            c.arg("--primary").arg("--input");
        } else {
            c.arg("--clipboard").arg("--input");
        }
    }

    let Ok(mut child) = c.spawn() else {
        return false;
    };
    let text = text.to_string();
    std::thread::spawn(move || {
        if let Some(mut si) = child.stdin.take() {
            use std::io::Write;
            let _ = si.write_all(text.as_bytes());
            let _ = si.flush();
            drop(si);
        }
        let _ = child.wait();
    });
    true
}

fn read_text_cli(primary: bool) -> Option<String> {
    for name in tool_candidates(false) {
        let Some(bin) = find_cmd(&[name]) else {
            continue;
        };
        let mut c = Command::new(&bin);
        if name == "wl-paste" {
            if primary {
                c.arg("--primary");
            }
            c.arg("--no-newline");
        } else if name == "xclip" {
            c.arg("-selection")
                .arg(if primary { "primary" } else { "clipboard" })
                .arg("-o");
        } else if name == "xsel" {
            if primary {
                c.arg("--primary").arg("--output");
            } else {
                c.arg("--clipboard").arg("--output");
            }
        }
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let Ok(mut child) = c.spawn() else {
            continue;
        };
        let (tx, rx) = channel();
        let stdout = child.stdout.take();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut out = Vec::new();
            if let Some(mut stdout) = stdout {
                let _ = stdout.read_to_end(&mut out);
            }
            let _ = tx.send(out);
        });

        match rx.recv_timeout(CLI_READ_TIMEOUT) {
            Ok(out) => {
                let _ = child.wait();
                if !out.is_empty() {
                    return Some(String::from_utf8_lossy(&out).into_owned());
                }
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    None
}
