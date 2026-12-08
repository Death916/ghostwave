# PLAN — replace the hand-rolled OSC 7501 layer with upstream libghostty program-status

Card `t_5424dd67` (stage 1 PLAN of job `t_9d129a51`) · repo `/home/death916/code/ghostwave` ·
branch `wt/ghostty-osc7501-upstream` · base `origin/master` `4f7f310` · written 2026-12-08.

**Planning only.** This branch changes `PLAN.md` and nothing else: no `src/` edit, no dependency
bump, no lockfile change. The plan is the deferred switch for the day a published crate carries the
API in §4.

`PLAN.md` is this repo's single working plan document and is replaced per job; this file replaces
the PageUp/PageDown plan (job `t_9d3b6535`), which stays readable in git history at `4f7f310`.

Two corrections to the card as filed, both verified at `origin/master` `4f7f310` on 2026-12-08:

- **There is no `0.2.1` pin to drop.** `Cargo.toml:18` is
  `libghostty-vt = { version = "0.2.2", features = ["png"] }`, `Cargo.lock:1759-1778` resolves
  `libghostty-vt` 0.2.2 and `libghostty-vt-sys` 0.2.2, and `libghostty-vt-sys` is **transitive** —
  it is not a direct dependency, so it moves through `Cargo.lock`, never through `Cargo.toml`.
- **`src/program_status.rs` does not exist on master.** `git grep 7501 origin/master -- src tests`
  → 0 hits. The module lives only on `origin/test/osc7501-58ba551` @ `14a315a` (2026-10-15,
  1685 lines, 46 tests), never merged. So the work is **build-new against the upstream API** —
  re-land that module with its parser already replaced — not a migration of an in-tree file.
  Every line reference below is to that ref: `14a315a:src/program_status.rs`.

---

## 0. Gate — what must be true before any of this executes

Re-verified live on 2026-12-08 (`crates.io` API, per-crate):

| crate | max / newest / max_stable | versions | carries the report API? |
|---|---|---|---|
| `libghostty-vt` | 0.2.2 (2026-09-28) | 0.1.0, 0.1.1, 0.2.0, 0.2.1, 0.2.2 | **no** |
| `libghostty-vt-sys` | 0.2.2 (2026-09-28) | same five | **no** (binds ghostty `a887df42`, pre-#14560) |
| `vtmux-ghostty-vt` | 3.8.0-rc.3 (2026-11-26) | 6, all `3.8.0-rc.*` | **yes** (`on_program_status`) |
| `ghostty-vt` | 0.9.0+ghostty-vt.1.0.1 (2026-11-14) | 6 | no — payload-less command type only |
| `yori-vt` | 0.1.0 (2026-12-08) | 1 | yes (own `src/status.rs`) |

Evidence document with the tarball-level greps: `OSC7501-CRATE-EXPOSURE.md` on
`wt/verify-osc7501-exposure`, PR #31.

**Execute trigger:** the first `libghostty-vt` release whose `OscCommandType`/`CommandType` has a
`PROGRAM_STATUS` variant **and** whose `Terminal` exposes a report callback (the shape in §4).
Until then this plan is read-only, and the 2026-11-27 ruling (keep the hand-rolled parser) stands.

Path B below (`vtmux-ghostty-vt`) is the only way to execute *today*; it is written down so the
choice is a two-minute decision, not a re-investigation, but it is **not** the default.

---

## 1. Ground truth: what exists, and where

| Fact | Value | How checked |
|---|---|---|
| master tip | `4f7f310` | `git rev-parse origin/master` |
| module ref | `origin/test/osc7501-58ba551` @ `14a315a` | `git show 14a315a:src/program_status.rs` (1685 lines) |
| module tests | 41 `#[test]` inline + 5 in `tests/program_status_pane.rs` | `git show 14a315a:… \| grep -c '#\[test\]'` |
| master tests | 315 `#[test]` across `src/` + `tests/` | `git grep -c '#\[test\]' origin/master` |
| dependency | `libghostty-vt` 0.2.2 (features `png`), `-sys` 0.2.2 transitive | `Cargo.toml:18`, `Cargo.lock:1759-1778` |
| call sites | 45 `libghostty_vt` references in 11 files | `git grep -o libghostty_vt origin/master -- src tests \| wc -l` |
| dev shell | `nix-shell` → rustc 1.99.1, cargo 1.99.0, zig 0.15.2 | ran `nix-shell --run '… --version'` 2026-12-08 |

The module is consumed only through `TermPane` (`src/term.rs:34,127-129,317,478-499`) and the iced
surfacing layer; nothing else in the tree names `program_status` except `src/lib.rs:7`.

**Sequencing decision (D0), made here:** land the module *already swapped*, in one branch, rather
than (a) re-land the hand-rolled parser then (b) swap it. Intermediate state (a) buys nothing: a
green test run of a parser that is about to be deleted proves nothing about the new path, and it
puts ~700 lines into the diff twice. Stage 3 therefore starts from `14a315a`, keeps bucket B, and
writes bucket A against the upstream API from the first commit.

---

## 2. Bucket map — every responsibility of the module, and its fate

Ranges are `14a315a:src/program_status.rs` unless a path is given.

### Bucket A — upstream replaces this (delete)

| # | What | Lines (14a315a) | Replaced by |
|---|---|---|---|
| A1 | Parser limits: `MAX_SEQUENCE`, `MAX_KEY`, `MAX_MSG_ENCODED/DECODED`, `MAX_TITLE_ENCODED/DECODED`, `MAX_APP`, `MAX_ID`, `MAX_ID_SEGMENT`, `MAX_ID_LEVELS` | 56-74 | libghostty's own limits (`program_status.zig:58-84` at `vt-1.0.2` — same numbers) |
| A2 | `Event`, `Scanner`, `ScanState`, `classify` — the pty byte scan: fragment tolerance, BEL/ST terminators, 4096 cap, ESC-inside-body recovery, and the OSC 133;A / `ESC c` side-events | 706-721, 723-857 | libghostty's OSC parser inside `vt_write` (see §5; D2 for the two side-events) |
| A3 | `Table::apply` + `Pairs` + `is_value_byte`/`trim`/`valid_id`/`valid_app`/`parse_progress`/`decode_free_text`/`is_control_char`/`base64_decode` — the validator: pair split, key/value limits, base64, control-char rejection, id grammar, state/kind/progress rules | 374-487, 539-677 | libghostty `validate()`/`parse()` (`program_status.zig:298-345`) |
| A4 | `QUERY_REPLY`, `MIN_REPLY_INTERVAL`, the `?` arm of `Tracker::feed`, `may_reply`, `replies_sent`/`replies_suppressed` | 82-88, 916-943, 862-866 | libghostty answers `OSC 7501 ; ?` through `on_pty_write` while the callback is registered (`stream_terminal.zig:1000-1018`); ghostwave already installs `on_pty_write` (`src/term.rs:206`) |
| A5 | `Applied::{Rejected, Ignored}` and the `rejected`/`ignored` counters | 218-235, 488-497 | nothing — upstream drops a bad report silently (§6.1) |

### Bucket B — genuinely ours, keeps working unchanged

| # | What | Lines (14a315a) | Why upstream will not cover it |
|---|---|---|---|
| B1 | `Record`, `Table` storage, `get`/`records`/`app_of`/`dominant`/`blocked_count`/`drop_transient`/`clear`, `store`, `evict`, `MAX_RECORDS`/`MIN_RECORDS` | 189-215, 238-372, 499-537, 76-78 | `terminal.h:1399`: *"The terminal doesn't store reports, so your application keeps them."* |
| B2 | `State`/`Kind` and their `glyph`/`urgency`/`dies_with_process` | 91-187 | vocabulary for the iced chrome; upstream's C enums are numerals |
| B3 | `sanitize`/`is_disarmed` | 679-704 | `terminal.h:1425-1430`: text is still untrusted outside the terminal — strip bidi/invisible formatting |
| B4 | Lifetime hook-ins: `child_exit`, `prompt_start`, `full_reset` | 945-960 | `terminal.h:1404-1423`: one-record-per-id, prompt/exit pruning and capacity are the embedder's rules |
| B5 | `Sourced` + `inbox` | 963-995 | no upstream equivalent — **but** no caller outside the module either (`src/app.rs` builds rows in `status_rows`). Candidate for deletion, not preservation (D4) |
| B6 | The iced surfacing layer | see §8 | pure presentation |

---

## 3. Manifest edits — exact

### Path A — official `libghostty-vt` (the default when the gate in §0 opens)

`Cargo.toml:18`, one line:

```diff
-libghostty-vt = { version = "0.2.2", features = ["png"] }
+libghostty-vt = { version = "<release carrying the program-status callback>", features = ["png"] }
```

Nothing else in `Cargo.toml` changes: `libghostty-vt-sys` is not listed there and must not be
added. `Cargo.lock` is regenerated, never hand-edited:

```bash
nix-shell --run 'cargo update -p libghostty-vt --precise <version>'
nix-shell --run 'cargo tree -i libghostty-vt-sys'   # expect exactly one libghostty-vt parent
```

Then prove the vendored engine actually contains the feature — this is the check that catches
"the crate version moved but the ghostty pin inside it did not":

```bash
SYS=$(ls -d ~/.cargo/registry/src/*/libghostty-vt-sys-<version>)
grep -n 'GHOSTTY_COMMIT' "$SYS/build.rs"          # must be >= a4aacd9 (PR #14560, 2026-10-06)
grep -rn 'PROGRAM_STATUS' "$SYS/src/bindings.rs"  # expect TerminalProgramStatus{,Fn}, Option::PROGRAM_STATUS
```

If the new release raises `rust-version` above what `shell.nix` provides (rustc 1.99.1 today, not
pinned in `shell.nix` — it comes from nixpkgs), the shell is part of the change. The build is only
ever run inside that shell (owner rule: every project builds through its own shell).

### Path B — `vtmux-ghostty-vt 3.8.0-rc.3` (only if the owner picks it; not the default)

Three coordinated edits, none of them small:

1. `Cargo.toml:18` → `vtmux-ghostty-vt = { version = "3.8.0-rc.3", features = ["png"] }`.
2. All 45 `libghostty_vt` paths in the 11 files named in §1 become `vtmux_ghostty_vt`. The safe
   surface is the same lineage, so this is a rename, not a rewrite — but it is a 45-site diff.
3. `shell.nix:27` and `devenv.nix:27`: `zig_0_15` → a Zig 0.17 toolchain. `vtmux-ghostty-vt-sys`
   3.8.0-rc.3 `build.rs:30` is `const ZIG_VERSION: &str = "0.17";` and the vendored build refuses
   a different minor. nixpkgs must have a `zig_0_17`; if it does not, path B is blocked on that.
4. Accepted cost, stated plainly: `3.8.0-rc.*` is a pre-release whose README promises no API to
   anyone else.

### Path C — `ghostty-vt 0.9.0+ghostty-vt.1.0.1` — rejected

Its `CommandType::ProgramStatus` is payload-less (`src/osc.rs:203`), there is no callback, and the
raw terminal handle (`as_raw()`) is `pub(crate)`, so `TerminalOption::PROGRAM_STATUS` cannot be set
from outside. It cannot replace the module.

---

## 4. Upstream API surface to call

**Flag: confirm exact Rust symbol names against the release that carries them.** The C symbols
below are verified in the `vt-1.0.2` headers (fetched 2026-12-08); the Rust names are verified only
in `vtmux-ghostty-vt 3.8.0-rc.3`, the closest thing to a released binding that exists. No Rust
binding in the `libghostty-vt` line has them yet, so §4 is a contract for stage 3 to confirm, not a
promise.

### C ABI (`include/ghostty/vt/` at tag `vt-1.0.2`)

| Symbol | Where | Shape |
|---|---|---|
| `GhosttyProgramStatusState` | `terminal.h:1257-1281` | `IDLE=0, WORKING=1, DONE=2, BLOCKED=3, ERROR=4, CLEAR=5` |
| `GhosttyProgramStatusKind` | `terminal.h:1289-1303` | `NONE=0, PERMISSION=1, QUESTION=2, AUTH=3` |
| `GhosttyTerminalProgramStatus` | `terminal.h:1348-1391` | `state`, `kind`, `int8_t progress` (-1 = none), `id`, `app`, `title`, `message` (`GhosttyString`); frozen layout, 80 bytes on 64-bit |
| `GhosttyTerminalProgramStatusFn` | `terminal.h:1469-1472` | `void (*)(GhosttyTerminal, void* userdata, const GhosttyTerminalProgramStatus*)` |
| `GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS` | `terminal.h:2644` | `= 47`, input type `GhosttyTerminalProgramStatusFn` |
| `GHOSTTY_OSC_COMMAND_PROGRAM_STATUS` | `osc.h:107` | `= 28` (command identification; not needed if we take the callback) |

Contract text worth trusting verbatim, because it decides bucket B: only reports that pass every
spec check reach the callback; `title`/`message` are already decoded and control-free but still
untrusted; RIS arrives as a `Clear` report with an empty id *before* the reset callback; the record
table, the id hierarchy, app inheritance, prompt/exit pruning and the 256/64 capacity are the
embedder's (`terminal.h:1336-1344`, `1399-1430`).

### Rust names as they exist today (`vtmux-ghostty-vt 3.8.0-rc.3`)

| Planned call | Verified at |
|---|---|
| `Terminal::on_program_status(closure)` | `src/terminal.rs:1862-1875` |
| `Terminal::clear_program_status()` (unregister) | `src/terminal.rs:2003-2015` |
| `ProgramStatusReport { state, kind, progress: Option<u8>, id: &str, app: &str, title: &str, message: &str }` | `src/terminal.rs:1951-1966` |
| `ProgramStatusState::{Idle, Working, Done, Blocked, Error, Clear}` | `src/terminal.rs:1920-1934` |
| `ProgramStatusKind::{None, Permission, Question, Auth}` | `src/terminal.rs:1938-1947` |
| re-exports from the crate root | `src/lib.rs:121` |

Mapping to bucket B, once confirmed: `ProgramStatusState::Clear` → `Table::clear(None)` (RIS) or
`clear(Some(id))`; every other state → `Table::store(Record)`. `app` arrives **as sent** (empty
when absent) — the inheritance rule stays ours (§8).

---

## 5. Wiring — how an upstream report reaches `Table`

### 5.1 The constraint

Today the scan runs *before* the VT sees the bytes (`src/term.rs:478-499`: `status.feed(data, …)`,
write the reply, then `self.term.vt_write(data)`). With upstream, the callback fires **inside**
`vt_write`. `TermPane` owns `term: Terminal` and `status: Table` as sibling fields
(`src/term.rs:24-129`), so a closure cannot hold `&mut self.status` while `self.term` is mutably
borrowed. Any "just capture the table" design either does not compile or needs `unsafe`.

### 5.2 Chosen shape: the shared-effects queue (D1)

`TermPane::new` already uses exactly this pattern for `title`/`pwd`/`bell`/`size`: an
`Arc`-shared `shared_effects` struct guarded by `Mutex`es, captured by the callbacks registered on
the terminal (`src/term.rs:194-270`). Program status joins it:

```rust
// src/program_status.rs (bucket B side)
pub struct OwnedReport {           // copied out of the callback's borrow-only &str
    pub state: State,
    pub kind: Option<Kind>,
    pub progress: Option<u8>,
    pub id: String,
    pub app: Option<String>,
    pub title: Option<String>,
    pub msg: Option<String>,
}
impl Table {
    /// Applies one decoded report: replaces its record whole, or clears.
    pub fn apply_report(&mut self, report: OwnedReport) -> Applied;
}
```

```rust
// src/term.rs, at construction, next to .on_pty_write (line ~206)
.on_program_status({
    let sink = shared_effects.program_status.clone();   // Arc<Mutex<Vec<OwnedReport>>>
    move |_term, report| sink.lock().unwrap().push(OwnedReport::from(report))
})
```

```rust
// src/term.rs::ingest_bytes — after vt_write, not before
self.term.vt_write(data);
let reports: Vec<OwnedReport> = std::mem::take(&mut *self.status_sink.lock().unwrap());
for report in reports {
    self.status.apply_report(report);
}
```

Cost: one small allocation per report. Unavoidable in any case — the callback's strings are only
valid for the call (`terminal.h:1338-1339`), so they must be copied before the table can hold them.
There is no lock contention to speak of: the callback runs on the pane's own thread, inside
`vt_write`.

### 5.3 Lifetimes after the swap

| Event | Today | After |
|---|---|---|
| child exits | `status.child_exit()` (`src/term.rs:445-460`, `src/pane.rs:350`) | unchanged |
| new prompt (`OSC 133;A`) | `Scanner` emits `PromptStart` → `drop_transient()` | **D2** — libghostty's semantic-prompt callback (`GHOSTTY_TERMINAL_OPT_SEMANTIC_PROMPT`, `terminal.h:255`, `PROMPT_START` step) if the landed Rust wrapper exposes it; otherwise a ~30-line OSC 133;A scan kept for this one job. Do **not** keep the whole `Scanner` for it |
| full reset (`ESC c`) | `Scanner` emits `FullReset` → `clear(None)` | upstream `Clear` report, empty id, before the reset callback (`terminal.h:1421-1423`) |
| query `?` | `Tracker::feed` writes `QUERY_REPLY`, rate-limited 250 ms | upstream writes the reply through the already-installed `on_pty_write`; **D3** whether to keep a rate limit in that handler |

---

## 6. Behaviour deltas that must be tested, never assumed

All six are differences between our `14a315a` implementation and libghostty `vt-1.0.2` as read
on 2026-12-08.

1. **Malformed reports are dropped silently.** Upstream returns `null` and logs
   (`program_status.zig:298-338`); it has no equivalent of `Applied::Rejected` vs `Applied::Ignored`.
   28 module tests assert those two outcomes by name (§9.4) — they cannot be kept; their intent
   moves to "the table gained no record", which is what a user-visible regression would look like.
2. **Query terminator is echoed.** Upstream replies with the terminator the query used
   (`stream_terminal.zig:1008-1015`): a BEL-terminated query gets a BEL reply. Ours always replies
   `ESC \` (`QUERY_REPLY`, line 82). The reply body itself is byte-identical to upstream's
   `query_reply` (`program_status.zig:104-107`).
3. **No reply rate limit upstream.** Nothing in `program_status.zig` or the query handler throttles;
   our `MIN_REPLY_INTERVAL` (250 ms, line 88) is gone unless we re-implement it in `on_pty_write`.
   D3: recommend accepting upstream (a program can make the terminal write once per query, which is
   the same exposure any OSC reply already has) and deleting the constant.
4. **`app` is not inherited upstream.** The callback carries what the program sent (possibly empty);
   the nearest-ancestor rule is the embedder's (`terminal.h:1409-1411`). `Table::app_of` keeps doing
   it — a test must keep proving it, since a naive `apply_report` could start trusting the empty
   string as "no app".
5. **Unknown state / unknown kind / unknown keys.** Upstream: unknown state → no report at all;
   unknown kind → `NONE`; unknown or malformed pairs skipped, the rest applied
   (`program_status.zig:208-220`, `290-307`). Ours matches, but with per-report reject/ignore
   accounting. After the swap the semantics are upstream's to define; the tests that must survive
   are behavioural ("record absent", "record present with kind None"), not accounting.
6. **Sequence cap is measured differently.** Ours counts the whole sequence against
   `MAX_SEQUENCE = 4096`; upstream counts the body against
   `max_body_bytes = 4096 - len("\x1b]7501;") - 2` (`program_status.zig:58-64`). A body sitting on
   the exact boundary behaves one byte differently; a new boundary test pins whichever rule the
   landed engine has.

---

## 7. Diff shape (per file)

Estimates are derived from the ranges in §2; stage 3 reports the real numbers.

| File | Change | Rough size |
|---|---|---|
| `src/program_status.rs` | delete A1-A5; keep B1-B4; rewrite `Tracker` as a ~90-line `OwnedReport` + `apply_report` adapter; keep 13 of 41 tests, delete 28, add ~6 | 1685 → ~700 lines |
| `src/term.rs` | add the `OwnedReport` sink to `shared_effects`; register `.on_program_status` in the constructor chain (~206); replace `status.feed(...)` + reply write with a post-`vt_write` drain (478-499); drop the `Tracker` use | +~40 / -~20 |
| `src/pane.rs` | comments on `ingest`/`exited` (332-353) describe the callback path, not a scan | ±3 |
| `src/status_overlay.rs` | none — it consumes `Record`/`State`/`Kind`/`sanitize`/`Table` only | 0 |
| `src/app.rs`, `src/chrome_widgets.rs`, `src/panes_grid.rs`, `src/main.rs`, `src/input.rs`, `src/keymap.rs`, `src/lib.rs` | none | 0 |
| `tests/program_status_pane.rs` | 5 tests survive; 2 gain assertions (split reads now exercise the upstream stream parser; the query is answered by libghostty) | +~30 |
| `Cargo.toml` | 1 line (§3) | +1/-1 |
| `Cargo.lock` | generated | mechanical |
| `shell.nix`, `devenv.nix` | only if the new `-sys` needs a different zig | path-dependent |

Net for the module: roughly **-700 / +150**. Nothing outside `src/program_status.rs`,
`src/term.rs`, `src/pane.rs` and `Cargo.*` should appear in the diff — a diff that touches the iced
files is a design error, because upstream cannot change what we draw.

---

## 8. What remains ours, and why (explicit)

| Ours | Why it cannot be upstream's | Citation |
|---|---|---|
| per-id record table, `Record`, `Table::store`/`evict`, 256/64 capacity | upstream keeps no records at all | `terminal.h:1399`, `1418-1419` |
| id hierarchy: a report replaces its record whole; `clear id` removes id + descendants; empty id clears all | stated as an embedder rule, not implemented | `terminal.h:1404-1408` |
| `app` inheritance from the nearest ancestor | embedder rule; upstream passes the raw value | `terminal.h:1409-1411` |
| prompt/exit pruning (`drop_transient`: working+blocked die, done+error stay) | "you may remove idle too; keep done and error until the user has seen them" | `terminal.h:1412-1417` |
| `sanitize` (bidi/invisible-formatting disarm) | text is untrusted *outside* the terminal, which is where we draw it | `terminal.h:1425-1430` |
| the iced surfacing layer: `StatusChip`/`StatusRow`/`StatusInbox`/`state_color`/`view` (`src/status_overlay.rs` 1-603), `pane_status_chip`/`tab_status_chip`/`status_rows`/`open_status_inbox`/`refresh_status_inbox` (`src/app.rs` 23, 390-391, 442, 596, 625-727), `tab_bar_with_status` (`src/chrome_widgets.rs` 16, 117-233), the pane label band chip (`src/panes_grid.rs` 43, 196-199, 260-310), the `Message::Status` plumbing (`src/main.rs` 119, 410, 436, 454-470, 678), the keybind (`src/keymap.rs` 138-139, 238; `src/input.rs` 467) | "How to show it, if at all, is up to your application" | `terminal.h:1310-1313` |
| reply rate limit (250 ms) — **only if D3 keeps it** | upstream has none; keeping it is our policy | `stream_terminal.zig:1008-1015` |

`inbox`/`Sourced` (963-995) are listed under bucket B for completeness but have no caller outside
the module. **D4:** delete them rather than port dead code; `src/app.rs::status_rows` already builds
the rows the UI shows.

---

## 9. Verification — commands that fail if the change is wrong

Baseline first, before touching anything (this is also the number the card must quote):

```bash
cd /home/death916/code/ghostwave
export CARGO_TARGET_DIR=/var/build/ghostwave/osc7501-upstream
bash ~/.hermes/scripts/build_gate.sh nix-shell --run 'cargo test --all-targets --no-fail-fast'
```

The gate is not optional: exit 3 = another heavy build holds the lock (comment on the card, block
`--kind transient`, do **not** compile anyway), exit 4 = under the RAM floor (retry later). The
baseline today on `4f7f310` is **315 `#[test]`**; the swap must not lower it (§9.4 accounts for the
28 deleted parser tests and the ~6 added).

After the swap, the same command must be green, plus:

```bash
# 9.2 the vendored engine really carries the API (§3)
SYS=$(ls -d ~/.cargo/registry/src/*/libghostty-vt-sys-<version>)
grep -n GHOSTTY_COMMIT "$SYS/build.rs"
grep -rn 'PROGRAM_STATUS' "$SYS/src/bindings.rs"

# 9.3 targeted, through the gate
bash ~/.hermes/scripts/build_gate.sh nix-shell --run 'cargo test --test program_status_pane'
bash ~/.hermes/scripts/build_gate.sh nix-shell --run 'cargo test program_status::'

# house bar (no CI in this repo; these are the gates the fleet applies)
nix-shell --run 'cargo fmt --check'
bash ~/.hermes/scripts/build_gate.sh nix-shell --run 'cargo clippy --all-targets -- -D warnings'
```

### 9.4 Test accounting

**Kept as-is (13 of 41 module tests):** `replacement_is_whole`,
`clear_removes_the_record_and_its_descendants_only`, `clear_without_an_id_removes_every_record`,
`app_is_inherited_from_the_nearest_ancestor`, `a_parent_record_need_not_exist`,
`records_at_capacity_evict_the_least_recently_updated`,
`eviction_does_not_silently_drop_a_blocked_record`,
`dominant_record_prefers_blocked_then_error_then_working`,
`child_exit_drops_working_and_blocked_only`, `sanitize_disarms_bidi_and_invisible_formatting`,
`lifetime_events_drive_the_table_through_the_tracker`,
`inbox_sorts_blocked_first_and_carries_its_source`, `records_go_away_with_their_table`.

**Deleted (28):** the 18 validator tests (`spec_example_report_parses` …
`app_outside_its_charset_is_absent_not_a_discard`), the 8 scanner tests
(`scanner_finds_a_whole_sequence` … `a_sequence_split_across_fragments_applies_once`), and the 2
reply tests (`query_is_answered_with_the_constant_and_never_with_report_content`,
`queries_are_rate_limited`). They pin code that no longer exists; keeping them would mean keeping
the parser.

**Kept from `tests/program_status_pane.rs` (5):** `a_program_status_sequence_renders_nothing`,
`the_spec_shell_function_drives_a_real_state_change`, `a_child_exit_drops_working_but_keeps_done`,
`a_query_leaves_no_record_and_echoes_no_report_content`,
`a_report_split_over_pty_reads_is_still_found`. The last two become the *real* upstream-wiring
tests: a split report now proves libghostty's stream parser plus our drain, and the query proves the
reply came out of `on_pty_write`.

**Must be added (~6):**

1. `an_upstream_report_reaches_the_table` — one `state=working` report → exactly one record, with
   `progress: None` when unspecified. **Fails with zero records if the callback is not installed** —
   the single most important new test.
2. `a_report_in_two_pty_reads_applies_once` — unit-level twin of the integration test, so a drain
   bug is visible without a pty.
3. `a_full_reset_clears_every_record_through_the_clear_report` — RIS → upstream `Clear`, empty id.
4. `a_query_reply_uses_the_querys_terminator` — BEL in, BEL out (delta 6.2); `ESC \` in, `ESC \` out.
5. `a_report_body_over_the_cap_creates_no_record` — body one byte over `max_body_bytes` (delta 6.6).
6. `an_unknown_kind_reads_as_none_and_an_unknown_state_creates_nothing` — pins delta 6.5
   behaviourally.

If D3 drops the rate limit, add a seventh that documents it: `every_query_is_answered`.

### 9.5 What would leave this green while being wrong

- `cargo test` green but **no callback registered** — impossible while test 1 exists; it reports
  0 records against 1 expected.
- Green with the drain **before** `vt_write` — caught by tests 1-2 (the report arrives during
  `vt_write`, so a pre-drain reads an empty queue).
- Green with `app` inheritance dropped — caught by the kept
  `app_is_inherited_from_the_nearest_ancestor`.
- Green with a **stale `-sys`** — caught by §9.2's `GHOSTTY_COMMIT` / `PROGRAM_STATUS` greps.

---

## 10. Risks

| # | Risk | Mitigation |
|---|---|---|
| R1 | **API-shape drift.** §4's Rust names are from a fork; the landed crate may call them differently, take ownership instead of a borrow, or hand back a `Result`. | Confirm symbol-by-symbol before writing (grep the unpacked crate); §4 is a contract to check, never an assumption. A structural surprise → block the card with the question, do not improvise a different crate. |
| R2 | **Behavioural drift** in parsing: silent drops, terminator echo, no rate limit, cap accounting (§6). | One test per delta; the 13 kept tests keep the table semantics honest. |
| R3 | **The build moves with the engine.** 0.2.x → 1.x changes the vendored ghostty pin and possibly the zig major the shell pins (`shell.nix:27` = `zig_0_15`; path B needs 0.17 per `vtmux-ghostty-vt-sys` `build.rs:30`). | Check the new `-sys` requirements *before* editing anything; shell changes are in scope then, host toolchains are not. |
| R4 | **aarch64 build cost.** The first build after the bump recompiles the whole vendored ghostty via zig (minutes to tens of minutes). | Build gate + per-card `CARGO_TARGET_DIR` under `/var/build/ghostwave/…`; heartbeat during the long build. |
| R5 | **The module was never merged.** If the owner parks the feature, none of this runs. | §0 gate; this plan is the deferred switch, not a commitment to land the feature. |
| R6 | **Path B supply chain.** `3.8.0-rc.3` is an RC from a personal project ("no API is promised to anyone else"). | Only on an explicit owner decision; the plan does not pick it. |
| R7 | **Branch and push.** Work on `wt/ghostty-osc7501-upstream` (the job's branch — never a new id-shaped one); push the feature branch with `fleet_push.sh` so the owner can test locally; the PR to `master` stays gated, and merging is not ours. | Same rule as every card; never push `master`. |

---

## 11. Ordered work items for stage 3

Precondition: the §0 gate is met **or** the owner names path B. Otherwise stop at item 0 and block.

0. Re-verify the gate: `crates.io` versions for `libghostty-vt`/`-sys`; if still 0.2.2 and no owner
   decision on path B → block `needs_input` with the version table, do not proceed.
1. Check out `wt/ghostty-osc7501-upstream`; branch off current `origin/master`.
2. Bring `14a315a:src/program_status.rs`, `tests/program_status_pane.rs` and the surfacing files into
   the tree **as-is** in one commit, run the baseline test command, and record the pass count
   (sanity: the hand-rolled path works before it is replaced).
3. Apply the §3 manifest edits; run the §9.2 greps; if the vendored build fails, stop and report the
   build log verbatim (do not downgrade to make it build).
4. Read the landed crate's program-status source; confirm/repair §4's names; write the final
   signatures into the card comment.
5. Rewrite `src/program_status.rs`: delete bucket A, keep bucket B, add `OwnedReport` +
   `Table::apply_report` (+ D4 decision on `inbox`).
6. Rewire `src/term.rs` per §5.2 (sink in `shared_effects`, register the callback, drain after
   `vt_write`); resolve D2 (prompt source) and D3 (reply rate limit) and record both.
7. Delete the 28 dead tests, add the ~6 new ones (§9.4), update the 5 integration tests.
8. Full verification (§9) through the gate, plus `fmt` and `clippy`; paste the real output.
9. Update `PROGRESS.md` with the placeholder-to-upstream swap (the job card's own step 3).
10. Push the branch (`fleet_push.sh dev "$PWD" origin wt/ghostty-osc7501-upstream`) and open the PR;
    merging stays gated.

Decision points to settle at stage 3, each once, each written into the card:
**D0** land already-swapped (decided here: yes) · **D1** queue sink vs `unsafe` table pointer
(decided here: queue) · **D2** prompt-start source · **D3** keep the 250 ms reply limit? ·
**D4** delete `inbox`/`Sourced`?

---

## 12. Non-goals

- No change to `ghostd`, sessions, durable-session replay, or any iced layout.
- No new dependency beyond the one crate bump; no git-rev pin (ruled out 2026-10-28 — that needs a
  fresh owner decision, not a coder's).
- No hand-edited `Cargo.lock`.
- No `nixos-rebuild`, no host-installed toolchain, no building outside `nix-shell`.
- Not merging, not releasing, not declaring the feature wanted.

---

## 13. Evidence appendix (re-runnable)

```bash
# module, ref, size, tests
git show 14a315a:src/program_status.rs | wc -l                      # 1685
git show 14a315a:src/program_status.rs | grep -c '#\[test\]'        # 41
git show 14a315a:tests/program_status_pane.rs | grep -c '#\[test\]' # 5
git grep -c '#\[test\]' origin/master -- src tests | awk -F: '{s+=$NF} END {print s}'   # 315

# absence on master
git grep 7501 origin/master -- src tests         # no hits
git ls-tree origin/master src/program_status.rs  # no entry

# dependency
sed -n '17,19p' Cargo.toml
sed -n '1759,1778p' Cargo.lock

# upstream C ABI (fetched 2026-12-08, tag vt-1.0.2)
curl -sSL https://raw.githubusercontent.com/ghostty-org/ghostty/vt-1.0.2/include/ghostty/vt/terminal.h \
  | grep -n -i 'program_status'      # 1253-1472 enums/struct/callback, 2644 option
curl -sSL https://raw.githubusercontent.com/ghostty-org/ghostty/vt-1.0.2/include/ghostty/vt/osc.h \
  | grep -n -i 'program_status'      # 104-107 command id 28

# upstream parser / limits / reply
#   src/terminal/osc/parsers/program_status.zig:58-84 (limits), 104-107 (query_reply), 298-345 (parse)
#   src/terminal/stream_terminal.zig:232-246 (effects doc), 1000-1018 (query reply + dispatch)

# dev shell
nix-shell --run 'rustc --version; cargo --version; zig version'   # 1.99.1 / 1.99.0 / 0.15.2
```
