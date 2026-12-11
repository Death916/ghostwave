# Doc-block trim, sitting 1 — the reasoning that left the source

Branch `wt/trim-comments-sitting-1`, cut from `origin/master` `cfd9fac` (PR #58).
Follow-up to `t_cd134019` (`wt/trim-comment-reasoning`, PR #45), which trimmed 46
blocks and stated the convention on content at `PROGRESS.md:169`; this card is the
remainder. **Sitting 1** = all 33 blocks over 3 lines in `src/app.rs` plus the ten
longest blocks outside it. No code line changed: `+114 −305`, every changed line a
comment.

Rule applied: a doc comment carries the contract a caller can rely on. The
paragraphs below are the parts that did not — the rationale, the history, the
"why this shape and not the other" — moved here rather than deleted.

## `src/app.rs`

- **`open_durable_pane`** (was 13). The fold into three lines dropped the upload
  story: the ghostd binary is uploaded in the background on first use, and until
  the upload lands the pane's ssh reports the missing binary and exits, which is
  what the auto-reconnect loop then retries. Re-running the command focuses the
  existing attach pane rather than stacking a second one, because one daemon
  serves one client at a time — that is the reason it is safe to run `ds <host>`
  twice, and the reason the guard refuses when another session already holds it.
- **`respawn_ready`** (was 13). The safety argument for the unkill: a `Waiting`
  pane can arrive from an explicit connect (`connect_remote_pane`, `ds <host>`) or
  from the automatic pass, which parks a non-zero exit in `Waiting` for its own
  attempt — so the safety does not rest on where the pane came from. It rests on
  uploads being started only by explicit connects: `ensure_remote_binary`'s only
  callers are `connect_remote_pane` and `attach_durable_pane`, and `binary_ready`
  is insert-only. Any future automatic trigger for an upload would turn this
  respawn (explicit-connect argv, tombstone clearing included) into a resurrection
  path for a killed session. That sentence is why the 3-line doc keeps a
  precondition about who may start an upload.
- **`kill_remote_session`** (was 11). Ordering detail: the local attach child is
  dropped and the pane put in `ReconnectState::Off` **before** the kill is
  spawned, so no reconnect tick can race it and no local ssh is left orphaned. The
  pane itself stays — only `Enter` brings it back, and a killed pane owes the
  clock nothing. Refusals are code, not prose: a binding not produced by
  `remote::remote_session` never reaches a remote command line, because a session
  name from a pane or a session file is not trustworthy as given.
- **`connect_remote_pane`** (was 10). "Immediately when the binary is there,
  otherwise once the upload lands" was kept; what went is the fact that this is
  the *explicit* variant — the one that clears the session's kill tombstone and is
  therefore the only path that puts a killed pane back in `Idle` (the fork resets
  the state; `reconnect_pass` skips `Off`, so nothing automatic gets this far).
- **module doc** (was 9). The layout-authority paragraph lost its argument: every
  pane's bounds are read back from `pane_grid::State` rather than derived a second
  time — one authority, no parallel arithmetic. The address rule survives: an
  index into `Tab::panes` is never reused (a closed pane leaves a tombstone), and
  anything that can outlive a tab (pty output, exit notices) is addressed by
  `PaneId`.
- **`push_remote_tab`** (was 9). The reason a `ds` session is born with a
  placeholder shell tab: the reference opens a remote session with `tabs` emptied
  by `park_current`, so the attach pane is its only pane; this port cannot leave a
  workspace empty (`relayout` walks the current tab), so a placeholder exists for
  the attach pane to take over. Without it a `ds` session would carry a stray
  local shell and stop being pure-remote — the exact condition session-manager `k`
  deletes a session on.
- **`session_manager_kill`** (was 8). Why fresh ssh connections: it still works
  when the panes are dead or the daemons are wedged. A session whose panes are
  *all* remote is removed; a mixed one keeps its local tabs. Bindings come out of
  a session file, so they are rederived from their host first and anything that
  does not check out is skipped.
- **`detach`** (was 7). A tab whose only cell is closed keeps that cell without a
  pane, the same way the layout crate's own tree keeps its empty sentinel: the tab
  stays until something is split into it.
- **`replace_workspace`** (was 7). The outgoing tabs are dropped, which closes
  their ptys — this front-end does not park a session the way the macroquad build
  does. Floating panes and the scratchpad go with their tab, so both are reset
  here rather than left holding panes that no longer exist.
- **`compress_idle_terminals`** (was 7). One pane's lock is taken, used and
  released per iteration, so no two panes are locked at once and no lock is held
  while anything else runs. It is driven by its own `CompressTick` ticker rather
  than `AppState::tick` because the latter does not run at all when `tick_rate` is
  `Off` — which is exactly the idle terminal compression exists for.
- **`break_pane_to_tab`** (was 7). The pane keeps its own `Arc` (pty, scrollback
  log, bridge receiver) tagged with its own `PaneId`, so moving it between tabs
  cannot misroute its output. Indices inside a tab are never reused, hence the
  tombstone. Breaking a tab that holds one live pane would leave a tab with no
  pane, so it is refused.
- **`open_plain_ssh`** (was 7). Not durable — no ghostd binding — so it gets no
  `ssh` marker in the session manager and does not auto-reconnect. Living in its
  own named session (`ssh-<host>`) is what lets a re-run resume it by re-opening
  the connection.
- **`session_of_host`** (was 7). The evidence is the saved session file, so a
  binding whose session is parked or closed still counts — there is no
  cross-window live pane registry. A live pane in the current session is the
  caller's first check, not this one's.
- **`stop_auto_reconnect`** (was 7). A killed pane is left alone: `Off` already
  means "nothing automatic runs", and downgrading it to `Manual` would silently
  stop the pane from saying it was killed. The guard lives in the method rather
  than in the key table so no future caller can reintroduce the downgrade.
- **`ensure_remote_binary`** (was 7). The result arrives on the upload channel and
  is drained by the tick, which is what keeps running while an upload is in
  flight. One upload per host at a time is what keeps two panes — or a manual
  reconnect racing the first connect — from writing the same remote binary
  concurrently.
- **`compress_ticker`** (was 7). Modelled on `crate::autosave`; it is separate
  from `crate::tick` because `tick_rate()` answers `Off` for an idle terminal and
  `main` then subscribes no ticker at all.
- **`UploadReport`** (was 6). The upload runs on a detached thread, so the result
  has to arrive even when the upload itself panics: a count that never comes back
  would pin the front-end at the slow tick forever. Hence send-once from `report`,
  or from `Drop`.
- **`new_pane_dir`** (was 6). The pane is read with `try_lock` so the spawn path
  never waits on a lock a caller may already hold.
- **`terminal_target`** (was 6). Layout commands keep reading `active_pane` /
  `focused_entry` because the scratchpad overlay never becomes the target of a
  split, a close or a rename.
- **`add_content_pane`** (was 6). A content pane has no pty and no VT, so nothing
  is sized and no terminal colours are applied; the grid still carries it exactly
  as it carries a terminal, keyed by the id it took from the same counter.
- **`resize_split`** (was 6). "Nearest ancestor on the axis" is the rule; the
  direction mapping is in the kept lines.
- **`refresh_titles`** (was 5). Polling a pane's process costs a `/proc` walk per
  pane, so the pass is throttled to one per `TITLE_REFRESH_PERIOD` whatever the
  tick rate.
- **`relayout_terminals`** (was 5). A content pane has no VT grid and is not
  resized; the scratchpad terminal is owned by the scratchpad state rather than by
  a tab, so it is sized here explicitly.
- **`find_pane`** (was 5). Pty messages arrive tagged with a `PaneId` rather than
  a location, so a pane that has moved between tabs still receives its own output;
  the scratchpad is resolved from the scratchpad state because it is in no tab.
- **`focus_or_open_attach`** (was 5). Only the own-session placement sets
  `fresh_session`, because the new tab replaces the placeholder tab of the session
  that placement just created.
- **`fork_ssh_pane`** (was 5). The program comes from the ssh seam so a test can
  substitute a stand-in for `ssh`; no unit test dials a host.
- **`Drop`/close/detach/add-pane/clear-slot blocks (4 each)**. `drop`: dropping the
  last handle to a pane closes its pty child and stops its bridge thread, while
  the slot itself stays so no later pane takes its index. The two close paths
  differ because a stack shares one cell (so it loses a member and keeps its cell)
  and a focused floating pane holds no grid cell (so the grid's close path cannot
  reach it). `add_pane` puts the new cell on the split's `b` side, the side the
  direction names: right of a horizontal split, below a vertical one.
- **`attach_durable_pane` guard** (plain `//` in the body, was 4). The invariant
  kept is one client per binding. The reasoning: it refuses before any session is
  created or switched and before an ssh child is spawned; a live pane for the host
  in this session is not a second attach, so it is left to be focused.
- **renamed-session test doc** (was 4). A renamed session keeps its durable
  binding in the new file while the name `ds <host>` targets no longer exists on
  disk, so the own-session placement must read that file and refuse instead of
  starting a fresh session and opening a second attach on a daemon that serves one
  client.

## Outside `app.rs` (the ten longest)

- **`input.rs` page-key predicate** (was 11). Only the plain keys qualify:
  `Shift+PageUp`/`Shift+PageDown` are global binds in the keymap table and never
  reach the pass-through path. A pane whose program is on the alternate screen is
  excluded — the program owns the screen and its page keys, and the alternate
  screen has no history to scroll. One predicate serves press, repeat and release
  so a page key consumed as a scroll can never have its release leak into the pty.
- **`remote.rs::sweep_pattern`** (was 11). `pkill -f` matches its pattern as a
  regex against the whole command line, so a bare name is both too broad — the `.`
  in a generated name matches `-`, which would SIGKILL a different session's
  daemon — and, for a name read out of a file, raw regex syntax. Hence: escape the
  name to a literal, pin it to a `ghostd …` command line, and let `new <session>`
  end there or be followed by the next argument so a daemon started *with* a
  command (`ghostd new <name> /bin/bash`) still matches.
- **`font_query.rs` family escape** (was 10). The family is Fontconfig metadata
  read from installed fonts and its bytes go straight into the child pty, so
  anything a terminal would act on is dropped rather than escaped.
  `char::is_control` covers the Unicode `Cc` category — C0, DEL, C1 — so a family
  cannot smuggle in an ESC, a BEL or an 8-bit CSI. A normal family name has no
  controls and is well under the cap, so it comes back unchanged.
- **`pane.rs` restore-from-log** (was 10). The order matters and mirrors the
  reference: the terminal and its history are built *before* the child starts. A
  shell started first would sit with its startup terminal probes in the pty buffer
  while the replay ran, and the answers arriving after its read timeout would be
  echoed back as caret-escaped garbage. The replayed bytes also seed this pane's
  own new log, so the history outlives a second restart.
- **`palette.rs` filter** (was 9). Details that left the doc: `ds <host>` opens
  where the caller's `default_placement` says and `dsp`/`dss` force it, with the
  titles stating the choice; `ds <host>` and `ssh <host>` also offer the durable
  session of a host the palette was told about, `durable` lists those sessions, so
  the difference between the two connections is visible before one is made.
- **`pane.rs` reconnect with explicit argv** (was 9). The explicit argv clears the
  remote tombstone, so it must never become what the pane *is*: a later
  auto-reconnect would re-run `ghostd unkill` and resurrect a session the user
  killed. The stored pair is restored before the call returns so a session save
  sees the canonical command.
- **`panes_grid.rs` shared-edge test** (was 9). It fails the day `SPACING` stops
  being zero, a cell is handed out short or overlapping, or `cell_metrics` stops
  adding the frame to the inset — the changes that would let a fill reach a
  stroke. The reach is the canvas' own edge plus the worst-case overhang of the
  paint rect, whose origin may sit half a pixel out.
- **`term.rs` primary-screen predicate** (was 9). Full-screen programs (`less`,
  `vim`, `htop`) switch to the alternate screen while they run and the alternate
  screen keeps no history, so this is also the answer to "does the pane have
  scrollback to scroll right now". A failed read reports `false` because callers
  take a key away from the program on a `true`, and a program that owns its key is
  safer than one that silently loses it.
- **`ui_fonts.rs` untrusted-text renderer** (was 9). The escape set is every
  Unicode control (C0 including ESC and BEL, DEL, C1) plus every bidi formatting
  control (U+061C, U+200E–U+200F, U+202A–U+202E, U+2066–U+2069), so Fontconfig
  metadata cannot inject escape sequences into the inherited stderr nor reorder
  the diagnostic to spoof its own family and list boundaries in a bidi-capable
  terminal. Printable text passes through so the diagnostic stays readable.
- **`pane.rs` restore durable remote** (was 8). A remote pane is never connected at
  restore, which is the reference's rule: coming back to a workspace must not
  silently re-open an ssh connection to every host it remembers.

## Measurement

Whole tree, sitting 1 base `cfd9fac` → tip:

| | base | after |
|---|---|---|
| comment blocks > 3 lines | 200 | 157 |
| rustdoc lines | 3146 | 2957 |
| plain `//` lines | 359 | 357 |
| comment share | 10.4% | 9.9% |

Remainder (157 blocks, `src/app.rs` now clean) becomes sitting 2.
