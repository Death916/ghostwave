# t_d6c10aca — ghostd: log thrash, DCS resize / Esc stall, 1-byte paste drop, attach hygiene

Findings C3, H1, H2, H3, M22, plus guide steps 5 and 6. Files: `ghostd/src/main.rs`,
`ghostd/src/lib.rs`, `ghostd/tests/lifecycle.rs`.

## What changed

### C3 — the ring log was rewritten on every read once it passed the cap

`accept_loop` truncated whenever `log_bytes > log_cap` **before** appending the chunk, and set
`log_bytes = log_cap`; the next PTY read (even one byte) was over the cap again, so every read
rewrote the whole log in place. Now it truncates only when `log_bytes + chunk.len() > log_cap +
2 MiB`, to a low-water mark of `log_cap * 3 / 4`, re-reads the real size from disk and adds the
chunk only after writing it. `truncate_log_front` writes the kept tail to `<log>.tmp.<pid>` and
renames it into place, so a concurrent `replay_tail` sees the old file or the new one and never a
half-rewritten one; the kept tail starts just after the first line break inside the window, so a
replay does not begin mid-line.

### H1 — `gw-size` never matched and a lone `Esc` stalled

The old parser stripped `b"Pgw-size "` from a buffer that starts with `ESC P`, so the prefix never
matched, and `trim_end_matches('\x1b')` left the terminating `\` glued to the row number so the
`u16` parse failed. The relay now keeps a small byte-level DCS state machine:

- `ESC P gw-size ` is the only head it waits for; any buffer that can no longer become one is
  forwarded to the pty instead of dropped (arrows, Alt+`P`, foreign DCS, >64 bytes).
- A complete message is applied with `strip_prefix`/`strip_suffix(b"\x1b\\")` on raw bytes before
  any `from_utf8_lossy`; a complete sequence that is not a usable `gw-size` is forwarded verbatim.
- The relay polls at 15 ms while a DCS is buffered (100 ms otherwise) and flushes a lone `0x1b`
  when that timeout expires, so `Esc` in Vim reaches the program without a following keystroke.

### H2 — one byte of client input dropped per 32 KiB read

`Ok(0) | Err(EAGAIN) => {}` plus a second `poll(0)` and a 1-byte `probe` read discarded one real
byte per read chunk. `Ok(0)` now breaks (client gone) and the redundant probe block is gone.

### H3 / M22 — `cmd_attach` handshake, flush, non-blocking writes, termios

- `valid_session_name` also refuses `.`, `..` and NUL; `cmd_attach` answers to it before deriving
  a socket path.
- Raw mode and `O_NONBLOCK` are saved and restored by a `Drop` guard (`RawTerminal`); the attach
  path returns an exit code instead of calling `std::process::exit`, so the guard runs on every
  path.
- The handshake accumulates bytes until `\n` (or 3 bytes) before testing `OK\n`, so a split ack
  no longer fails an attach.
- Bytes after `OK\n` (the replay) are flushed to stdout immediately after the handshake, and any
  remainder is flushed before exit; `flush_stdout` waits on `POLLOUT` when the tty is full, because
  `O_NONBLOCK` on stdin also makes the shared tty stdout non-blocking.
- Writes to the non-blocking socket (resize DCS, stdin → daemon) use `write_all_blocking`.

### Guide step 5 — `[cmd...]` reaches the child

`accept_loop` takes `cmd` and passes it to `spawn_child(cmd)`; `ghostd new n -- htop` runs htop.

### Guide step 6 — `PING`

`probe_session` sends `PING\n`; `handle_client` answers `OK\n` and returns before resizing the pty
or marking the session attached. `ever_attached` moved into `handle_client` (an `AtomicBool`), so
only a real SIZE handshake counts as the first attach: a probe neither keeps a session alive past
`--first-attach-secs` nor resizes it to `100x30`.

## RED → GREEN

All six tests were written first and run against base `8f21261` with `ghostd/src/*` stashed, then
against the fix:

| test | assertion on the unfixed code |
|---|---|
| `dcs_gw_size_resizes_remote_pty` | waited 15s for `"40 120"`, saw `… stty size\r\n…24 80\r\n` |
| `lone_escape_is_not_swallowed` | the lone Esc reached the child as exactly one 0x1b byte — left: `[]`, right: `[27]` |
| `large_paste_over_32k_loses_zero_bytes` | the paste lost 1 byte(s) — left: 40959, right: 40960 |
| `log_truncation_uses_hysteresis` | the log still holds its first line after passing the cap: 1049649 bytes |
| `a_probe_does_not_count_as_an_attach` | a session nobody attached to still times out after being probed |
| `an_attach_of_an_unusable_name_is_refused` | and says why: `ghostd: no session '.'` (no name validation) |

The paste and Esc tests switch the session's tty to raw with `stty raw` from `printf`-assembled
commands, because a typed line is echoed by the tty before it runs and a literal marker in the
command text would match its own echo.

Suite: ghostd **34 → 40** tests (18 lib + 16 → 22 lifecycle), all green.

## Measurements

- Ring log, 1 MiB cap, ~1.3 MiB of `seq` output: 1,489,324 bytes with the first line intact after
  the fix; 1,049,649 bytes with the first line gone on the unfixed code (cut back to the cap on
  every read).
- Paste: 40 KiB (40 960 bytes) arrives complete; the unfixed relay delivers 40 959.
- DCS: `stty size` reports `40 120` after `ESC P gw-size 120 40 ESC \`; it reported `24 80` before.

## Reported limits

- **rustfmt**: the three files were formatted by an older rustfmt than the shell's 1.99.1, so the
  base `8f21261` already yields 11 / 15 / 13 formatting diffs (import ordering, single-line struct
  literals, 100-column wrapping). The added lines are written in the surrounding style and add no
  new diff class; no pre-existing line was reformatted.
- **clippy**: 4 warnings in `ghostd`, all on pre-existing lines (`let _ = set_nonblock`,
  `strip_dcs_sizes`, the `listener.accept()` match, the SIZE parse). None is on an added line.
- No GUI or remote-host smoke: every assertion is a process-level test driving the real `ghostd`
  binary in its own `GHOSTWAVE_STATE_DIR`.
