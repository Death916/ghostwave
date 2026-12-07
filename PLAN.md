# PLAN — PageUp/PageDown in ghostwave (redo of reverted `4150de7`)

Card: t_9d3b6535 · repo: `/home/death916/code/ghostwave` · branch `wt/t_9d3b6535` off `master` `1a08166`
Baseline: `cargo test` on `master` = **211 passed / 0 failed**.

## 1. The complaint

"pg down/up dont work": at a shell prompt, with output in ghostwave's own
scrollback, pressing **PageUp / PageDown does nothing**. It is not broken code —
it is a design hole: plain page keys fall through to the shell, and only
**Shift+PageUp / Shift+PageDown** scroll ghostwave's scrollback.

The reverted patch (`4150de7`) "fixed" it by binding `PageUp`/`PageDown`
unconditionally in `normal_binds()`. It (a) did not compile — `match` arms mixing
`Action` and `Option<Action>`, `src/keymap.rs:394` — and (b), even if it had
compiled, it would have taken the page keys away from every full-screen program
(`less`, `vim`, `htop`, `git log`), because a Normal-mode bind is resolved
*before* the key is ever handed to the pty.

## 2. PageUp end-to-end today (`master` `1a08166`)

1. **Platform → code.** iced reports the *physical* key; `src/keys.rs:89-90` maps
   `Code::PageUp`/`Code::PageDown` to `Key::PageUp`/`Key::PageDown`, and
   `keys::keypress()` builds `KeyPress { key, mods: mods_from(modifiers), text }`.
   `main.rs:328` calls it; `main.rs:332` calls `input::key_press(.., Action::Press)`.
2. **Bind resolution.** `src/input.rs:64` → `keymap::handle(mode, kp)`.
   - `keymap.rs:349` `global_binds()` runs first. It matches **Shift**+PageUp
     (`keymap.rs:280`) → `Action::PageUp`. A **plain** PageUp matches nothing.
   - `keymap.rs:361` then dispatches on mode: `Mode::Normal => normal_binds()`.
   - `normal_binds()` (`keymap.rs:389-392`) returns `None` — deliberately:
     "zellij normal mode has no binds; everything passes".
   - `keymap.rs:376-380`: `None` + `Mode::Normal` → `Dispatch::Pass`.
3. **Pass.** `src/input.rs:80-94`: `content_key()` (content panes only → false for
   a terminal), the Shift+Arrow special case (not these keys), then `send()`.
4. **pty.** `input.rs:174-190` `send()` → `pane.key_press(kp, Press)`
   (`src/pane.rs:354`) → `TermPane::handle_key` (`src/term.rs:528-541`) encodes
   the key with libghostty-vt's key encoder into `TermPane::response` and flushes
   it to the pty master. For a primary-screen terminal with no application modes
   set, `PageUp` encodes as **`ESC [ 5 ~`** and `PageDown` as **`ESC [ 6 ~`**
   (`src/term.rs:536-538`).
5. **What the inner program does with it.** A shell/readline has no binding for
   `ESC[5~`: it reads the bytes and ignores them. The screen does not move —
   *that is the bug the user sees.* A full-screen program that has switched to
   the **alternate screen** (`less`, `vim`, `man`, `git log` via `less`) does
   have a binding and pages its own view: `less` scrolls one screenful.
6. **Ghostwave's own scrollback.** Only reached through an `Action`
   (`input.rs:389-398`: `Action::PageUp` → `pane.scroll_page(-1)` →
   `TermPane::scroll` → `TermViewport::Delta`, `src/term.rs:672-688`). Today
   that means **Shift+PageUp only**. In the alternate screen there is no
   scrollback to scroll, so Shift+PageUp there is a no-op.

**So:** with `less` running, plain PageUp already works (it reaches `less`);
at a shell, plain PageUp is read and discarded; and ghostwave's own scrollback
answers only to Shift+PageUp, which nothing in the UI advertises.

## 3. Decision

**The app's scroll handling wins — not a Normal-mode bind, and not Scroll mode.**

- `normal_binds()` stays empty. A bind there is resolved before the pty sees the
  key and can never reach the inner application; that is precisely the reverted
  patch's defect.
- Scroll mode (`Ctrl+s`, `scroll_binds()` `keymap.rs:474-475`) already maps
  PageUp/PageDown; it is unchanged and remains the explicit way in.
- The new rule lives in the **app layer** (`src/input.rs`), because only there
  does the dispatch path hold the pane's VT state — the bind table in
  `src/keymap.rs` is a pure function of `(key, mods, mode)` and cannot know
  whether the pane's program currently owns the screen.

The rule:

> In **Normal mode**, a **plain** (no-modifier) `PageUp`/`PageDown` aimed at a
> focused **terminal** pane that is on the **primary screen** is ghostwave's
> scrollback: it scrolls the pane a page. If the pane is on the **alternate
> screen**, the key is passed to the program unchanged.

Why that condition is the honest one:

- The primary screen *is* ghostwave's scrollback — that screen is the only one
  that has history. When a program is on the primary screen there is nothing in
  the program that can consume `ESC[5~` (readline, `cat`, `tail -f` and friends
  do not page), so claiming the key costs the user nothing.
- The alternate screen *is* the program's own view; `less`/`vim` own their page
  keys there, and there is no ghostwave scrollback to scroll anyway. Passing the
  key there keeps the pager working — the thing the reverted patch broke.
- Modifier variants are untouched: **Shift+PageUp/PageDown keep their existing
  global bind** and work in both screens (no-op in the alternate screen, which
  has no history), and `Ctrl+s` Scroll mode is unchanged.
- Escape hatch for the one residual case — a pager that stays on the primary
  screen (`less -X`): `Ctrl+g` **Locked** mode passes every key straight to the
  pane (`input.rs:39-44`, `keymap.rs:305-311`). It is documented here rather
  than silently losing the keys.

Consumed here also means consumed on **release** and on **repeat**: a press that
became a scroll must not leak its key-release into the pty (kitty
release-reporting would see a bare release), and holding the key should keep
scrolling instead of spamming the pty.

## 4. Work items (order is the commit order)

1. `src/term.rs`: add `TermPane::on_primary_screen() -> bool` — `matches!(
   self.term.active_screen(), Ok(Screen::Primary))`; a read error reports *not
   primary*, so the key is given to the program rather than taken from it.
   Import `libghostty_vt::screen::Screen`.
2. `src/input.rs`: add `fn scrollback_page_key(state: &AppState, kp: &KeyPress)
   -> Option<Action>` — plain mods only; `PageUp => Action::PageUp`,
   `PageDown => Action::PageDown`; focused entry must be `PaneEntry::Term`; and
   that pane must be on the primary screen. One predicate, three call sites, so
   press/release/repeat can never disagree.
3. `src/input.rs` `key_press`: in the `Dispatch::Pass` arm, before the Shift+Arrow
   special case, consume it as an `Action`.
4. `src/input.rs` `repeat`: same consumption, before `send()`.
5. `src/input.rs` `key_release`: return without sending the release when the same
   predicate holds.
6. Tests (see §5). No test-only production hooks.

## 5. Verification (commands and expected results)

All builds through the gate, one target dir for this card:

```
CARGO_TARGET_DIR=/var/build/ghostwave-t_9d3b6535 \
BUILD_GATE_WAIT=900 bash ~/.hermes/scripts/build_gate.sh cargo test
```

- **RED, before item 2-3:** the new `plain_page_keys_scroll_ghostwaves_own_scrollback`
  fails (`assert!(after.offset < before.offset)`), proving the complaint on code.
- **GREEN, after:** whole suite passes: **211 + 5 new = 216 passed / 0 failed**
  (52 lib + 157 bin + 1 + 6; 5 new: plain page keys scroll the scrollback,
  a held page key keeps scrolling, the alternate screen keeps the key, the pty
  encoding of PageUp/PageDown is `ESC[5~`/`ESC[6~`, and the alternate-screen
  flag drives `on_primary_screen()`; the keymap test `normal_unbound_passes_to_terminal`
  gains the page-key assertions).
- `git -C /home/death916/code/ghostwave rev-parse master` still `1a08166`;
  `git status` clean on `master`.

What the tests assert (the behaviour claim, mechanically):

| pane's screen | key | what happens | how the test sees it |
|---|---|---|---|
| primary (`bash`) | plain PageUp | ghostwave scrollback scrolls up a page | `scrollbar().offset` decreases |
| primary (`bash`) | plain PageDown | scrolls back down | offset increases |
| primary | held PageUp (`repeat`) | keeps scrolling | offset decreases |
| alternate (`less`, after `ESC[?1049h`) | plain PageUp | **not** consumed; `ESC[5~` goes to the pty | offset unchanged + encoder test `response == b"\x1b[5~"` |
| any | Shift+PageUp | unchanged global bind | existing test `scrolling_and_clear_reach_the_pane` |

## 6. Scope — what is NOT done

- No change to `normal_binds()`, `scroll_binds()`, or any other bind table entry.
- No Shift+PageUp/PageDown, Ctrl+f/Ctrl+b, or Ctrl+s change.
- No mouse-wheel or scrollbar-drag change; no "type-to-snap-to-bottom" change.
- No config option for the new rule (`scrollback_page_keys = ...`); if the owner
  wants it off, that is a separate card.
- No rebind of `Home`/`End`/`Insert`/`Delete`.

## 7. Risks

- **Primary-screen pagers** (`less -X`, `less` when its output is not a tty) lose
  plain PageUp. Accepted and documented; `Ctrl+g` Locked mode still delivers the
  raw key. Every other mainstream pager uses the alternate screen.
- **Pane lock**: the rule locks the focused pane's mutex to read its screen. It
  is the same lock `send()` and `key_release()` already take on this path, and it
  is released before `execute()` runs.
- **Screen-read race**: a program can switch screens between the read and the
  key reaching the pty; worst case one page key goes the wrong way, self-corrects
  on the next press.
- **A pane that is not a terminal** (preview/AI/visualizer) is untouched: the
  content-pane path (`content_key`) already handles page keys and runs first.

---

# PLAN — answer a font query so a program can learn ghostwave's real font

Card: `t_c989ef4e` (REDO, stage 1 PLAN). Repo: `ghostwave`, base `master` = `1a08166`.
Branch: `wt/t_c989ef4e`, worktree `.worktrees/t_c989ef4e`. **Nothing is pushed; hermz publishes.**

`relay: job=t_c989ef4e`

---

## 0. PREMISE CHECK — read this first (measured, not assumed)

The card says the missing thing is "the font query (**OSC 12**)" and that answering it makes
`fastfetch` show ghostwave's real font. Both halves are wrong, and stage 3 cannot build a
correct reply on top of them. Evidence:

**a) OSC 12 is the cursor colour, not a font.** xterm/ECMA-48 assign 10–19 to "dynamic
colours"; 12 = cursor colour (`OSC 12 ; rgb:RRRR/GGGG/BBBB`), and the query form is
`OSC 12 ; ?`. Sources: <https://ghostty.org/docs/vt/osc/1x> (table: `12` → "Cursor color"),
<https://terminalguide.namepad.de/seq/osc-12/> ("Change/Read Cursor Color"), Alacritty's
escape table (`OSC 12 | IMPLEMENTED`). No terminal defines a font reply for OSC 12, so a
reply would have to be invented, and libghostty-vt would also answer the same query with a
colour (it owns 4/10–19 — see §1), i.e. the program would receive two replies to one query.

**b) At this pin the VT cannot even tell us "that was a font query".** `libghostty-vt` 0.2.1's
Rust surface (`~/.cargo/registry/src/…/libghostty-vt-0.2.1/src/osc.rs:170-198`) has
`CommandType` = title/icon/prompt/clipboard/pwd/mouse-shape/colour/kitty-colour/notification/
hyperlink/conemu/text-sizing — no font command — and the C enum it mirrors
(`libghostty-vt-sys-0.2.1/src/bindings.rs:3101-3127`, `OscCommandType`) has the same 22 values.
The effect callbacks are the same list as `src/term.rs:202-269`: `on_pty_write`, `on_bell`,
`on_enquiry`, `on_xtversion`, `on_title_changed`, `on_pwd_changed`, `on_size`,
`on_color_scheme`, `on_device_attributes`, `on_clipboard_write` — nothing font-shaped, and no
DCS/XTGETTCAP surface at all (`grep -rn "gettcap\|dcs" src/` in that crate: empty).

**c) `fastfetch` never sends an OSC font query on Linux.** In `fastfetch` (installed here:
2.63.1, source `src/detection/terminalfont/terminalfont.c` @ `dev`) every Linux path reads
config files or runs a terminal-specific helper; the only escape-sequence font query in the
whole module is in `detectKitty()`:

```
"\eP+q6b697474792d71756572792d666f6e745f66616d696c79;6b697474792d71756572792d666f6e745f73697a65\e\\"
```

i.e. **XTGETTCAP** (`DCS +q <hex-cap>`) for the caps `kitty-query-font_family` /
`kitty-query-font_size`, expecting `DCS 1+r <hexkey>=<hexvalue> ST` — and that branch only
runs when the terminal's process name is `kitty` (`terminalfont.c:421`), which ghostwave can
never be. `ghostwave` matches nothing in the common or Linux matcher, so the module errors.
Measured on orac right now under a non-matching parent:

```
$ fastfetch -s font:terminalfont --format json
[ { "type": "Font", "error": "No fonts found" },
  { "type": "TerminalFont", "error": "Unknown terminal: hermes" } ]
```

So ghostwave's symptom is `Unknown terminal: ghostwave` (fastfetch's `terminalfont` module), or
a *system* font from fastfetch's separate `font` module / a `-c examples/N.jsonc` preset — the
owner runs `fastfetch -c examples/$preset.jsonc` (`~/nixconfig/home-manager/home.nix:306-312`).
The "Noto Sans" the card reports is that system-font path (fontconfig default), and **no escape
sequence ghostwave can emit changes it.** Fixing the fastfetch *output* needs a fastfetch change
(add `ghostwave` to its matcher) — upstream, out of scope; noted in §6.

**d) The only documented *font* query a terminal answers is OSC 50** (`ESC ] 50 ; ? ST`), xterm's
"Change/Query Font": with no characters after `?` the terminal replies with the current font as
`ESC ] 50 ; <font> ESC \` (<https://terminalguide.namepad.de/seq/osc-50_xterm/>). libghostty-vt
parses no OSC 50 at all (same enum evidence as (b)), so there is no double reply and nothing to
override.

### Decision for stage 2 (plan review) — pick one, this is what stage 3 builds

* **RECOMMENDED — Option A: answer the xterm font query, `OSC 50 ; ?`.** It is the real
  font query, its reply is a plain font name (assertable character-for-character), it needs no
  invented format, and it collides with nothing in the VT. Satisfies the card's acceptance
  ("feeds the font query, asserts the configured font name comes back"). It does **not** change
  what `fastfetch -c examples/N.jsonc` prints — nothing in ghostwave can (see (c)).
* **Option B: also/instead answer XTGETTCAP `DCS +q` for the two kitty caps.** Answering the
  exact bytes fastfetch sends, in fastfetch's hex reply shape. Rejected as scope: the only
  program known to send it gates on `processName == "kitty"`, so it reaches zero extra
  consumers; a second protocol doubles the encoding surface for nothing.
* **Option C: answer OSC 12 with a font (the card as literally written).** Rejected: §0(a) —
  it redefines a colour query, would need ghostwave to strip the query out of the byte stream
  to avoid libghostty-vt's own colour reply, and breaks cursor-colour queries for every other
  program.

If the ruling is B or C, stage 3 is a different job; the rest of this plan (hook point, plumbing,
test shape) holds for any of them, only the scanner's grammar and reply encoder change.

---

## 1. What ghostwave does with an inbound OSC 12 today (traced)

1. `src/pty.rs` reader thread → `PtyMsg::Data` on the pane's channel.
2. **Live path:** `src/main.rs:253-259` (`Message::Output`) → `Pane::ingest(&data)`
   (`src/pane.rs:332-343`): appends to the pane log, then
   `self.term.term.vt_write(data)` (`pane.rs:340`). No scan, no interception — the bytes go to
   the VT verbatim.
3. **Restore/prime path:** `TermPane::poll_pty` (`src/term.rs:417-456`) → `self.term.vt_write(&data)`
   (`term.rs:439`), drained synchronously by `prime_pty` (`term.rs:349-371`).
4. Inside libghostty-vt, `OSC 1 2 ; ?` is `osc.color_operation` (10–19) — Ghostty's own docs put
   `n=12` at cursor colour. libghostty-vt answers colour queries itself through the
   `on_pty_write` callback installed at `term.rs:202-210` (`write_raw(fd, data)`), which is why
   the crate's own test at `term.rs:1121-1124` sees an OSC 11 reply without any app code.
   **Nothing in ghostwave turns this into a font answer, and nothing currently answers any font
   query at all.**
5. Replay is separate and must stay separate: `session::replay_pane_log` (`src/session.rs:378-392`)
   feeds recorded history to `vt_write`. Recorded queries are historical; answering them would
   inject replies into a brand-new shell.

## 2. Where the real font setting lives (do not hardcode)

`font_family` (optional) + `font_size` in `~/.config/ghostwave/config.toml`
(`src/config.rs:10-12`, `Config::path()` `config.rs:191-200`, `Config::load()` `config.rs:177-189`)
→ `main.rs:738` `ui_fonts::init(config.font_family.as_deref())` → `resolve_family()` matches it
against `fc-list` and stores the **resolved** family in `ui_fonts::ACTIVE_FAMILY`
(`src/ui_fonts.rs:14,19-36`); unset/unfound falls back to the bundled face, family
`"JetBrains Mono"` (`ui_fonts.rs:34,40`). `ui_fonts::primary()` (`ui_fonts.rs:39-56`) reads the
same `ACTIVE_FAMILY`, so it is the single source of truth. `init` runs before any pane is created.

## 3. Design (Option A) — the smallest honest scope

Everything happens **above** the VT, on the same inbound bytes, in the pane. `libghostty-vt` is
not touched (pinned 0.2.1), and the bytes the VT receives are unchanged: the scanner only reads
the slice.

1. **`src/ui_fonts.rs`** — one new accessor:
   `pub fn active_family() -> &'static str` → `ACTIVE_FAMILY.get()` or `"JetBrains Mono"`.
   Doc comment states: the family the cells are measured from, i.e. what a font query must
   answer.
2. **`src/font_query.rs`** (new, std only — same shape as `src/program_status.rs` on the
   `wt/osc7501` branch, which is the house pattern for scanning pty bytes):
   `pub struct Scanner { buf: [u8; N], state }` with
   `pub fn feed(&mut self, data: &[u8], family: &str) -> Vec<u8>` returning zero or more complete
   replies. Grammar, exactly:
   * start: `ESC ]` (`0x1b 0x5d`); body accumulates until `BEL` (`0x07`) or `ESC \` (`0x1b 0x5c`).
   * retain at most 64 body bytes (`"50;?"` is 4); a longer body abandons the sequence and
     returns to idle, so an OSC 8 hyperlink or a clipboard payload is never buffered.
   * a retained body is a query **only** when it is exactly `50;?` — `50;` + anything else is a
     *set* command and is ignored; `12;?`, `4;0;?`, `52;…` etc. are ignored.
   * reply: `ESC ] 50 ; <family> ESC \`, echoing the terminator the query used (BEL → `BEL`),
     matching the VT's own convention ("try to match the terminator used in the request").
   * fragment tolerance: state survives across `feed` calls, so a query split by the pty reader
     still gets exactly one reply.
3. **`src/term.rs`** — `TermPane` gains `font_query: crate::font_query::Scanner` and
   `pub font_family: String` (captured once in `TermPane::new` from `ui_fonts::active_family()`,
   so every pane answers what the app is actually configured to use). One new module-private
   helper `fn scan_queries(&mut self, data: &[u8])` that appends `scanner.feed(data, &self.font_family)`
   to the existing `self.response` buffer (`term.rs:91`, flushed by `flush_response`,
   `term.rs:517-524`). Call it at the top of the `PtyMsg::Data` arm in `poll_pty`
   (`term.rs:434-441`), before `vt_write`.
4. **`src/pane.rs`** — `Pane::ingest` (`pane.rs:332-343`) calls `self.term.scan_queries(data)`
   before `vt_write` and then `self.term.flush_response()` (the iced path never flushed responses
   before; `flush_response` is a no-op when the buffer is empty, and `write_input` already writes
   to the pty from this same thread).
5. **Not touched:** `session::replay_pane_log` (no answering of replayed bytes), `src/input.rs`
   (keyboard only — it has no part in inbound OSC), the VT crate, `main.rs` beyond nothing.

## 4. Tests (assertable without a real terminal)

`src/font_query.rs` `#[cfg(test)]`, driving the scanner over raw bytes:

| test | input | assert |
|---|---|---|
| `answers_the_font_query` | `b"\x1b]50;?\x1b\\"`, family `"Fira Code"` | reply == `b"\x1b]50;Fira Code\x1b\\"` |
| `echoes_bel_terminator` | `b"\x1b]50;?\x07"` | reply ends `\x07`, not `ESC \` |
| `split_across_feeds_answers_once` | `b"\x1b]50"` then `b";?\x1b\\"` | one reply, same bytes as above |
| `ignores_set_command` | `b"\x1b]50;Monospace\x1b\\"` | empty |
| `ignores_other_oscs` | `b"\x1b]12;?\x1b\\"`, `b"\x1b]4;0;?\x1b\\"` | empty |
| `oversized_body_is_abandoned` | `ESC]50;` + 200 × `x` + `ST` | empty, and the next valid query still answers |

Plus one pane-level test in `src/term.rs`'s test module (the card's acceptance line): build a pane
without a child — `TermPane::new(80, 24, cell, None, &[], None, 1000, 1<<20, false, None)` — feed
`b"\x1b]50;?\x1b\\"` through the same entry point the live path uses, and assert the bytes in
`pane.response` decode to `ESC ] 50 ; <ui_fonts::active_family()> ESC \`. The expected family is
read from `ui_fonts::active_family()` at assert time, so the test is order-independent w.r.t. any
other test calling `ui_fonts::init`.

No test needs a pty, a display, or a child process; the reply is asserted at the term layer,
exactly like `terminal_responds_to_probes` (`term.rs:1069-1132`).

## 5. Verification commands (stage 3 runs these and pastes the output)

```
export CARGO_TARGET_DIR=/var/build/ghostwave/t_c989ef4e
cd .worktrees/t_c989ef4e
bash ~/.hermes/scripts/build_gate.sh nix-shell --run 'cargo test'
```

* Expected: green, `216` tests on `master` **plus** the 7 new ones (`cargo test font_query`
  lists them). Exit 3 from the gate = lock held → comment + block `transient`, never build anyway;
  exit 4 = low RAM → retry.
* `bash ~/.hermes/scripts/build_gate.sh nix-shell --run 'cargo test font_query -- --nocapture'`
  to show the new test names on their own.
* Manual end-to-end (needs the GUI, so it is a `NEEDS-VULCAN:` line, not a stage-3 acceptance):
  in a ghostwave pane run
  `printf '\033]50;?\033\\'; timeout 1 cat -v` — expect `^[]50;JetBrains Mono^[\` (or the
  configured family).

Baseline for comparison is the card's `216`; if stage 3 measures something else on `master`, that
number wins and the card records the difference.

## 6. Risks / traps

* **Double replies.** Only a risk for OSC 12 (Option C), not OSC 50 — the VT parses no OSC 50
  (§0b), so nothing else can answer it.
* **`;` in a family name** would make the reply ambiguous for a strict parser. `fc-list` families
  do not normally contain `;`; the code does not escape it and that is recorded, not hidden.
* **Fragmenting.** The pty reader chunks arbitrarily; the scanner state is per-pane and persistent,
  so no reply is lost or duplicated across a chunk boundary.
* **Replay.** Answering replayed history would spawn phantom replies in fresh shells; §3.5 keeps
  `replay_pane_log` untouched and the plan's test does not exercise it.
* **The card's stated goal is not met by this change** — fastfetch will still print a system font
  or `Unknown terminal: ghostwave`, because it never asks (§0c). If the owner wants fastfetch to
  show the real font, that is an upstream fastfetch card (matcher entry for `ghostwave`) or a
  `terminalfont`-aware preset, and hermz should decide whether to file it. Nothing in ghostwave
  can do it.

## 7. NOT doing (explicit)

* No OSC 12 answer, no cursor-colour behaviour change.
* No XTGETTCAP / kitty-cap font query (Option B) unless stage 2 rules for it.
* No font *size* in the reply (`OSC 50` has one name field; size is a separate protocol).
* No `OSC 50` *set* support (changing the font at runtime) — the query only.
* No edits to `libghostty-vt` (pinned 0.2.1), no dependency changes.
* No push, no PR, no merge: branch + commit reported to hermz.

## 8. Ordered work items for stage 3

1. `git worktree`/branch `wt/t_c989ef4e` from `master` (already created at `.worktrees/t_c989ef4e`),
   confirm `git log -1` is `1a08166`.
2. Run the suite once through the gate and record the real baseline count (card says 216).
3. `src/ui_fonts.rs`: add `active_family()` (+ doc comment).
4. `src/font_query.rs`: `Scanner` + the six unit tests from §4.
5. `src/term.rs`: `font_query` field, `font_family` field, `scan_queries()`; call it in `poll_pty`;
   add the pane-level acceptance test.
6. `src/pane.rs`: call `scan_queries` + `flush_response()` in `ingest`.
7. `cargo fmt`/`clippy` as the repo does, full suite through the gate, paste output.
8. Update `PROGRESS.md` with the traced path and the premise correction (this repo keeps a running
   progress log — the `wt/osc7501` branch shows the shape).
9. Commit PLAN.md and the implementation separately (plan commit is already on the branch), report
   branch + commit hashes; **do not push**.

---

# PLAN — durable sessions as their own type, and a readable durable marker in the session list

Card: t_a4284019 · branch `wt/t_a4284019` · worktree `/home/death916/code/ghostwave/.worktrees/t_a4284019`
Repo: ghostwave (iced front-end + core lib). Base commit: `1a08166`.

## 0. The owner's report, verbatim

> i started a session with ctrl shift p then ssh orac. this was not durable as when i rejoined it it was a new
> shell. we need: 1 durable sessions to be there own type and command and if they are already it should show in
> the command pane when typing durable. and 2 it should show in the session list if its durable or not by a
> label or highlight or something else

### 0.1 Owner follow-up (2026-10-21, after the first plan revision)

> sorry the ds command does work jsut needs to be more obvious

This settles the one thing the plan had left open and narrows the job to discoverability:

- `ds <host>` already produces a durable session — its behaviour is **not** changed by this plan (§3 D3 keeps the
  `ds ` item's *title and action* byte-identical; only its category becomes `Remote — durable`, and §4.4 requires
  the existing `dynamic_ds_prefix` test to pass unmodified — it asserts titles only).
- The failure was that nothing in the palette or the session list made the difference *visible*: `ssh orac` and
  `ds orac` looked the same, and a durable session was badged `ssh`. So the work is labels + the durable
  inventory, which is what §3 D3/D5/D6 do.
- Consequence for §7: the owner has now said the two commands stay; this plan must not re-litigate that. §7 is
  closed as "keep both, make durable obvious".

## 1. Root cause (verified by reading the code, not assumed)

Two independent defects, one per numbered want.

**(a) The palette cannot show that a durable session already exists, and cannot show that `ssh` is not durable.**
`ssh <host>` (`src/app.rs:1061` `connect_ssh`) spawns a plain `ssh` pty with `remote: None`; the remote shell
dies with the connection. Durable is a *different* command, `ds <host>` (`src/app.rs:1087`
`connect_durable_ssh`), which runs `ssh -t <host> … ghostd attach ghostwave-<host>` and binds the pane to a
`RemoteSpec`. The palette (`src/palette.rs:80` `filtered_items`) knows both prefixes, but:

- `ds <host>` only ever builds **one** item for the literal text typed — the already-known durable sessions are
  never listed, so there is nothing to "show when typing durable";
- the plain item is titled `Connect SSH: <host>` in category `Remote`, exactly like the durable one, so nothing
  in the palette says which one survives a reconnect (this is how orac was opened non-durably);
- `PaletteState` is built from a static inventory at `src/input.rs:459` (`default_items(&theme::names())`) — it
  has no channel for runtime data at all.

**(b) The session list's marker means the opposite of what it says, and plain ssh has no marker.**
`session::has_remote` (`src/session.rs:151`) is true only for panes with `remote.is_some()` — i.e. durable. The
picker renders that as a lowercase **`ssh`** badge (`src/sessions_overlay.rs:198-212`). So a durable session is
labelled `ssh`, and a plain `ssh <host>` session — the thing that bit the owner — has **no marker at all** and is
indistinguishable from a local session in `Session Manager`.

## 2. Scope — and what is deliberately NOT done

In scope: `src/session.rs`, `src/sessions_overlay.rs`, `src/ui_session.rs`, `src/palette.rs`, `src/input.rs`,
`src/app.rs` (one tab-title string). No new files in `src/`.

NOT done (each is a real gap, called out so review does not read silence as coverage):

- no ghostd change, no daemon protocol change;
- no change to what any existing command *does*: `ds <host>` and `ssh <host>` keep their exact behaviour and
  their existing palette titles (owner, §0.1) — this card is labels + inventory only;
- no new on-disk file/format: no "known hosts" history (see D1 for why);
- no auto-connect on restore — `remote.rs`'s invariant ("a remote pane is never auto-connected on restore") holds;
- no change to `PaneState` / `RemoteSpec` / session JSON: files stay readable by older builds;
- no status-bar / tab-bar badge work beyond D6's tab title; no hover tooltips, no new modal;
- no change to the pane label band: `src/pane_canvas.rs:124-140` (`remote_status`) renders
  `ssh <host> — reconnecting (attempt N) — Esc to stop` and `ssh <host> — disconnected (Enter connect | k kill)`
  for a durable pane, so a durable session is spelled `ssh` there too — the same misleading label D5/D6 fix in
  the picker and the tab, in a second render site. Not fixed by this plan: out of the sanctioned file set;
- the README "Not in this build" section is already stale (remote/SSH is ported) — left alone, not this card.

## 3. Binding design decisions

**D1 — the durable inventory is read from disk + live panes, not from a new file.**
Sources: new `ghostwave::session::all_remote_specs() -> Vec<(String, String)>` (every saved session's
`(host, daemon session)` pairs, in session-name order) merged with the current workspace's live
`AppState::live_remote_specs(&tabs)` (`src/app.rs:1249`), deduped by host with the existing
`remote::dedupe_hosts` (`src/remote.rs:223`), sorted by host. Rationale: the picker already derives its badges
from the session files ("the current session is written every two seconds", `src/ui_session.rs:47`), and a
durable session that has been killed or deleted no longer exists — a persisted host list would offer targets
that are gone. Cost: one small JSON read per saved session, once per palette open, on the input path.

**D2 — the palette is handed the durable targets, it does not read the disk itself.**
Same rule `SessionsOverlay` already follows (`src/sessions_overlay.rs:1-8`): a widget that reads the data dir
cannot be tested without touching it. `PaletteState` gains `durables: Vec<(String, String)>` (host, daemon
session) and a constructor `PaletteState::with_durables(items, durables)`; `PaletteState::new(items)` keeps its
signature and means "no durable targets", so every existing palette test compiles unchanged.

**D3 — query grammar in `filtered_items` (trimmed, case-insensitive on the prefix).**
Let `q = self.query.trim()`, `lower = q.to_lowercase()`.

| query | items returned |
|---|---|
| `ds <host>` (`lower.starts_with("ds ")`, non-empty host) | title and action **unchanged** (`Durable SSH (ghostd): <host>`, `ConnectDurableSsh(host)`); category becomes `Remote — durable` (today `Remote`, `src/palette.rs:115`) |
| `durable` bare (`lower == "durable"`) | one item per known target, **no create item** (a create needs a host): title `Durable session: <host> — <daemon session>`, category `Remote — durable`, `ConnectDurableSsh(host)`; if the inventory is **empty**, fall through to normal fuzzy filtering |
| `durable <text>` (`lower.starts_with("durable ")`) | known targets whose host or daemon session contains `<text>` (case-insensitive), in host order; then, when `<text>` is non-empty, one extra `New durable SSH (ghostd): <text>` (`Remote — durable`, `ConnectDurableSsh(<text>)`) |
| `ssh <host>` | `Connect SSH: <host>` with category `Remote — not durable` (title byte-identical, so the existing test holds), **plus** — only when a known target's host equals `<host>` — `Durable session: <host> — <session>` (`Remote — durable`, `ConnectDurableSsh(host)`) |
| anything else | unchanged fuzzy scoring |

The empty-inventory fall-through for bare `durable` is deliberate: with nothing to list, the existing
"No matching commands" hint is the honest answer, and the hint text is updated (D7) to say how to create one.

**D4 — one core predicate for the three states.** In `src/session.rs`:

```rust
/// Whether a saved session is a durable (ghostd-bound) remote session, a plain
/// ssh one, or neither.
pub enum RemoteKind { Durable, PlainSsh }

/// The remote kind of `name`: `Durable` when any pane carries a [`RemoteSpec`],
/// else `PlainSsh` when any pane's program is `ssh` (how `connect_ssh` spawns
/// one), else `None`, and `None` for a session that does not load.
pub fn remote_kind(name: &str) -> Option<RemoteKind>
```

plus `pub fn all_remote_specs() -> Vec<(String, String)>`. A durable pane wins over a plain one in a mixed
session (`Durable` covers `PlainSsh`). Detection of a plain pane is exact, not heuristic: `connect_ssh` spawns
program `"ssh"` with `remote: None`, and the saved `PaneState.program` is that same string.
`has_remote(name)` stays, re-implemented as `remote_kind(name) == Some(RemoteKind::Durable)`, so its only
caller, `src/ui_session.rs:55` (`remote_names`'s filter), keeps working.

**D5 — the picker carries kinds, not a set.** `SessionsOverlay.remotes: HashSet<String>` becomes
`kinds: HashMap<String, RemoteKind>`; `SessionsOverlay::new(current, names, kinds)`; `is_remote` is replaced by
`is_durable(name)` and `kind(name) -> Option<RemoteKind>`; `relist(names, kinds)`. `ui_session::remote_names()`
becomes `remote_kinds() -> HashMap<String, RemoteKind>` and its three call sites (`open_picker`,
`refresh_picker`, the delete branch of `picker_message`) pass the map through.

Badges in `view` (`src/sessions_overlay.rs:198-212`): `Durable` → `ds` in `theme.search_match` (the highlight
colour the current `ssh` badge already uses), `PlainSsh` → `ssh` in `theme.tab_inactive_text` (dim). The header
line becomes `SESSIONS — current: <name> (durable)` / `(ssh)` / `<name>` so the highlighted row is not the only
place the state is readable. The key-hint line gets no change.

**D6 — the tab title names the type.** `connect_durable_ssh` titles its tab `ds <host>` (today `ssh <host>`,
`src/app.rs:1115`) while plain `connect_ssh` keeps `ssh <host>`. The *session* name stays `ssh-<host>`
(`remote::ssh_session`) for both — that is the documented reason a repeated `ds`/`ssh` on the same host focuses
the existing session instead of stacking a duplicate (`src/remote.rs:70-79`), and it must not drift.

**D7 — the palette's empty hint** becomes
`No matching commands (try: open <path> | ssh <host> | ds <host> | durable | theme <name>)` — today's string
(`src/palette.rs:472`) with the two durable forms inserted and `theme <name>` **kept**: dropping an existing
affordance is not this card.

## 4. Ordered work items (stage 3 executes these in this order)

1. `src/session.rs` — add `RemoteKind`, `remote_kind`, `all_remote_specs`, `has_remote` on top of `remote_kind`.
   `all_remote_specs` is a thin fan-out over the **existing** `session::remote_specs(name)` (`src/session.rs:157`,
   today per-session, used by the manager's kill path) over `list_sessions()` (`src/session.rs:113`, already the
   enumerator behind `core::list_sessions()` at `src/ui_session.rs:43`) — reuse it rather than re-walking the JSON.
   Tests (in the existing `mod tests`, which runs against the real data dir with unique names + cleanup —
   see §6 Risks): `a_durable_pane_makes_the_session_durable`, `a_plain_ssh_pane_is_ssh_and_not_durable`,
   `neither_pane_kind_is_neither` (`remote_kind` → `None`), `all_remote_specs_lists_a_durable_binding`
   (assert `contains`, never list equality — the real dir may hold the owner's sessions).
2. `src/ui_session.rs` — `remote_kinds()`, and the three call sites (`refresh_picker` :62, `open_picker`
   :249, the delete branch of `picker_message` :283). Rename/retarget the test
   `a_remote_pane_comes_back_disconnected_and_its_session_is_badged_ssh` (:561) → `…_is_badged_durable`, and in
   the same test retarget **both** `remote_names()` assertions — :586 `remote_names().contains(&name)` and :589
   `names().contains(&name) || remote_names().contains(&name)` — onto `remote_kinds()`
   (`remote_kinds().get(&name) == Some(&RemoteKind::Durable)`, and the :589 fallback likewise).
3. `src/sessions_overlay.rs` — `kinds: HashMap<String, RemoteKind>`, `is_durable`, `kind`, badges, header.
   The third argument of `new`/`relist` is constructed at **four** sites in this file and every one of them changes
   (`remotes: HashSet<String>` → `kinds: HashMap<String, RemoteKind>`); the tree's other three third-arg sites are
   the production calls in `src/ui_session.rs` (:64, :249, :285 — §4.2). Plus the four `is_remote` assertions:

   | site | line | edit |
   |---|---|---|
   | `picker()` test helper | 331-338 | `HashSet::new()` → `HashMap::new()` (mechanical) |
   | `the_current_session_is_listed_and_selected` | 346 | `!is_remote("default")` → `!is_durable("default")` |
   | `a_session_with_a_durable_remote_pane_is_badged_ssh` → `…_is_badged_ds` | 351-357 | `HashSet::from(["ds-prod"])` → `HashMap::from([("ds-prod", Durable)])`; both `is_remote` → `is_durable` |
   | `an_unknown_current_session_is_added_to_the_list` | 362 | `HashSet::new()` → `HashMap::new()` (mechanical) |
   | `a_relist_keeps_the_selection_on_the_current_session` | 440-446 | `relist` third arg `HashSet::from(["a"])` → `HashMap::from([("a", Durable)])`; 446 `is_remote` → `is_durable` |

   Add `a_plain_ssh_session_is_badged_ssh_and_a_durable_one_ds` and `a_mixed_session_with_a_durable_pane_is_durable`.
4. `src/palette.rs` — `durables` field, `with_durables`, the D3 grammar, the D3 category strings, the D7 hint.
   Keep `dynamic_ssh_prefix` and `dynamic_ds_prefix` passing **unmodified** (byte-identical titles/actions).
   New tests: `typing_durable_lists_the_known_durable_sessions`,
   `durable_with_a_host_offers_the_new_session_below_the_known_ones`,
   `ssh_beside_a_known_durable_target_offers_the_durable_session`,
   `a_bare_durable_with_an_empty_inventory_lists_nothing_durable`.
5. `src/input.rs` — `Action::OpenCommandBar` builds the targets
   (`remote::dedupe_hosts(live + session::all_remote_specs())`, sorted by host) and calls
   `PaletteState::with_durables(...)`. This is the *action* path, never the render path: `live_remote_specs`
   takes pane mutexes (`src/app.rs:1249-1259`) and `view` must not block on them.
   Update `the_durable_ssh_action_opens_its_own_session_and_binds_the_pane` (`src/input.rs:2199`) to expect tab
   name `ds <host>`; in `the_plain_ssh_action_opens_its_session_without_a_ghostd_binding` add
   `assert_eq!(s.current().name, format!("ssh {TEST_HOST}"))`. Add
   `the_palette_lists_the_durable_sessions_it_was_given` (open, type `durable`, expect the item + action).
6. `src/app.rs` — the D6 tab title (`src/app.rs:1115` only). No app.rs test asserts that string today
   (`src/app.rs:1578` is a test *helper* that names a restored tab `ssh {host}`; leave it, it is just a name).

## 5. Verification — exact commands, expected results

Gate every compile (mandatory, orac is 4 cores / shared):

```sh
cd /home/death916/code/ghostwave/.worktrees/t_a4284019
export CARGO_TARGET_DIR=/var/build/ghostwave/t_a4284019        # per-card; never a shared target dir
bash ~/.hermes/scripts/build_gate.sh nix-shell ./shell.nix --run 'cargo test --all-targets --no-fail-fast'
```

- exit 0 **and** `build_gate.sh` exit 0. Exit 3 from the gate = lock held → comment + block `transient`, do not
  compile anyway. Exit 4 = low RAM → retry later.
- expected: every `test result: ok`, zero `FAILED`, for the four targets the suite runs: `--lib` (core),
  the bin unittests (`src/main.rs` + modules), `tests/flood_throughput.rs`, `tests/term_core.rs`.
  Baseline count at `1a08166`: 204 `#[test]` in `src/` + 7 in `tests/` (measured by `grep -c '#\[test\]'`).
- **The real edit set, so stage 3 knows what must move** (no test is deleted; every edit below is either a
  signature ripple or an assertion retarget, and any *other* test that needs touching is a plan defect — report
  it, do not silently widen the diff):
  - `src/sessions_overlay.rs`: the third argument of `new`/`relist` is constructed at **four** sites
    (`picker()` :331-338, `an_unknown_current_session_is_added_to_the_list` :362 — both mechanical
    `HashSet::new()` → `HashMap::new()`; `…_is_badged_ds` :351-355, `a_relist_…` :440-443 — value changes), and
    the four `is_remote` assertions (:346, :356, :357, :446) become `is_durable`;
  - `src/ui_session.rs`: `a_remote_pane_comes_back_disconnected_and_its_session_is_badged_ssh` is renamed and
    both of its `remote_names()` assertions (:586, :589) move to `remote_kinds()`;
  - `src/input.rs`: `the_durable_ssh_action_opens_its_own_session_and_binds_the_pane` (:2199, tab `ds <host>`)
    and the added assertion in `the_plain_ssh_action_opens_its_session_without_a_ghostd_binding` (§4.5).
  - Count: 204 → **215** `#[test]` in `src/` (11 new: 4 in `session.rs`, 4 in `palette.rs`, 2 in
    `sessions_overlay.rs`, 1 in `input.rs`); `tests/` stays 7. Stage 3 must paste the real per-target counts and
    reconcile any difference.
- a fresh `CARGO_TARGET_DIR` recompiles libghostty-vt with zig (`shell.nix` pins zig 0.15.2); `/var/build` had
  25 GB free at plan time, the last target dir cost 5.3 GB. Use `nix-shell ./shell.nix` — **not** a minimal
  shell (PROGRESS.md:643 records why).
- **Do NOT run `cargo fmt --check`**: measured on this tree, it already fails at `1a08166` with pre-existing
  diffs in `src/` and `tests/term_core.rs` (FMT_EXIT=1 before any edit). Keep hand formatting consistent with
  the surrounding code instead.
- Manual GUI check (badge colour, the `durable` list on screen) needs a Wayland session and is the owner's
  local test — the PR body must say so; do not claim it.

## 6. Risks

- **Lock ordering.** `live_remote_specs` locks each pane mutex. It is called from the palette-open action only
  (D2/§4.5), never from `view`. Two panes cannot deadlock here (sequential, one at a time), but a future caller
  inside the render path would.
- **Test hermeticity.** `src/session.rs`'s own tests run against the **real** `~/.local/share/ghostwave` (only
  `ui_session::test_lock` — in the *bin* test binary — redirects `XDG_DATA_HOME`). So the lib tests must use
  unique names, must assert with `contains`, and must clean up; and the palette must never read the disk in a
  test path (that is what D2 buys).
- **Prefix parsing.** `lower == "durable" || lower.starts_with("durable ")` must be checked before the generic
  fuzzy path, and `"ds "` must stay a separate prefix (a query `ds` with no space keeps falling through, as it
  does today). A sloppy `starts_with("ds")` would swallow `dsomething`, and `starts_with("durable")` would
  swallow a future `durable-x` command.
- **Category strings are fuzzy-matched**, so renaming `Remote` → `Remote — durable` / `Remote — not durable`
  changes what a query like `remote` matches. No test asserts on those categories today; the new tests do.
- **Discoverability, not enforcement.** After this change the palette *shows* the difference and offers the
  durable alternative; it does not stop anyone choosing plain `ssh`. Making `ssh` durable-by-default is a
  product decision that belongs to the owner — out of scope here (see §7).
- Badge colour choice reuses existing theme roles (`search_match`, `tab_inactive_text`), so no theme file,
  `Config` or `Theme` change is needed and themes without the role cannot regress.

## 7. The `ssh` question — closed by the owner (§0.1)

Both commands stay: `ssh <host>` keeps spawning a plain ssh pty, `ds <host>` keeps spawning the durable one.
The plan only *labels* them and offers the durable twin next to a plain `ssh <host>` when a durable session for
that host is already known (§3 D3). No command is renamed, removed, or made durable by default, and no
`ssh-plain` alias is introduced — the owner has explicitly said `ds` works and the gap is discoverability.

---

# PLAN — a pane's canvas must not paint over its frame stroke

relay: job=t_b6e8cb0c · stage 1 (PLAN), **revision 3** (this card: `t_142a44ce`) · stage-2 verdict
that produced it: changes-required on `t_69b8f4cd` (round 2) · branch `wt/t_b6e8cb0c` (based on
`master` @ `a9c2f97`) · owner report: "pane still overlaps border. the canvas seems to go over the
border line but you can see a small bit of it on the left" · screenshot `https://ibb.co/VWvPmKyj`
· **owner answer to §9 arrived mid-review, quoted verbatim in §9**

This card arrived from the dashboard with **no body and no plan stage bought**; the previous card in
this series (`t_2a5f5dab`, PR #16, merged as `46c1ce1`) fixed the *missing* frame line where two
panes touch. This one is the residual report: the frame line is there, but a pane's **canvas paints
over it**. *Revision 3 corrects that reading with the owner's own answer (§9): the covered stroke is
on the edge two **stacked** panes share, which §1.3 shows no canvas paint can reach — so this plan
fixes a real overhang defect that is **not** the owner's report, and says so everywhere.*

## Revision 3 — what changed (this card `t_142a44ce`)

Stage 2 round 2 (`t_69b8f4cd`) accepted the geometry and the clip finding and returned three
blocking defects plus four minors. Revision 3 is those fixes and nothing else: **no measured number
from revision 2 changed**, and no design change follows from the fixes except one extra test.

1. **B1 — §5's full-suite expectation was false.** Revision 2 said `220 passed` / "218 today". Enumerated
   here, at the base commit `a9c2f97` (the two plan commits touch PLAN.md only):

   ```
   grep -rho '#\[test\]' src/   | wc -l   → 252      (72 lib-target + 180 bin-target modules)
   grep -rho '#\[test\]' tests/ | wc -l   →   7      (flood_throughput 1, term_core 6)
   #[ignore] anywhere / cfg(feature in src/ / doctest code fences in the lib modules → 0 / 0 / 0
   ```

   **259 test functions**, not 218. The 218 was PR #16's tree (`46c1ce1`) — two merges stale
   (`c8b7404` +24, `a9c2f97` +17), and the same stale `PROGRESS.md:1377` source that revision 1 got
   its count from. §5 now says *measure the base run, then expect exactly +3* (262), and separately
   why the increment is +3 and not the +2 stage 2 counted: B2 adds a third test (§4).
2. **B2 — the shared edge, which is where the owner's report lives, is now computed.** New §1.3
   derives the gap from a pane's painted fill to its own and its neighbour's stroke at a stacked
   split's boundary, states why §1.1's fill row and §1.2's marker threshold are unchanged there, and
   pins the painted excursion with a new test. The layout-level half is already pinned
   (`framed_panes_carry_their_frame_on_shared_edges`); §1.3 says so rather than duplicating it.
3. **B3 — §9's question is answered, and the answer refutes revision 2's mapping.** The owner's
   sentence is quoted verbatim in §9. It places the covered stroke at the **shared edge of a
   vertically stacked split**, which §1.3 proves is not something `paint_pane` can paint. §9's "a
   pane frame → the clamp is the whole fix" mapping is replaced by the truth: **stage 3 does not
   address the reported symptom under any configuration this plan computes.** The symptom becomes
   its own card — first lead PR #16 (`46c1ce1`), merged against this same report — with the owner's
   `font_size` / `padding` / `show_frames` and an unscaled capture still owed (§9).
4. **Minors, applied verbatim.** M1: §1.1's cursor row is now an explicit *assumption* with the FFI
   citation and the font size at which it would matter. M2: §1.2's `padding = 0` case opens at
   `font_size ≥ 6`, not "any font". M3: the `font_size 12` row says the marker **is** drawn — in the
   gutter, on screen, simply not touching a stroke — which is what §3's no-clip finding implies.
   M4: the `NEEDS-OWNER-VERIFY` move is stated canvas-local (`−1.2 → 0`), the only form that holds
   for focused and unfocused panes alike.

## Revision 2 — what changed, and against what evidence

1. **Withdrawn: §1's old causal claim.** Revision 1 said the `origin_offset` paint rect can extend
   the pane's background fill "up to 0.5 px past the canvas onto the cell's stroke". It cannot: with
   frames on the canvas edge is `inset = 4.0` px inside the stroke's inner edge, and a ≤0.5 px
   overhang lands in that gap, which is painted the same `theme.bg` the fill uses. Zero visible pixel
   in every configuration (§1.1). Stage 2 was right and revision 1 was wrong.
2. **Added: what actually leaves the canvas.** `paint_pane` paints five things; four are provably
   inside it, and one — the search rows' left gutter marker — leaves it by up to
   `cell.w − config.padding` px and does reach the stroke, but only when a cell is wider than the
   gutter (§1.2). That threshold is now measured, not asserted: `cw = 0.600 · font_size` from the
   bundled face, so the marker's path to a stroke opens at `font_size ≥ 16` (unfavourable layout
   phase) / `≥ 18` (any phase) at the default `padding = 6.0` — and at `font_size ≥ 6` if the owner
   runs `padding = 0` (revision 3 corrects this sentence in §1.2; that claim of "any font" was loose).
3. **Withdrawn: the whole-paint `with_clip`.** Stage 2 called it a crop of the marker; measured, it
   is worse — at the defaults the marker's ink lies **entirely outside** the canvas
   (canvas-local `−1.2 … −0.3`), visible only because iced gives the canvas no clip, so
   `with_clip(ORIGIN .. bounds.size())` around `paint_pane` would **delete the search marker**. The
   clip is replaced by a clamp on the one primitive that leaves (§3).
4. **§9 is asked with this card**, not after stage 3: at the defaults nothing in `paint_pane` touches
   a stroke, so the screenshot's element is still unidentified and only the owner can identify it.

§5 is still the acceptance; §10 now lists what stage 2 has to judge **revision 3** on.

## 0. PREMISE CHECK (measured, not assumed — unchanged from revision 1, re-verified by stage 2)

* `https://ibb.co/VWvPmKyj` → image `https://i.ibb.co/0jfdtwND/image.png`, HTTP 200, **1492x922**.
  Decoded with a stdlib PNG reader and measured column-by-column (scripts kept at
  `~/.hermes/profiles/dev/cache/scratch/{pngtool,peaks,colprof,rgb2}.py`). Stage 2 re-fetched and
  re-measured it independently and got the same numbers.
* The image is a **downscaled crop of a screen, not a window capture**: every 1 px feature is a
  3–4 px luminance ramp; the only full-height bright line, `x 1424..1427`, ramps
  `(65,61,73) → (130,101,57) → (109,82,51)`.
* **No theme frame colour appears in the image.** Dracula's active stroke `#bd93f9` → 0 px at a ±20
  tolerance; tokyonight `#7aa2f7` likewise 0 px. `theme.frame` (`#44475a` for dracula) matches
  13 996 px, but they are glyph antialiasing scattered over the text area, not a stroke.
* The one full-height line at `x≈1424–1427` is **warm brown/orange** — dracula `search_match`
  `#ffb86c` blended ~50 % with the pane background, not a frame colour.
* Nothing in `master` draws a persistent right-hand panel: `src/main.rs:610-650` is a `Column` of
  tab bar / pane grid / status bar, with floats, toast, the search overlay
  (`OverlayPosition::TopRight`) and the *centred* sessions modal stacked above.
* This tree has **no scrollbar painting at all** (`scrollbar()` in `src/term.rs` is the VT's
  scroll-offset query, not a widget), so the right-edge line is not a scrollbar either.

**Verdict: PREMISE UNRESOLVED for the exact element — and revision 2 adds that no `paint_pane`
primitive can draw a full-height line, so the screenshot's element is not inside a pane's canvas at
all.** §1.2's marker is one row tall and `cw/8` wide; it cannot produce `x≈1424–1427`. What *is*
provable is a real overhang defect in `paint_pane` (§1.2); it is not necessarily the owner's.

Revision 3 adds the owner's own answer (§9, verbatim): the covered stroke is the **shared edge of a
two-pane stacked split**. That is the same conclusion from the other end — §1.3 computes that edge
and shows `paint_pane` stops ≥ 3.5 px short of even the pane's *own* stroke there, so the report is
not this diff's defect and not this diff's fix.

## 1. The geometry, from the constants up (traced, not inferred)

Given for frames on: `PANE_GAP = 4.0` (`src/panes_grid.rs:49`), `PANE_INSET = 2.0` (`:52`),
`SPACING = 0.0` (`:98`), `FRAME_ACTIVE_W = 2.0` / `FRAME_INACTIVE_W = 1.0`
(`src/pane_canvas.rs:23-25`):

* `inset(frames)` = `PANE_INSET + PANE_GAP/2` = **4.0 px** (`src/panes_grid.rs:113-119`); `0.0` with
  frames off.
* `cell_metrics` = `{ frame: 1.0 unfocused / 2.0 focused, padding: inset + frame }` = **5.0 / 6.0
  px** (`src/panes_grid.rs:135-146`).
* The terminal body is `container(Canvas::new(PaneCanvas).width(Fill).height(Fill)).padding(metrics.padding)`
  (`src/panes_grid.rs:202-221`), and iced hands `Canvas::draw` that child's layout bounds
  (`iced_widget-0.14.2/src/canvas.rs:291`, `let bounds = layout.bounds();`). So **canvas-local 0 is
  `metrics.padding` px inside the cell**, and the stroke — the `Content` border on the cell's
  outermost `frame` px (`src/panes_grid.rs:242-250`) — has its **inner edge `inset = 4.0` px outside
  the canvas**.
* The region between the canvas edge and the stroke is painted `theme.bg` by `Content::style`
  (`src/panes_grid.rs:243`), the same colour `paint_pane` fills with
  (`default_bg = rgb(theme.bg)`, `src/pane_canvas.rs:178,180-184`).
* The painter's own `padding` is **not** `metrics.padding`: `PaneCanvas.padding` is
  `state.config.padding` (`src/panes_grid.rs:189`, `src/main.rs:550`, default `6.0` at
  `src/config.rs:161`), so text and markers are laid out against `config.padding` inside a canvas
  that is inset by `metrics.padding`. At the defaults that is 6.0 vs 5.0 unfocused / 6.0 focused —
  a 1 px disagreement in unfocused panes, noted in §7 as out of scope.
* `rect` = the paint rect: `origin_offset = bounds.round() - bounds`, `pane_rect = Rectangle::new(origin_offset, bounds.size())`
  (`src/panes_grid.rs:502-503`). So in canvas-local coordinates `rect.x ∈ (−0.5, 0.5]` and
  `rect.x + rect.width = bounds.width + rect.x` — up to 0.5 px past the right/bottom edge and up to
  0.5 px before the left/top edge.

### 1.1 Every primitive `paint_pane` paints, against those numbers

`cw = cell.w`, `p = config.padding` (6.0 default), `rect.x ∈ (−0.5, 0.5]`.

| primitive | code | horizontal extent, canvas-local | can it reach the stroke (inner edge at `−4.0`)? |
|---|---|---|---|
| background fill | `src/pane_canvas.rs:180-184` | `rect.x … rect.x + width` = `−0.5 … width + 0.5` | **no** — 4.0 px of `theme.bg` gap between the canvas edge and the stroke, and the fill is `theme.bg`: zero visible pixel, all four edges, every configuration |
| cell background / glyph / underline / strike | `src/pane_canvas.rs:234-266` | `x = ox + col·cw` for `col < cols`, `cols = ⌊(w − 2p)/cw⌋` (`src/panes_grid.rs:61-68`) → the last ink ends at `rect.x + w − p` | **no** — ≥ 5.5 px inside the right edge; the same arithmetic bounds rows at the bottom |
| cursor block / bar / underline | `src/pane_canvas.rs:302-320` | `ox + vp.x·cw`, ink `… + cw`; `vp.x < cols` is an **assumption**, see below | **no, on that assumption** — inside the text area |
| **search-row left marker** | `src/pane_canvas.rs:285-295` | `x = ox − cw = rect.x + p − cw`, ink `x … x + cw/8` | **yes**, when `cw > p + inset + rect.x` |

**M1 — the cursor row's "no" is an assumption, not a measured invariant, and it is written down as
one.** `vp` is `snapshot.cursor_viewport()`, used at `src/pane_canvas.rs:302-305` as
`cx = ox + vp.x as f32 * cw` with no clamp. That call hands libghostty's FFI values straight
through: `libghostty-vt-0.2.1/src/render.rs:495-505` reads `CURSOR_VIEWPORT_X` and constructs
`CursorViewport { x, .. }` unchanged, and the only contract in the tree is the binding's field
comment, `libghostty-vt-sys-0.2.1/src/bindings.rs:2797-2798` — "Cursor viewport x position in cells
(uint16_t). Only valid when CURSOR_VIEWPORT_HAS_VALUE is true." The C/Zig side that would have to
guarantee `x < cols` is **not vendored** in either crate, so `vp.x < cols` cannot be verified from
this tree; it is assumed, on the reading that a *viewport* position is a position inside the
viewport. If `x == cols` ever arrives (pending-wrap is the usual way), the block's ink right edge is
`rect.x + p + (vp.x + 1)·cw`, which passes the canvas edge by up to `cw − p` and reaches the stroke
at `cw > p + inset` — worst phase `font_size ≥ 17` at the defaults, the marker's defect class one
axis over. (At the defaults it would already pass the canvas edge, but into the `theme.bg` gap —
invisible, same colour — so the visible symptom needs the stroke, i.e. `font_size ≥ 17`.) Round 2
estimated `≥ 21`; same class, different truncation case. Either way it is not
this diff's defect: it is recorded here so a later card starts from an assumption instead of from
the false "no" revision 2 shipped.

With frames off (`inset = 0`, `metrics.padding = 0`, `SPACING = 0`) the canvas fills the cell and the
≤0.5 px overhang lands on the neighbour's own `theme.bg` area, which carries no ink before
`cell-local p = 6` — still zero visible pixel, and there is no stroke to cover.

### 1.2 The marker is the only path, and its threshold is measured

`cw` is not free: `cell_dims` measures `font.metrics('M', font_px).advance_width`
(`src/pane.rs:803-816`) from the primary face. For the bundled `assets/JetBrainsMono-Medium.ttf`,
read straight out of the TTF (upem 1000; advance 600 units for `M`, `█` U+2588 *and* `▏` U+258F;
script `~/.hermes/profiles/dev/cache/scratch/fontadv.py`):

```
upem=1000  'M' advance=600 → ratio 0.600
font_size 12 → cw 7.200      16 → cw 9.600      20 → cw 12.000
font_size 15 → cw 9.000      17 → cw 10.200     24 → cw 14.400
```

The marker's ink left edge is `p − cw` (plus `rect.x`) from the canvas edge; the stroke's inner edge
is `inset = 4.0` px out. So it crosses the stroke when `cw > p + inset + rect.x`, i.e. at the
defaults `cw > 10.0 + rect.x`: **≥ 16 px from the best layout phase (`rect.x ≈ −0.5`, `cw 9.6`),
≥ 18 px from every phase (`rect.x = +0.5`, `cw 10.8`)**. Clearance of the marker's left ink edge from
the stroke's inner edge at `rect.x = 0` is `p + inset − cw = 10.0 − cw`:

| `font_size` | `cw` | clearance from stroke | where the ink lands |
|---|---|---|---|
| 12 (default) | 7.2 | **+2.8 px** | drawn 1.2 px left of the canvas edge, in the gutter — on screen (iced clips nothing, §3), simply not touching the stroke |
| 15 | 9.0 | +1.0 px | gutter, 1 px short of the stroke |
| 16 | 9.6 | +0.4 px (worst phase `−0.1`) | touches the stroke only at `rect.x ≈ −0.5` |
| 17 | 10.2 | **−0.2 px** | 0.2 px of `search_match` orange on the 1 px stroke |
| 18 | 10.8 | −0.8 px | covers the unfocused stroke, reaches the cell edge |
| 20 | 12.0 | −2.0 px | past the 1 px stroke and past the cell edge, into the neighbour's gutter |
| 24 | 14.4 | −4.4 px | 3.4 px into the neighbouring cell |

The threshold moves with the configured padding: `cw > padding + 4.0 + rect.x` — `padding = 4` opens it
at `font_size ≥ 13` (best phase), `padding = 2` at `font_size ≥ 10`, and `padding = 0` at
`cw > 4.0 + rect.x`, i.e. `font_size ≥ 6` from the best layout phase (`≥ 8` from the worst) — not
"at any font". A
configured font family (`ui_fonts::init`, `src/ui_fonts.rs:19-45`) changes the ratio and moves the
threshold with it; the fix in §3 does not depend on the ratio.

The marker is **one row tall and `cw/8` wide** (0.9 px wide, one cell row tall, at the defaults). So: a real, visible
overhang defect — but a per-row sliver, not the full-height line at `x≈1424–1427` in the screenshot.

### 1.3 The shared edge — where the owner's report actually is

§1.1 measures one pane's canvas against **its own** stroke. The owner's answer (§9) puts the covered
stroke at the edge two stacked panes **share**, where one pane's paint meets the *neighbour's*
stroke — a case §1.1 never writes down. With `SPACING = 0.0` (`src/panes_grid.rs:98`) the cells
touch, so for a stacked split at boundary `S` (A above, B below, `S = a.y + a.height = b.y`):

* A's stroke band is `[S − frameA, S]`, B's is `[S, S + frameB]`: the two meet exactly on `S`. That
  **layout-level** invariant is already pinned — `framed_panes_carry_their_frame_on_shared_edges`
  (`src/panes_grid.rs:831-865`) runs the stacked case through `assert_framed_shared_edge` (`:738`),
  which asserts the cells touch (`gap ≈ 0`), the strokes touch (`stroke_gap ≈ 0`) and neither cell's
  terminal area reaches under a stroke. Nothing here duplicates it; what it does not pin is what is
  **painted**.
* A's canvas bottom edge sits `metrics.padding = inset + frame = 4.0 + frameA` above `S`
  (`src/panes_grid.rs:113-119,135-146,202-221`), i.e. at `S − 4.0 − frameA`. The fill's overhang is
  ≤ 0.5 px (§1.1 — `origin_offset ∈ (−0.5, 0.5]`), so it reaches at best **`S − 3.5 − frameA`**:
  **3.5 px clear of A's own stroke band, and `3.5 + frameA` px clear of B's** (which begins at `S`;
  its far edge is a further `frameB` on, i.e. `3.5 + frameA + frameB`). At the defaults — A
  unfocused, B focused — that is 3.5 px clear of A's stroke and 4.5 px clear of B's.
* So **§1.1's fill row is unchanged at the shared edge: zero visible pixel, every configuration.**
  The distance to a stroke only *grows* there, because the neighbour's stroke is on the far side of
  a boundary the canvas is already `4.0 + frameA` away from.
* **§1.2's marker threshold is unchanged too, and the neighbour's stroke is strictly harder to
  reach than the pane's own.** The marker's ink left edge is `p − cw + rect.x` from the canvas edge.
  It touches the pane's own stroke at `cw > p + inset + rect.x = p + 4.0 + rect.x` (§1.2); reaching a
  neighbour across a shared edge means clearing the pane's own stroke band **and** the boundary,
  i.e. `cw > p + 4.0 + frameA + rect.x` — the same inequality plus `frameA > 0`. Every font that
  touches a neighbour's stroke already touches the pane's own, so §1.2's table and its
  `font_size ≥ 16…18` verdict stand at a shared edge. (The marker only leaves a canvas on its
  **left**, so this is the side-by-side case; a vertically stacked pane's left edge is a window edge
  or another split, same arithmetic.)
* With frames off there are no strokes (`frame = 0`, `inset = 0`, `metrics.padding = 0`): the fills
  meet, both are `theme.bg`, and there is nothing to cover (§1.1).

**Consequence for stage 3, stated before it starts: nothing this plan changes is at a shared
edge.** `paint_rect` moves no pixel (§3), and the marker clamp moves an x that already has
`p + inset − cw ≥ 2.8 px` of clearance from the nearest stroke at the defaults (§1.2). The paint
excursion is pinned by a new test (§4, test 3) — deliberately *not* by extending
`framed_panes_carry_their_frame_on_shared_edges`, which reasons about cell and terminal-area rects
and would stay green through a paint change that walked a fill out over a stroke.

## 2. Candidates, ranked, with the evidence that decides them

| # | Cause | Evidence | Verdict |
|---|---|---|---|
| C1 | background fill overhang from `origin_offset` (`§1.1`) | ≤ 0.5 px into a 4.0 px `theme.bg` gap, same colour | **cannot produce any visible pixel** — hygiene only |
| C2 | the terminal keeps one more row/column than fits | `cols = ⌊(w − 2p)/cw⌋` → the last cell ends ≥ 5.5 px inside | **ruled out** by arithmetic (`bounds_to_cols_rows_calculations` already covers the fit) |
| C3 | the search rows' gutter marker (`§1.2`) | `x = ox − cw`; crosses the inset at `cw > p + inset + rect.x`, measured `font_size ≥ 16…18` at defaults, `≥ 10` at `padding = 2` | **the only primitive in `paint_pane` that reaches a stroke** — real, configuration-dependent, not the screenshot |
| C4 | the reported line is not a pane frame at all but chrome/overlay (tab bar, status bar, search overlay, sessions modal), or something outside this tree | nothing in `master` places a full-height line at the image's right edge (`§0`) | **only the owner can say** — §9, asked with this card |
| C5 | **the shared edge of a stacked split** (the owner's own answer, §9): a stroke that is missing/covered *where two panes touch* | §1.3: no `paint_pane` primitive gets within 3.5 px of a shared edge at any configuration, so the paint cannot be the cause; PR #16 (`46c1ce1`) was merged against this exact symptom — "fix(panes): draw the frame on the edges two panes share (owner: frames are missing where panes touch)" | **the owner's report, and outside this diff** — first lead of its own card: an incomplete/regressed PR #16 fix, or a layer above the canvas (container `Border` with `frame_w`, `pane_grid`'s cell rects) |

## 3. Decision — design for stage 3

Two changes; the first is the defect fix, the second is hygiene that makes "a pane paints only inside
its canvas" true by construction. **Neither touches the shared-edge symptom** (§1.3, §2 C5): this
diff is the fix for a real overhang that is not the owner's report, and stage 3 must not present it
as one.

1. **Bound the search marker (the real defect, `src/pane_canvas.rs`).** The marker belongs in the
   gutter left of the text origin, but the gutter is only `p` wide, so a cell wider than the gutter
   puts it outside the canvas. Clamp it:

   ```rust
   /// The x a search row's gutter marker is drawn at: one cell left of the text
   /// origin, but never outside the canvas.
   ///
   /// The gutter is only `padding` wide, so a cell wider than the gutter would
   /// otherwise put the marker's ink past the canvas edge and onto the pane's own
   /// frame stroke. Clamping keeps the marker visible and the stroke intact.
   fn marker_x(padding: f32, cell_w: f32) -> f32 {
       (padding - cell_w).max(0.0)
   }
   ```

   used at `src/pane_canvas.rs:289` in place of `ox - cw` (`ox = rect.x + padding`, `:166`). While
   `cell_w ≤ padding` — `font_size ≤ 10` at the defaults — the value is `padding − cell_w` exactly,
   i.e. today's position; above that the marker stops at the canvas edge instead of marching toward
   the stroke (and, from `font_size 18`, into the neighbour). In between it moves right by
   `cell_w − padding`: 1.2 px at the default `font_size 12`.

2. **Keep the painted rect inside the canvas (hygiene, `src/panes_grid.rs`).** Extract the inline
   math into a documented helper

   ```rust
   /// The rect a pane paints into: the canvas' bounds, snapped to whole pixels
   /// without growing past them.
   fn paint_rect(bounds: Rectangle) -> Rectangle
   ```

   returning `Rectangle { x: fx, y: fy, width: bounds.width - fx, height: bounds.height - fy }` where
   `fx = bounds.x.round() - bounds.x`, `fy = bounds.y.round() - bounds.y`. It keeps the "rounded
   origin" intent the module was built around and stops the rect growing past the edge. **It moves no
   pixel** (§1.1) and the plan says so rather than selling it as the fix; it is what makes the
   invariant checkable in a unit test.

**Deliberately not done: `frame.with_clip(...)` around `paint_pane`.** Revision 1 proposed it and §7
claimed it changed no content; both were wrong. Measured: at the defaults the marker's ink is at
canvas-local `−1.2 … −0.3`, i.e. **entirely outside the canvas**, and it is on screen only because
iced hands the canvas no clip (`iced_widget-0.14.2/src/canvas.rs:290-312`, `_viewport` unused;
`container::clip(true)` only narrows the viewport, `container.rs:351-372`). A clip over the canvas
bounds would therefore **delete the search marker on every pane at default metrics** — a regression
traded for nothing, because the only other thing that leaves the canvas is the fill overhang, which
is invisible and already removed by change 2. `Frame::with_clip` exists
(`iced_graphics-0.14.0/src/geometry/frame.rs:145-155`) and its region is frame-local, so the
mechanism is available and correctly understood — it is simply the wrong instrument here.

## 4. Tests (assertable without a display)

* New `panes_grid::tests::paint_rect_stays_inside_the_canvas` — table of bounds: integer
  (`x: 592.0, y: 24.0, 597.0x640.0` → rect == bounds exactly), both-fractional
  (`x: 592.5, y: 24.25, 597.75x640.5`), and the worst cases `x.999`/`y.999`; assert
  `rect.x >= b.x`, `rect.y >= b.y`, `rect.x + rect.width <= b.x + b.width`,
  `rect.y + rect.height <= b.y + b.height`, `rect.x.fract() == 0.0`, `rect.y.fract() == 0.0`.
  **RED against today's code**: with `x: 592.5, width: 597.75` the shipped rect ends at `1190.75`
  while the canvas ends at `1190.25`. Run it against the current `draw()` body first (temporary
  `#[cfg(test)]` copy of the inline math, or run it before the helper exists) and paste the failure.
* New `pane_canvas::tests::search_marker_stays_inside_the_canvas` — table over `(padding, cell_w)`:
  `(6.0, 7.2)` → today `−1.2`, expected `0.0`; `(6.0, 9.6)` → `−3.6` → `0.0`; `(6.0, 10.8)` →
  `−4.8` → `0.0`; `(6.0, 20.0)` → `−14.0` → `0.0`; `(12.0, 7.2)` → `4.8` unchanged; and a sweep
  `cell_w 1.0 … 32.0` at `padding 6.0` asserting `x >= 0.0` and `x + cell_w/8.0 <= 6.0 + cell_w`
  (the marker never leaves the canvas on any font). **RED evidence**: the same table evaluated
  against today's `padding - cw` expression, pasted on the card — four negative rows.
* New `panes_grid::tests::painted_fill_cannot_reach_a_shared_edge` — the **painted** half of §1.3,
  for the owner's own configuration: a **stacked** split (`SplitDir::Vertical`, the setup the layout
  test already uses at `:845-850`), `frames = true`, both focus combinations. From `regions()`
  (`:697-703`, the engine's own layout) with `a` above `b`: `S = b.y` (assert
  `b.y − (a.y + a.height) ≈ 0`, i.e. the cells touch), `canvas_bottom = a.y + a.height − m_a.padding`,
  `fill_reach = canvas_bottom + 0.5` (§1.1's worst-case overhang). Assert
  `fill_reach <= a.y + a.height − m_a.frame − 3.5 + 0.01` (clear of A's own stroke band) **and**
  `fill_reach <= S − (3.5 + m_a.frame) + 0.01` (clear of B's); mirror both on `x` for the
  side-by-side split. **This one is GREEN on today's tree** — it pins a property the tree already
  has, so unlike the other two it is not a RED test: write it first, watch it pass, and say so on
  the card instead of dressing it up as a failure. It is a guard, not a discovery, and a real one:
  `S` comes from `pane_grid`'s own layout (`regions()`), not from this crate's formula, so the test
  fails the day `SPACING` stops being 0, a cell is handed out short/overlapping, or `cell_metrics`
  stops including the frame and the 4.0 px inset in `padding` — exactly the changes that would let a
  fill reach a stroke.
* Everything after PR #16 must stay green: `framed_panes_carry_their_frame_on_shared_edges`,
  `frameless_panes_touch_with_no_gutter`, `click_to_pane_index_mapping`,
  `stack_label_string_formatting`, `bounds_to_cols_rows_calculations`.

## 5. Verification (stage 3 runs these and pastes the real output)

Through the build gate, per-card target dir, never a bare `cargo`:

```sh
CARGO_TARGET_DIR=/var/build/ghostwave/t_b6e8cb0c \
  bash ~/.hermes/scripts/build_gate.sh \
  nix-shell --run 'cargo test --locked panes_grid::'
# expect: 7 passed / 0 failed  (5 existing + paint_rect_stays_inside_the_canvas + painted_fill_cannot_reach_a_shared_edge)

CARGO_TARGET_DIR=/var/build/ghostwave/t_b6e8cb0c \
  bash ~/.hermes/scripts/build_gate.sh \
  nix-shell --run 'cargo test --locked pane_canvas::'
# expect: 1 passed / 0 failed  (the new marker test; pane_canvas has no other unit tests)

CARGO_TARGET_DIR=/var/build/ghostwave/t_b6e8cb0c \
  bash ~/.hermes/scripts/build_gate.sh nix-shell --run 'cargo test --locked'
# expect: 0 failed / 0 ignored, and passed == whatever this same command reports on the base + 3
#   measured at the base a9c2f97, by enumeration: 259 test functions
#   (grep -rho '#\[test\]' src/ = 252, tests/ = 7; #[ignore] = 0, cfg(feature = 0, no doctests)
#   → 262 after the three new tests. Do NOT reuse 218: that is PR #16's tree (46c1ce1), two
#   merges stale (c8b7404 +24, a9c2f97 +17). Run the base count yourself and paste both numbers.

CARGO_TARGET_DIR=/var/build/ghostwave/t_b6e8cb0c \
  bash ~/.hermes/scripts/build_gate.sh nix-shell --run 'cargo clippy --locked --all-targets'
# expect: rc 0, no new warnings (any pre-existing warning in a touched file is recorded, not fixed)
```

Gate exit 3 = another build holds the lock → comment and block the card `transient`; exit 4 = not
enough RAM → retry. Never compile around the gate.

**Not verifiable here, by construction:** orac is headless (`nixos` aarch64, no display, no GPU/EGL
surface), so the *visual* result cannot be produced on this box. Stage 3 must state on the card, and
must not claim a pixel moved:

```
NEEDS-OWNER-VERIFY: at font_size 12 / padding 6 (defaults) the only intended visible change is the
search marker moving 1.2 px right, canvas-local -1.2 -> 0 (unfocused cell-local 3.8 -> 5.0,
focused 4.8 -> 6.0 - state the canvas-local number, it is the one that does not move with focus);
nothing else should look different. At font_size >= 17 a search row's orange gutter marker used to
sit on the pane's frame stroke and must now stop at the pane's edge. This diff does NOT address the
owner's report: the covered stroke is at the shared edge of a stacked split (PLAN.md 1.3 and 9),
where nothing this diff paints changes - that symptom is its own card, first lead PR #16 (46c1ce1).
```

## 6. Risks / traps

* **The owner's symptom is not in this diff at all — now confirmed, not suspected.** The owner's
  answer (§9) puts it at the shared edge of a stacked split, and §1.3 shows no `paint_pane`
  primitive reaches such an edge at any configuration. The symptom becomes its own card (§9); this
  plan does not chase it, and stage 3 must not describe its diff as closing the report.
* **The marker's clamp is a small visible move** at `cell_w > padding` (≤ 1.2 px at the defaults) —
  unavoidable, since the alternative that keeps it still is letting it paint over the stroke.
  Do not "improve" it by clipping: that deletes the marker at the defaults (§3).
* **`cw` depends on the font.** The clamp is ratio-independent, but the *threshold* at which the
  defect shows is not: 0.600 for the bundled face, different for a configured family. Do not hardcode
  0.6 anywhere in the fix or tests beyond documenting the measured number.
* **Two paddings disagree** (`config.padding` 6.0 in the painter vs `metrics.padding` 5.0/6.0 in the
  layout). It does not cross a stroke at the defaults and is out of scope (§7); do not "fix" it here
  by feeding `metrics.padding` into the painter — that would move every glyph in every pane.
* **Do not "fix" this by widening `PANE_INSET`.** The gap already exists (4 px + stroke) and PR #16's
  shared-edge invariant (`framed_panes_carry_their_frame_on_shared_edges`) would have to move with it.
* **`paint_rect` changes no pixel.** If stage 2 wants a one-change diff, dropping it leaves the
  marker fix intact; keeping it costs six lines and makes the invariant testable.

## 7. NOT doing (explicit)

* No `with_clip` around `paint_pane` or around the fill — measured to crop the search marker at the
  defaults and to fix nothing else (§3).
* No change to `SPACING`, `PANE_GAP`, `PANE_INSET`, `TITLE_H`, the stroke widths or any theme colour.
* No redesign of the grid, the title band, the frames-off path, floats, or the overlay stack.
* No patch or vendoring of iced; `Cargo.lock` untouched.
* No change to `src/pane_canvas.rs`'s painting content beyond the marker's x (§3, change 1) — cell
  colours, glyphs, cursor and the text origin stay as they are. Revision 1 claimed "containment
  only"; that was false both ways (the clip changed content, the clamp is a content change) and is
  withdrawn.
* No fix for the `config.padding` / `metrics.padding` disagreement; no scrollbar, chrome or overlay
  work; the screenshot's element is §9's.
* **No work on the shared-edge symptom** (§1.3, §2 C5) — not in this branch, not in this diff. It is
  carved out to its own card in §9, with PR #16 `46c1ce1` as its first lead.
* No merge, no push to `master`; the PR is stage 3's, and `death916/ghostwave` is public so the merge
  is the owner's.

## 8. Ordered work items for stage 3

1. In `/home/death916/code/ghostwave/.worktrees/t_b6e8cb0c` (branch `wt/t_b6e8cb0c`, already merged
   up to `master` @ `a9c2f97`), confirm `git status` is clean and `git log -1` is this plan commit.
2. **Measure the base count first**, before touching `src/`: run the full suite through the gate on
   the base commit and record `N passed / 0 failed / 0 ignored`; expect 259 (the enumeration in §5).
   That number, +3, is §5's acceptance — never a quoted constant from an older card.
3. Paste the RED evidence for the two defect tests before adding either helper: the current inline
   rect math for `paint_rect_stays_inside_the_canvas`, and `padding − cell_w` for
   `search_marker_stays_inside_the_canvas` (§4). Run `panes_grid::` through the gate, record the
   failures, then delete the temporary copies. Test 3 (`painted_fill_cannot_reach_a_shared_edge`) is
   the exception: add it first and record that it **passes on the base tree** (§4).
4. Add `fn marker_x(padding: f32, cell_w: f32) -> f32` in `src/pane_canvas.rs` with the doc comment
   and use it at `:289`; add its test.
5. Add `fn paint_rect(bounds: Rectangle) -> Rectangle` in `src/panes_grid.rs` with the doc comment and
   use it in `draw()`; add its test.
6. Run §5's four commands; paste `N passed / M failed`, clippy rc, and `rustfmt --check` on the two
   touched files (this module has pre-existing import-order hunks — say so, do not "fix" them).
7. `PROGRESS.md`: one dated entry in the repo's running-log style, recording the revision-3
   arithmetic (4 px inset, 0 visible px for the fill, 3.5 px clearance at a shared edge, the marker
   threshold, the rejected clip) and the fact that the owner's shared-edge report is **not** this
   diff's — with PR #16 named as its first lead.
8. One commit for the behaviour (`fix(panes): keep a pane's canvas inside its frame`), push the
   branch through `~/.hermes/scripts/fleet_push.sh dev "$PWD" origin wt/t_b6e8cb0c`, open the PR
   against `master` and read it back (state, head sha, base, mergeable).
9. Mark the card `NEEDS-OWNER-VERIFY` with §5's wording (headless box), repeat in the summary that
   the owner's shared-edge report is carved out (§9) and not closed by this PR, and hand stage 4 to
   `review`.

## 9. OWNER QUESTION — answered mid-review; the answer reframes the job

Revision 2 asked which border in `https://ibb.co/VWvPmKyj` is being covered, because §0 finds no
theme frame colour in the image to measure. The owner answered on the dashboard while round 2 was in
review — **verbatim**:

> "it was a 2 pane split one above the other the black canvas ( it hink) overlaps the border.
>  i cans ee the border highlight color all around the pane escept where they touch"

Read literally: a **two-pane split, one pane above the other**; the frame highlight is intact on every
side **except the shared edge**. That is exactly the configuration §1.3 computes and §0/§1.1 never
addressed.

**What the answer buys — and what it does not.** Revision 2's mapping, "'a pane frame' → stage 3's
marker clamp plus the snap is the whole fix", is **withdrawn: it is refuted by this answer and by
this plan's own arithmetic.** At a shared edge a pane's fill stops ≥ 3.5 px short of its own stroke
and ≥ 3.5 + frameA px short of the neighbour's (and 3.5 + frameA + frameB short of the neighbour's
far edge — §1.3); the marker is a one-row, `cw/8`-wide
sliver that at `font_size ≤ 15` never leaves the gutter (§1.2). **Nothing stage 3 changes is painted
at a shared edge, so stage 3 does not close the owner's report under any configuration this plan
computes.** Any wording that says otherwise is wrong and must not reach stage 3 or stage 4.

**The sharper lead:** this is the *same symptom* PR #16 was merged for. `46c1ce1` — "fix(panes): draw
the frame on the edges two panes share (owner: frames are missing where panes touch)" — and
`framed_panes_carry_their_frame_on_shared_edges` (`src/panes_grid.rs:831`) pins the layout that fix
produced. The owner reporting the shared edge again therefore points at an **incomplete or regressed
PR #16 fix, or at a layer above the canvas** — the container `Border` with `frame_w`
(`src/panes_grid.rs:242-250`), the cell rects `pane_grid` hands out, or the stroke's colour/alpha —
not at a new mystery, and certainly not at `paint_pane`.

**Carve-out — the shared-edge symptom is its own card, not this branch's.** Spec recorded here so
the card needs no re-derivation:

* **title:** `a pane frame is still covered on the edge two stacked panes share`
* **first lead:** PR #16 `46c1ce1`, `framed_panes_carry_their_frame_on_shared_edges` and
  `assert_framed_shared_edge` (`src/panes_grid.rs:738`) — note what the test asserts (layout rects
  only: cells touch, strokes touch, no terminal area under a stroke) and therefore what it cannot
  catch (anything painted), then check whether the container `Border` is drawn on the shared edge at
  all and with which colour and alpha.
* **still owed by the owner before it starts:** `font_size`, `padding` and `show_frames` from
  `~/.config/ghostwave/config.toml` (defaults 12.0 / 6.0 / on — `src/config.rs:157,161`) and an
  unscaled capture of the stacked split. The supplied image is resampled to 1492x922 and carries no
  theme frame colour at all (§0), so it cannot be measured to the pixel.
* **where it lives:** its own branch and card, raised by the orchestrator against the owner's answer.
  Not `wt/t_b6e8cb0c`, not stage 3, not this PR.

The honest statement stays, and is repeated in §5's `NEEDS-OWNER-VERIFY` and in stage 3's summary:
**stage 3 must not be sold as closing the owner's report.**

## 10. What stage 2 has to judge **revision 3** on

1. **B1:** is §5's full-suite expectation now true at the base commit — measured-then-incremented
   (+3, 262 at `a9c2f97`), with the measurement shown rather than quoted — and are the per-module
   rows (`panes_grid::` 5 → 7, `pane_canvas::` 0 → 1) still right? Is the move from +2 to +3
   justified by §4's third test rather than smuggled in?
2. **B2:** is §1.3's arithmetic right for the stacked case — canvas edge at `S − 4.0 − frameA`, fill
   reach `S − 3.5 − frameA`, clearances `3.5` / `3.5 + frameA` / `3.5 + frameA + frameB` — and is it
   right that the marker's own-stroke threshold is met strictly before the neighbour's? Is §4's test
   3 the right pin, and is the plan honest that it is **green before** the diff?
3. **B3:** does §9 carry the owner's sentence verbatim, withdraw the "the clamp is the whole fix"
   mapping, name PR #16 `46c1ce1` as the first lead, and carve the symptom into its own card with the
   owed inputs? Is there anywhere left in this plan that sells stage 3 as closing the report?
4. **M1–M4:** is the cursor row now an explicit assumption with its FFI citation and its own
   threshold (not a fake "no")? Does `padding = 0` open at `font_size ≥ 6`? Does the `font_size 12`
   row stop calling a visible gutter marker invisible? Is the `NEEDS-OWNER-VERIFY` move stated
   canvas-local (`−1.2 → 0`)?
5. **Standing:** §1.1's four rows, §1.2's table, §3's two changes, §4's RED/GREEN expectations, the
   scope in §7, and the no-clip finding that decides against `with_clip`.

## durable ssh — open in a pane of the current session, plus a placement config

`surface: files=7 lines=~240 new_deps=no` (config.rs, keymap.rs, app.rs, palette.rs, input.rs,
README.md, plus this PLAN.md section; PLAN.md is plan-only and not part of the code diff)

Job `t_2b6d9c03`, relay stage 1. Base: the dispatcher cut the branch at local `master` `a91a1a8`, which was 30 commits behind
`origin/master`; the pre-push gate refuses a branch behind master, so the branch was merged
forward before this section was pushed and **every line cite below is re-verified at
`5fba514`** (`origin/master` at the time of writing). The design below is fixed by the manager's job card; this section does not redesign it, it fills in
the exact edits, the exact assertions and the split.

*Round-1 plan review (`t_a4504ec6`, changes-required) applied here: §2's targeted command now uses
`cargo test --lib -- config:: durable` (D1); §1(e) names the four `input.rs` test sites and §2/§5/§7
count **seven** palette title assertions plus the `input.rs:2472` assertion edit (D2); §6 states how a
saved-but-dead binding is treated (D3). Nothing else in the design moved.*

### 1. What changes

**(a) `src/config.rs` — the type, the parser, the field.**

Next to `RemoteConfig` (today `src/config.rs:46-55`):

```rust
/// Where a durable `ds <host>` connection opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DurablePlacement {
    /// Today's behaviour: switch to (or create) the host's own `ssh-<host>` session.
    #[default]
    OwnSession,
    /// Stay in the session the workspace is in and add the attach tab there.
    Pane,
}

impl DurablePlacement {
    /// Parses the config spelling; anything unrecognised is `OwnSession`, so a
    /// typo in config.toml cannot stop the app from starting.
    pub fn from_config(raw: &str) -> Self { if raw == "pane" { Self::Pane } else { Self::OwnSession } }
    /// The config.toml / README spelling.
    pub fn config_name(self) -> &'static str { match self { Self::Pane => "pane", Self::OwnSession => "own-session" } }
    /// The palette spelling, e.g. `Durable SSH (ghostd, new pane): orac`.
    pub fn palette_label(self) -> &'static str { match self { Self::Pane => "new pane", Self::OwnSession => "own session" } }
}
```

`RemoteConfig` gains one field, last, so an existing `[remote]` block is untouched:

```rust
    /// Where `ds <host>` opens: "own-session" (default) or "pane".
    pub durable_ssh_placement: DurablePlacement,
```

and `durable_ssh_placement: DurablePlacement::OwnSession` in `impl Default for RemoteConfig`
(`src/config.rs:80-88`).

The tolerance lives in a hand-written `Deserialize` on the enum, the way `PaneTitleFormat`
(`src/config.rs:139-152`) and `DynamicTitleMode` (`src/config.rs:109-126`) already do it in this
file — no `deserialize_with`, no new helper:

```rust
impl<'de> Deserialize<'de> for DurablePlacement {
    /// Any string that is not exactly `"pane"` is `OwnSession`: the plan's contract
    /// is that a typo in config.toml costs the user their placement, never the start.
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        Ok(DurablePlacement::from_config(&String::deserialize(deserializer)?))
    }
}
```

`#[serde(default)]` on the struct plus a field with no attribute is what makes a config.toml with no
such key behave exactly as today: serde fills every missing field from `RemoteConfig::default()`
(`src/config.rs:46`). `Config::load()` (`src/config.rs:177-190`) is the reason the fallback must be in
the enum and not a parse error: a failing `toml::from_str` drops the *whole* config to
`Config::default()`, silently losing the user's theme and font.

**(b) `src/keymap.rs` — the action carries the resolved placement.**

`src/keymap.rs:131` `ConnectDurableSsh(String)` becomes
`ConnectDurableSsh(String, DurablePlacement)`, with `use crate::config::DurablePlacement;` beside the
existing `use crate::layout::Dir;` (`src/keymap.rs:6`). Both are lib modules and `config` does not
depend on `keymap`, so there is no cycle.

The placement is resolved *in the palette*, not in the action, on purpose: the palette already needs
the value to build the item text, so resolving once means the text and the behaviour cannot drift.
`Action::ConnectDurableSsh(host, placement)` always says what will happen.

**(c) `src/app.rs` — `connect_durable_ssh(host, placement)`, one shared attach tail.**

`pub fn connect_durable_ssh(&mut self, host: &str, placement: DurablePlacement)`
(today `src/app.rs:1156-1190`). The host-validity guard and the whole "already bound here? focus /
reconnect / else create the pane" tail move verbatim into a private helper, so `OwnSession` cannot
drift from today:

```rust
pub fn connect_durable_ssh(&mut self, host: &str, placement: DurablePlacement) {
    if !remote::host_is_valid(host) {
        self.toast(format!("not an ssh destination: {host}"));
        return;
    }
    match placement {
        DurablePlacement::OwnSession => {
            let target = remote::ssh_session(host);
            let fresh = if self.current_session != target {
                self.open_remote_session(&target)
            } else {
                false
            };
            self.attach_durable_pane(host, fresh);
        }
        DurablePlacement::Pane => self.attach_durable_pane(host, false),
    }
}
```

`attach_durable_pane(&mut self, host: &str, fresh_session: bool)` is today's body from the
`remote_pane_of_host` focus check down to the `push_remote_tab`/toast — unchanged, including
`RemoteSpec::for_host(host)`, `ensure_remote_binary`, and the `fresh_session` hand-off. In the `Pane`
arm `fresh_session=false`, so the attach tab is **pushed beside** the current tabs and stays in
`self.current_session`: no `open_remote_session`, therefore no `ui_session::switch`, no save/load, no
window change. The unit of "pane" here is one tab holding the attach pane, which is how every remote
pane is opened in this front-end (`push_remote_tab`); this is deliberate, not a limitation to fix
here.

`remote_pane_of_host` (`src/app.rs:1385-1397`) stays session-local in this sitting — the cross-session
rule is sitting 2 (§6).

**(d) `src/palette.rs` — the placement is a palette field, three prefixes, honest titles.**

- `PaletteState` (`src/palette.rs:81-93`) gains `pub default_placement: DurablePlacement`.
- `with_durables(items, durables)` → `with_durables(items, durables, placement)`; `new(items)` keeps
  its signature and passes `DurablePlacement::OwnSession`; `Default` follows `new`. Five construction
  sites update: `PaletteState::new`'s own call (`src/palette.rs:103`), `input.rs:515`, and the three
  palette tests at `src/palette.rs:966/979/998`.
- `durable_item(host, session)` (`src/palette.rs:70-77`) → `durable_item(host, session, placement)` and
  titles `Durable session: {host} — {session} ({placement.palette_label()})`.
- `filtered_items` (`src/palette.rs:125` onwards): `ds <host>` uses `self.default_placement`; new
  `dsp <host>` forces `Pane`; new `dss <host>` forces `OwnSession`. Both new prefixes are matched
  before the generic fallback and cannot collide with `"ds "` (the strings differ at index 2). Titles:
  `Durable SSH (ghostd, {label}): {host}` — so `ds orac` reads `Durable SSH (ghostd, new pane): orac`
  under a `pane` config and `… (own session): orac` by default.
- `durable <text>` and bare `durable`: inventory items carry the default placement, and the
  "new durable" item (`src/palette.rs:156-171`) reads
  `New durable SSH (ghostd, {label}): {text}`.
- The no-match hint (`src/palette.rs:561`) becomes
  `open <path> | ssh <host> | ds <host> | dsp <host> | dss <host> | durable | theme <name> | about`
  (the trailing `about` is new on this base — keep it).
- The `ds`/`dsp`/`dss` bare-query behaviour is unchanged: a prefix with no host still offers nothing.

**(e) `src/input.rs` — dispatch and palette construction.**

`src/input.rs:541` → `Action::ConnectDurableSsh(host, placement) => state.connect_durable_ssh(&host, placement)`.
`src/input.rs:515` (palette open) passes `state.config.remote.durable_ssh_placement` as the third
`with_durables` argument.

The four test sites in the same file must also move to the two-argument variant: `src/input.rs:2384`,
`:2450` and `:2464` construct `Action::ConnectDurableSsh(…)` directly, and `:2472` is an existing
assertion (`item.action == Action::ConnectDurableSsh(TEST_HOST.to_string())`) that gains
`OwnSession`. That is R5's "input.rs 5 (1 dispatch, 4 tests)" and §5 step 6's work; the only other
consumer is `durable_targets` (`src/input.rs:340-351`), which needs **nothing** — a durable pane
opened in the current session is already in `live_remote_specs(&state.tabs)`, and the saved sessions
are already swept by `all_remote_specs()`.

**(f) `README.md` — the config key, and a dangling reference the base already left behind.**

The Configuration block (`README.md:69-95`) has no `[remote]` section today, so add one after `[ai]`,
listing the three keys that already exist plus the new one, each with the accepted values and the
default marked:

```toml
[remote]                     # durable SSH (ghostd) panes
auto_reconnect = true        # retry a dropped attach
reconnect_attempts = 5
reconnect_delay_secs = 3
durable_ssh_placement = "own-session"  # "own-session" (default) or "pane"
```

The `## Not in this build` section itself was **removed on `5fba514`** (PR #23), so the job card's
"fix the stale bullet" item is already done — do not re-add that section, and do not claim credit
for removing it. What the base did leave behind is a dangling reference: `README.md:128` still
reads ``- `ghostd/` — the remote session daemon (standalone crate; see "Not in this build")``.
Reword that one line to name the daemon for what it is — the remote side of the durable panes,
built by `scripts/build-ghostd.sh` — and drop the dead pointer. Nothing else in the README moves.

### 2. How it is verified

All commands from the card's worktree root, with a per-card target dir so no two cards share one:

```sh
export CARGO_TARGET_DIR=/var/build/ghostwave-t_51e62697
nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo test"
```

- **rc 0**, and the log ends with `test result: ok.` for every target: `lib`, the bin's `#[cfg(test)]`
  modules, and the two integration targets `tests/term_core.rs` and `tests/flood_throughput.rs`
  (`cargo test` runs all of them; rc 0 means all of them green). No pre-existing test may go red —
  the only edits to existing assertions are the seven palette title assertions in §1(d)
  (`src/palette.rs:949, 970, 973, 983, 984, 991, 1005`) plus the one `Action` assertion at
  `src/input.rs:2472`, plus the three `Action` constructor calls at `src/input.rs:2384/2450/2464`.
- **rc 3** = another heavy build holds the lock: do not compile anyway; block the card `--kind transient`
  with that reason. **rc 4** = low RAM: retry later.
- A cold `CARGO_TARGET_DIR` means libghostty-vt rebuilds via zig; it is minutes, not seconds. Reusing
  the existing `/var/build/ghostwave-t_f275a01b` is forbidden (stale rlibs across worktrees).

Targeted first pass, to iterate without the full suite:

```sh
nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo test --lib -- config:: durable"
```

The `--` is required: `cargo test` takes exactly one positional TESTNAME filter, and a second bare
argument is a clap error (`error: unexpected argument 'durable' found`, rc 1). Everything after `--`
is a libtest filter, so the two patterns are OR-ed.

Expect the new config tests and the existing durable ones green, then the full run above.

New/updated tests (all assertable without a display):

| file | test | pins |
|---|---|---|
| `src/config.rs` | `durable_ssh_placement_defaults_to_own_session` | `parse_toml("")`, `RemoteConfig::default()`, and an existing `[remote]` block **without** the key (`auto_reconnect = false`) all yield `OwnSession` |
| `src/config.rs` | `durable_ssh_placement_parses_pane` | `[remote] durable_ssh_placement = "pane"` → `Pane` |
| `src/config.rs` | `an_unknown_durable_ssh_placement_falls_back` | `"sideways"` parses **Ok** and yields `OwnSession` (never a failed start) |
| `src/palette.rs` | `dsp_forces_a_new_pane_and_dss_forces_its_own_session` | both prefixes, title text and the placement in the action |
| `src/palette.rs` | `the_configured_default_is_what_ds_does_and_says` | `PaletteState` built with `Pane` → `ds orac` title says `new pane` **and** the action carries `Pane` |
| `src/palette.rs` | the seven existing durable title assertions (`:949, :970, :973, :983, :984, :991, :1005`) | updated to the `(… )` suffix; `:984` also gains the placement label in `New durable SSH (ghostd, own session): ora` |
| `src/input.rs` | `the_durable_ssh_action_opens_its_own_session_and_binds_the_pane` | **unchanged assertions**, action now `(host, OwnSession)` — the byte-for-byte proof; the three constructor calls (`:2384/2450/2464`) become two-arg and `:2472`'s assertion carries `OwnSession` |
| `src/input.rs` | `the_pane_placement_stays_in_the_current_session` | `current_session` before == after; current tab named `ds <host>`; `remote_spec_of` bound to `ghostwave-<host>`; toast `durable ssh: <host>`; pane program is the ssh stand-in |

The pane test must **not** read `Config::load()`: the input tests' `state()` (`src/input.rs:786-790`)
does, so it would inherit the owner's real `~/.config/ghostwave/config.toml` and go flaky on his
machine. It passes the placement in the `Action` and asserts the config default through `parse_toml`
instead.

Manual window check (named here; stage 3 does it only if it has a Wayland display, otherwise records
`NEEDS-VULCAN: manual window check` — never a fabricated pass):

1. `cargo run`, `Ctrl+Shift+P`, type `dsp orac` → the attach pane appears **beside** the tabs of the
   session you were in; the status bar / session manager still shows that same session name; nothing
   was saved or switched.
2. `Ctrl+Shift+P`, type `ds orac` with no `durable_ssh_placement` key → today's behaviour: the
   workspace switches to `ssh-orac` and the pane is its only tab.
3. Add `[remote] durable_ssh_placement = "pane"` to the config, relaunch → `ds orac` opens in place,
   the palette item reads `Durable SSH (ghostd, new pane): orac`, and `dss orac` still switches.
4. Session manager: a session holding the new pane plus a local shell still shows its local tabs and
   is not removed by `k`.

### 3. Scope edges

**In:** placement as a parameter with a config default, `dsp`/`dss` overrides, item text that states
the placement, the README `[remote]` block and the dangling `ghostd/` layout reference.

**Out:** the cross-session one-attach refusal and the mixed-session purity test (sitting 2, §6); the
ghostd daemon; the reconnect loop; plain `ssh <host>` (still always its own `ssh-<host>` session);
the kill verbs; multiplexing one daemon across two clients; reconnecting a parked session's pane on
switch; writing anything into the owner's config.toml; `ghostd/`.

### 4. Risks / unknowns, and the check that resolves each

- **R1 — the input tests' `state()` calls `Config::load()`** and would read the owner's real
  config.toml. *Check:* the pane test passes the placement explicitly and the config assertions go
  through `parse_toml`; `grep -n "Config::load" src/input.rs` after the change must still show only
  the one pre-existing call.
- **R2 — the `ds` item text and behaviour can disagree** if the palette resolves the default while
  the app re-reads its own config. *Check:* the action carries the resolved `DurablePlacement`, and
  `the_configured_default_is_what_ds_does_and_says` asserts text **and** action together.
- **R3 — `sessions_overlay` classification of a mixed session.** `session::remote_kind`
  (`src/session.rs:165-186`) already returns `Durable` when *any* pane is remote, so a mixed session
  shows the `ds` badge — correct and unchanged. What must stay true is the other half:
  `is_pure_remote` (`src/session.rs:222-228`) returns false for a mixed pane list, which is what stops
  `k` deleting local work. Sitting 2's test pins it; until then this sitting changes nothing there
  (`k`'s path is untouched).
- **R4 — duplicate attach.** With sitting 1 alone, `dsp <host>` into session B while the daemon is
  attached in session A opens a second attach that ghostd refuses (one client per daemon by design):
  the pane reports the failure and the reconnect loop retries. That is the bug sitting 2 closes; it
  is the reason sitting 2 is not optional, only later.
- **R5 — churn in the `Action` variant.** 16 sites carry it: `src/palette.rs` 11 (3 production:
  `durable_item`, the `ds` item, the `durable <host>` item; 8 test assertions) and `src/input.rs` 5
  (1 dispatch, 4 tests). The compiler finds every one, so no wildcard can hide a missed site.
  *Check:* the build is the check.
- **R6 — `durable_targets` (`src/input.rs:340`) needs no change** (see §1(e)). *Check:* the palette's
  `dsp` test uses an explicitly-constructed state; if a live pane in the current session were missing
  from the inventory, `ssh <host>` beside a durable twin would already be broken today — it is not.

### 5. What stage 3 (CODE) must do, in order

1. Read this plan and the PLAN REVIEW card's verdict; apply any `changes-required` first and say so.
2. `src/config.rs`: the enum + helpers + field + deserializer + 3 tests.
3. `src/keymap.rs`: the two-field variant.
4. `src/app.rs`: split `connect_durable_ssh` into the router + `attach_durable_pane`.
5. `src/palette.rs`: field, constructor, `ds`/`dsp`/`dss`/`durable` branches, `durable_item`, hint,
   and the seven title updates (`:949/970/973/983/984/991/1005`) + two new tests.
6. `src/input.rs`: dispatch, `with_durables` argument, the three `Action` constructor sites
   (`:2384/2450/2464`) and the `:2472` assertion moved to the two-arg action, add the
   pane-placement test.
7. `README.md`: the `[remote]` block and the stale bullet.
8. Run §2's gate; paste the real tail. Then hand stage 4 to `review` — do **not** merge, do **not**
   push `master`.
9. Create the sitting-2 card (§6) before completing, and list its id in `created_cards` — its body
   must carry the §6 dead-pane sentence (toast `bound in session <name>`, refusal decided on
   saved-session evidence, test pins the wording) verbatim, since sitting 2 is where it is implemented.

### 6. The bite-size split, and what this relay's CODE owns

Two sittings. **This relay's CODE stage (`t_51e62697`) owns sitting 1 only:**

> **Sitting 1 (this card's CODE): placement is a parameter — config default + palette overrides.**
> One behaviour: a durable attach can be told where to open, and `ds` obeys the configured default.
> Files: config.rs, keymap.rs, app.rs, palette.rs, input.rs, README.md. One test run proves it:
> `dsp <host>` stays in the current session, `ds <host>` is byte-for-byte today's behaviour.

> **Sitting 2 (its own card, created by stage 3, assignee `dev`, parent `t_2b6d9c03`): one attach per
> binding across sessions, plus the mixed-session purity test.** Adds
> `ghostwave::session::session_of_host(host) -> Option<String>` in `src/session.rs` (built on the
> existing `list_sessions()` + `remote_specs()` — never a hand-rolled scan of the data directory),
> makes the `Pane` arm refuse with `bound in session <name>` when the binding
> lives in another session (current-session focus keeps priority), and adds
> `a_mixed_session_is_not_pure_remote` to `src/session.rs` proving a durable + local session is not
> deletable by `k`. Files: session.rs, app.rs. One test run.

**Dead-pane case (D3):** `session_of_host` rests on `session::remote_specs` (`src/session.rs:193-206`),
which reads the *saved* session file via `load(name)`, so the refusal is decided on saved-session
evidence — a parked or closed session still counts as bound, because there is no cross-window live
pane registry (`live_remote_specs(&state.tabs)` sees only the current window; cf. the disk-vs-live
split in `kill_session_remotes`, `src/app.rs:1268-1278`) — which is why the toast says
`bound in session <name>` rather than "already attached", and sitting 2's test pins both the refusal
and that wording against a session that is saved but not open.

Why the split is honest: sitting 1 is a self-contained, owner-visible behaviour (`dsp` works, `ds` is
unchanged) with its own test, and it already needs six files and ~200 lines of touched assertions.
Bundling sitting 2 would put a second behaviour in the same diff and make one CODE run carry two
verification stories — the shape that has burned cards before. The cost of the split is R4, stated
plainly rather than hidden.

Sitting 3 is **not** needed: the purity test rides with sitting 2 (same file, same run) and the README
bullet rides with sitting 1 (same file, same edit).

### 7. What stage 2 should judge this plan on

1. Is the `OwnSession` arm in §1(c) really byte-for-byte today's code path — the switch/create first,
   the focus check only afterwards, as `src/app.rs:1156-1190` does it today?
2. Is a hand-written `Deserialize` on the enum plus the struct-level `#[serde(default)]` — with **no**
   attribute on the new field — sufficient for "missing key behaves as today **and** unknown value never
   fails `Config::load()`", given `RemoteConfig`'s `#[serde(default)]` at `src/config.rs:46`?
3. Does resolving the placement in the palette (and carrying it in the `Action`) actually remove the
   text/behaviour drift of R2, or is there a second reader left?
4. Is splitting the cross-session refusal into sitting 2 defensible under the bite-size rule, with R4
   stated as the cost — or is it so entangled with the `Pane` arm that it must be in this diff?
5. Are the file/line estimates and the seven palette-title updates complete, i.e. is there a test or
   call site in §1 that the plan does not name?
---

# PLAN — version + build date when `about` or `version` is typed in the palette

relay: job=`t_f275a01b` · stage 1 (PLAN) · repo `ghostwave` · branch **`wt/palette-version-build-date`**
cut from `origin/master` `f607c5b` (§0.1) · owner ask, verbatim:

> "add version/build date info to the command pallet when about is typed or version. its hard to
> see what version is running without checking when the running binary was built"

Read literally: with the palette open (`Ctrl+Shift+P`), typing **`about`** or **`version`** must show
which ghostwave is running *and when that binary was compiled*. Today neither exists anywhere in the
UI, and the binary has no `--version` either.

## 0. Measured starting point

### 0.1 The worktree was cut from a stale local `master` — the plan is cut at `origin/master`

```
$ git log --oneline -1                     # worktree HEAD as the dispatcher left it
a91a1a8 Merge pull request 'fix(panes): keep a pane's canvas inside its frame stroke' (#20) …
$ git log --oneline -1 origin/master
f607c5b Merge pull request 'libghostty-vt 0.2.2 + adopt three library features …' (#25)
$ git -C /home/death916/code/ghostwave status -sb
## master...origin/master [behind 25]
$ git merge-base --is-ancestor origin/master a91a1a8 ; echo $?
1                                          # the stale head is NOT on top of origin/master
$ git checkout -b wt/palette-version-build-date origin/master
Switched to a new branch 'wt/palette-version-build-date'
```

Every citation below was re-read **on `f607c5b`** after that switch (the 25 missing commits are the
libghostty-vt 0.2.2 work; they do not move any line cited here, but the numbers were re-checked
rather than carried over). The stale branch is not rewritten — no `reset --hard` on a worktree.

### 0.2 There is no version surface anywhere in the app

```
$ grep -n '^version' Cargo.toml
3:version = "0.1.3"
$ grep -rn "CARGO_PKG_VERSION" --include=*.rs src/
src/remote.rs:212,470,539,892,1144,1178      # the ghostd handshake / upload check: the *remote
                                             # daemon's* version string, unrelated to this binary
$ grep -rn "\-\-version" src/main.rs
                                             # no output: the binary has no CLI version flag
```

So `0.1.3` exists only in `Cargo.toml`; nothing in the UI or on the command line reports it, and
nothing anywhere records **when** the binary was built. That is exactly the owner's complaint.

### 0.3 The palette's query grammar today (`src/palette.rs`)

`PaletteState::filtered_items` (`palette.rs:110`) handles, in order:

| query | result | where |
|---|---|---|
| empty | the whole inventory | `palette.rs:112` |
| `open <path>` | one `Open file:` row | `palette.rs:117` |
| `ds <host>` | one durable-SSH row | `palette.rs:129` |
| `durable`, `durable <text>` | the known durable sessions | `palette.rs:141-157` |
| `ssh <host>` | SSH row (+ its durable twin) | `palette.rs:159` |
| anything else | `score_item` fuzzy over title/category/shortcut | `palette.rs:177-194` |

`default_items` (`palette.rs:730`) builds the inventory — Pane/Tab/Terminal/Session/View/App rows
plus one row per theme, ending with `Lock Terminal` (`palette.rs:786`). **No About or version row
exists**, and no inventory title/category/shortcut contains "about" or "version", so both queries
land in the fuzzy branch and return an empty list (the "No matching commands" hint,
`palette.rs:542`).

### 0.4 The four facts the design rests on (each checked, not assumed)

1. **One dispatch site.** `Action` (`keymap.rs:65-146`) is matched **exhaustively** at
   `input.rs:352` (`pub(crate) fn execute`). The other `match action` sites are their own enums:
   `preview.rs:324` (`PreviewAction`) and `ui_session.rs:262` (`SessionsAction`). A new variant
   therefore costs exactly one arm, and the compiler finds anything else.
2. **Toasts are transient.** `AppState::toast` (`app.rs:662`) stores `(String, Instant)`
   (`app.rs:371`) and the tick clears it after **2.5 s** (`app.rs:624`). So the toast can confirm,
   but the **palette row is the durable display** of the text.
3. **Row geometry.** A row is one title line at `size 14.0` plus a category badge and an optional
   shortcut, inside a 600 px × 380 px modal (`palette.rs:555-668`, `:683-700`). A ~48-char title
   (`48 × ~8.4 px ≈ 400 px`) fits with no wrap and no truncation.
4. **The palette is rebuilt on every open**, so nothing needs invalidating:
   `Action::OpenCommandBar` (`input.rs:513`) constructs
   `PaletteState::with_durables(default_items(&theme::names()), durable_targets(state))`.

### 0.5 Baseline (measured on this branch at `f607c5b`, this worktree)

```
$ BUILD_GATE_WAIT=600 BUILD_JOBS=3 bash ~/.hermes/scripts/build_gate.sh \
    env CARGO_TARGET_DIR=/var/build/ghostwave-t_f275a01b nix-shell --run 'cargo test'
running 82 tests    test result: ok. 82 passed; 0 failed …   (lib)
running 181 tests   test result: ok. 181 passed; 0 failed …  (bin "ghostwave")
running 1 test      test result: ok. 1 passed; 0 failed …    (tests/flood_throughput.rs)
running 6 tests     test result: ok. 6 passed; 0 failed …    (tests/term_core.rs)
running 0 tests     test result: ok. 0 passed …              (doc-tests)
                                     → 270 passed / 0 failed / 0 ignored

$ … nix-shell --run 'cargo clippy --all-targets'
exit 0, and 64 unique warnings are ALREADY on the base
  ("ghostwave (bin) generated 38 warnings", "(lib) generated 26 warnings");
  per file: term.rs 19, app.rs 12, search.rs 10, scratchpad.rs 9, input.rs 7, clipboard.rs 7,
  main.rs 4, palette.rs 3, … , keymap.rs 0, lib.rs 0.
  → `cargo clippy -- -D warnings` is NOT achievable on this tree; §4 does not ask for it.

$ … nix-shell --run 'cargo fmt --check'
exit 1 at the base: 5033 diff lines, the first in src/clipboard.rs (import order).
  → repo-wide rustfmt is already dirty; this diff must not "fix" it (§4).
```

The first compile of a fresh target dir is the long pole: `libghostty-vt-sys` runs a `zig build` of
the vendored ghostty (measured here: ~10 min wall on this 4-core box, ~2.6 GB of target dir before
the Rust crates finish). Budget for it rather than assuming a fast first `cargo test`.

## 1. Candidates, and why the chosen one wins

| # | Where the "when was it built" number could come from | Evidence | Verdict |
|---|---|---|---|
| C1 | `build.rs` stamps the compile clock into an env var (`GHOSTWAVE_BUILD_EPOCH`) | no dependency, no external `date`, no file written; rebuilds move it | **chosen** — it is literally the compile instant, and it is testable |
| C2 | `std::fs::metadata(std::env::current_exe()).modified()` at runtime | reports the **file's** mtime — every `cp`/`rsync`/install of the binary resets it, and `cargo run` after a relink reports link time, not compile time | rejected: a different question ("when was this file copied") with a wrong-feeling answer |
| C3 | `option_env!("SOURCE_DATE_EPOCH")` / nix-provided timestamp | nothing in this repo's `shell.nix`/`devenv.nix` exports one; would report the *nix build* time only when built through nix, which `cargo test`/`cargo run` are not | rejected: silently absent in the normal dev flow |
| C4 | Version only, no date (`env!("CARGO_PKG_VERSION")`) | never goes stale, but it is precisely what the owner says is not enough — `0.1.3` does not distinguish today's build from last week's | rejected by the ask |
| C5 | Version in the status bar / title bar instead of the palette | the owner named the palette (`about` / `version`); the status bar is a different product decision | not this card (§6) |

## 2. Design (binding — stage 3 does not re-litigate)

Pipeline: **compile clock → one env const → lib formatter → palette row**, and the same string as a
toast when the row is submitted.

### 2.1 `build.rs` (new, package root, ~10 lines)

```rust
fn main() {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!("cargo:rustc-env=GHOSTWAVE_BUILD_EPOCH={secs}");
}
```

* One env var, **unix seconds** — the script does no date formatting, so the date math lives in the
  lib where it can be unit-tested (§2.2, §3). No dependency, no external `date`, nothing written.
* **It deliberately emits no `rerun-if-changed`.** Cargo's default then applies: rerun when *any*
  file in the package changes, i.e. the stamp moves whenever the crate is genuinely recompiled. (A
  `rerun-if-changed=build.rs` alone would freeze the stamp across source edits — the exact failure
  that would make the feature useless.)
* Consequence, documented in `build_info`'s docs rather than hidden: a build that only *relinks* an
  unchanged crate keeps the previous stamp. That is the honest answer — the crate was compiled then.

### 2.2 `src/build_info.rs` (new, in the lib) + `pub mod build_info;` in `src/lib.rs`

`src/lib.rs` is an alphabetical list (`clipboard`, `config`, `font_query`, …), so the new line goes
**before** `pub mod clipboard;` (`lib.rs:3`).

```rust
//! What the running binary is: its crate version and the instant it was compiled.

/// The crate version from `Cargo.toml` (`0.1.3`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Unix seconds of the compile, written by `build.rs`.
pub const BUILD_EPOCH: &str = env!("GHOSTWAVE_BUILD_EPOCH");

/// Formats a unix timestamp as `YYYY-MM-DD HH:MM UTC` (civil-from-days, no dependency).
pub fn format_utc(epoch_secs: u64) -> String;

/// When this crate was compiled, `YYYY-MM-DD HH:MM UTC`.
pub fn build_date() -> String;

/// `ghostwave 0.1.3 — built 2026-10-30 05:12 UTC` — the one line both surfaces show.
pub fn summary() -> String;
```

`build_date` parses `BUILD_EPOCH` with
`.parse().expect("build.rs sets GHOSTWAVE_BUILD_EPOCH to unix seconds")` — **loud**, not
`unwrap_or(0)`: a build with no stamp must fail rather than claim 1970. Every cargo build sets it,
and §3 pins that it parses.

### 2.3 `src/keymap.rs` — one variant

`About,` in the `// global` group of `Action`, immediately after `Lock,` (`keymap.rs:120`).

### 2.4 `src/input.rs` — one arm

In `execute`, in the `// global` region next to `Action::Quit`/`Action::OpenCommandBar`
(`input.rs:484`, `:513`):

```rust
Action::About => state.toast(ghostwave::build_info::summary()),
```

### 2.5 `src/palette.rs` — the row

1. `const ABOUT_CATEGORY: &str = "About";` beside `DURABLE_CATEGORY` (`palette.rs:51`).
2. ```rust
   /// The single row shown for `about`/`version`: what this binary is and when it was built.
   fn about_item() -> PaletteItem {
       PaletteItem::new(ghostwave::build_info::summary(), ABOUT_CATEGORY, None, Action::About)
   }
   ```
3. In `filtered_items`, **after** the `ssh ` branch (`palette.rs:175`) and **before**
   `let is_theme_filter = …` (`palette.rs:177`):

   ```rust
   if lower.len() >= 3 && ["about", "version"].iter().any(|w| w.starts_with(&lower)) {
       return vec![about_item()];
   }
   ```

   Grammar: `about`, `abo`, `version`, `vers`, `ver` → exactly the one info row. A 1–2 char query
   (`a`, `v`) keeps the normal fuzzy list, so nothing is hijacked while the user is typing some
   other command. Anything longer than the word (`aboutx`) falls through to fuzzy.
4. Inventory (`default_items`, after `Lock Terminal`, `palette.rs:786`):
   `PaletteItem::new("About ghostwave", "App", None, About),` — browsable, and findable by fuzzy
   (`abo`) and by substring; also the anchor for a future keybind.
5. Empty-state hint (`palette.rs:542`) gains `| about`:
   `"No matching commands (try: open <path> | ssh <host> | ds <host> | durable | theme <name> | about)"`.

The row and the toast print the **identical** string (`build_info::summary()`), so the two can never
disagree.

## 3. Tests (all headless)

`src/build_info.rs`, `#[cfg(test)]`:

| test | asserts |
|---|---|
| `formats_the_epoch` | `format_utc(0) == "1970-01-01 00:00 UTC"` |
| `formats_a_known_modern_instant` | `format_utc(1_700_000_000) == "2023-11-14 22:13 UTC"` |
| `formats_a_leap_day` | `format_utc(951_782_400) == "2000-02-29 00:00 UTC"` |
| `the_build_stamp_is_wired` | `BUILD_EPOCH.parse::<u64>()` is `Ok(n)` with `n > 1_600_000_000` (proves `build.rs` ran) |
| `summary_names_the_version_and_the_date` | `summary()` starts with `"ghostwave "`, contains `env!("CARGO_PKG_VERSION")`, contains `" — built "`, ends with `" UTC"` |

`src/palette.rs`, in the existing `mod tests`:

| test | asserts |
|---|---|
| `about_and_version_show_the_build_info_row` | for `about` and `version`: `filtered_items().len() == 1`, `category == "About"`, `title == ghostwave::build_info::summary()`, `action == Action::About` |
| `about_prefixes_resolve_but_short_queries_do_not` | `abo`, `ver`, `vers` → the same single row; `a` → the info row is **absent** (normal filtering applies) |
| `about_is_browsable_in_the_inventory` | `default_inventory()` contains an item titled `"About ghostwave"` with `Action::About` |

`src/input.rs`, in the existing `mod tests` (helper `fn state() -> AppState`, `input.rs:785`):

| test | asserts |
|---|---|
| `executing_about_toasts_the_version_and_build_date` | after `execute(&mut s, Action::About)`, `s.toast` message == `ghostwave::build_info::summary()` |

No test needs a display, a pty child, or the network; `state()` already spawns the first pane the way
every neighbouring test does.

## 4. Verification — exact commands, expected results

Per-card target dir, every compile through the gate:

```sh
cd /home/death916/code/ghostwave/.worktrees/<stage-3 workspace>
export CARGO_TARGET_DIR=/var/build/ghostwave-<stage-3 card id>
BUILD_GATE_WAIT=600 BUILD_JOBS=3 bash ~/.hermes/scripts/build_gate.sh \
  nix-shell --run 'cargo test'
```

* Expected: `0 failed`, `0 ignored`, and the pass count is **279** — the §0.5 baseline **270 + 9**
  (5 in `build_info` → lib 82→87, 3 in `palette` + 1 in `input` → bin 181→185, the two integration
  targets unchanged). Stage 3 must **re-measure the baseline on its own workspace** and paste both
  numbers; a quoted constant from here is not evidence.
* Gate exit 3 = another heavy build holds the lock → `kanban_comment` + block `kind=transient`,
  never compile around it. Exit 4 = < 5000 MB available → retry later. Never share a target dir
  between worktrees (stale rlibs).

```sh
# the new tests, individually (build_info is a lib module; palette/input are bin modules)
CARGO_TARGET_DIR=/var/build/ghostwave-<id> bash ~/.hermes/scripts/build_gate.sh \
  nix-shell --run 'cargo test --lib build_info:: && \
                   cargo test --bin ghostwave palette::tests::about && \
                   cargo test --bin ghostwave executing_about'
```
→ 5 tests in the lib target, **3** in the bin target named `palette::tests::about_…`, 1 in the bin
target from `input::tests` — all listed by name and passing. The `palette::tests::` segment is
required: the three tests live in the existing `mod tests` of `src/palette.rs`, so their full paths
are `palette::tests::about_…`, and a filter of `palette::about` matches **nothing** while still
reporting `test result: ok. 0 passed` (§9 D2).

```sh
CARGO_TARGET_DIR=/var/build/ghostwave-<id> bash ~/.hermes/scripts/build_gate.sh \
  nix-shell --run 'cargo clippy --all-targets'
```
→ exit 0, and **no warning that is not already on the base**. This tree carries 64 pre-existing
clippy warnings (§0.5), so `-D warnings` is not the bar and must not be added — the bar is that the
warning set is unchanged. The four pre-existing sites in the files this diff touches are
`palette.rs:193` (`sort_by_key`), `palette.rs:325` and `palette.rs:443` (collapsible `if`),
`input.rs:170`, `:560`, `:1046`, `:1073`, `:1353`, `:1435`, `:2281`; `keymap.rs` and `lib.rs` are
clean. New code must not add a warning, and those ten must be left alone.

```sh
# formatting: the two NEW files only — repo-wide `cargo fmt --check` already fails at the base
rustfmt --edition 2024 --check build.rs src/build_info.rs    # (inside the dev shell)
```
→ exit 0 for the new files. In the four existing files, match the surrounding style by hand; do
**not** run repo-wide `cargo fmt` (5033 lines of pre-existing drift, §0.5).

```sh
# the end-to-end wire (build.rs -> env! -> summary()) — two tests, not a strings grep
CARGO_TARGET_DIR=/var/build/ghostwave-<id> bash ~/.hermes/scripts/build_gate.sh \
  nix-shell --run 'cargo test --lib build_info::'
```
→ `the_build_stamp_is_wired` passes: it parses `BUILD_EPOCH` (`env!("GHOSTWAVE_BUILD_EPOCH")`, written
by `build.rs`) as a `u64` and asserts it is a real epoch `> 1_600_000_000` — so a missing
`build.rs`/stamp fails loudly instead of printing `1970-01-01`. `summary_names_the_version_and_the_date` passes:
`summary()` starts with `ghostwave `, carries `env!("CARGO_PKG_VERSION")`, contains ` — built `, and
ends with ` UTC`. Together these are the whole chain; there is no third assertion to make.

**There is deliberately no `strings` gate, because one cannot work.** `summary()` assembles the line
at runtime (`format!` over `format_utc(BUILD_EPOCH)`), so the joined text never exists as a
contiguous literal in the binary, and `strings` (default ASCII charset) additionally breaks any run
at the multi-byte em dash `—`. Measured on this box with rustc 1.95.0 in the repo's own dev shell, on
a same-shape minimal program (`const VERSION`/`const BUILD_EPOCH` + runtime `format_utc` +
`format!("ghostwave {VERSION} — built {}", …)`, §9 D1):

| probe (`≈ /var/build/ghostwave-<id>/debug/ghostwave`) | result |
|---|---|
| `./repro_bin` (runtime) | `ghostwave 0.1.3 — built 2026-10-31 03:10 UTC` |
| `strings repro_bin \| grep -aF '<that exact line>'` | **exit 1, no match** |
| `strings repro_bin \| grep -aE 'ghostwave 0\.1\.3 — built [0-9]{4}'` | **exit 1, no match** (also unoptimized) |
| `strings repro_bin \| grep 'ghostwave'` | one line, exactly `ghostwave ` — the fragment, not the line |
| `strings repro_bin \| grep -x ' built '` | one line, ` built ` |
| `grep -c 1793416227 repro_bin_debug` (unoptimized) | `1` — the epoch literal is there |
| `grep -c 1793416227 repro_bin` (`-O`) | `0` — const-folded away; do **not** grep for it in an optimised build |

So: do not add a `strings` check, do not grep for the epoch in a release/`-O` artefact, and do not
"fix" the code if such a grep fails — it fails on correct code. The `0.1.3` string is present in the
binary but proves nothing (it is already there from `CARGO_PKG_VERSION` in `src/remote.rs`, §0.2).

**Not verifiable on orac, and stage 3 must say so instead of implying a visual check:** the box is
headless, so nobody can open the palette and *look*. The tests pin the wiring, the row's
text/category/action and the toast; the pixels are the owner's (`NEEDS-OWNER-VERIFY` line, or a
`NEEDS-VULCAN:` follow-up if he wants it checked on the laptop).

## 5. Risks

* **R1 — non-reproducible builds.** A compile timestamp makes each build's binary differ. Inherent
  to the feature; nothing in this tree depends on reproducible outputs.
* **R2 — stamp goes stale after a relink-only rebuild** (§2.1). Accepted and documented in the
  module docs; it is the correct reading of "when the crate was compiled".
* **R3 — `env!` / `expect` fails if `build.rs` is removed** or a non-cargo build is attempted.
  Loud failure is the point; a test pins that the const parses.
* **R4 — new `Action` variant.** Only `input.rs:352` matches exhaustively today; the compiler is the
  safety net. If a `match` elsewhere needs an arm, add the arm — do not restructure the enum.
* **R5 — row width.** `summary()` is ~48 chars at `0.1.3`. If a future version or a longer stamp
  overflows the 600 px modal, let the title fill the row (`Length::Fill`) rather than shortening the
  string: the owner asked for the information.
* **R6 — the prefix rule overlaps the fuzzy fallback** (`abo` matches both the rule and the
  inventory row). The rule returns first, so exactly one row is shown, and the `palette` test pins
  `len == 1`.
* **R7 — the date is UTC only.** Deliberate: one unambiguous stamp, no locale/timezone dependency.
  The row says `UTC`.

## 6. NOT doing (explicit)

* No CLI `--version` / `-V` flag for the `ghostwave` binary (a separate, small card if wanted).
* No git commit hash, branch name, or dirty-worktree marker in the string.
* No About dialog/window, no status-bar, tab-bar or title-bar version, no new keybind.
* No change to `ghostd`, the ssh upload path, or the `ghostd <ver>` handshake.
* No reproduction/build-id work (R1).
* No README/PROGRESS rewrite beyond one short `PROGRESS.md` entry if the repo's log style asks for
  it (previous cards did add one; keep it to the behaviour, not to this plan).

## 7. Ordered work items for stage 3 (CODE)

1. Work in a worktree whose HEAD is `origin/master` (`f607c5b`) or later; confirm
   `git merge-base --is-ancestor f607c5b HEAD`. Record the real baseline test count first (§4).
2. `build.rs` (§2.1) + `src/build_info.rs` (§2.2) + the `lib.rs` line; then the five `build_info`
   tests (§3) and `cargo test --lib build_info::` green — that is C1's end-to-end evidence
   (`the_build_stamp_is_wired` + `summary_names_the_version_and_the_date`), taken **before** the
   palette work so a wiring failure cannot hide behind it. Do **not** add a `strings` check (§4).
3. `keymap.rs` `About` + `input.rs` arm (§2.3, §2.4) + the `input.rs` toast test.
4. `palette.rs`: const, `about_item`, the query branch, the inventory row, the hint string
   (§2.5) + the three palette tests.
5. Full suite, clippy, per-test filters (all §4) — paste the real output. No `strings` command.
6. Commit on the job branch, `fleet_push.sh dev "$PWD" origin <branch>`, open the PR against
   `master` and read it back (state, head sha, base). `ghostwave` is a **public** repo, so the merge
   is the owner's — state that in the PR body.
7. On the card: `NEEDS-OWNER-VERIFY` for the on-screen row (headless box), then hand stage 4 to
   `review`.

## 8. What stage 2 (PLAN REVIEW) must judge

1. **Is C1 the right source for "when the binary was built"** — compile clock via `build.rs` — given
   the rejected alternatives in §1, and is the no-`rerun-if-changed` choice (§2.1) correct rather
   than a fresh way to freeze the stamp?
2. **Is the grammar right:** `about`/`version` plus ≥3-char prefixes return exactly one row, while
   `a`/`v` and any longer word fall through (§2.5.3, §3 R6)?
3. **Does the plan separate what it can prove from what it cannot?** The row's text/action, the toast
   and the `build.rs → env! → summary()` wiring are testable headless (§4); the pixels are not, and
   §4 says so — and §9 removed the one §4 check that was not actually verifiable.
4. **Are the file list and the test count complete** (6 touched files, +9 tests, one exhaustive
   `Action` match at `input.rs:352`), and is anything in §6 silently in scope?

## 9. Errata — round-1 plan review (`t_9ddaca09`), fixed 2026-10-30

Round 1 returned **changes-required** on two §4 verification defects only. The design (§1, §2, §3,
§5, §6) is unchanged and was explicitly verified sound — C1 (`build.rs` stamp), the ≥3-prefix
grammar, the 6-file/9-test surface and every line citation are **not** re-opened here. Both defects
below were reproduced independently by me on orac, in this repo's own dev shell
(`nix-shell shell.nix`, rustc 1.95.0), before editing §4.

### D1 — the §4 `strings | grep` "end-to-end evidence" could never match (removed)

`summary()` builds its line with `format!` over a **runtime** date (`build_date()` → `format_utc()`),
so the joined text is never one contiguous literal. Repro: a same-shape minimal program
(`const VERSION: &str = "0.1.3"`, `const BUILD_EPOCH: &str = "1793416227"`, runtime `format_utc`,
`format!("ghostwave {VERSION} — built {}", …)`), compiled with `rustc -O` **and** unoptimized:

```
$ ./repro_bin
ghostwave 0.1.3 — built 2026-10-31 03:10 UTC

$ strings repro_bin | grep -aF "ghostwave 0.1.3 — built 2026-10-31 03:10 UTC"
grep exit=1                       # no match, on correct code — optimized and unoptimized both

$ strings repro_bin | grep -aE 'ghostwave 0\.1\.3 — built [0-9]{4}'
grep exit=1

$ strings repro_bin | grep 'ghostwave'
ghostwave                          # the fragment only (line ends there)
$ strings repro_bin | grep -x ' built '
 built
```

Two independent causes: the line is runtime-assembled, and `strings`' default ASCII charset breaks a
run at the multi-byte em dash `—` (the em dash bytes *are* in the binary — `grep -c $'\xe2\x80\x94'`
→ 1 — just not in a printable run).

Extra measured trap for stage 3: the **epoch literal** is only a raw byte string in an unoptimized
build — `grep -c 1793416227 repro_bin_debug` → `1`, but `grep -c 1793416227 repro_bin` (`-O`) → `0`
(`.parse::<u64>()` on a const is folded and the literal is dropped). So an epoch grep is not a
release-safe check either.

**Fix:** the `strings` command is **deleted** from §4 and from §7 steps 2 and 5; no verification step
gates on it. The honest end-to-end evidence is the pair of tests the plan already specified —
`the_build_stamp_is_wired` (parses `BUILD_EPOCH` = `env!("GHOSTWAVE_BUILD_EPOCH")` as a real epoch
`> 1_600_000_000`) and `summary_names_the_version_and_the_date` (the `summary()` shape) — both run by
`cargo test --lib build_info::`. §4 now states plainly why the joined line is not in the binary, and
warns against "fixing" code when such a grep fails. The `0.1.3` string *is* present, but proves
nothing: `CARGO_PKG_VERSION` is already in the binary via `src/remote.rs` (§0.2).

### D2 — `cargo test --bin ghostwave palette::about` matched 0 tests (filter fixed)

The three palette tests live in the existing `mod tests` of `src/palette.rs`, so their full paths are
`palette::tests::about_…`; `cargo test` filters by **substring of the full path**, and the `::tests`
infix breaks `palette::about`. `src/palette.rs:802` is `mod tests {` inside `pub mod palette`, and the
three test names are `about_and_version_show_the_build_info_row`,
`about_prefixes_resolve_but_short_queries_do_not`, `about_is_browsable_in_the_inventory` (§3).

Probe crate with the identical layout and the identical three test names:

```
$ cargo test --bin probe palette::about
running 0 tests
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; ...
        # ^ "ok / 0 passed" — the trap: stage 3 could read this as success

$ cargo test --bin probe palette::tests::about
running 3 tests
test palette::tests::about_is_browsable_in_the_inventory ... ok
test palette::tests::about_and_version_show_the_build_info_row ... ok
test palette::tests::about_prefixes_resolve_but_short_queries_do_not ... ok
test result: ok. 3 passed; 0 failed; ...; 1 filtered out
```

**Fix:** §4's filter is now `palette::tests::about`, expected result restated as **3** tests named
`palette::tests::about_…`, with a note that a bare `palette::about` matches nothing yet still prints
`ok`. The other two filters were re-checked and are correct as written: `--lib build_info::` matches
`build_info::tests::…`, and bare `executing_about` matches `input::tests::executing_about_…`
(substring, and no other test in `input.rs` carries that infix).

Nothing else in §0–§8 changed; §7 step 2 keeps the same ordered position for the wiring evidence
(it is now the `build_info` test run, not a grep), so the palette work stays blocked behind a
failure it cannot hide.

---

# PLAN — libghostty-vt 0.2.2 now; ghostty 1.4's library gains are a separate card; and the 761 lines of hand-rolled selection the library already replaced

Card: `t_df08b599` · repo `/home/death916/code/ghostwave` · worktree `.worktrees/t_df08b599` · branch `wt/t_df08b599` off `master` `a91a1a8`
Owner's ask (verbatim): *"ghostty has released version 1.4 and i think libghostty was been updated. see if our depencies can be updated for it and also see if any of the featurees it brings weve already implemented and use the library ones instead. check for other things from lib we could use instead of handroll also to save on our own code complexity and ge tthe full benefits of libghostty"*

## 0. The answers, before the evidence

1. **"Can our dependencies be updated for 1.4?"** Not by bumping what we depend on — but a 1.4 binding *does* exist, and it is not the crate we use. **`ghostty-vt` / `ghostty-vt-sys` `0.8.0+ghostty.1.4.0-main.83fb956`** were published **2026-10-28T07:23Z** (§1), a fork of our own dependency ("Adapted from libghostty-vt 0.2.2", `ghostty-vt src/lib.rs:37`) re-pinned to ghostty `83fb956` = `1.4.0-main`. Adopting it is a **migration, not a bump**: it replaces our 9 `on_*` callbacks with an `Event` drain, drops allocators, and needs rustc 1.96 + Zig 0.17 (§4). The crate we actually depend on — **`libghostty-vt` 0.2.2** (2026-09-28) — vendors **the same ghostty commit as 0.2.1**: `a887df42c56f6de86c0fe6da9c4eeca37931e083`, `1.3.2-dev`, dated 2026-07-11, so *our* dependency carries no 1.4 API at all. What we do in this card is **0.2.1 → 0.2.2**, an API-identical soundness release (§2), and the fork goes to its own card (§4 Routing).
2. **"Features 1.4 brings that we already implemented — use the library ones."** None of the 1.4-only APIs is implemented by us. The two hand-rolled subsystems 1.4 *would* replace are find-in-rows (`src/search.rs`) and session replay (`src/session.rs` pane logs); both are un-swappable inside this card — our pin has no 1.4 API, and the only 1.4 candidate here that is a crate-level safe binding over a ghostty source it vendors and pins itself is the migration of §4 — so they are a follow-up card, not stage 3.
3. **"Other things from the library we could use instead of hand-rolling."** Yes, three, all available in the pin we already link: a **dead 761-line hand-rolled selection module** (`src/selection.rs`), **scrollback compression** (`Terminal::compress`, never called — and it is 1.4's headline memory feature), and **OSC 8 hyperlinks** (`GridRef::hyperlink_uri`, while we re-scrape row text in `link_at_cell`).

## 1. Measurement log (every claim below is reproducible)

Registry/API, 2026-10-28:

```sh
curl -sS -H 'User-Agent: ghostwave-dev-plan' https://crates.io/api/v1/crates/libghostty-vt
#   {"max_stable_version":"0.2.2","newest_version":"0.2.2", ... "created_at":"2026-09-28T12:46:33Z"}
curl -sS -H 'User-Agent: ghostwave-dev-plan' \
  https://crates.io/api/v1/crates/libghostty-vt-sys/0.2.2   # features: vendored (default), kitty-graphics, link-dynamic, pkg-config, bindgen-tool
```

The registry landscape, from a search (this is the command that reproduces §0.1 and §4 — the two per-crate lookups above cannot see a crate that is not `libghostty-vt`):

```sh
curl -sS -H 'User-Agent: ghostwave-dev-plan' 'https://crates.io/api/v1/crates?q=libghostty&per_page=50'
#   libghostty · libghostty-vt · libghostty-vt-sys · ghostty-vt · ghostty-vt-sys ·
#   ghostty-vt-rs-sys · mnml-libghostty-vt(-sys) · khostty-vt · spyc-vt-sys ·
#   zgx-ghostty-sys · embers-ghostty-sys · betamax-core · qwertty-term-vt · …
```

Five crates from four projects are the candidates for a 1.4 binding — three published 2026-10-27/28, two 2026-09 — and ours is in the same table only for comparison (per-crate `GET /api/v1/crates/<name>` and `/api/v1/crates/<name>/<version>`, 2026-10-28T13:2xZ):

| crate | version | published | `rust-version` | downloads (crate / that version) |
|---|---|---|---|---|
| `ghostty-vt` | `0.8.0+ghostty.1.4.0-main.83fb956` | 2026-10-28T07:23:15Z | 1.96 | 362 / 15 |
| `ghostty-vt-sys` | `0.8.0+ghostty.1.4.0-main.83fb956` | 2026-10-28T07:23:13Z | 1.96 | 459 / 21 |
| `ghostty-vt-rs-sys` | `0.2.0` | 2026-10-27T18:59:19Z | 1.90 | 565 / 50 |
| `libghostty-vt` (ours) | `0.2.2` | 2026-09-28T12:46:33Z | 1.90 | 182 706 / 8 485 |
| `khostty-vt` | `0.1.0` | 2026-09-20T09:00:03Z | 1.75 | 20 / 20 |
| `gpui-libghostty` | `0.3.1` | 2026-09-25T14:51:45Z | 1.95 | 836 / 371 |

Round 2's table listed four of these and never evaluated the last two. Both are rejected on a fact read out of their own tarballs, not on a hunch:

| crate | the measured fact that decides it |
|---|---|
| `khostty-vt` `0.1.0` | It *is* a safe 1.4 wrapper — `Search` (`src/search/mod.rs:60`), `SnapshotDecoder` (`src/snapshot/mod.rs:89`) over `ghostty_search_new` / `ghostty_snapshot_encode` (`src/ffi.rs:1838`, `:1870`) — but it vendors and pins **no** ghostty source: `build.rs:18-20`, `:59`, `:73` look for an already-built `libghostty-vt` through `GHOSTTY_VT_LIB` / `GHOSTTY_VT_LIB_DIR`, and `build.rs:161-165` warns *"Build it with `zig build -Dlibghostty-vt=true`"*. It is a route only if we build and ship the C library ourselves — strictly more than §4's migration. |
| `gpui-libghostty` `0.3.1` | It is a GPUI terminal *component*, not a binding for our term core: `src/lib.rs:1-9` renders through Ghostty's Metal / Wayland-OpenGL surface and binds `Terminal` to the host application's GPUI via `bind_gpui!(gpui)`. It does vendor 1.4 source — `vendor/ghostty/VENDOR.md:4` (commit `9f0e1719`), with `ghostty_snapshot_encode` in `vendor/ghostty/include/ghostty/vt/snapshot.h:284` — but exposes nothing `src/term.rs` could call. |

`ghostty-vt` is the only 1.4 candidate here that is a crate-level safe binding over a ghostty source it vendors and pins itself, and it is what §4 evaluates. Measured from the downloaded tarball:

```sh
# ghostty-vt-0.8.0+ghostty.1.4.0-main.83fb956
grep -n 'Adapted from' src/lib.rs                      # 37://! Adapted from libghostty-vt 0.2.2 (MIT OR Apache-2.0).
grep -n 'rust-version' Cargo.toml                      # 14:rust-version = "1.96"
# ghostty-vt-sys-0.8.0+…/GHOSTTY.lock:
#   commit = 83fb95624b0439ee660c2679b43b38c8b63769cd
#   version = 1.4.0-main+83fb956
grep -n 'pub fn ' ghostty-vt-…/src/search.rs           # Search::new/tick/run/feed/matches/viewport_matches/select_next/select_prev/…
grep -n 'pub fn \|pub struct ' ghostty-vt-…/src/snapshot.rs   # encode, encode_to, Decoder::{new,decode,ready,next_page}
for s in ghostty_search_new ghostty_snapshot_encode ghostty_terminal_paste \
         ghostty_terminal_continuation_alloc ghostty_terminal_mode_get; do
  printf '%-40s %s\n' "$s" "$(grep -c "$s" ghostty-vt-sys-…/src/bindings.rs)"; done
#   ghostty_search_new 1 · ghostty_snapshot_encode 3 · ghostty_terminal_paste 6
#   ghostty_terminal_continuation_alloc 1 · ghostty_terminal_mode_get 0
```

So the 1.4 API surface §3 needs **is published and wrapped** — by a fork, not by our crate. `ghostty_terminal_mode_get` is gone, but the safe crate keeps `Terminal::mode()` (`src/terminal.rs:409`, now returning `Result`), so the loss is at the C level, not at the API level we use (`term.rs:840`).

`ghostty-vt-rs-sys` 0.2.0 is **raw FFI only** — there is no `ghostty-vt-rs` safe crate on crates.io (`GET /api/v1/crates/ghostty-vt-rs` → 404) — but it is the interesting second lead: it ships **prebuilt static libraries** for eight targets including `aarch64-unknown-linux-gnu` (`prebuilt.rs:9`) and `wasm32-unknown-unknown` (`prebuilt.rs:10`), so it needs **no Zig at all**, and its pinned commit `4a4fc017…` is dated 2026-10-27T16:34Z with the message `up to 1.4.1-dev`. It carries the same 1.4 symbol set (`ghostty_search_new`, `ghostty_snapshot_encode`, no `ghostty_terminal_mode_get`). Writing our own safe wrappers over it is strictly more work than §4's migration, so it is recorded as an alternative, not a route.


Crate source diff, `0.2.1` vs `0.2.2` (both tarballs downloaded and unpacked side by side):

```sh
diff -ru src-0.2.1 src-0.2.2     # 237 diff lines, exactly 4 touched files
```

| file | change |
|---|---|
| `Cargo.toml`, `Cargo.lock`, `.cargo_vcs_info.json` | version bump, `libghostty-vt-sys` 0.2.2 |
| `src/terminal.rs` | the only source change: clipboard soundness (below) |

**No module added, no public signature changed, no new safe wrapper.** The 0.2.2 change is upstream issue #74: `ClipboardWrite::contents()` no longer calls `slice::from_raw_parts` on `NULL` (the "clear clipboard" shape: OSC 52 with an empty payload), and `ClipboardContent { mime, data }` no longer turns non-UTF-8 bytes into an invalid `&str` (`data` degrades to `""`; `mime` falls back to `application/octet-stream`). Both hunks are in `src/terminal.rs` at the `contents()`/`ClipboardContent::from_raw` sites; the tests added are `#[cfg(miri)]`.

Vendored engine, both versions:

```sh
grep -n GHOSTTY_COMMIT libghostty-vt-sys-0.2.{1,2}/build.rs
#   const GHOSTTY_COMMIT: &str = "a887df42c56f6de86c0fe6da9c4eeca37931e083";   ← identical, both
diff -u libghostty-vt-sys-0.2.1/src/bindings.rs libghostty-vt-sys-0.2.2/src/bindings.rs
#   (empty) — the FFI surface is byte-identical
git -C <ghostty checkout> log -1   # a887df4 2026-07-11, build.zig.zon: .version = "1.3.2-dev"
```

Ghostty 1.4.0 was released **2026-10-27** (ghostty.org release notes), i.e. one day before this card, and three weeks *after* the newest `libghostty-vt` crate. It requires **Zig 0.17** to build ("Changes for Package Maintainers"); our `shell.nix` pins `zig_0_15` (0.15.2, `shell.nix:27`) with the comment that the pinned ghostty needs it (`shell.nix:8-9`).

Toolchain on this box, measured (every number is a command in §4.2):

```sh
nix-shell ./shell.nix --run 'rustc --version; zig version'
#   rustc 1.95.0 (59807616e 2026-04-14) · 0.15.2   (/nix/store/d01f6ax…-zig-0.15.2/bin/zig)
nix-instantiate --eval -E '(import <nixpkgs> {}).lib.version'          # "26.05pre-git"
nix-instantiate --eval -E '(import <nixpkgs> {}).zig_0_17.version'
#   error: undefined variable — "Did you mean one of zig_0_12 … zig_0_16?"   ← no 0.17 in nixpkgs
nix-instantiate --eval -E '(import <nixpkgs> {}).rustPackages_1_97.rustc.version'   # "1.97.1"
nix-instantiate --eval -E '(import <nixpkgs> {}).rustPackages_1_98.rustc.version'   # "1.98.1"
curl -sS https://ziglang.org/download/index.json | grep -c '0.17.0'    # 0.17.0, 2026-10-01
```

C API delta, our pin vs `v1.4.0` (headers fetched from the tag, symbol sets diffed):

```sh
grep -rho 'ghostty_[a-z_0-9]*' <pin>/include/ghostty/vt/ <pin>/include/ghostty/vt.h | sort -u   # 190
grep -rho 'ghostty_[a-z_0-9]*' h14/include/ghostty/vt/ h14/include/ghostty/vt.h | sort -u      # 215
```

New in 1.4 (38 symbols): `ghostty_search_{new,set,get,get_multi,run,feed,tick,free}`, `ghostty_snapshot_{encode,encode_alloc,encode_buf}`, `ghostty_snapshot_decoder_{new,new_buf,decode,next,ready,set,get,get_multi,free}`, `ghostty_terminal_continuation_{alloc,buf,write}` + `ghostty_terminal_vt_write_until`, `ghostty_terminal_paste`, `ghostty_kitty_graphics_animation_tick`, `ghostty_render_state_image_{get,get_multi,iterator_new,iterator_next,iterator_free}`, `ghostty_render_state_{clean,row_iterator_next_dirty}`, `ghostty_formatter_format`, `ghostty_osc_set`, `ghostty_wasm_*` rework.
Removed/renamed in 1.4 (breaking): `ghostty_terminal_mode_get/set` → the `GHOSTTY_TERMINAL_OPT_MODE` terminal option (`ghostty_terminal_set(term, GHOSTTY_TERMINAL_OPT_MODE, &cfg)`, `terminal.h:2050`), `ghostty_render_state_colors_get`, `ghostty_vt_osc_free` → `ghostty_osc_free`, and the per-type `ghostty_wasm_alloc_*` helpers collapse to `ghostty_wasm_alloc/free`.

## 2. Why 0.2.2 is not cosmetic for us

Our clipboard path takes the shape the fix is about. `src/term.rs:349`:

```rust
.on_clipboard_write(|_term, clip| {
    for content in clip.contents() { ... }
```

Any program can send OSC 52 with an empty payload ("clear the clipboard"); libghostty then passes `contents = NULL, contents_len = 0`, and 0.2.1's `contents()` runs `std::slice::from_raw_parts(null, 0)` — UB that the rustbindings' own regression test documents (upstream #74, "`from_raw_parts` requires a non-null pointer even at length zero"). That is reachable from ordinary terminal content, so the bump is a soundness fix on a live code path, not housekeeping.

**Honesty constraint for stage 3:** no test we can write *proves* the UB is gone — the upstream tests are Miri-gated and Miri is not part of our toolchain. Stage 3 must say exactly that: the evidence is (a) the version bump, (b) the upstream diff, (c) a regression test that the empty-payload OSC 52 shape is handled without a panic and without a clipboard write, which pins the behaviour but cannot demonstrate the absence of UB.

## 3. What 1.4 would give us, and what it would replace here

| 1.4 C API | what we have today | size it would delete |
|---|---|---|
| `ghostty_search_*` (`search.h`) | `src/search.rs` — re-scans every row through `RowIteration` on each tick (`run_on_rows`), plus the match model in `src/search_overlay.rs` | 322 lines + the match/highlight bookkeeping; lib matches are `Selection`s that survive alt-screen switches, resize/reflow and scrollback pruning — ours do not |
| `ghostty_snapshot_encode/decode` (`snapshot.h`) | `src/session.rs` — tee raw pty bytes to a per-pane log, front-truncate at `max_log_mb`, replay with `vt_write` on restore | the log/truncate/replay machinery (`AsyncPaneLog`, `truncate_log_front`, `replay_pane_log`) |
| `ghostty_terminal_paste` | `TermPane::paste_text` (`src/term.rs:836`) already uses `paste::encode` + `mode(BRACKETED_PASTE)` | nothing — the lib call only folds the mode check in; low value |
| kitty graphics animation / relative placements + `render_state_image_*` | we render **no** kitty images at all; we only install a PNG decoder so the core accepts them (`term.rs:1138`) | n/a — a feature we do not have |
| OSC 7501 program-status, OSC 99 notifications, OSC 72 drag&drop parsing | none | n/a — new capabilities |
| `terminal_continuation_*` | we `vt_write` whole reads | n/a — we do not chunk |

## 4. Why none of §3 can be in stage 3

Three independent blockers, each measured:

1. **Our dependency carries no 1.4 API, and the only 1.4 candidate here that is a crate-level safe binding over a ghostty source it vendors and pins itself is a migration, not a bump.** `libghostty-vt` 0.2.2 vendors ghostty `a887df42` (`1.3.2-dev`); `search`/`snapshot`/`image` wrappers do not exist in it (§1). The alternative — `ghostty-vt` `0.8.0+ghostty.1.4.0-main.83fb956` (§1) — does wrap them, and this is what adopting it costs in *our* tree, measured:
   - terminal effects become an **`Event` drain** (`Terminal::events`, `ghostty-vt src/terminal.rs:271`; `Event` enum at `:1223`, `ClipboardWrite` included) where we register **9 callbacks** — `on_pty_write`, `on_size`, `on_device_attributes`, `on_xtversion`, `on_color_scheme`, `on_title_changed`, `on_pwd_changed`, `on_bell`, `on_clipboard_write` at `term.rs:290,299,311,329,330,331,337,343,349`;
   - it has **no custom allocators and no `'alloc` lifetime**, so `format_selection_alloc(None, opts)` (`term.rs:698`, `:825`) becomes `fmt::Formatter` + `FormatterOptions::with_selection` (`ghostty-vt src/fmt.rs:20,71`), and `Bytes::new_with_alloc` (`term.rs:1163`) goes away;
   - every getter returns `Result` (its `README.md`), and the crate is Apache-2.0-only where ours is `MIT OR Apache-2.0`.
   That is **12 call sites rewritten in `src/term.rs`** — the same file stage 3 edits for the 0.2.2 bump. Doing both in one card would bury an API-identical soundness fix inside a pane/effects rewrite and make stage 4 review nothing useful.
2. **Toolchain: real, but a Nix rebuild is *not* what unblocks it.** Measured in §1, argued here:
   - **Zig** — `ghostty-vt-sys` 0.8.0 hard-checks `0.17.x` (`build.rs:437`) but *resolves* zig as `ZIG` first (`build.rs:397`), then `PATH` if it reports 0.17 (`:404`), then `mise which zig` (`:409`), panicking with "set ZIG to the Zig 0.17 binary" (`:424-429`) otherwise. So **`ZIG=/path/to/zig-0.17.0/zig` is sufficient and no `shell.nix` edit is required to point at a 0.17 binary.** Our pinned nixpkgs *has no* `zig_0_17` (highest is `zig_0_16` = 0.16.0) and `/nix/store` holds only `zig-0.15.2`, so the 0.17 binary has to come from ziglang.org — `0.17.0`, 2026-10-01, `zig-aarch64-linux-0.17.0.tar.xz` exists — or from `mise`. **A Nix rebuild cannot produce one from this channel.**
   - **rustc** — `ghostty-vt` needs `>= 1.96` (`Cargo.toml:14`); the dev shell measures **1.95.0**. nixpkgs carries `rustPackages_1_97.rustc` = 1.97.1 and `rustPackages_1_98.rustc` = 1.98.1, usable ad hoc (`nix-shell -p …`), again with no rebuild.
   - **Opposite toolchains** — these conflict *only while both sys crates are in one build graph*: `libghostty-vt-sys` 0.2.2 builds ghostty 1.3.2-dev, which requires zig **0.15.2** (`shell.nix:8-9`, `:27`), while `ghostty-vt-sys` 0.8.0 requires **0.17.x**. A straight swap has one sys crate and therefore one toolchain; a side-by-side evaluation cannot have both.
3. **Moving the pin is a source-level decision.** `libghostty-vt-sys` can be pointed at a checkout with `GHOSTTY_SOURCE_DIR`, but then the checked-in `bindings.rs` must match that checkout (it is generated, not built), and every removed symbol (§1) breaks the safe crate. That is a dedicated branch with its own review — which is exactly what Routing below is.

**Routing:** the 1.4 work is a *separate card*, title **`libghostty 1.4: evaluate ghostty-vt 0.8.0 (the published 1.4 binding) against our src/search.rs and src/session.rs`**. Its blocker is **not** "owner builds a devenv with Zig 0.17" — nothing external blocks it: `ZIG=` covers Zig 0.17 and `nix-shell -p` covers rustc 1.96+, both without a Nix edit. It is a *scoped migration* with three measured costs to weigh (12 call sites, day-old fork with 15 downloads of that version, Apache-2.0-only vendor) against the measured prize (the `search`/`snapshot` wrappers that would delete `src/search.rs` and the pane-log replay), and the second lead `ghostty-vt-rs-sys` 0.2.0 (prebuilt static libs for `aarch64-unknown-linux-gnu`, no Zig at all) is the fallback if the 0.17 toolchain proves painful. It is not carved out of this plan as stage 3 scope, and this plan does not schedule it.

## 5. What we can adopt today, measured against the code

**a. Dead hand-rolled selection — delete `src/selection.rs` (761 lines, 10 `#[test]`s).**
Every symbol in the file (`SelectionModel`, `GridCell`, `SelectionMode`, `expand_word_range`, `extract_selection_*`, `pixel_to_cell`, …) is unreferenced outside the file:

```sh
grep -rn 'SelectionModel\|GridCell\|SelectionMode\|pixel_to_cell\|cell_to_pixel' src/ tests/ | grep -v '^src/selection.rs'
#   (no output)
grep -n 'mod selection' src/main.rs          # 34:pub mod selection;   — the only reference
```

The live path already **is** the library: `src/term.rs:1005` `SelectionState` drives `selection::gesture::{Gesture, PressEvent, DragEvent, ReleaseEvent}`, `Selection::adjust`, `Terminal::set_selection`, and `copy_selection` copies through `FormatOptions::new().with_trim(true).with_unwrap(true)` (`term.rs:823`). Its four clipboard wrappers (`selection.rs:484-500`) just call `ghostwave::clipboard::{write_text,write_primary_text,read_text,read_primary_text}`, which `term.rs` calls directly. The 10 tests in the file test the dead model, so they leave with it.

**b. Scrollback compression — `Terminal::compress`, present since before 0.2.1, never called.**

```sh
grep -rn 'compress\|CompressionMode' src/       # (no output)
grep -n 'pub fn compress' <registry>/libghostty-vt-0.2.1/src/terminal.rs   # 482
```

`CompressionMode::{Incremental,Full}` + `CompressionResult::{Unsupported,Pending,Complete}` + `compression_activity()` are all in the API we already link (the 0.2.1→0.2.2 diff does not touch them). This is 1.4's memory headline ("70% to 90% less physical memory for typical text") available to us **today**, and it is caller-driven: incremental steps on idle, restart when `compression_activity()` changes. It changes storage only — "never its logical contents or scrollback limit; accessing compressed history restores it transparently".

**c. OSC 8 hyperlinks — `GridRef::hyperlink_uri` (in 0.2.1's `screen.rs:116`; the 0.2.2 diff leaves `screen.rs` untouched).**
`TermPane::link_at_cell` (`term.rs:888`) reconstructs the row as a string, strips variation selectors, and scans for `http(s)://` / path-shaped tokens. Consequence: an OSC 8 link whose display text is not its URL (the common case — `ls --hyperlink`, `git`'s docs links, systemd, many CLIs) is not clickable, and a long URI is truncated by the row scan. Fix: ask the cell for `hyperlink_uri` first (authoritative, and it survives wide chars / grapheme clusters), fall back to the text scan for bare URLs so the existing clickable-URL feature keeps working.

**d. `png` 0.17 vs 0.18 — one dependency too many.**
`Cargo.toml:30` says `png = "0.17"` for our kitty `DecodePng` impl; `libghostty-vt`'s `png` feature already pulls `png 0.18.1` (`Cargo.lock` contains both). The crate's own `RustPngDecoder` is still unusable — `graphics.rs:904` is a public struct with a private `buf` field and **no constructor** — so our impl stays, on 0.18. API delta measured against the vendored `png-0.18.1` source: identical except `output_buffer_size()` now returns `Option<usize>` (`decoder/mod.rs:668`), so the call at `term.rs:1160` needs one `?`/`unwrap_or(0)`.

**e. Considered and deliberately not in stage 3**

| candidate | why not |
|---|---|
| `paste::is_safe` | available, unused; only meaningful with an "unsafe paste?" confirm prompt — UI scope, deserves its own card |
| `focus::Event::encode` (mode 1004 in/out reporting) | we implement no focus reporting at all; adding it changes what every program receives — separate card |
| `log::set_logger` | debugging aid, not code reduction |
| `osc::Parser` for `src/font_query.rs` | the pin's `GHOSTTY_OSC_COMMAND_*` enum has **no OSC 50** (`osc.h:43-66`), so the hand-written scanner in that 339-line module is the only way to answer font queries — keep it |
| `sgr::Parser`, `unicode::grapheme_width` | nothing in our tree hand-parses SGR or computes widths; no saving |
| `fmt::Formatter` | we already copy through the lib's `FormatOptions`; the full-VT dump has no caller |
| a pty layer | libghostty-vt has none by design; `src/pty.rs` (forkpty via `nix`) stays ours |

## 6. Scope of stage 3 — the smallest honest set

**In:**
1. `libghostty-vt` `0.2.1` → `0.2.2` (`Cargo.toml:18`, lock refreshed for the crate + `libghostty-vt-sys`).
2. Unify `png` on 0.18 (`Cargo.toml:30`, one line in `term.rs`'s decoder).
3. Delete `src/selection.rs` and `src/main.rs:34` (`pub mod selection;`) — 761 lines, 10 tests.
4. Idle scrollback compression: `TermPane::compress_idle_step()` + one bounded step per pane from a dedicated low-rate ticker (§8.2 — **not** `AppState::tick`, which in the `Off` config never runs at all).
5. OSC 8 first in `link_at_cell`, text-scan fallback preserved.
6. Six new tests (§7).

**Out, with reasons recorded:** everything in §3/§4 (needs the §4 migration — a fork of our own crate, rustc 1.96, Zig 0.17 outside nixpkgs — not a dependency bump), §5e (each has its own reason), and any UI change beyond what 4 and 5 require.

## 7. Verification — commands and expected results

Baseline is measured, not quoted. On `a91a1a8`, in the dev shell, with this card's own target dir:

```sh
cd /home/death916/code/ghostwave/.worktrees/t_df08b599
export CARGO_TARGET_DIR=/var/build/ghostwave/t_df08b599
BUILD_GATE_WAIT=900 bash ~/.hermes/scripts/build_gate.sh \
  nix-shell ./shell.nix --run 'cargo test --locked'
```

> **Baseline, measured on the merged base `75da9ce` (`origin/master` brought forward on 2026-10-28, exit 0):**
>
> | target | result |
> |---|---|
> | `unittests src/lib.rs` (`ghostwave` lib) | **76 passed, 0 failed** |
> | `unittests src/main.rs` (`ghostwave` bin) | **191 passed, 0 failed** |
> | `tests/flood_throughput.rs` | 1 passed |
> | `tests/term_core.rs` | 6 passed |
> | **total** | **274 passed, 0 failed**, exit 0 |
>
> Pre-existing warnings at the base: 3, all in the bin test target (`src/main.rs:376` unused `VecDeque`, two "does not need to be mutable"); the lib target is warning-free. Stage 3 records these, fixes none of them, and adds none.
>
> (Measured twice: `273` on the pre-rebase `a91a1a8`, `274` after `origin/master` added one `src/remote.rs` test. Stage 3 starts from the merged base, so **274** is the number it must hold to.)

The 10 tests that leave with `src/selection.rs` are in the **bin** target (`selection::tests::*`, seen in the bin run above), and the six new tests land in `src/term.rs`, i.e. the **lib** target.


Per-module after the change (same gate, same target dir):

```sh
bash ~/.hermes/scripts/build_gate.sh nix-shell ./shell.nix --run 'cargo test --locked term::'
bash ~/.hermes/scripts/build_gate.sh nix-shell ./shell.nix --run 'cargo test --locked app::'
bash ~/.hermes/scripts/build_gate.sh nix-shell ./shell.nix --run 'cargo test --locked'
bash ~/.hermes/scripts/build_gate.sh nix-shell ./shell.nix --run 'cargo clippy --locked --all-targets'
```

Expected after the change: **lib 82** (76 + the six new `term::` tests), **bin 181** (191 − the ten `selection::tests::`), integration **7** unchanged, i.e. **270 passed / 0 failed** total and exit 0. These are the arithmetic of measured numbers — stage 3 still asserts them by running, and if a target disagrees it reports the real line rather than adjusting it. Clippy: no new warnings (the base's three bin-target warnings are recorded, not fixed).

Dependency proof:

```sh
cargo tree -i png --locked        # exactly one png, 0.18.x
cargo tree -i libghostty-vt --locked   # 0.2.2; sys 0.2.2
```

Deletion proof:

```sh
git grep -n 'mod selection' -- src/ tests/    # no match after the change
test ! -e src/selection.rs && echo gone
```

The six tests (all in `src/term.rs`'s `#[cfg(test)] mod tests`, no display, no pty):

1. `paste_of_empty_osc52_payload_does_not_panic` — `on_clipboard_write` installed with a `Vec` sink; `vt_write(b"\x1b]52;c;\x07")`; asserts no panic **and** no write recorded. This is the 0.2.2 shape (§2) — a behaviour pin, not a UB proof; the summary must say so.
2. `osc52_text_write_still_reaches_the_sink` — a normal `\x1b]52;c;` + base64 + BEL still writes text (no regression in the callback path).
3. `compression_returns_complete_and_keeps_scrollback` — fill 2× scrollback, then `compress(Full)`; assert `CompressionResult::Complete` (fails loudly if the target reports `Unsupported`), then assert the oldest and newest lines are still readable through the render iterator. **This is the test that proves compression actually works on this build rather than being silently unsupported.**
4. `compression_activity_is_a_token` — `compression_activity()` changes after new output and is stable when idle (the scheduling contract §5b relies on). The token is documented as **opaque, comparable only by equality, and may wrap** (`libghostty-vt-0.2.2/src/terminal.rs:493-496`: "The value may wrap and changes in either direction have the same meaning"), so the assertion is `token != previous`, never an ordering — and fill scrollback first (write enough lines to leave the primary screen) so the activity is guaranteed to move rather than depending on where a short write lands in the compression window.
5. `link_at_cell_prefers_the_osc8_uri` — write a row whose display text is `docs` and whose OSC 8 target is `https://example.com/x`; `link_at_cell(row, col_of_docs)` returns the URI, not `docs`.
6. `link_at_cell_still_finds_a_bare_url` — a plain `https://example.com/plain` row still resolves (the fallback).

## 8. Risks and how stage 3 handles them

1. **Compression must be serialized with every other terminal operation** (lib doc: "not thread-safe with other operations on the same terminal… serialize it with writes, rendering, searches", `libghostty-vt-0.2.2/src/terminal.rs:479-481`). The pane handle is `SharedPane = Arc<Mutex<Pane>>` (`src/pane.rs:26`), reached as `PaneEntry::Term(SharedPane)` (`pane.rs:602-604`) out of `Tab.panes: Vec<Option<PaneEntry>>` (`src/app.rs:86`) — there is no `Arc<Mutex<PaneEntry>>` in the tree. The stepper takes one pane's `Mutex<Pane>` and holds it across exactly one `compress` call, then releases it before touching the next pane: never two locks at once, never a lock held while sending messages.
2. **`AppState::tick` runs at 16 ms (Fast) / 125 ms (Slow) — and in `Off` it does not run at all, so compression must not hang off `tick_rate()`.** `tick_rate()` (`app.rs:643-658`) returns `Off` when there is no toast, no wave energy, `visual_wave == false`, no visualizer, `dynamic_title == Off`, no AI reply pending and no remote activity; `visual_wave` defaults to `true` (`config.rs:167`). Critically, `main.rs:658-661` does `match self.state.tick_rate() { app::TickRate::Off => {} … }` — **no ticker subscription is created**, so `AppState::tick` is never called and `TickSlot::period()`'s `Off → 3600 s` (`tick.rs:26`) is unreachable from the subscription path. A user with `visual_wave = false` and `dynamic_title = "off"` would therefore get **no compression at all** (not one step an hour) in exactly the idle-terminal scenario the feature exists for. **Decision — chosen trigger:** compression runs off a dedicated low-rate ticker, not the animation tick. Concretely: a `Message::CompressTick` delivered by a 4 s stream (modelled on `tick::stream` / `autosave::stream`) subscribed whenever any tab holds a `PaneEntry::Term`, *independent of `tick_rate()`*; its handler `AppState::compress_idle_step()` walks the panes and, per pane, reads `compression_activity()`, keeps the token cached, and calls `compress(Incremental)` **exactly once** when the token is unchanged from the cached one and the pane has been idle for ≥ 2 s since the token last changed. This is the crate's own contract ("cache it and restart its compression idle delay whenever the value changes", `terminal.rs:493-496`), it costs one token read per pane per 4 s, and it is what makes the `Off` config work. When a step returns `Complete` for the current token, nothing more is done until the token changes again. Explicitly rejected: promoting `tick_rate()` to `Slow` while work is pending (that subscribes the app's 125 ms tick-and-repaint loop — wave, toasts, visualizer — for housekeeping) and changing `tick.rs:26`'s `Off → 3600 s` (recorded here as dead code on the `main.rs:660` path so stage 3 does not "fix" it or depend on it).
3. **`CompressionResult::Unsupported` is a legitimate answer** on some targets; the code must treat it as "do nothing, remember it, stop asking", and test 3 must fail rather than skip if it appears here (x86_64/aarch64 Linux are supported per the release notes — so on orac it must be `Complete`/`Pending`).
4. **Deleting `src/selection.rs`** is safe today (grep-verified, §5a) but it is a removal of a public `mod` from the binary; a stale local branch could conflict. Stage 3 does the deletion in its own commit so it can be reverted alone.
5. **`png` 0.18 rename surface** is limited to `output_buffer_size() -> Option<usize>`; if `cargo build` disagrees with that claim the honest move is to keep 0.17 and record it, not to rewrite the decoder.
6. **`clip.at_cell` reordering (OSC 8 first)** must not change click-through for text that merely *contains* a URL with a hyperlink attached elsewhere; test 6 is the guard.

## 9. Work items for stage 3, in order

| # | change | files |
|---|---|---|
| C1 | bump `libghostty-vt` to 0.2.2, refresh lock | `Cargo.toml:18`, `Cargo.lock` |
| C2 | unify `png` on 0.18 (+ `output_buffer_size` Option) | `Cargo.toml:30`, `src/term.rs:1145-1170` |
| C3 | delete the dead selection module | `src/selection.rs` (−761), `src/main.rs:34` |
| C4 | `TermPane::compress_idle_step()` + `AppState::compress_idle_step()` + `Message::CompressTick` on its own 4 s stream (§8.2 — independent of `tick_rate()`) | `src/term.rs`, `src/app.rs`, `src/main.rs` (`Message`, update handler, `subscription()`) |
| C5 | OSC 8 first in `link_at_cell` | `src/term.rs:888` |
| C6 | the six tests of §7 | `src/term.rs` `#[cfg(test)]` |

Each item is its own commit, so stage 4 can review and revert them independently.

## 10. What stage 2 has to judge

1. **B1** Is §1's central claim right — that the crate *we* depend on cannot carry 1.4 because its `build.rs` pins `a887df42…` and its `bindings.rs` is byte-identical 0.2.1→0.2.2 — and does §1/§4 keep that separate from the **fork** that does carry 1.4 (`ghostty-vt` 0.8.0), each with a command that reproduces it rather than an assertion?
2. **B2** Is §4's cost list complete for *this* repo — the fork's 12 call sites (9 callbacks, 2 `format_selection_alloc`, 1 `Bytes::new_with_alloc`), Zig 0.17 vs a nixpkgs that has no `zig_0_17`, rustc 1.95 vs the fork's 1.96 floor, and the generated `bindings.rs`? §4 now says a Nix rebuild is **not** the blocker (`ZIG=`, `nix-shell -p rustPackages_1_97`) — is that right, and does the Routing card overstate what is already possible?
3. **B3** Is §2's reachability claim right — does `on_clipboard_write` really take the empty-payload shape — and does the plan refuse to claim a test proves the UB is gone?
4. **B4** Is §5a's "dead" claim true under the whole tree (`src/`, `tests/`, and the `ghostwave` lib target), and is the 10-test subtraction the only test-count effect?
5. **B5** Is §8.1–8.3's compression design (one pane lock at a time, one `Incremental` step per pane per 4 s ticker, idle-delay gated on `compression_activity()`, `Unsupported` is terminal-but-not-a-skip) sufficient, and is test 3 the right pin?
6. **B6** Is the scope in §6 actually the smallest honest set for the owner's ask — i.e. does it leave out something the ask plainly wanted, or include something it did not?

### Round-2 changelog (what this revision changed, and why)

| defect | what changed | evidence now in the plan |
|---|---|---|
| **D1** "only published binding" was false | §0.1, §0.2, §1 (registry landscape block + candidate table + tarball measurements), §4.1, §4 Routing | `curl …'?q=libghostty&per_page=50'`; `crates.io` per-crate versions/dates/`rust-version`/downloads; `ghostty-vt` `src/lib.rs:37`, `Cargo.toml:14`, `src/search.rs`, `src/snapshot.rs`; `ghostty-vt-sys` `GHOSTTY.lock` and `src/bindings.rs` symbol counts |
| **D2** follow-up card's blocker misstated | §1 (toolchain block), §4.2, §4 Routing (new title + no-Nix blocker) | `build.rs:397/404/409/437` (Zig resolution via `ZIG`), `shell.nix:8-9,27`, dev-shell `rustc 1.95.0 / zig 0.15.2`, nixpkgs has **no** `zig_0_17` (max `zig_0_16`), `rustPackages_1_97.rustc` = 1.97.1, ziglang.org `0.17.0` aarch64-linux tarball |
| **D3** tick-`Off` had no stated behaviour | §6 item 4, §8.2 (new decision paragraph), §9-C4, §10-B5 | `app.rs:643-658`, `config.rs:167`, `main.rs:658-661`, `tick.rs:26` |
| note: wrong pane type | §8.1, §9-C4 | `pane.rs:26`, `pane.rs:602-604`, `app.rs:86` |
| note: test 4 could be flaky | §7 test 4 | `libghostty-vt-0.2.2/src/terminal.rs:493-496` (token is opaque and may wrap; fill scrollback first) |
| note: `term.rs:1156` | §5d | the call is at `term.rs:1160` |

**One correction to the D3 brief itself.** The card says the `Off` config makes compression "advance ~once/hour". Measured, it is worse: `main.rs:658-661` never subscribes a ticker when `tick_rate()` is `Off`, so `AppState::tick` is not called at all and `tick.rs:26`'s `Off → 3600 s` is unreachable from that path. The `Off` config gets **no** compression, not a slow one — which is why §8.2 now takes the trigger off `tick_rate()` entirely instead of budgeting within the tick.

### Round-3 changelog (round 2's standing defect: false universals about the 1.4 binding)

| defect | what changed | evidence now in the plan |
|---|---|---|
| **U1** the plan called `ghostty-vt` uniquely safe and the sole published 1.4 binding — false, `khostty-vt` 0.1.0 is a published safe 1.4 wrapper | §0.2 (`PLAN.md:1210`), §1 (`:1251`), §4.1 (`:1350`) now carry **one identical** qualifier — *the only 1.4 candidate here that is a crate-level safe binding over a ghostty source it vendors and pins itself* | §1 rejection table below the registry table: `khostty-vt` `build.rs:18-20,59,73,161-165` (needs an externally built `libghostty-vt`), `gpui-libghostty` `src/lib.rs:1-9` + `vendor/ghostty/VENDOR.md:4` (GPUI component that vendors source) |
| **U2** the two candidates were in the plan's own registry output but never evaluated | §1 registry table gains both rows (version/published/`rust-version`/downloads) and a per-crate "fact that decides it" row naming the file it was read from | `GET /api/v1/crates/khostty-vt[/0.1.0]`, `…/gpui-libghostty[/0.3.1]` (2026-10-28T13:2xZ); the `.crate` tarballs unpacked in `~/.hermes/profiles/dev/cache/scratch/lgvt-r3/` |
| **U3** target count was one short | §1 now says **eight** prebuilt targets and names the missing one, `wasm32-unknown-unknown` | `ghostty-vt-rs-sys-0.2.0/prebuilt.rs:5-13` — the `PREBUILT` slice has eight entries, `wasm32-unknown-unknown` at `:10` |

---

# PLAN — a killed durable session must not come back (`t_6abf6154`)

Card: `t_6abf6154` · repo `/home/death916/code/ghostwave` · branch `wt/t_6abf6154` off `master` `a91a1a8`.
Base suite, measured on this tree: **273** test functions (`grep -rh '^\s*#\[test\]' src/ | wc -l` = 266,
`tests/` = 7, `#[ignore]` = 0). The `ghostd` crate has **0** tests.
This is a stage-1 card: the only file it changes is `PLAN.md`.

## 0. The report, and how it was reproduced

> "starting a new durable session to a host that had a previously killed one still tries to re attacth
> and replay old session. kill remote session doesnt work properly and spawning a new one jsut goes to
> the old stuck one"

All three sentences reproduce **locally, with no ssh and no remote host**: the shipped static daemon
(`assets/ghostd-aarch64`, `ghostd 0.1.3`) driven directly, with `GHOSTWAVE_STATE_DIR` pointed at a
throwaway directory. The scripts are `repro2.sh`, `repro3.sh`, `repro5.sh`, `repro6.sh`, `repro8.sh` in
`~/.hermes/profiles/dev/cache/scratch/ghostd-repro/` — evidence for this plan, not part of the diff.

The shipped asset **is** built from this tree (`grep -c -a "wedged daemon" assets/ghostd-aarch64` = 1,
same for `busy: another client is attached`), so what is measured here is the code in `ghostd/src`.

Seven findings. Each is a mechanism read out of the code *and* an output block from a run.

### F1 — a new session replays the dead session's output

`main.rs:52` opens the log `create(true).append(true)`; `main.rs:205-219` replays the whole file to every
new client; nothing truncates it on `new`, and `cmd_kill` (`main.rs:525-564`) never removes it.

```
=== 1. fresh session s1, one command, then detach
--- log size: 370        --- marker in the log? 2
=== 2. ghostd kill s1  → ghostd: killed 's1'
--- state dir: s1.log                     ← the log outlives the daemon
=== 3. ghostd new s1 (a NEW session) then attach
--- bytes the brand-new session showed its first client: 528
--- does it contain the killed session's marker? 2
```

### F2 — `recover_session` never kills the wedged daemon

`lib.rs:112-127`: `read_to_string(pid_file)` then `pid_str.trim().parse::<i32>()`. The pidfile has been
**two lines** since the child pid was added (`main.rs:48-51`), so `trim()` yields `"2182633\n2182635"`,
the parse always fails, and the whole body is skipped — no SIGTERM, no SIGKILL. All it does is unlink the
socket and pidfile, i.e. it forgets a live daemon instead of killing it.

```
=== D3.2 new s2 over the wedged daemon
[ghostd:probe] s2: no response in 2s -> Unresponsive
[ghostd:new] s2: wedged daemon — recovering
--- old daemon after the recovery: alive          ← it was never signalled
--- new pidfile daemon=2182774                    ← a second daemon now owns the name
--- after killing s2, is the old daemon STILL alive? alive
```

### F3 — state files are removed by *name*, not by owner

`main.rs:133-134` (accept-loop cleanup), `main.rs:561-562` (`cmd_kill`) and `lib.rs:128-129`
(`recover_session`) all `remove_file(socket_path(name))` / `pid_path(name)` unconditionally — any of them
deletes whichever daemon currently owns that name, not the one that wrote the files.

```
=== attach exited rc=1
=== new exited rc=0            ← the pane re-created the session (F4)
=== state dir: s7.log          ← the dying old daemon unlinked its successor's sock+pid
--- orphan daemon 2185083: alive
--- ghostd kill s7 → ghostd: no session 's7'   exit=1
--- orphan daemon after ghostd kill: alive     ← unreachable and unkillable by the CLI
```

### F4 — the pane's script cannot tell "no session" from "session ended"

`remote.rs:191-194` builds `"$BIN" attach {s} 2>/dev/null || { "$BIN" new {s} >/dev/null 2>&1 && exec
"$BIN" attach {s}; }`, and `cmd_attach` exits **1** for every failure (`main.rs:375`, `:426`, `:433`,
`:481`). So a session that just *ended* — killed, or its shell exited — is re-created by the pane itself.
Measured twice: on `ghostd kill` (above) and by typing `exit`:

```
=== F4b.1 daemon=2187979; log before: 186 bytes   (typed: echo MARKER-BEFORE-EXIT, then exit)
=== F4b.2 s8 is BACK: old daemon 2187979 (dead), new daemon 2188104 (alive)
          log now: 633 bytes, MARKER-BEFORE-EXIT x2
```

A durable remote shell cannot be exited, and a killed session is immediately re-created.

### F5 — a liveness probe counts as an attach (found, not a symptom of this card)

`main.rs:77-84` sets `ever_attached = true` on `accept()`, before the SIZE handshake, so any probe
defeats the first-attach safeguard: `new s5 --first-attach-secs 3`, one probe, `sleep 5` →
`--- s5 daemon after the deadline (must be dead): alive`. Fixing it needs a protocol verb; see §9.

### F6 — a stale socket file makes the name permanently uncreatable, silently

`main.rs:358-364` calls `daemonize()` and then `UnixListener::bind(&sock)` — never
`ghostd::bind_listener` (`lib.rs:416-432`), the function that exists to clear a socket which refuses
connections. `bind_listener` is called from nowhere (`grep -rn bind_listener` → its definition only). And
because the parent has already exited 0, the child's bind failure is printed to `/dev/null` and lost.

```
=== SIGKILL the daemon; state left: s10.log s10.pid s10.sock
--- new s10 exit=0  (no output)
--- daemons named s10: 0 process(es)      ← new said "ok", no daemon exists
--- a client attaching: exit=1  ghostd: no session 's10'
```

### F7 — `kill` reports success it never verified

`main.rs:545-563` SIGKILLs and removes the state files without re-checking that the daemon died; the
shell side (`remote.rs:236-241`) ends with `|| true; true`, so the ssh child exits 0 even when nothing
was killed; `spawn_kill` (`remote.rs:418-437`) discards the outcome and the toast is unconditional
(`app.rs:1220`, `:1236`). The mechanism is fixed below (F2/F3 make a surviving daemon detectable); the
truthful toast is §9.

## 1. One root cause

A durable session's identity is a **name**, and its state (`<name>.sock`, `<name>.pid`, `<name>.log`) is
treated as belonging to the name rather than to the daemon instance that owns it. Nothing records "which
daemon wrote this", so (a) a new daemon inherits a dead one's log, (b) a wedged daemon cannot be killed
because the function that should kill it cannot parse the file that names it, (c) any daemon can delete
any other's state files, (d) a stale socket blocks the name forever, and (e) the pane cannot distinguish
"create the session" from "the session ended". Fix them as one idea — *state belongs to the daemon that
wrote it, and the daemon says why a connection failed* — not as seven patches.

## 2. The change set (stage 3 executes these; order = commit order)

### C1 — the log belongs to its daemon (`ghostd`, F1)
* `cmd_new`: **after** the probe (so a healthy session is never touched) and **before** binding, truncate
  the log: `let _ = fs::write(log_path(name), b"");` — with one `eprintln!` line when it discarded a
  non-empty log. A `new` session starts with no history.
* `cmd_kill`: after the daemon is confirmed dead, `let _ = fs::remove_file(log_path(name));`.
* Doc on both: replay is only ever the history of the daemon that is attached to; a session no daemon
  holds has nothing to replay.

### C2 — `recover_session` parses, kills and verifies (`ghostd`, F2)
Replace `lib.rs:110-130` with a `-> bool` ("the old daemon is gone"):
* read the pidfile through the new `read_pidfile` (below); no pidfile → `false` (nothing that names a
  victim — the caller reports it, it does not guess);
* `SIGTERM`, 1 s poll, `SIGKILL`, then `!pid_alive(daemon)` as the verdict;
* kill the recorded child's process group (`kill_child_group`, 2 s) — a killed daemon must not orphan the
  session's program (this is what `cmd_kill` already does at `main.rs:558-560`);
* remove the state only if the daemon is confirmed dead **and** the pidfile still names it (C3).
* `cmd_new` calls it and **dies** when it returns `false`:
  `die("'{name}' is held by a wedged daemon that will not die — kill it by hand")`. Never bind a second
  daemon over a live one.

### C3 — state files are removed only by their owner (`ghostd`, F3)
New in `lib.rs`, all `pub` and doc'd:
* `read_pidfile(name) -> Option<(Pid, Option<Pid>)>` — first line is the daemon, second (optional) the
  child; a file that does not parse is `None`.
* `pidfile_names(name, daemon) -> bool` — the ownership test.
* `remove_state_if_owned(name, daemon)` — removes `<name>.sock`/`<name>.pid` **only** when
  `pidfile_names` is true.
* `write_pidfile(name, daemon, child)` — write `<name>.pid.tmp`, then `rename` (a reader must never see a
  half file; today `main.rs:48-51` writes 15 bytes non-atomically).
* Call sites: accept-loop cleanup (`main.rs:133-134`) → `remove_state_if_owned(name, getpid())`;
  `cmd_kill` and `recover_session` → remove only after a confirmed death, only if the file still names
  that pid.
* `cmd_kill` with no pidfile must **not** delete a socket that still accepts a connection (that daemon is
  alive, it is just not named): try `UnixStream::connect`; connects → `eprintln!("'{name}' has no pidfile
  but its daemon answers — kill it by hand")` + exit 1; refused → the socket is stale, remove it.

### C4 — `new` binds before it daemonizes, through `bind_listener` (`ghostd`, F6)
`main.rs:358-364` becomes: `let listener = bind_listener(name).unwrap_or_else(|e| die(&format!(...)));`
**before** `daemonize()`, and the daemon then runs `accept_loop(listener, ...)` on the inherited fd
(`daemonize` only forks — no exec — so the fd survives; the socket is `CLOEXEC` but nothing execs).
Effects: a stale socket is cleared (that is what `bind_listener` is for), a live one is refused, and a
bind failure reaches the caller with a real exit status instead of vanishing into `/dev/null`.

### C5 — the daemon says *why* a connection failed (`ghostd`, F4)
New constants in `lib.rs`, doc'd as the contract with `src/remote.rs`:

| code | meaning | who returns it |
|---|---|---|
| `1` | there is no session (unchanged meaning — old app keeps working), **and, unchanged, a live session that is attached elsewhere (busy)** | `cmd_attach`: connect failed; busy: the refusal text as the handshake's first chunk (`main.rs:81`, `:441`) with **no `OK\n` seen**, so the relay's `Ok(0)` (`main.rs:481`) exits 1 |
| `3` | the daemon holds the session but never answered (wedged) | `cmd_attach`, the 8 s handshake deadline (`main.rs:423`, exit at `:426-427`) |
| `4` | the session exists but ended | `cmd_attach`: `Ok(0)` at the handshake (`main.rs:432-434`, the daemon accepted and closed before acking), and `Ok(0)` in the relay (`main.rs:481`) **after `OK\n` was seen** |

**Busy stays on exit 1 — decided here, not later** (stage-2 D1; the codes are asset-locked, §6).
Measured on this tree: the accept loop writes `busy: another client is attached\n` and returns, dropping
the stream (`main.rs:78-82`, the write at `:81`); `cmd_attach`'s handshake takes that text as its first
chunk and puts it in `out_buf` (`main.rs:438-441`, no `OK\n`), so the relay's first read is `Ok(0)` →
`exit(1)` (`main.rs:481`) before any flush — the text reaches nobody. The pane's script then falls into its
`|| { new … }`, which probes: `Probe::Healthy` → `die("…already exists")` (`main.rs:351`) → script exits 1 →
`remote.rs:601` (`auto_reconnect && code != 0`) retries, bounded by `reconnect_attempts = 5`
(`config.rs:84`, reset on success at `app.rs:1189`). So a transient overlap — a second app instance, or a
manual `ghostd attach` held during a reconnect — self-heals, and busy **cannot** create a session or
truncate the log, because C1's truncation sits *after* the probe. Mapping busy to 4 instead would hand a
*live* session the fate of a dead one (clean exit → `Manual`, zero retries); 4 must mean "it ended, stop
reconnecting" and nothing else. No new `eprintln!` for busy either: the pane discards the attach's stderr
(`2>/dev/null`), and detecting the string in Rust would couple the client to the daemon's English text
(§7.2).

The discriminator for 4 is the handshake, and busy cannot fake it: on success the daemon sends `OK\n`
(`main.rs:201`); on busy it *writes the refusal before dropping the stream* (`main.rs:81-82`), so a busy
client's first handshake read yields that text, never `Ok(0)`. Implementation: record whether `OK\n` was
seen. The relay's `Ok(0)` (`main.rs:481`) exits **4** only when it was (the session ended while we were
attached — the reported symptom) and **1** when it was not (busy: retry, never create). The handshake's own
`Ok(0)` (`main.rs:432-434`) stays **4** as planned: there the daemon accepted and closed before any ack, so
the connection carried a session that is over; it is not the busy shape, which always delivers bytes first.

### C6 — the pane creates only when the session is *missing* (`app`, F4)
`remote.rs:188-198` becomes (same `sq`/`dquoted` shape, same version check first):

```
"$BIN" attach {session} 2>/dev/null; rc=$?; \
if [ $rc -eq 1 ] || [ $rc -eq 3 ]; then \
  if "$BIN" new {session} >/dev/null 2>&1; then "$BIN" attach {session} 2>/dev/null; rc=$?; fi; fi; \
if [ $rc -eq 4 ]; then exit 0; fi; \
exit $rc
```

* `exec` is dropped so the *second* attach gets the same translation — otherwise a session that ends
  right after being created still reports 4 and the pane loops.
* **4 → exit 0 is the app-side signal**: `remote.rs:601` reads `auto = auto_reconnect && code != 0`, so a
  pane whose session ended is left disconnected (`Enter` reconnects). That is the whole reason a killed
  session stays killed — no `app.rs` change is needed, and none is made.
* **busy never enters this script as 4** (C5): it arrives as 1, the create branch runs, `new`'s probe
  answers `Healthy` and `new` dies without binding or truncating, so the script's status stays 1 and the
  pane's existing auto-reconnect retries it — the one path this card deliberately leaves as it is.
* A dropped ssh still exits 255 → auto-reconnect is untouched.

Doc comment on `attach_cmd` must state the contract: 1/3 create, 4 is an ending, nothing else creates,
busy is 1 on purpose (probe-guarded, retried), and no `exec`.

### C7 — journal
`PROGRESS.md`: one entry, the seven findings in two or three sentences, the measured numbers, and the
explicit "the daemon fixes reach no host until the assets are rebuilt" from §6.

## 3. Wire compatibility (what this does to the owner's hosts *today*)

| app | daemon | result |
|---|---|---|
| old (0.1.3) | old (0.1.3) | today's behaviour — the baseline the other rows are compared to |
| new | new (0.1.4, §6) | the fix |
| new | old (0.1.3, cached on every host) | **exactly today's behaviour** (no session → 1 → create; ended → 1 → create) |
| old | new | the old app **downgrades the asset back to 0.1.3** before its first pane, so it lands in the "new app / old daemon" row above — today's behaviour |

**How the `old | new` cell actually executes** (stage-2 D3). Not "the old script treats 4 as failure and
creates" — that path cannot run. The old app's `ensure_remote_binary` (`app.rs:1453-1470`, skipped once
`binary_ready` holds the host, `:1458`) calls `upload_ghostd` (`remote.rs:478-521`), whose `version_check`
(`remote.rs:450-455`) fails against a 0.1.4 binary, so it re-uploads its **own embedded 0.1.3 asset** over
it — a downgrade — and verifies it. From then on the old tab is talking to a 0.1.3 daemon and behaves like
`old | old`. Where that upload does not happen (it failed, or the host was already marked ready), the old
script's first act is still the version gate (`remote.rs:191-194`): `$($BIN --version)` ≠ the *app's*
version → prints "ghostd missing/stale —
reconnect to upload", **exit 1 before any attach** — which the pane reads as a failure and retries, never
as a 4. So the cell's outcome ("today's behaviour") stands; the mechanism is the asset version, not the
exit code. Two app versions alternating on one host therefore flip the cached binary's version back and
forth under the running panes — pre-existing (both sides key on the same string, by design), not
introduced here, and the reason the version must move in lockstep with the assets (§6).

The version check at the top of `attach_cmd` (`$BIN --version` vs `ghostd {CARGO_PKG_VERSION}`) is what
keeps the two sides in lockstep, and it is why **the version must not be bumped before the assets are
rebuilt** — a bump with a stale asset would make every durable pane refuse to attach
("ghostd missing/stale — reconnect to upload" forever).

## 4. Tests

`ghostd/tests/lifecycle.rs` (new file, 5 tests). Each test takes its own `GHOSTWAVE_STATE_DIR` under
`std::env::temp_dir()` and holds a **process-wide `Mutex`** while it does — the env var is global and
`set_var` is `unsafe` in edition 2024, so the safety comment goes on the lock. A `Drop` guard SIGKILLs
the pids it recorded and removes its directory. Binaries come from `env!("CARGO_BIN_EXE_ghostd")`.

| test | RED on `a91a1a8` | GREEN after |
|---|---|---|
| `a_new_session_does_not_replay_a_killed_ones_output` — new, attach-driver writes `echo MARKER`, kill, new, read `<state>/s.log` and one attaching client | log keeps the marker, client sees it (F1 measurement above) | log empty, client output has no marker |
| `new_recovers_a_wedged_daemon_and_leaves_one_daemon` — new, `SIGSTOP` the daemon, `new` again | old pid alive, second daemon binding | `new` exit 0, old pid dead, pidfile line 1 is the new pid |
| `a_session_that_ended_is_not_reported_as_missing` — attach a client, `ghostd kill` while attached | attach exits 1 | attach exits 4; `attach <no such name>` still exits 1 |
| `a_kill_leaves_no_state_behind` — new, kill | `<name>.log` survives | no `.sock`/`.pid`/`.log`; a later `new` works with an empty log |
| `a_busy_attach_is_not_reported_as_ended` — new; client A is a child `attach` whose stdin stays open (that is what makes the `client_tx` test at `main.rs:78` true), client B attaches | passes today (B exits 1) — a **pin, not a RED**: it exists so the exit-code refactor cannot quietly move busy onto 4 | B exits **1**, never 4; `<name>.pid` and `<name>.log` are byte-identical before and after, and A is still relaying (write a line to A's stdin, read it from its stdout) |

`ghostd/src/lib.rs` unit tests (2): `pidfile_names_reads_the_two_line_file` (two lines, one line,
garbage) and `state_files_are_removed_only_by_their_owner` (pidfile names 100; removal as 200 leaves both
files, as 100 removes both).

`src/remote.rs`: `StubRemote` (`remote.rs:1069-1105`) gains `attach_rc` and `new_rc` (its `attach`/`new`
arms currently `exit 0` unconditionally), and one new test
`a_pane_creates_the_session_only_when_attach_says_it_is_missing` asserts, for rc ∈ {1, 3} with `new`
succeeding: `record.new` exists and the final status is the second attach's; for rc ∈ {0, 4}: no create,
and the script's own status is 0 for 4. Its **busy-shape case** is the pin D1 asks for: `attach_rc = 1`
with `new_rc = 1` (exactly what `new` does when its probe answers `Healthy` — `main.rs:351`) must leave the
script's status **1**, so `remote.rs:601` auto-reconnects, and must not produce a status of 0. Two existing
textual assertions change: `remote.rs:880-883` (`exec` is gone; the create is now conditional on rc) and the
hostile-name test at `:1107-1126` (the stub's attach must exit 0 there, unchanged, and `injected` must
still not exist).

## 5. Verification (stage 3 runs these and pastes the real output)

```bash
export CARGO_TARGET_DIR=/var/build/ghostwave-t_6abf6154      # per card, never shared
# 1. baseline, measured on a91a1a8 BEFORE the diff, and pasted with the after-run:
grep -rh '^\s*#\[test\]' src/ | wc -l        # 266
grep -rh '^\s*#\[test\]' tests/ | wc -l      # 7   → 273 test functions
grep -rh '^\s*#\[test\]' ghostd/ | wc -l     # 0
# 2. app suite — expect base + 1 passed / 0 failed / 0 ignored (273 + the one new test);
#    the base number itself is taken from the run on a91a1a8 and pasted beside it
bash ~/.hermes/scripts/build_gate.sh nix-shell --run 'cargo test 2>&1 | tail -20'
# 3. daemon suite — expect 7 passed / 0 failed (5 lifecycle + 2 lib), 0 before
bash ~/.hermes/scripts/build_gate.sh nix-shell --run 'cd ghostd && cargo test 2>&1 | tail -20'
# 4. no new warnings
bash ~/.hermes/scripts/build_gate.sh nix-shell --run 'cargo clippy --all-targets 2>&1 | tail -20'
#    and, for the daemon:  cd ghostd && cargo clippy --all-targets
```

End-to-end, against a **native** build (`cd ghostd && cargo build` → `ghostd/target/debug/ghostd`), with
`GHOSTWAVE_STATE_DIR` in the scratch dir. Every assertion below is one of the measured blocks in §0,
re-run against the fixed binary; paste the raw output of each:

1. kill → `new` → an attaching client sees **nothing** of the dead session (F1).
2. wedged (`SIGSTOP`) → `new` → old daemon dead, exactly one daemon, a client can attach (F2/F3).
3. attached → `ghostd kill` → the attach process exits **4**, and the pane script (driven with a stub
   HOME holding the built binary) exits **0** without creating a session (F4/F7).
4. `exit` typed in the durable shell → no new daemon appears (F4b).
5. `kill -9` the daemon → `new` binds a fresh daemon and a client attaches (F6).
6. after 3–5: `ls $GHOSTWAVE_STATE_DIR` — no `.log`, no `.pid`, no `.sock` left behind.
7. busy: `new`, an attach held open, a second `attach` → the second exits **1** (not 4), the first still
   relays, and `<name>.pid`/`<name>.log` are unchanged; the C6 script run against that state exits **1**
   (the `new` it falls into dies with "already exists") so the pane retries, and **no** daemon or session was
   created.

**Never run any of this without `GHOSTWAVE_STATE_DIR` set.** Two of the owner's live sessions are running
on this host (`ghostwave-orac`, `ghostwave-death916orac` — visible in `ps`); a bare `ghostd kill-all`
would destroy them.

## 6. Delivery — what stage 3 does NOT deliver (and why that is a separate card)

The daemon that runs on a host is the **embedded static asset** (`include_bytes!("../assets/ghostd-…")`,
`remote.rs:46-49`), and the app only re-uploads when `$BIN --version` differs from its own
(`remote.rs:191-194`, `:450-455`). So every fix in `ghostd/src` is **inert on every host** until:

* both manifests go to `0.1.4` (`Cargo.toml:3`, `ghostd/Cargo.toml:3`), **in the same commit** as
* `assets/ghostd-x86_64` and `assets/ghostd-aarch64` rebuilt by `scripts/build-ghostd.sh both`
  (`scripts/build-ghostd.sh:1-30`), and the app rebuilt to embed them.

That cannot be done on orac, and the closest-looking workaround is a trap worth naming (stage-2 D4). The
script's NixOS path is a **hosted x86_64 1.86.0 toolchain**: `RUST_VERSION="1.86.0"`
(`scripts/build-ghostd.sh:21`), `nixos_setup` fetches and patchelf's `rustc`/`cargo` for
`x86_64-unknown-linux-gnu` (`:71-77`), and `nixos_build` copies `rust-std-1.86.0-<target>` into **that
toolchain's own sysroot** — `SYSROOT="$tc/rustc-1.86.0-x86_64-unknown-linux-gnu/rustc"` (`:61`), the copy at
`:98-101` — then links with `$SYSROOT/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld` (`:110`). None of
it can execute on `uname -m` = `aarch64`. The nix `rustc` here is **1.95.0**, measured in this repo:
`nix-shell --run 'rustc --version'` → `rustc 1.95.0 (59807616e 2026-04-14)`, sysroot
`/nix/store/8865lxjk610n0n0sjsgf11599gq37i3g-rustc-1.95.0`, whose `lib/rustlib` holds only
`aarch64-unknown-linux-gnu` and the wasm targets — **no** musl std. A `rust-std` is loadable only by the
`rustc` of the *same version*, so 1.86.0's tarballs are valid only inside the 1.86.0 toolchain the script
fetches itself; dropping them into the 1.95.0 nix sysroot cannot link. So stage 3 does **not** bump any
version and does **not** touch `assets/`: a bump with a stale asset bricks every durable pane (§3).

Stage 3 creates the follow-up card, `NEEDS-VULCAN:` rebuild the assets at 0.1.4 — one command on any
x86_64 host with rustup. It also records two **unverified** alternatives (do not trust them until measured;
each pairs a std with the rustc that loads it): for the **aarch64** asset on orac,
`nix-shell -p pkgsMusl.rustc pkgsMusl.cargo --run 'cd ghostd && cargo build --release'`; for the **x86_64**
asset, a `rust-std` matching the rustc it will load (as measured here that means
`rust-std-1.95.0-x86_64-unknown-linux-musl` with a 1.95.0 x86_64 rustc — never the script's 1.86.0 std into a
1.95.0 sysroot) plus `pkgsCross.musl64.stdenv.cc` as the linker.

**Stage 3's summary must say this plainly**: source fixed and verified; no host behaves differently until
that card lands.

## 7. Risks / traps

1. **Destroying the owner's live sessions.** `GHOSTWAVE_STATE_DIR` or nothing; `kill-all` only ever
   inside a scratch state dir. (§5.)
2. **Old daemon, new app** = today's behaviour, on purpose (§3). Do not "fix" that by message-grepping
   `attach`'s stderr: it couples the script to an English string.
3. **`bind` before `daemonize`** moves where the socket is created. It works because `daemonize` forks
   only (no exec, so `CLOEXEC` never fires) — but the first lifecycle test must prove a client can attach
   through it, not assume it.
4. **Truncating the log on `new`** is a real behaviour change: history is now only replayable while its
   daemon lives. That is the point of the card, but say it in PROGRESS.md — an `attach` to a *live*
   session still replays everything.
5. **The ssh hop is not verifiable here — for want of a key, not of a daemon** (stage-2 D2, re-measured by
   this seat). The assumption: `ssh -t … sh -c` returns the remote command's status as the pane's exit code,
   and `last_exit_code != 0` drives the reconnect pass (`remote.rs:600-601`). Measured on orac: sshd **does**
   listen — `ss -tln` → `LISTEN 0.0.0.0:22` and `[::]:22`; `ps` → `sshd: …openssh-10.5p1… [listener]`
   (root); `journalctl --follow -n 0 _SYSTEMD_UNIT=sshd.service` running. The blocker is authentication:
   `ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new localhost true` →
   `death916@localhost: Permission denied (publickey).`, rc 255 — publickey only — and
   `~/.ssh/authorized_keys` does not exist (`~/.ssh` holds only `hermes_ed25519`, `hermes_ed25519.pub`,
   `known_hosts`, `agent/`). **Stage 3 runs that probe first.** If it still fails, stage 3 states the
   assumption and marks the end-to-end claim `NEEDS-OWNER-VERIFY` with exactly this reason ("no authorized
   key for localhost; sshd listens on :22, publickey-only"), plus the one-line owner action that would make
   it verifiable here: append `~/.ssh/hermes_ed25519.pub` to `~/.ssh/authorized_keys`. The sentence "no sshd
   listens on orac" is false and must not reach C7's journal or `PROGRESS.md`.
6. **Parallel tests and the env var**: one `GHOSTWAVE_STATE_DIR` per test, a process-wide mutex around
   it, `unsafe { env::set_var }` with a safety comment (edition 2024).
7. **Two-line pidfile readers**: `read_pidfile` is the only reader; do not leave `cmd_kill`'s inline parse
   (`main.rs:535-540`) duplicated after the refactor.
8. **`busy` is exit 1 on purpose** (D1; the reasoning is in C5). Giving it 4 would hand a *live* session the
   fate of an ended one — script exit 0 → `Manual`, zero retries — where today the pane probe-guards its way
   into the existing retry loop (bounded by `reconnect_attempts` = 5). If "attached elsewhere" should ever be
   visible, it needs a distinct code **and** a script branch that retries without creating: its own card, not
   a quiet change here. Wire codes are asset-locked (§6), so this decision cannot be revisited cheaply after
   the 0.1.4 rebuild. Held by the `a_busy_attach_is_not_reported_as_ended` lifecycle test and the busy-shape
   case of the app test (§4).

## 8. NOT doing (explicit)

* **No version bump, no asset rebuild** on this card (§6) — the follow-up card owns them.
* **F5** (a probe counts as an attach): needs a new protocol verb plus a version handshake to be
  version-safe; a safeguard erosion, not one of the reported symptoms. Own card.
* **The kill toast / exit status**: making "Killed remote session" truthful needs the ssh child's outcome
  carried into the tick loop (`spawn_kill` is fire-and-forget, `kill_cmd` ends with `true`,
  `remote.rs:236-241`). Own card.
* **Naming sessions** (so two durable sessions can exist on one host). The name is derived from the host
  on purpose (`term::remote_session`); this card makes *the* session on a host recoverable, it does not
  add a second one.
* **`pkill` sweeping a daemon that has no pidfile at all** from the CLI. After C3 a live daemon always
  owns its pidfile, so this is only reachable for daemons started by the *old* binary; the app's kill path
  already sweeps them (`kill_pattern`).
* **A distinct "attached elsewhere" exit code for `busy`** (§2 C5, §7.8): busy keeps exit 1 and the pane's
  existing retry, and no message is added for it. Making the overlap visible, or retrying explicitly on a
  distinct code, is its own card.
* No touch to the pty/term/search subsystems, no keymap or palette changes, no UI.

## 9. Ordered work items for stage 3

1. `ghostd/src/lib.rs`: `read_pidfile` / `pidfile_names` / `remove_state_if_owned` / `write_pidfile`, the
   three exit-code constants, and the rewritten `recover_session` (C2, C3, C5) + the two unit tests.
2. `ghostd/src/main.rs`: `cmd_new` (probe → recover-or-die → truncate log → `bind_listener` → daemonize),
   accept-loop cleanup and pidfile write through the new helpers, `cmd_attach`'s exit codes (1/3/4 — the
   relay distinguishes them by whether `OK\n` was seen, and busy stays **1** with no new message), `cmd_kill`
   (verify death, owned removal, log removal, no-pidfile rule) (C1–C5).
3. `ghostd/tests/lifecycle.rs` — the five tests (C2–C5 plus the busy pin); run `cd ghostd && cargo test`
   through the gate.
4. `src/remote.rs`: the new `attach_cmd` script + doc comment, `StubRemote`'s `attach_rc`/`new_rc`, the new
   test (including its busy-shape case), and the two existing assertions (C6).
5. `cargo test` + `cargo clippy --all-targets` for both crates through the build gate; paste the counts.
6. The seven end-to-end checks of §5 against `ghostd/target/debug/ghostd`; paste the raw output.
7. `PROGRESS.md` entry (C7), then commit, push the branch with `fleet_push.sh`, open the PR, create the
   `NEEDS-VULCAN:` asset follow-up card, and hand stage 4 to `review`.

## 10. What stage 2 has to judge

1. **Is the root cause right?** F1/F2/F3/F4/F6 are reproduced in §0 with the code anchor beside each one.
   The load-bearing claim is F3: *any* daemon deletes *any* daemon's state files, which is what leaves a
   live daemon with no `.pid`/`.sock` (measured). Challenge it if C3 does not actually close it.
2. **Is C4 safe?** binding before `daemonize` is the one structural change; the plan gives its reason
   (F6's silent bind failure) and its only evidence requirement (a lifecycle test that attaches).
3. **Is C5/C6's contract right** — 1 keeps its old meaning so an old daemon is not broken *and* stays the
   code for `busy`, 4 maps to exit 0 in the script because `remote.rs:601` treats a clean exit as "do not
   reconnect", and no `app.rs` change is needed? Is any path left where a killed session still gets
   re-created, and is any path left where a *live* session stops retrying?
4. **Is the scope split honest** — source now, assets by a `NEEDS-VULCAN:` card, and a summary that says
   no host changes behaviour until then?
5. **Are the numbers right** — 273 → 274 in the app, 0 → 7 in `ghostd` (5 lifecycle + 2 lib), and are the
   RED expectations for all seven new tests actually red on `a91a1a8` (the busy pin is the one exception: it
   guards a status that must *stay* 1, so it passes on `a91a1a8` too and is labelled as a pin)?


## kill a durable remote session for good — bounded replay, no resurrection

surface: files=12 lines=~470 new_deps=no

Stage 1 PLAN for job `t_c230fb14`. Re-verified against `wt/kill-durable-session-final`
(`2128be3`, `= origin/master`), not against the card text. This section plans **S1 only
(D1–D5: kill is final and kill is reachable)**; D6 (bounded replay + responsive ingest) is
planned by its own S2 card, created from this one.

### 0. Premises — re-checked on the branch

| # | Card premise | Reality on `2128be3` |
|---|---|---|
| 1 | `attach_cmd` runs `new` on exit 1/3, `exit 0` on 4 | **Confirmed**, `src/remote.rs:201-215`. No branch reads any other status; `5` would fall through `exit $rc` and look like a failure. |
| 2 | `reconnect_pass` retries any exited+`Idle` remote pane with non-zero exit | **Confirmed**, `src/remote.rs:597-672`; `remote_pending_pane` (`:582`) keeps the clock running for anything `exited` or not-`Idle`. |
| 3 | `kill_remote_pane` only calls `spawn_kill` | **Confirmed**, `src/app.rs:1271-1281`: no `ReconnectState`, no child teardown, no killed marker. |
| 4 | `k` only works when already disconnected | **Confirmed**, `src/input.rs:116-130` returns early unless `remote_pane_disconnected()`, which is `pane.rs:315` (`remote.is_some() && exited.is_some()`). The palette verb `KillRemoteSession` (`input.rs:543` → `app.rs:1286`) is *not* gated, but it needs the palette to be openable, i.e. a key event, which is exactly what queues behind a flood. |
| 5 | replay is the whole ring log, unbounded at the front end | **Confirmed**, `ghostd/src/main.rs:210-224` (whole file), `src/pty_bridge.rs:52` `fmpsc::unbounded`, `COALESCE_CAP` 256 KiB per message. S2. |
| 6 | `cmd_kill` itself is sound | **Confirmed**, `ghostd/src/main.rs:578-626`. It is the right place to append the tombstone. |
| 7 | `ReconnectState` is `{Idle, Waiting, Manual}` | **Confirmed**, `src/term.rs:158-167`. |
| 8 | `RemoteConfig` unchanged | **Confirmed**, `src/config.rs:47`. This plan adds no key. |

Two things the card did not state, both load-bearing for stage 3:

* **An existing lifecycle test pins the behaviour we are changing.**
  `ghostd/tests/lifecycle.rs::a_kill_leaves_no_state_behind` (`:389`) asserts
  `ghostd new k` **succeeds** immediately after `ghostd kill k`. After D2 that is a
  refusal, so this test must be *rewritten* (kill → `new` refused → `unkill` → `new`
  works → the reused name still starts with an empty log) rather than left green by
  weakening the tombstone.
* **`respawn_waiting` (`src/app.rs:1549`) is reached only from `drain_remote_uploads(ok)`,
  and the only panes it can see are panes a *user action* put into `Waiting`**
  (`connect_remote_pane`, `connect_durable_ssh`). `reconnect_pass` never calls it — it
  respawns waiting panes itself once the host is ready. So the explicit (unkill-first)
  respawn can be used there without turning auto-reconnect into a resurrect path.

### 1. What changes, file by file

**`ghostd/src/lib.rs`** — the tombstone's vocabulary, shared by the CLI and any host.

* `pub const ATTACH_KILLED: i32 = 5;` documented as *terminal*: "the session is absent
  **and** the name carries a kill tombstone; a caller must not create the session".
* `pub const KILL_SUPERSEDED: i32 = 6;` documented as *not a failure*: "the daemon this
  `kill` named is gone, but another daemon now owns the name — the client must not sweep
  by pattern". Read only by `kill_cmd` (§1, `src/remote.rs`); an old daemon never returns
  it, so the shell's behaviour against one is unchanged.
* `pub fn killed_path(name: &str) -> PathBuf` — `state_dir().join(format!("{name}.killed"))`.
  Same `state_dir()` the socket, pidfile and log already live in, so `ghostd` and the
  app agree by construction: **the app never reads it**, it only learns the state from
  exit code `5`.
* `pub fn is_killed(name: &str) -> bool` — existence of `killed_path`. The *presence* is
  the whole semantic; the body is diagnostic only.
* `pub fn write_tombstone(name: &str, daemon: Pid)` — writes
  `killed <unix_secs> <daemon pid>\n` through `<name>.killed.tmp` + `rename`, the same
  atomic-write rule `write_pidfile` already uses, so a reader never sees a half file.
* `pub fn clear_tombstone(name: &str)` — removes `killed_path` if present; idempotent.
* Unit tests: write→`is_killed` true, body parses as `<secs> <pid>`, `clear`→false,
  clear on a name that was never killed does nothing and creates nothing.

**`ghostd/src/main.rs`** — the ordering that makes a kill final.

* `cmd_kill(name)` becomes, in this exact order:
  1. **No pidfile**: if the socket still answers, exit `1` with the existing
     "kill it by hand" message and write **no** tombstone — a daemon we cannot name is
     not a daemon we may declare dead. Otherwise remove the stale socket, then
     `write_tombstone(name, Pid::from_raw(0))` is **not** what happens: use the
     daemon-less variant `write_tombstone_none(name)` (a `None` pid renders `0`, which
     no signal path can mistake for an owner — `parse_pid` already refuses `0`). Print
     `ghostd: no live session '<name>'; it stays killed until 'ghostd unkill <name>'`
     and exit `0`. (Changing this from 1 to 0 stays safe now that `kill_cmd` *reads*
     the status: 0 is the sweep status, and an orphan hunt is exactly what this
     branch wants — there is no daemon left to protect.)
  2. SIGTERM → 3 s poll → SIGKILL → poll, **unchanged**.
  3. `kill_child_group(child)`, **unchanged**.
  4. If the daemon survived: exit `1`, message unchanged, **no tombstone, no state
     removal** (a live session must not be marked dead). `kill_cmd` still sweeps on
     this status — an orphan is exactly what the sweep is for.
  5. `successor = !remove_state_if_owned(name, daemon) && read_pidfile(name).is_some()`
     — unchanged, **plus one re-read**: immediately before the tombstone write the
     pidfile is read again, and a pidfile that is not `daemon`'s also sets
     `successor` (a `new` can bind in the gap between the removal and the write).
     If `successor`: **no** log removal, **no** tombstone,
     `println!("ghostd: '{name}' was killed; another daemon now owns it")` and
     `exit(KILL_SUPERSEDED)` — that status is what makes `kill_cmd` skip its sweep
     (§1, `src/remote.rs`). Otherwise: remove the log, then
     `write_tombstone(name, daemon)`.
     **The ordering claim is weaker than the round-1 plan asserted, and this plan
     states it instead**: between `remove_state_if_owned` and the tombstone write a
     name is briefly neither killable (no socket/pidfile) nor blocked (no tombstone) —
     the mandated order *creates* that instant. It is therefore **reported** (exit 6)
     rather than assumed away, and the residual check-then-act gap after the last
     ownership read is named in §4 and referred to stage 3, not declared closed.
  6. `println!("ghostd: killed '{name}'")`, `exit(0)` — the status that lets the shell
     sweep.
* `cmd_new(name, cmd, log_cap, first_attach_secs, force)`:
  * after the name check: `if is_killed(name) && !force` → `die("session '<name>' was
    killed — 'ghostd unkill <name>' to create it again (or 'ghostd new --force')")`.
    Exit is `1` (`die`) and the message says what to do; **never** a silent recreate.
  * the probe (`Healthy` / `Unresponsive` / `NoSession` recovery) runs **unchanged and
    before** any tombstone clearing, so `--force` cannot preempt a live session: a
    healthy daemon still dies with "already exists", a wedged one is still recovered.
  * `let listener = bind_listener(…)`; **then** `if force { clear_tombstone(name) }`;
    then `daemonize()`. Clearing last means a bind failure (the realistic failure)
    leaves the tombstone in place instead of un-killing the name by accident.
* `cmd_attach(name)`: `connect_with_retry` fails → `if is_killed(name)` print
  `ghostd: session '<name>' was killed — 'ghostd unkill <name>' to create it again`
  and `exit(ATTACH_KILLED)`, else the existing `exit(ATTACH_NO_SESSION)`.
* New `cmd_unkill(name)`: name check, `clear_tombstone(name)`, then
  `println!("ghostd: '{name}' may be created again")`, exit `0` whether or not a
  tombstone was there (idempotent, so the attach script can call it blindly).
* `usage()`: add `ghostd unkill <name>`, `new --force`, and the `5` exit code to the
  contract text.
* `main()`: parse `--force` anywhere in the `new` argument list (before the name),
  and dispatch `"unkill"`.

**`ghostd/tests/lifecycle.rs`** — the daemon's half, end to end:

* `a_killed_session_reports_killed_and_cannot_be_recreated`: new → attach → kill →
  `attach` exits **5** and its stderr names `unkill`; `new` exits non-zero and its
  stderr names `unkill`; `<name>.killed` exists; `list` does not show the name.
* `a_kill_leaves_no_state_behind` (rewritten, see §0): kill → `new` refused →
  `unkill` → `new` succeeds → the reused name still starts with an empty log.
* `new_force_recreates_a_killed_name`: kill → `new --force` exits 0 → attach works.
* `a_kill_of_an_unknown_name_tombstones_it`: `kill no-such` exits 0, `.killed`
  exists, `new no-such` is refused, `unkill` then `new` works.
* `an_unkill_with_nothing_killed_is_a_no_op`: exit 0, no files created.

**`src/remote.rs`** — the line that ends the loop.

* `fn attach_script(session: &str, explicit: bool) -> String` becomes the single script
  body; `pub fn attach_cmd(session)` = `attach_script(session, false)`,
  `pub fn attach_cmd_explicit(session)` = `attach_script(session, true)`, both wrapped
  the same `sh -c` + `sq`. The script:
  * version check (unchanged, first);
  * `if [ <explicit> ]; then "$BIN" unkill <session> >/dev/null 2>&1 || true; fi;` —
    **only** in the explicit variant, after the version check so a stale binary cannot
    fake an unkill;
  * `"$BIN" attach <session>; rc=$?;`
  * `if [ $rc -eq 1 ] || [ $rc -eq 3 ]; then … new … attach …; fi;` (unchanged);
  * `if [ $rc -eq 4 ] || [ $rc -eq 5 ]; then exit 0; fi;` ← **D3**; `exit $rc` last.
* `pub fn attach_argv_explicit(host, session)` mirrors `attach_argv` with
  `attach_cmd_explicit`. `attach_argv` is untouched for plain `ssh` panes (D7).
* Doc comments on both entry points: 1 = no session *and* busy, 3 = wedged, 4 = ended,
  5 = killed, and that 5 is terminal so a killed session is never rebuilt by an
  automatic path; the explicit variant is the only one that clears the tombstone.
* `remote_pending_pane` (and therefore `pending`): add the `Off` exclusion —
  `remote.is_some() && reconnect != Off && (exited.is_some() || reconnect != Idle)`.
  A killed pane owes the clock nothing (no busy-spin, no `Slow` tick forever).
* `reconnect_pass`: after the `remote.is_none()` continue, `if pane.term.reconnect ==
  ReconnectState::Off { continue; }` — **before** the Idle→Waiting transition, so it
  spends no attempt and never respawns.
* `kill_cmd`'s sweep stops being unconditional — **review finding 2**. The script keeps
  the pidfile kill first and *reads its status*:

  ```
  BIN="$HOME/.cache/ghostwave/ghostd-$(uname -m)"; [ -x "$BIN" ] || { echo ...; exit 1; }
  "$BIN" kill <session> 2>&1; krc=$?
  if [ $krc -eq 6 ]; then :; else pkill -9 -f <pattern> 2>/dev/null || true; fi
  true
  ```

  The sweep therefore runs on **every** path except a reported successor: it still runs
  in the no-pidfile/orphan branch (status 0 + tombstone) and on the survived-SIGKILL
  path (status 1), and an old daemon never returns 6, so its behaviour is unchanged.
  Doc comment states why the status matters: the anchored sweep exists for *a daemon
  whose pidfile is already gone* (`kill_pattern`, `remote.rs:217-229`), while
  `daemonize` is fork+setsid+fork with **no exec** (`ghostd/src/lib.rs:431-454`), so a
  freshly bound successor's command line still matches the pattern — sweeping it would
  SIGKILL a session the user just started and leave its `.sock`/`.pid` behind with no
  tombstone.
* Tests: the script-shape tests (`:~1150-1250`) gain a `5` case (exit 0, no `new`), a
  "1 and 3 still run `new`" assertion, a "4 still exits 0" assertion, and a pair
  asserting `attach_cmd` contains **no** `unkill` while `attach_cmd_explicit` runs
  `unkill` **before** `attach` (index comparison, not just containment).
  **The existing pattern test `the_kill_command_escalates_and_anchors_its_orphan_sweep`
  (`remote.rs:941-960`) changes with the script**: its "contains `pkill -9 -f <pattern>`"
  assertion becomes an assertion on the *shape* — `krc=$?` and `[ $krc -eq 6 ]` appear
  before the `pkill`, and the sweep sits in the `else` arm — because containment alone
  would pass on a sweep that is no longer conditional. **New test
  `a_successor_report_skips_the_sweep`**: run the generated script with a stub `$BIN`
  that exits 6, with a stub `pkill` earlier on `PATH` that appends its argv to a file →
  the file is empty; with `$BIN` exiting 0 and again with 1 → `pkill` was invoked with
  the anchored pattern. That is the pin for "a successor is never shot".

**`src/term.rs`** — **D1: a new `ReconnectState::Off` variant** (not a side flag: the
enum is matched exhaustively in four places, so a variant makes every site decide, and
it cannot be forgotten in a `Default`/reset path the way a bool can).

```rust
/// The user killed this binding. No automatic path may reconnect or respawn it;
/// only an explicit connect (`Enter`, `ds <host>`) resets it to `Idle`.
Off,
```
`start_child` already sets `Idle`, so every explicit connect clears `Off` for free.
No other change in this file.

**`src/pane.rs`** — two small methods, no behaviour change elsewhere.

* `pub fn kill_remote_child(&mut self)` — `pty_rx = None; pty = None; child = None;`
  (`Pty::Child::drop` is the bounded SIGHUP→SIGKILL reap at `src/pty.rs:264`, so this
  cannot hang the UI thread), then `exited = Some("killed (remote session)")`,
  `last_exit_code = Some(0)`, `reconnect = ReconnectState::Off`, `dirty = true`.
  **`Some(0)` is not a guard, and no test may lean on it** (review finding 4): dropping
  `pty_rx` makes the reader fail, the bridge posts `BridgeMsg::Exited("pty closed")`
  (`pty_bridge.rs:96`) → `Message::Exited` (`main.rs:264`) → `pane.exited()` →
  `child.poll_reap()` with `child == None` → `None` (`pane.rs:349-352`), so
  `reconnect_pass` reads `unwrap_or(255)` (`remote.rs:611`) on the very next tick and
  would retry. It is set because it is the honest status of the child we just dropped,
  not because it stops anything. **`Off` is the only real guard** — and it holds,
  because nothing in production writes `Idle` except `start_child` (`term.rs:668`).
  Tests assert `Off` plus "no reconnect attempt spent", never `last_exit_code`.
* `pub fn respawn_remote_with(&mut self, program: &str, args: &[String]) -> bool` —
  swaps `program`/`args`, calls `respawn_remote()`, restores the canonical
  `program`/`args` **before returning**, so the explicit argv can never reach
  `session::save` and be replayed by a later auto-reconnect (D7: session file format
  untouched).
* `remote_disconnected()` stays as it is (`exited.is_some()`), so the dead-pane key
  table still works on a killed pane.

**`src/app.rs`** — **D4 and the explicit connect**.

* `kill_remote_pane(tab, pane) -> bool`: after the `binding_is_valid` refusal,
  * lock the pane, `kill_remote_child()` — `Off` is set **before** the ssh kill is
    spawned, so no `reconnect_pass` tick can race the kill and no local attach child is
    left orphaned;
  * `spawn_kill(…)`;
  * toast `"killed {session} on {host} — Enter reconnects"` (or, when `spawn_kill`
    returns false, the existing refusal toast).
  The pane stays as a killed pane; only `Enter` revives it.
* `kill_active_remote_pane()` keeps closing the pane after a successful spawn (D4
  allows it) and its toast says so.
* `stop_remote_reconnect()` gains **one guard: `if reconnect == Off { return; }`, no
  toast** — **review finding 5, decided here**: `Esc` on a killed pane is a **no-op,
  not a downgrade**. Left as it is, `remote_dead_key` (`input.rs:116-130`, which keeps
  `Esc`) would route it here and this function would silently write `Manual`
  (`app.rs:1359-1364`), dropping the `pane_canvas` "killed (Enter reconnect)" arm
  (`pane_canvas.rs:126-139`) and falsifying `Off`'s own doc ("only an explicit connect
  resets it to `Idle`"). No resurrection either way (`Manual` never retries), but the
  pane would stop telling the user it was killed. The guard sits in this function
  rather than in the key table so no future caller can reintroduce the downgrade.
* `connect_remote_pane(tab, pane)`: clears `Off` and uses the explicit argv —
  `let argv = remote::attach_argv_explicit(&host, &session); let (program, args) =
  self.ssh.pane_command(&argv); guard.respawn_remote_with(&program, &args)` (via the
  ssh seam, so no unit test dials a host). On `respawn` failure it falls back to
  `Manual` exactly as now.
* `respawn_waiting(host)`: same explicit respawn (justified in §0 — every pane in that
  state got there from a user action).
* Tests: killing a **connected** remote pane sets `Off`, `exited`, drops the child, and
  spends no reconnect attempt across three `reconnect_pass` calls; `Enter` after a kill
  clears `Off` and spawns the explicit command (assert the recorded argv carries
  `attach_cmd_explicit`); a killed pane leaves `remote::pending()` false; and
  **`stop_remote_reconnect` on a killed pane leaves `reconnect == Off`** (with the
  canvas still offering "killed (Enter reconnect)"), while on a `Waiting` pane it still
  drops to `Manual` — the pin for finding 5.

**`src/input.rs`** — D5. `remote_dead_key` keeps `k`/`Enter` exactly as they are, and keeps
`Esc` too — the `Off` guard in `stop_remote_reconnect` (§1, `src/app.rs`) is what makes `Esc`
a no-op on a killed pane. Add one test: with a *connected* remote pane, `Ctrl+Shift+K` kills
it (via the recording ssh double) — i.e. the kill no longer needs the pane to be dead or the
palette to be open. And state the known-and-accepted routing: on a **dead** pane
`remote_dead_key` returns `true` for **every** key (`input.rs:51`, before `keymap::handle`),
so `Ctrl+Shift+K` is swallowed there too — that is why `k` stays in the dead-pane table, and
with the chord working on a live pane **D5 is still met**.

**`src/keymap.rs`** — D5's dedicated chord. `Ctrl+Shift+K` is unbound on the branch
(`ctrl(k,m,K)` → `ClearTerminal` requires *no* shift, so
`mods_match` keeps them distinct; `Ctrl+Shift+P/C/V/D/W/T` are taken, `K` is not).
Add to `global_binds`, next to the other `ctrl_shift` arms:
`_ if ctrl_shift(k, m, K) => Action::KillRemoteSession,`
plus a keymap test that `Ctrl+Shift+K` yields that action and `Ctrl+K` still yields
`ClearTerminal`.

**`src/palette.rs`** — the existing verb gains its chord in the label:
`PaletteItem::new("Kill Remote Session", "Session", Some("Ctrl+Shift+K"), KillRemoteSession)`.
No gating change is needed: `kill_active_remote_pane` is already reachable for a
connected pane; D5 is about not needing the palette at all.

**`src/pane_canvas.rs`** — `remote_status` gets one arm before the `(_, true)` arm:
`(ReconnectState::Off, _) => Some(format!("ssh {host} — killed (Enter reconnect)"))`,
so a killed pane says so instead of reusing the "disconnected" line.

**`PROGRESS.md`** — one entry for the job (the repo's convention), one line.

### 2. How it is verified

**Run everything from the CODE card's own worktree** — `$HERMES_KANBAN_WORKSPACE`, with
`wt/kill-durable-session-final` checked out — and never from another card's worktree or a
`/var/build/.../t_<someone-else>` tree: stage 3's changes exist only in its own checkout, so
a gate run elsewhere tests a tree that has none of them. Use the repo's own `shell.nix`, and
**`CARGO_TARGET_DIR=/var/build/ghostwave-<your card id>`** (per card, never shared, never the
worktree), with every compile through the build gate:

```
CARGO_TARGET_DIR=/var/build/ghostwave-<your card id> \
  nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo test"
# expected: all root-crate unit+integration tests pass, including the new
# src/remote.rs script tests, src/keymap.rs, src/app.rs and src/input.rs ones.

CARGO_TARGET_DIR=/var/build/ghostwave-<your card id> \
  nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo test --manifest-path ghostd/Cargo.toml"
# expected: ghostd lib unit tests (incl. the new tombstone test) and all
# ghostd/tests/lifecycle.rs tests pass, incl. the new ones and the rewritten kill test.

CARGO_TARGET_DIR=/var/build/ghostwave-<your card id> \
  nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo clippy --all-targets"
CARGO_TARGET_DIR=/var/build/ghostwave-<your card id> \
  nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo clippy --all-targets --manifest-path ghostd/Cargo.toml"
# expected: no warnings introduced by this diff.
```
`rc 3` from the gate = another build holds the lock → comment and `kanban_block(kind=
"transient")`, do **not** compile. `rc 4` = RAM floor → retry once, then block. Both
target dirs are per-card, under `/var/build`, never the worktree.

Targeted runs, for fast iteration and for the card's evidence:
```
… cargo test --lib -- remote::        # script shape + exit-code mapping
… cargo test --lib -- keymap::        # the new chord
… cargo test --lib -- remote_kill     # app/input kill-path tests
… cargo test --manifest-path ghostd/Cargo.toml --test lifecycle
```

**The manual end-to-end check that actually runs on orac** (no GUI, no real ssh: the
daemon binary driven directly, in a throwaway `HOME` so the real cache and
`~/.local/share/ghostwave` are never touched):

```bash
H=/var/build/ghostwave-<your card id>/manual-home
# state_dir() honours GHOSTWAVE_STATE_DIR (ghostd/src/lib.rs:262-269) — left set, the
# ~/.local/share/ghostwave assertion below would be about a directory nothing wrote.
unset GHOSTWAVE_STATE_DIR
rm -rf "$H"; mkdir -p "$H/.cache/ghostwave"
cp /var/build/ghostwave-<your card id>/debug/ghostd "$H/.cache/ghostwave/ghostd-aarch64"
export HOME=$H; BIN=$H/.cache/ghostwave/ghostd-aarch64
$BIN new demo;                        # exit 0
$BIN attach demo & sleep 1; kill %1   # bash job spec — run this block under bash, not sh
$BIN kill demo                        # exit 0, "ghostd: killed 'demo'"
ls "$H/.local/share/ghostwave"        # demo.killed present; no .sock/.pid/.log
for i in 1 2 3; do                    # ≥2 reconnect windows
  $BIN attach demo; echo "attach rc=$?"   # rc=5 every time, never 1, never a new daemon
  $BIN list; echo "list rc=$?"            # empty: nothing recreated
  sleep 3
done
$BIN new demo;   echo "new rc=$?"     # non-zero, stderr names unkill
$BIN new --force demo; echo "force rc=$?"  # 0 — the explicit override works
$BIN kill demo; $BIN unkill demo; $BIN new demo   # 0 — the explicit-connect path works

# the successor case (finding 2) is NOT hand-reproducible: it needs a `new` to bind in the
# gap between `kill`'s state removal and its tombstone write. It is covered by the new
# `a_successor_report_skips_the_sweep` test; a manual probe would be racy by construction and
# is not claimed here.
```
The **only** half not exercised on orac is an iced window over a real ssh connection;
the pane-level behaviour is covered by the unit tests through the `SshRunner` seam, and
the real two-window check is recorded as `NEEDS-VULCAN:` in the stage-3 summary and on a
follow-up card, not claimed as done here.

### 3. Scope edges

Smallest honest scope: the eleven source files above, plus `PROGRESS.md`. Explicitly
**not** done in S1:

* **D6** — the daemon still replays the whole log and the front end still pushes it
  through an unbounded channel. Consequence, stated up front: after S1 a **kill is
  reachable** (no `remote_pane_disconnected` gate, no palette needed) but on a pane that
  is mid-flood the chord still waits for the queue to drain. That is S2's job and the
  reason S2 exists; it must not be claimed as fixed by S1.
* No replay resume offset, no multiplexing, no `[remote]` config key, no change to plain
  `ssh <host>` panes, no change to the session-file format (the `Off` state is runtime
  only; a restored pane still comes back `Manual` and disconnected, as the existing
  `ui_session.rs:604` test pins).
* No change to `ghostd kill`'s signal ladder or to `recover_session`.
* No upstream touch, no `master` push, no PR, no runtime cap.

**And the honest boundary above all of them — S1 is source-only (review finding 1).** Every
`ghostd/` change in §1 does nothing on any host until a **separate `NEEDS-VULCAN:` card**
rebuilds **both** embedded assets (`scripts/build-ghostd.sh both`) and **then** moves **both**
manifests to `0.1.4` — in that order, never the reverse (§5). `assets/` is already stale:
last built at `6ebd0cb` (2026-08-19) while `ghostd/src/` moved on at `1bf02ea`, `d57b0de`,
`6d82359` and `72e9695` with no bump; and `upload_ghostd` **skips the upload** whenever the
host's `$BIN --version` already equals the app's (`version_check`, `remote.rs:467-472`; the
skip at `:517-520`). So today every host keeps its 0.1.3 daemon, `attach` returns 1 and its
`new` recreates — the reported symptom persists there. S1 therefore makes **no `Cargo.toml`
and no `assets/` edit**: the app half (kill reachable, `Off`, `5 → exit 0`, conditional sweep)
is real on orac as soon as it lands, the daemon half (tombstone, `unkill`, `--force`, `6`) is
not — and the stage-3 summary must say so in exactly those words.

### 4. Risks and unknowns, each with the check that resolves it

| Risk | Check that settles it |
|---|---|
| **Where the tombstone lives.** If the app ever needed to read it, two clients could disagree on `state_dir`. | It is only ever read by `ghostd`, from the same `state_dir()` as the socket/pidfile/log, and the app learns the state solely from exit `5`. Check: `grep -rn "killed_path\|is_killed" src/` must find **no** hit outside `ghostd/`. |
| **An old daemon without `ATTACH_KILLED`.** It returns `1`, which still means "create me". | **Two old daemons, and only one is covered by S1.** (a) A daemon from this tree's *previous* build is caught by `new`'s tombstone refusal, so `1 → new (refused) → exit 1` cannot resurrect — it only burns reconnect attempts. (b) A **stale same-version** daemon — what every host actually runs today — is **not** covered: `version_check` (`remote.rs:467-472`) passes because both crates are still `0.1.3`, so `upload_ghostd` skips, `attach` runs against a daemon with no tombstone code, returns 1, and the script's `new` recreates the session. **The round-1 wording ("attach and `new` are always the same, new, binary") was wrong** and is replaced by §3's boundary: S1 changes no host's behaviour until the `NEEDS-VULCAN:` asset rebuild at 0.1.4. Check: a lifecycle test that asserts `new` refuses **without** consulting `attach` at all. |
| **Tombstone written before the state is gone** would let a window exist where neither the kill nor the recreate is blocked. | The window exists and **S1 does not claim otherwise**: the order is fixed (kill → verify death → remove state → remove log → tombstone), so between the removal and the write a name is briefly neither killable nor blocked. What S1 changes is that a `new` landing in it is **detected** (pidfile re-read → exit `6` → no sweep → no tombstone, §1) rather than shot and tombstoned. Check: the lifecycle test asserts `.killed` exists **and** `.sock`/`.pid`/`.log` do not after one `kill`; the detection has its own test. |
| **`pkill -9 -f` sweeping a successor.** `kill_cmd` kills then sweeps by pattern. | **The window is real today and wide** (review finding 2): `cmd_kill` removes state → removes log → writes the tombstone, so a concurrent `new`/`attach_cmd` landing in that gap sees `NoSession`, binds, and `daemonize` (fork+setsid+fork, **no exec**, `ghostd/src/lib.rs:431-454`) leaves an argv that still matches `kill_pattern` (`remote.rs:227-229`) — the following `pkill -9` SIGKILLs the session the user just started, leaving `.sock`/`.pid` with no tombstone. S1 makes the sweep **conditional**: `cmd_kill` re-reads the pidfile and exits `6` when another daemon owns the name, and `kill_cmd` skips `pkill` on `6` only (§1). That closes the reported path; it does **not** close the check-then-act gap between the last ownership read and the remote `pkill` (~one ssh round-trip), and this plan says so explicitly rather than asserting it closed: fully closing it needs a lock file, which is out of S1's scope and **referred to stage 3** — stage 3 must not describe the window as closed either. Check: the updated `the_kill_command_escalates_and_anchors_its_orphan_sweep` (`remote.rs:941-960`) plus `a_successor_report_skips_the_sweep`. |
| **`--force` short-circuiting the probe**, i.e. clearing a live session's name. | Clear happens after `bind_listener` succeeds, so a healthy/wedged daemon is still handled first. Check: lifecycle test `new --force` against a **live** session exits non-zero with "already exists", and no tombstone is created. |
| **`Off` making the UI stop ticking while a pane still needs the user.** | `remote_pending_pane` excludes `Off`, so no busy-spin; the pane's own `exited` label and `Enter` handler are not tick-driven. Check: an app test asserting `remote::pending()` is false with a killed pane, and that `Enter` (a key event, not a tick) still revives it. |
| **The explicit argv leaking into the saved session**, which would make every later auto-reconnect run `unkill`. | `respawn_remote_with` restores `program`/`args` before returning, and `session::save` reads them afterwards. Check: a test that respawns explicitly and then asserts the pane's `program`/`args` equal `remote::attach_argv(...)`; plus the existing session round-trip test stays green. |
| **Two crates, one `CARGO_TARGET_DIR`.** | Root and `ghostd` are separate packages (no workspace); using one target dir for both is what the card's gate line does. If it produces a stale-artefact oddity, give `ghostd` its own subdirectory — a change to the command, not to the plan. |

### 5. What stage 3 (CODE) must do, in order

1. `ghostd/src/lib.rs`: `ATTACH_KILLED`, `KILL_SUPERSEDED`, `killed_path`/`is_killed`/`write_tombstone`
   (+ the no-daemon variant)/`clear_tombstone`, and the one unit test.
2. `ghostd/src/main.rs`: `cmd_kill` ordering **with the successor report (`6`) and the
   pidfile re-read before the tombstone**, `cmd_new --force` refusal/clear, `cmd_attach`
   exit 5, `cmd_unkill`, usage and argument parsing.
3. `ghostd/tests/lifecycle.rs`: the four new tests and the rewrite of
   `a_kill_leaves_no_state_behind`; run `cargo test --manifest-path ghostd/Cargo.toml`
   through the gate. **This is the point where "a kill is final" is proved** — do not
   go further on a red daemon.
4. `src/remote.rs`: `attach_script`/`attach_cmd_explicit`/`attach_argv_explicit`, the
   `5 → exit 0` line, the `Off` exclusions in `remote_pending_pane` and `reconnect_pass`,
   the **conditional sweep in `kill_cmd`**, the updated pattern test and
   `a_successor_report_skips_the_sweep`.
5. `src/term.rs` (`Off`), `src/pane.rs` (`kill_remote_child`,
   `respawn_remote_with`), `src/app.rs` (`kill_remote_pane`, `connect_remote_pane`,
   `respawn_waiting`, the `Off` guard in `stop_remote_reconnect`), `src/pane_canvas.rs`
   (`Off` label).
6. `src/keymap.rs` (the chord) + `src/palette.rs` (the label) + `src/input.rs` (the
   connected-pane kill test) — D5.
7. Full `cargo test` (root and `ghostd`), `clippy --all-targets` both, then the manual
   script of §2 with its raw output pasted on the card.
8. `PROGRESS.md` entry; commit; push the **job branch** (`wt/kill-durable-session-final`)
   with `fleet_push.sh`; hand stage 4 to `review` with the split metadata
   (`sitting: 1 of 2`, `next_sitting: <S2 CODE card>`).
9. Record `NEEDS-VULCAN:` for the real two-window GUI check on a follow-up card — do not
   claim it verified on orac.

If the run runs out of budget mid-way, the safe stopping point is **after step 3**: D2+D3
alone end the resurrection (a killed session's `attach` returns 5 → the script exits 0 →
`reconnect_pass` sees a clean exit → `Manual`), and D1/D4/D5 are then a second sitting on
the same branch. Ship what is green, never a half-wired `Off`.

**S1 is source-only — no host behaves differently when this card is green (review finding
1).** The daemon half (every `ghostd/` change in §1) is inert on every host until the
**separate `NEEDS-VULCAN:` card** does two things **in this order**: `scripts/build-ghostd.sh
both` rebuilds `assets/ghostd-x86_64` **and** `assets/ghostd-aarch64`, then `Cargo.toml:3`
and `ghostd/Cargo.toml:3` move to `0.1.4` in one commit, and the app is rebuilt to embed
them. Reversing that order bricks every durable pane with "ghostd missing/stale — reconnect
to upload" (§3). The assets are **already stale today** — `assets/` last built at `6ebd0cb`
(2026-08-19) while `ghostd/src/` moved at `1bf02ea`, `d57b0de`, `6d82359` and `72e9695` with
no bump — and `upload_ghostd` skips the upload whenever the host's `--version` already
matches the app's (`version_check` `remote.rs:467-472`, the skip at `:517-520`), which is
the state every host is in. So **this card edits neither `Cargo.toml` nor `assets/`**; step
9 exists to create that card, and the stage-3 summary must state plainly that the app half
is live on orac while the daemon half — tombstone, `unkill`, `--force`, exit `6` — reaches a
host only through it.

### 6. The bite-size split

The manager's sizing is adopted, with one honest note.

* **S1 = D1–D5 (this relay's CODE card, `t_129e258a`)** — the daemon protocol change,
  the pane state, the kill path and the input routing. Twelve files, ~470 lines
  including tests, no new dependency, no new config, no UI redesign. **One sitting, at
  the upper bound.** The internal seam, if a sitting has to be split, is
  *step 1–3* (tombstone + exit code + script, i.e. *a kill is final*) then
  *step 4–6* (*a kill is reachable and honest*); the split point and the ordering are
  already written into §5, so it can be taken without re-planning.
* **S2 = D6 (bounded replay + responsive ingest)** — a separate stage-1 PLAN card is
  created from this one, parented to the CODE card `t_129e258a`, on the same branch, and
  must not re-plan S1.

### 7. What stage 2 has to judge

1. **Is `Off` the right shape** (a variant, not a bool), and does every site that
   matters decide explicitly — `reconnect_pass`, `remote_pending_pane`,
   `remote_pane_needs_connect`, `pane_canvas` — with no place where a killed pane is
   silently reset to `Idle`?
2. **Is the tombstone ordering right** — is there any window in `cmd_kill` or `cmd_new`
   where a name is neither killable nor blocked, and is `--force` genuinely unable to
   preempt a live daemon? (§1 answers the first part honestly: a brief window exists; it is
   *detected* via the pidfile re-read and exit `6`, not assumed away.)
3. **Is the explicit connect race-free** — does `attach_cmd_explicit` keep the
   `unkill` *after* the version check and *before* `attach`, and can the explicit argv
   reach the session file?
4. **Is D3 actually the load-bearing line**, and is the old-daemon fallback (tombstone
   in `new`) honest rather than theoretical?
5. **Is the S1/S2 line honest** — does the plan admit that a flood still delays the
   chord until D6, instead of claiming the owner's "wont respond to kills" is fixed?

---

## bounded replay and responsive ingest for durable sessions (S2)

surface: files=5 lines=~350 new_deps=no

Stage 1 PLAN for job `t_c230fb14`, **S2 of 2** — D6 from the S1 plan
(`## kill a durable remote session for good — bounded replay, no resurrection`, above).
Re-verified against `wt/kill-durable-session-final` at `c395551` (round-2 revision; the
plan was first written at `5ba2ff8`, and `6d3f620` + the test-only `c395551` landed on top
of it afterwards — §0 says exactly which files those moved), not against the card text.
D6's shape is fixed by the manager (bound the replay, keep input live, no new dependency,
`OK\n` untouched); this plan only puts it into files, tests and an order.

### 0. Premises — re-checked on the branch at `c395551`

| # | Card premise | Reality at `c395551` |
|---|---|---|
| 5a | replay is the whole ring log | **Confirmed.** `ghostd/src/main.rs:211-226` opens the log, `File::open` → `read(&mut [0u8; 32768])` → `write_all_blocking` in a loop until EOF. No cap, no offset, no line snap. The log's cap is `DEFAULT_LOG_CAP_MB = 32` MiB (`ghostd/src/lib.rs:34`), enforced in the accept loop (`main.rs:110-115`). |
| 5b | the front end pushes that at the UI in 256 KiB units through an unbounded channel | **Confirmed.** `src/pty_bridge.rs:16` `COALESCE_CAP = 256 * 1024`; extend-then-coalesce loop `:60-86`; `fmpsc::unbounded` at `:52` (spawn) and `:117` (idle); `stream()` maps to `Message::Output` (`:131`). The app's arm is `src/main.rs:256-263` → `pane.ingest` (`src/pane.rs:373-385`: log write, `scan_queries`, `vt_write`, `flush_response`). Keys arrive on a *different* subscription (`iced::event::listen_with(key_listener)`, `src/main.rs:659`) but every message is handled on the same update loop, so one 256 KiB `vt_write` + `refresh_search` is time a key waits. |
| 5c | a reconnect that dies mid-replay re-replays from byte 0 | **Confirmed** by construction: replay always starts at the file's first byte, and the log is only discarded by `new`/`kill`, so the next attach repeats the identical prefix. Bounding the replay removes the loop this causes. |
| 6 | `src/pty.rs` reader is already bounded | **Confirmed, and it matters:** `spawn_reader` uses `sync_channel(512)` (`src/pty.rs:128`), but it hands the bridge **up to 64 KiB per `PtyMsg::Data`** (`src/pty.rs:133`, `buf = [0u8; 65536]`). Only the iced side is unbounded, so the pty→app hop already has backpressure to build on — and the 64 KiB read is why §1 splits an over-cap first chunk instead of trusting the coalesce loop. |
| 8 | `RemoteConfig` untouched | **Confirmed.** `{auto_reconnect, reconnect_attempts, reconnect_delay_secs, durable_ssh_placement}`, `src/config.rs:45-56`. This plan adds no key (D7). |

Two things the card did not say, both load-bearing for stage 3:

* **The S1 commits landed on 3 of the 5 files this plan changes — but not on the code it
  rewrites.** `6d3f620` (the S1 FIX, committed after this plan's `5c464a5`) touches
  `ghostd/src/lib.rs` (+77: `is_killed`, the tombstone writers, `clear_tombstone`),
  `ghostd/src/main.rs` (+50: hunks at the `use nix` import list of that diff, `cmd_new`,
  `cmd_kill` and the help text) and `ghostd/tests/lifecycle.rs` (+90: `Sandbox::remove_state_dir`,
  `a_kill_records_its_tombstone_even_when_the_state_dir_does_not_exist_yet`,
  `an_unkill_whose_tombstone_will_not_clear_fails`,
  `a_force_new_whose_tombstone_will_not_clear_does_not_daemonize`), plus `src/app.rs` (not in
  this plan's file list). `c395551` is test-only and touches `ghostd/tests/lifecycle.rs` again
  (`settled_log` + `a_busy_attach_is_not_reported_as_ended`). **Neither commit has a hunk
  inside `handle_client` (`main.rs:144-342`) or its replay step (`:211-226`), and neither
  touches `src/pty_bridge.rs` or `src/input.rs`** — so the load-bearing premise survives (the
  replay rewrite steps around nobody); what the two commits do move is the line numbers
  (re-derived at `c395551` in §0/§1) and the test baseline (§2, §5). Stage 3 rebases on
  `c395551`, not on the commit this section was first written against.
* **`ghostd new <name> <cmd…>` silently ignores `<cmd>`.** `cmd_new` takes `cmd` and
  `main.rs:411` calls `accept_loop(listener, name, log_cap, first_attach_secs)` — `cmd`
  never reaches `spawn_child(&[])` (`main.rs:48`). Pre-existing, not this card's job, but it
  means **no verification here may rely on `ghostd new name seq …`**; the session is
  driven by attaching and typing into the login shell (see §2, manual check).

### 1. What changes, file by file

**`ghostd/src/lib.rs`** — one constant and one helper, both shared by the daemon and its
tests.

```rust
/// Most log bytes a freshly attached client is replayed. The ring log can hold
/// far more; showing the tail is what a terminal attach is for.
pub const REPLAY_TAIL_BYTES: u64 = 256 * 1024;

/// The bytes to replay to a newly attached client: at most `cap` trailing bytes
/// of the log, started just after the first line break inside that window so the
/// replay does not begin mid-line. A log no larger than `cap` is returned whole.
/// Best-effort — an unreadable log replays nothing.
pub fn replay_tail(path: &Path, cap: u64) -> Vec<u8>;
```

Contract, in order:

1. `len = metadata(path).len()`; if that fails, return `vec![]`.
2. `if len <= cap` → read the whole file (this is today's behaviour for a small log, kept
   deliberately: no snap, because there is no byte to drop and a log with no newline at all
   must still be replayable).
3. Otherwise `start = len - cap`, `seek(Start(start))`, then `f.take(cap).read_to_end(&mut buf)`
   — **`take(cap)` is the guarantee, not the metadata**: the accept loop can append between
   the `metadata` call and the read, and the replay must stay bounded anyway.
4. Snap forward: `if let Some(i) = buf.iter().position(|&b| b == b'\n') { buf.drain(..=i); }`.
   A tail with no line break at all is returned as-is — it is still bounded, and a single
   line longer than the bound has no boundary to snap to (documented in the doc comment).
5. Return `buf` (possibly empty if the window began with a newline as its last byte).

Unit tests (in the existing `mod tests`, using the `state_dir_for` temp-dir helper):
`a_log_smaller_than_the_bound_is_replayed_whole`, `an_oversized_log_replays_at_most_the_bound_and_starts_on_a_line`,
`a_tail_with_no_line_break_is_still_bounded`, `an_empty_log_replays_nothing`.

**`ghostd/src/main.rs`** — the replay step only.

* Replace `handle_client` step 3 (`:211-226`) with:

  ```rust
  // 3. Replay a bounded tail of the log — history continuity without wedging
  //    the attach on a huge scrollback (or re-replaying it on every retry).
  let replay = replay_tail(log_file, REPLAY_TAIL_BYTES);
  if !replay.is_empty() && write_all_blocking(stream.as_raw_fd(), &replay).is_err() {
      return;
  }
  ```

* Steps 1 and 2 (`SIZE` wait, `set_term_size`, the `OK\n` ack, `:163-209`) are **not
  touched** — the ack keeps its meaning ("the daemon is alive and has applied your size"),
  it is still written *after* the size is applied and *before* any history, so an attach
  still fails fast against a wedged daemon. The bound changes how many bytes follow the
  ack, never what the ack is or when it is sent. `probe_session`/`recover_session`
  (`lib.rs:114,154`) only read the ack, so they are unaffected.
* Import list: drop `File` (`std::fs`) and `Read` (`std::io`) — the replay site was their
  only user — and add `replay_tail, REPLAY_TAIL_BYTES` to the `use ghostd::{…}` list.

**`ghostd/tests/lifecycle.rs`** — the end-to-end bound, on the real binary.

* Add a raw-bytes attach helper after `Attach` (`struct Attach` `:262-266`, `impl Attach`
  `:268-308` at `c395551` — the card's `:238` is `impl Drop for Sandbox`, which drifted),
  because `Attach` drains
  through `String::from_utf8_lossy` and a byte budget must be counted in bytes:
  `fn attach_raw(&self, name: &str) -> RawAttach` collecting into `Arc<Mutex<Vec<u8>>>`,
  with `fn len(&self)`, `fn bytes(&self)`, `fn wait_quiet(&self, quiet: Duration, max:
  Duration)` (return the buffer once it has not grown for `quiet`), and `write`/`kill` the
  same way `Attach` has them.
* New test `an_attach_replays_only_a_bounded_tail` (`Sandbox::new("tail")`):
  1. `new_session("s")`, attach, write `seq 1 400000; echo TAIL-MARKER\n`, wait for the
     marker, drop the attach (the daemon keeps the shell and the log).
  2. Poll `fs::metadata(sandbox.path("s.log")).len()` until `> 1 MiB` (bound 10 s) — the
     log is far past `REPLAY_TAIL_BYTES`.
  3. Attach raw; `wait_quiet(300 ms, 15 s)`; assert
     `received.len() as u64 <= REPLAY_TAIL_BYTES + 4096` (slack for the shell's prompt and
     echo of the next command), assert `received` contains `TAIL-MARKER` (the *newest*
     bytes were kept, not the oldest), and assert the first line is a whole line:
     `let nl = received.iter().position(|&b| b == b'\n')`, `first_line = &received[..nl]`,
     every byte of `first_line` (after trimming `\r`) is an ASCII digit.
  4. Write `echo LIVE-MARKER\n` on the same client and `expect` `LIVE-MARKER` within 10 s —
     live relay still works after the truncated replay.

**`src/pty_bridge.rs`** — bound what reaches the UI and stop growing a queue for a replay.

* `COALESCE_CAP`: `256 * 1024` → `32 * 1024`, and the doc comment says exactly what it now
  guarantees: "Cap, in bytes, on **every** coalesced output message this bridge sends. The
  coalesce loop stops extending past it, and a reader chunk larger than the cap is split
  before it is sent, so one iced update's `vt_write` never exceeds it — that is the longest a
  key can wait behind one update." (Today's comment claims a per-update bound the code does
  not have: `spawn_reader` hands over up to 64 KiB per `PtyMsg::Data` (`src/pty.rs:133`) and
  only the coalesce *loop* is capped (`:63`), so the first chunk goes out whole. This
  revision takes **option (a)** of review finding D2 — split an over-cap first chunk before
  `send` — so the claim becomes true rather than being restated weaker. That adds one
  behaviour ("cap every message, splitting when needed") to the same file and the same gate
  run: S2 stays one sitting, daemon half then front-end half if stage 3 must split it.)
* `const COALESCE_QUEUE: usize = 64;` — at most 64 × 32 KiB = 2 MiB in flight between the
  bridge thread and the UI, a *hard* bound now that every message is ≤ `COALESCE_CAP`,
  instead of an unbounded `Vec` queue.
* `Slot`'s field types change with the bounded channel (review finding **D3**): `rx` at
  `:31`, `Mutex<Option<fmpsc::UnboundedReceiver<BridgeMsg>>>` →
  `Mutex<Option<fmpsc::Receiver<BridgeMsg>>>`; `keepalive` at `:35`,
  `Option<fmpsc::UnboundedSender<BridgeMsg>>` → `Option<fmpsc::Sender<BridgeMsg>>`.
  Compile-forced by the channel swap, but it is part of this file's diff and stage 4 will
  read it.
* `fmpsc::channel::<BridgeMsg>(COALESCE_QUEUE)` in `spawn` (`:52`) and in `idle` (`:117`)
  instead of `fmpsc::unbounded`. Do **not** use `iced::futures::executor::block_on`: iced
  depends on `futures` with `default-features = false, features = ["std", "async-await"]`
  (`iced_futures-0.14.0/Cargo.toml:51-57`), so the `executor` module is not compiled in.
  Instead add two helpers, used for every send:

  ```rust
  /// Hands `msg` to the UI, waiting (1 ms at a time) while the queue is full so a
  /// flood applies backpressure to the pty instead of growing a queue nobody asked
  /// for. Returns false once the UI side is gone.
  fn send_blocking(tx: &mut fmpsc::Sender<BridgeMsg>, mut msg: BridgeMsg) -> bool {
      loop {
          match tx.try_send(msg) {
              Ok(()) => return true,
              Err(e) if e.is_full() => {
                  msg = e.into_inner();
                  std::thread::sleep(std::time::Duration::from_millis(1));
              }
              Err(_) => return false,
          }
      }
  }

  /// Sends `buf` as one or more `COALESCE_CAP`-sized data messages, then empties it.
  /// A single reader chunk can exceed the cap (`spawn_reader` reads up to 64 KiB,
  /// `src/pty.rs:133`), so the split is what makes "at most `COALESCE_CAP` per
  /// `Message::Output`" true instead of merely typical. Returns false once the UI
  /// side is gone.
  fn send_data(tx: &mut fmpsc::Sender<BridgeMsg>, buf: &mut Vec<u8>) -> bool {
      let mut start = 0;
      while start < buf.len() {
          let end = (start + COALESCE_CAP).min(buf.len());
          if !send_blocking(tx, BridgeMsg::Data(buf[start..end].to_vec())) {
              return false;
          }
          start = end;
      }
      buf.clear();
      true
  }
  ```

  The `PtyMsg::Data` arm becomes `if !buf.is_empty() && !send_data(&mut tx, &mut buf) {
  return; }`, replacing the `tx.unbounded_send(… std::mem::take(&mut buf))` at `:77-81`.
  Every other `tx.unbounded_send(...)` in the thread (`:83, :88, :92, :96`) becomes
  `if !send_blocking(&mut tx, …) { return; }`. Backpressure then runs the existing chain:
  bridge thread waits → the reader's `sync_channel(512)` fills → the reader thread blocks
  in `send` → the pty buffer fills → the flooding program blocks on write. That is what a
  terminal does; **terminal output is never dropped**.
* `stream()` (`:127-136`) is unchanged apart from the receiver type — a bounded
  `fmpsc::Receiver` is still a `Stream`, so the `map` from one `BridgeMsg` to one
  `Message::Output` stays; only the message size and queue depth change.
* `#[cfg(test)] mod tests` (the file has none today):
  * `a_replay_sized_burst_arrives_as_bounded_messages` — feed **a 96 KiB first chunk** (one
    and a half caps: larger than any message may be, which is the only feed that can make the
    `<= COALESCE_CAP` assertion fail — 4 KiB chunks always coalesce to exactly the cap),
    then 4 KiB chunks up to 1 MiB total, through `sync_channel`, and drive `stream()` with a
    hand-rolled poll loop
    (`std::task::Waker::noop()` + `Context::from_waker`, 1 ms sleep on `Pending`; no
    executor needed). Assert every `Message::Output` payload is `<= COALESCE_CAP`, the
    concatenation equals the input exactly, and the message count is
    `>= 1 MiB / COALESCE_CAP` (a replay is many updates, not one blob). The poll loop runs
    a stand-in for the key path (increment a counter) after each message and asserts it ran
    once per message: the drain yields between updates.
  * `a_full_queue_backpressures_the_bridge` — send `COALESCE_QUEUE * COALESCE_CAP + 64 KiB`
    from a feeder thread while nobody polls the stream; after 300 ms assert the feeder has
    **not** finished (it cannot, by construction) and that the reader side has backed up;
    then drain and assert every byte arrives in order.

**`src/input.rs`** — one test at the real ingest/dispatch seam.

* `a_replay_sized_ingest_leaves_the_next_key_working`: `state()`, take the active pane,
  `guard.ingest(&vec![b'x'; 32 * 1024])` (exactly one maximal replay update), drop the
  guard, then `press(&mut s, Key::PageUp, Mods::SHIFT)` after `fill_scrollback(&mut s, 100)`
  and assert the scrollbar offset moved — the next key is still dispatched after a
  maximal-sized output update. (No wall-clock assertion: the bound is proven structurally
  by the bridge test, and a timing assertion on a shared 4-core box is a flake, not a
  measurement.)

Nothing else changes. In particular `src/main.rs`'s `Message::Output` arm, `src/pane.rs`,
`src/remote.rs`, `src/config.rs`, `src/session.rs` and the daemon's live relay
(`main.rs:228-341`) are untouched.

### 2. How it is verified (stage 3 runs these and pastes the real output)

From the repo root, on the job branch. `CARGO_TARGET_DIR` must belong to **the executing
card alone**, never another card's directory — the first draft of this plan hardcoded the PLAN
card's id, which is exactly what stage 3 must not do. Note that **the per-task id variable is not
present in a worker's shell**: `scrub_kanban_env` in `tools/environments/local.py` strips the
`TASK`, `RUN_ID`, `CLAIM_LOCK` and `GOAL_*` keys from every local child env, so only `BOARD`,
`BRANCH`, `DB`, `WORKSPACE`, `WORKSPACES_ROOT` and `CLAIM_TTL` survive. Derive the id from
`$HERMES_KANBAN_WORKSPACE`, whose last path component is this card's own worktree directory
(`…/.worktrees/t_<card id>`), and let the assertion below fail loudly rather than silently
collapsing to the shared bare prefix `/var/build/ghostwave-`:

```
# Per-card target dir: the worktree basename is this card's id (t_<id>).
export CTD=/var/build/ghostwave-${HERMES_KANBAN_WORKSPACE##*/}
# Assert the derivation happened: the suffix must be non-empty and a single path component.
case "${CTD#/var/build/ghostwave-}" in
  ''|*/*|.) echo "CTD='$CTD' is not a per-card dir; export CTD=/var/build/ghostwave-<your card id> by hand" >&2; exit 1;;
esac
CARGO_TARGET_DIR=$CTD nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo test"
CARGO_TARGET_DIR=$CTD nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo test --manifest-path ghostd/Cargo.toml"
CARGO_TARGET_DIR=$CTD nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo clippy --all-targets"
CARGO_TARGET_DIR=$CTD nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo clippy --all-targets --manifest-path ghostd/Cargo.toml"
```

Both manifests are needed: the root run does not build `ghostd`'s tests and the `ghostd/` run
does not build the app's.

Expected counts, stated against the **branch-tip baseline at `c395551`** so stage 3 can
reconcile instead of guessing:

| suite | baseline at `c395551` | this plan adds | expected after S2 |
|---|---|---|---|
| root bin (`cargo test`) | 201 (unchanged since `5ba2ff8`: `src/` carries the same 294 `#[test]` at both revisions) | 2 `pty_bridge` + 1 `input` | **204** |
| root lib | 93 | 0 | **93** |
| `ghostd` lifecycle | **12** | 1 (`an_attach_replays_only_a_bounded_tail`) | **13** |
| `ghostd` lib | **10** | 4 (`replay_tail` unit tests) | **14** |

The round-1 review card says stage 3 "will see lib 13 / lifecycle 14"; that is the same +5
split the other way (3 lib + 2 lifecycle). This plan names **four** `replay_tail` unit tests
and **one** lifecycle test (§1), so the numbers to reconcile against are lib 14 / lifecycle
13. If stage 3 lands a different split it must say which named test replaced which — the
total (+5 in `ghostd`) is what must hold, and every one of the tip's 12 lifecycle + 10 lib
tests must still pass (none of them touches the replay step or `pty_bridge`).

Record the clippy warning count *before* the change and assert it did
not grow (the remaining ones at `c395551` are pre-existing — `dead_code` in `input.rs`,
the `ghostd` `cmd` unused argument, and `remote.rs:736`; take the count with
`cargo clippy --all-targets 2>&1 | grep -c '^warning'` before and after). `rc 3` from the gate = another build holds the lock →
comment that on the card and block `transient`, never compile anyway; `rc 4` = RAM floor →
wait and retry once, then block.

Manual check on orac, no GUI needed (scratch state dir; the bound is 256 KiB so the claims
are directly observable):

```
export GHOSTWAVE_STATE_DIR=$(mktemp -d /tmp/gw-s2-XXXX)
B=$CTD/debug/ghostd          # after cargo build --manifest-path ghostd/Cargo.toml with the same CARGO_TARGET_DIR
"$B" new big
# Fill the log by driving the session's own shell (ghostd new ignores a command argument).
( sleep 0.5; printf 'seq 1 400000; echo TAIL-MARKER-42\n'; sleep 3 ) | "$B" attach big >/dev/null
"$B" list                                               # expect log= well above 262144B
# Attach to the old session and measure exactly what the daemon replays.
( sleep 2 ) | timeout 5 "$B" attach big > /tmp/gw-s2-replay.bin
wc -c < /tmp/gw-s2-replay.bin                           # expect <= ~266240 (262144 + prompt)
grep -c TAIL-MARKER-42 /tmp/gw-s2-replay.bin            # expect 1  (the tail, not byte 0)
head -c 12 /tmp/gw-s2-replay.bin | od -c                # expect only digits then \r \n
"$B" kill big
```

Before/after on the same box: at `5ba2ff8` the same measurement reads `log=` bytes
(the full log); after S2 it reads ≤ 262144 + slack. The end-to-end GUI claim
("the pane paints and answers a key while an old session's history streams in, and
Ctrl+Shift+K kills it") is a **two-window manual check on the owner's laptop**, not
something this card can run — it belongs with the existing NEEDS-VULCAN asset/rebuild card
for this job, and stage 4/5 should record it as such rather than as verified here.

### 3. Scope edges — the smallest honest change

Done: a named 256 KiB replay bound snapped to a line boundary; the UI fed in 32 KiB
updates through a 64-message bounded queue with backpressure, where "32 KiB" is a real
per-message cap (an over-cap reader chunk is split before it is sent); tests at the daemon,
the bridge and the ingest seam.

Explicitly **not** done: replay resume offsets (the card excludes them); any protocol
change, including the `OK\n` handshake and the `SIZE`/DCS size messages; any new config key
or CLI flag (D7 — the bound is a constant); any new dependency; dynamic/adaptive bounds;
bounding the daemon's live per-client buffer `client_out` (`main.rs:319-332`, which grows
while a client is slow *during* live output — a different defect, and backpressure there
would need a decision the card does not make); dropping terminal output under load (the
front end backpressures instead); the session-file log replay at startup
(`src/session.rs:439-453`); plain `ssh <host>` panes; S1's kill/tombstone behaviour; upstream.

### 4. Risks / unknowns

| Risk | How it is resolved |
|---|---|
| The byte bound starts the replay mid-escape-sequence or mid-line. | The line snap removes the mid-line case whenever the tail holds a newline; a leading partial escape is at worst one ignored sequence, and the shell's next prompt redraws the line. Covered by `an_oversized_log_replays_at_most_the_bound_and_starts_on_a_line` (first line is a whole digit run) plus the `od -c` check in §2. |
| A tail with **no** newline (a single line longer than the bound, or `\r`-only progress output). | Nothing is snapped; the tail is returned bounded as-is. Documented on the helper and pinned by `a_tail_with_no_line_break_is_still_bounded` (exactly `cap` bytes, the file's last bytes). Accepted: bounded garbage beats an unbounded replay. |
| Snapping lands on an empty result (the window begins with `\n` as its last byte). | `replay_tail` returns empty, `handle_client` skips the write, live relay starts immediately. Correct (there is nothing to show) and cheaper than today. |
| The log grows between `metadata` and the read, so the replay exceeds the bound. | `f.take(cap)` caps the read; the test writes `> 1 MiB` and asserts `<= bound + 4096`, so a regression here fails. |
| Bounding the daemon alone is not enough — a 256 KiB replay still arrives as one 256 KiB `vt_write`. | Both halves are planned: `COALESCE_CAP` 32 KiB and the bounded queue. `a_replay_sized_burst_arrives_as_bounded_messages` feeds a first chunk larger than the cap and fails if a message ever exceeds `COALESCE_CAP`. |
| A split inside a reader chunk cuts an escape sequence or a UTF-8 character in half. | Harmless: `Message::Output` reaches `pane.ingest` → `vt_write` (`src/pane.rs:381`), and the Ghostty parser is stateful across calls — it already sees arbitrary boundaries because the daemon writes the log in 32 KiB pieces and the reader reads up to 64 KiB. The split only chooses different boundaries, never reorders or drops bytes (the test asserts the concatenation equals the input exactly). |
| `iced::futures` has no executor, so `block_on`/`.send().await` is unavailable. | Verified in the registry manifest (`iced_futures-0.14.0/Cargo.toml` sets `default-features = false`); the plan uses `try_send` + a 1 ms sleep loop and needs no feature flag. |
| A full queue blocks the bridge thread while its pane is being torn down. | `send_blocking` returns `false` on `TrySendError::disconnected` and the thread exits, exactly as today's `unbounded_send(...).is_err()` path did. |
| The reader thread stalls with the queue full, so the pty child blocks on write. | That is the intended backpressure chain (§1), and the child's output is still being logged by the daemon on the remote side; a local pane's child simply runs slower while the UI drains. No new deadlock: the UI always polls the stream while the pane exists. |
| `refresh_search` cost grows with more, smaller messages (8× the render-state rebuilds per MiB while a search is open). | `refresh_search` returns immediately unless `search.active() && search.dirty` (`src/pane.rs:497-500`), so the cost exists only while searching, and it was already paid per message at 256 KiB. |
| `tests/flood_throughput.rs` budget moves. | It does not: that test drives `Pty::spawn_reader` (`src/pty.rs`, untouched) and asserts on the reader alone, not the bridge. No threshold changes. |
| The new lifecycle test is timing-sensitive (how long to wait for 1 MiB of log, or for the replay to finish). | The replay is read to quiescence (`wait_quiet`) rather than after a fixed sleep, and the size assertion keeps 4 KiB of slack for the prompt. |

### 5. What stage 3 (CODE) must do — ordered

1. `ghostd/src/lib.rs`: add `REPLAY_TAIL_BYTES` + `replay_tail` with the §1 contract and
   its four unit tests; run `cargo test --manifest-path ghostd/Cargo.toml --lib`.
2. `ghostd/src/main.rs`: swap the replay step for `replay_tail`, fix the import list, run
   the ghostd suite (the 12 lifecycle tests and 10 lib tests at the tip must stay green —
   nothing in S1's or the FIX's paths moves).
3. `ghostd/tests/lifecycle.rs`: add `RawAttach` + `an_attach_replays_only_a_bounded_tail`;
   run it alone, then the whole ghostd suite.
4. `src/pty_bridge.rs`: `COALESCE_CAP` → 32 KiB and its corrected doc comment, the `Slot`
   field types (`rx`, `keepalive`), `COALESCE_QUEUE` + `fmpsc::channel` + `send_blocking` +
   `send_data` (the over-cap split), and its two tests; run
   `cargo test --bin ghostwave pty_bridge`.
5. `src/input.rs`: add `a_replay_sized_ingest_leaves_the_next_key_working`.
6. Full gate: both `cargo test` runs and both clippy runs (§2), paste the real output, and
   reconcile the counts against the §2 table (bin 204 / lib 93 / lifecycle 13 / lib 14).
7. Manual check in §2 against a scratch `GHOSTWAVE_STATE_DIR`; record the byte count and
   `grep -c TAIL-MARKER`, and the before number if it is cheap to take on `5ba2ff8`.
8. Commit in that order (daemon helper → daemon call site → lifecycle test → bridge →
   input test), `git push` the branch, and add the GUI caveat to the PR body.

### 6. Bite-size split

**One sitting.** 5 files, ~350 changed lines, no new dependency, no cross-crate API
change (one new `pub` helper in `ghostd`'s own lib), and the two test suites it touches are
the ones this job already runs. Compare S1: 12 files / ~470 lines in one sitting. If stage 3
finds the lifecycle test cannot be made deterministic within one attempt, the natural split
is *daemon half* (items 1–3) then *front-end half* (items 4–5) — the two halves do not
share a file and each is independently verifiable — but there is no reason to expect that.
The D2 split (`send_data`) does not add a second behaviour to plan around: it is part of
"cap every message" and lands in item 4 with the rest of the bridge.

### 7. What stage 2 has to judge

1. **Is 256 KiB the right bound**, and is `32 KiB`/`64 messages` a defensible UI-side
   pairing (2 MiB in flight — a hard bound once every message is split to ≤ `COALESCE_CAP`,
   as §1 now does), or does it over-constrain throughput?
2. **Is the line-snap fallback honest** — is returning an unsnapped bounded tail the right
   answer for a log with no newline in the window, versus replaying nothing?
3. **Is the `OK\n` claim true** — does bounding the bytes after the ack leave every reader
   of the ack (`probe_session`, `recover_session`, `cmd_attach`) with the same semantics?
4. **Is backpressure, rather than a drop policy, the right call** for the bridge, and does
   `send_blocking`'s 1 ms loop hide a stall that should be visible?
5. **Is the front-end evidence strong enough** — the bridge tests prove the bound and the
   backpressure; does the input.rs test actually prove "keys stay serviced", or does stage
   4 need the GUI check promoted from a note to a required (NEEDS-VULCAN) step?

## durable-session attach replay: bound it by screen updates

surface: files=5 lines=~200 new_deps=no

Stage 1 PLAN for job `t_96734d37` (owner report 2026-12-04, ghostd **0.1.4**), on
`wt/fix-replay-screen-updates` cut from `origin/master` at `cf95ad2`. Read against the code
at that commit, not against the card text. The card's decision is fixed (a replay must be
bounded in screen updates and in input latency, not only in bytes; no new dependency; no
change to the `OK\n` handshake, tombstone/kill semantics or the session-file format); this
section only puts that decision into files, tests and an order.

**The load-bearing fact this plan is built on:** the S2 plan below
(`## bounded replay and responsive ingest for durable sessions (S2)`) is **already merged**.
`0.1.4` ships it. So the card's premise 4 is right and S2's answer was incomplete: bytes are
bounded and messages are capped, but two things are still unbounded in **screen updates**,
and one of them is the input path. §0 shows each one with its line numbers; §1 fixes them.

### 0. Premises — re-checked against `cf95ad2`

| # | Card premise | Reality |
|---|---|---|
| 1 | `REPLAY_TAIL_BYTES` is 256 KiB and the replay has no line/escape cap | **Confirmed.** `ghostd/src/lib.rs:684` `REPLAY_TAIL_BYTES = 256 * 1024`; `replay_tail` (`:695-726`) snaps to the next `\n` and returns ≤ cap. There is no cap on sequences, lines or distinct screen updates anywhere in the file. |
| 2 | `src/pty_bridge.rs` `COALESCE_CAP` is 256 KiB and the app queue may be unbounded | **Moved — and it moved in the right direction in S2.** `COALESCE_CAP = 32 * 1024` (`src/pty_bridge.rs:19`), `COALESCE_QUEUE = 64` (`:24`), a bounded `fmpsc::channel(COALESCE_QUEUE)` (`:94`, `:158`), `send_blocking` parks the bridge thread on a full queue (`:60-71`) and `send_data` splits an over-cap reader chunk (`:78-89`). Hard bound: **2 MiB / 64 updates** in flight, with backpressure all the way to the pty. Already pinned by `a_replay_sized_burst_arrives_as_bounded_messages` (`:239`) and `a_full_queue_backpressures_the_bridge` (`:273`). **This plan does not re-do them.** |
| 3 | one `Message::Output` per 256 KiB → `pane.ingest` → `vt_write`; do keys queue behind a burst | **Half right.** One update carries ≤ 32 KiB (`src/main.rs:256-263` → `src/pane.rs:450-462`, one `vt_write` per message, `refresh_search` returns immediately unless a search is open, `:574-577`). So a key waits at most one update's parse. **But the daemon never reads the client's input at all while the replay is being written**: `handle_client` writes the whole tail (`ghostd/src/main.rs:225-228`) and only then starts the relay loop that reads input (`:241-308`). Input is dead for the whole replay, and a slow client (a laptop whose link just came back) makes that replay take seconds. That is the "never gets to a prompt again" half of the report, in code. |
| 4 | a reconnect that dies mid-replay re-replays from byte 0; what bounds the retry loop | **Confirmed.** `attach_cmd` (`src/remote.rs:213-245`) re-runs `ghostd attach` with no offset, and `reconnect_pass` (`:644-725`) allows `remote.reconnect_attempts` attempts (default **5**, `src/config.rs:135`) at 3 s doubling delays. Each attempt re-paints the same tail from byte 0. The loop is bounded; one iteration is not bounded in screen updates. |
| 5 | what `ghostd/tests/lifecycle.rs` already covers | **Bytes only.** `an_attach_replays_only_a_bounded_tail` (`:988`) asserts `received.len() <= REPLAY_TAIL_BYTES + 4096`, the newest bytes, a whole first line, and that live relay still works. Nothing covers input during a replay, and nothing covers the app-side restore replay. |

Three measurement facts, from orac, that the reproduction must match
(`~/.local/share/ghostwave/ghostwave-orac.log`, 201,593 B):

```
bytes 201593  LF 888  CR 752  ESC 20290  BEL 8
CSI 20280 (m 15530, H 2427, h 630, l 576, K 552, G 545, J 8, n 4)  OSC 8  DCS 0
CSI K: [2K 545, [K 7]   CR-without-LF 20   longest line 23508 B   printable 177416 B
```

i.e. ~1 escape per 10 bytes, 76 % of them SGR attributes, 2,427 absolute cursor moves and
552 erase-line — a terminal-heavy *painting* log, not a text log. That is the shape the
synthetic log in §2 must have.

**The one path with no bound on screen updates at all** (found here, not in the card): the
app's restore path. `Pane::restore_remote` (`src/pane.rs:334-364`) and `Pane::restore`
(`:296-323`) call `session::replay_pane_log` (`src/session.rs:439-455`), which reads the
pane log up to `max_log_mb` (**32 MiB** by default, `src/config.rs:215`) and feeds **all of
it** through `vt_write` in one synchronous call on the UI thread, before the pane is
returned. And `Pane::ingest` appends every received byte to that pane log (`:454-456`), so a
remote pane that reconnected N times holds N copies of the daemon's replay; the next restore
paints them all. One restore can therefore push **~160× the measured replay** in one call —
bounded only by a config value that exists for disk retention, not for drawing. This is the
"replaying scrollback over again" shape, and it is bounded by a constant in one function.

### 1. What changes

#### Sitting A — the daemon hears the client while the replay drains (`ghostd`)

**`ghostd/src/lib.rs`** — one constant, one helper, both unit-tested:

```rust
/// Most replay bytes written to a newly attached client between two visits to that
/// client's own input. A replay is history, not a lock: a keystroke that arrives
/// during it must reach the session's program without waiting for the rest of the tail.
pub const REPLAY_SLICE_BYTES: usize = 8 * 1024;

/// `replay` in `REPLAY_SLICE_BYTES` slices, in order, covering it exactly once.
pub fn replay_slices(replay: &[u8]) -> impl Iterator<Item = &[u8]> + '_;
```

**`ghostd/src/main.rs`** — extract the client→pty byte machine and use it twice:

* `struct ClientInput { pty_out: Vec<u8>, in_dcs: bool, dcs_buf: Vec<u8> }` with
  `fn feed(&mut self, bytes: &[u8], pty_fd: i32)` — the body currently inlined at
  `:257-304` (DCS `\x1bPgw-size c r\x1b\\` applied to the pty and dropped, every other byte
  forwarded; the `ESC` + non-`P` re-handling at `:259-271` and the 64-byte overflow guard at
  `:273-275` preserved verbatim). Semantics must not change — this is a move, not a rewrite,
  and the existing DCS tests must pass untouched.
* `fn service_client_input(stream: &UnixStream, input: &mut ClientInput, pty_fd: i32)`:
  `fd_read` in a loop while it returns data (≤ 32 KiB per read), feed each chunk, flush to
  the pty. Returns when `EAGAIN`. No timeout, no sleep — a bounded, non-blocking drain.
* `handle_client` step 3 becomes:

  ```rust
  let replay = replay_tail(log_file, REPLAY_TAIL_BYTES);
  let mut input = ClientInput::default();
  for slice in replay_slices(&replay) {
      if write_all_blocking(stream.as_raw_fd(), slice).is_err() {
          return;
      }
      service_client_input(&stream, &mut input, pty_write.as_raw_fd());
  }
  ```

  and the relay loop keeps its own `ClientInput` for the live phase (`:235-304` replaced by
  calls into the same struct — the state machine is per-client either way, so a DCS that
  straddles the replay/live boundary still completes).

Bound this creates: **at most `REPLAY_SLICE_BYTES` (8 KiB) of replay is written between two
reads of the client's input.** The `OK\n` ack is untouched (`:216-221`); the replay still
starts after it; nothing about `SIZE`/DCS changes.

#### Sitting B — nothing paints more than one replay window (`src/`)

**`src/session.rs`** — one constant and a paint budget in `replay_pane_log`:

```rust
/// Most bytes of a pane's saved log that a restore paints into the terminal.
/// The daemon can never replay more than this (`ghostd::REPLAY_TAIL_BYTES`), so
/// painting more is redundant screen updates, once per reconnect, on the UI thread.
pub const RESTORE_REPLAY_BYTES: u64 = 256 * 1024;
```

`replay_pane_log(name, term, log_cap_bytes, replay_cap_bytes)` keeps today's retention rule
(the *file* is truncated at `log_cap_bytes` exactly as now) but hands `vt_write` only the
trailing `replay_cap_bytes` of what it read, as one slice if the window is smaller than the
file. It still returns the whole retained data, so `log_seed` keeps seeding the new pane log
with the full history — **retention is unchanged, only painting is bounded**. A partial
escape at the window's first byte is one ignored sequence (the same argument S2 §4 already
makes for `replay_tail`).

**`src/pane.rs`** — the two call sites: `restore` passes `(log_cap, log_cap)` (a local pane's
own scrollback is still restored in full — that is the feature), `restore_remote` passes
`(log_cap, RESTORE_REPLAY_BYTES)` (a remote pane's history will be re-sent by its daemon
anyway, and only the tail of it can ever be).

Why a cap and not an incremental drain: `pane.rs:285-294` and `term.rs:702-717` establish
that the history must be in the VT **before** the child spawns, or the shell's startup probes
are answered late and echoed as caret-escaped garbage. A per-frame drain would have to defer
`spawn_child`, i.e. add a pane lifecycle state — a bigger change than this report justifies.
The bound that matters (a single burst of VT state the event loop must swallow) is created by
the cap.

### 2. How it is verified — commands and expected results

From the worktree root, per-card target dir (the worktree's last path component is this
card's id), never a shared one:

```
export CTD=/var/build/ghostwave-${HERMES_KANBAN_WORKSPACE##*/}
case "${CTD#/var/build/ghostwave-}" in ''|*/*|.) echo "bad CTD: $CTD" >&2; exit 1;; esac
CARGO_TARGET_DIR=$CTD nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo test"
CARGO_TARGET_DIR=$CTD nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo test --manifest-path ghostd/Cargo.toml"
```

`rc 3` = another build holds the lock → comment and block `transient`, never compile anyway;
`rc 4` = RAM floor → retry once, then block. Expected: every existing test passes, plus the
four new ones in §1 named in the output. **Take the test count on the first run before adding
anything** and reconcile against it; this plan does not guess the baseline.

**Reproduction, no GUI — Sitting A** (`ghostd/tests/lifecycle.rs`):

`a_client_is_heard_while_the_replay_drains` uses a **test-owned client**, never
`attach_raw`. `attach_raw` (`ghostd/tests/lifecycle.rs:157-179`) spawns a `ghostd attach`
child *and* an unconditional reader thread over its stdout, so a `setsockopt` "on the
client's socket" would target an fd this process does not own and "read nothing" is
impossible — the child keeps draining. The test opens its own stream instead:

1. `Sandbox::new("heard")`, `new_session("s")`; `attach_raw`, write
   `seq 1 400000; echo TAIL-MARKER\n`, drop it. Then wait for the log to **settle**, not
   for the marker: the pty echoes the typed line, so `wait_for(b"TAIL-MARKER")` returns on
   the echo, before `seq` has run. Use the existing helper —
   `let log = sandbox.settled_log("s", Duration::from_millis(500), Duration::from_secs(60))`
   (`lifecycle.rs:185-215`) — and assert `log.len() as u64 >= 2 * REPLAY_TAIL_BYTES`
   (a log shorter than twice the replay window would make the replay short and the test
   would prove nothing) and `log.windows(11).any(|w| w == b"TAIL-MARKER")`. The fill is
   ~2.6 MB of `seq` output, so "settled" means the log stopped changing for 500 ms — the
   same criterion `an_attach_replays_only_a_bounded_tail` uses (`:1003-1010`).
2. **Connect as the test's own client and retry while the daemon is busy.** `drop(first)`
   closes the `ghostd attach` child's stdin; that child notices EOF on its ~100 ms poll
   (`ghostd/src/main.rs:527-536`), exits, the daemon's `handle_client` sees the closed
   socket and only then clears `client_tx` (`:344`) — milliseconds after step 1 returns.
   Until then the accept loop answers `busy: another client is attached\n` and drops the
   stream without ever reading a `SIZE` line (`:91-95`). So the ack is only ever asserted
   against a **granted** session:

   ```rust
   use std::os::unix::net::UnixStream;     // add to the test file's imports
   use std::io::ErrorKind;                 // and to the `io::{…}` list

   let deadline = Instant::now() + Duration::from_secs(20);
   let (mut client, _ack) = loop {
       let mut client =
           UnixStream::connect(sandbox.path("s.sock")).expect("the session socket exists");
       client
           .set_read_timeout(Some(Duration::from_secs(5)))
           .expect("a read timeout");
       let mut ack = [0u8; 3];
       // SIZE and the command in one write: the daemon's byte-at-a-time SIZE reader
       // stops at the first `\n` (`main.rs:186-197`), so the command is still queued,
       // unread, when the replay starts — that keeps step 4 free of a socket-buffer race.
       let granted = client
           .write_all(b"SIZE 80 24\necho IN-MARKER-OK\n")
           .is_ok()
           && client.read_exact(&mut ack).is_ok()
           && ack == *b"OK\n";
       if granted {
           break (client, ack);
       }
       // Refused. A busy daemon never reads the SIZE line, so the command was
       // discarded too and a fresh connection must send both again. The write
       // itself can fail too (the refusal is written and the stream dropped
       // immediately), so the whole attempt is retried, not just the read.
       drop(client);
       assert!(
           Instant::now() < deadline,
           "every reconnect was refused: the detached client never released the \
            session (last 3 bytes {ack:?})"
       );
       std::thread::sleep(Duration::from_millis(200));
   };
   ```

   That is the `lifecycle.rs:1014-1029` retry — 200 ms sleep, 20 s deadline, "retried
   rather than assumed" — moved onto a test-owned `UnixStream`, where the refusal arrives
   as three bytes on our own socket instead of as a child's exit code. After the loop
   `client` is a granted session (`OK\n` read, replay starting) and the test **never reads
   again until step 5** — no reader thread, no drain, no `setsockopt` (see "why the daemon
   blocks", below).
3. Poll `sandbox.path("s.log")` for `IN-MARKER-OK` for up to 5 s. Nothing is read from
   `client` in the loop, so at every iteration the test has consumed **zero replay bytes**.
4. Assert the log contains `IN-MARKER-OK` — input was serviced while the daemon was still
   writing the replay. On `origin/master` the daemon is parked in `write_all_blocking` (it
   cannot fit the replay into a peer that never reads, below) and never reads the queued
   command, so the 5 s poll expires and this assertion **fails**; with the fix it is read by
   the first `service_client_input` visit, right after the first 8 KiB slice.
5. **Bounded drain — there is no EOF to wait for.** The daemon keeps the connection open for
   live relay and closes it only on client close, session end or a poll error
   (`ghostd/src/main.rs:310-344`), so a `read_to_end` would sit in the 5 s read timeout and
   return `Err(WouldBlock)`. Read until the timeout instead, and let the byte bound stop the
   loop too — this states what "drain complete" means so it is not improvised:

   ```rust
   // "Drain complete" = a read returned its 5 s timeout, i.e. the replay plus whatever
   // the queued command itself printed have been delivered and the socket has been
   // silent for the whole timeout; or the daemon closed (`Ok(0)`, session end). A read
   // that returns bytes never completes it — a live socket always has more later.
   let mut received: Vec<u8> = Vec::new();
   let mut buf = [0u8; 32 * 1024];
   loop {
       match client.read(&mut buf) {
           Ok(0) => break,
           Ok(n) => {
               received.extend_from_slice(&buf[..n]);
               if received.len() as u64 > REPLAY_TAIL_BYTES + 4096 {
                   break; // stop reading; the assertion below reports the excess
               }
           }
           Err(e)
               if e.kind() == ErrorKind::WouldBlock
                   || e.kind() == ErrorKind::TimedOut =>
           {
               break
           }
           Err(e) => panic!("the drain failed: {e}"),
       }
   }
   assert!(!received.is_empty(), "the replay arrived after the ack");
   assert!(
       received.len() as u64 <= REPLAY_TAIL_BYTES + 4096,
       "the replay is bounded: {} bytes (bound {REPLAY_TAIL_BYTES})",
       received.len()
   );
   assert!(
       received.windows(11).any(|w| w == b"TAIL-MARKER"),
       "the replay keeps the log's newest bytes: {} bytes, tail {:?}",
       received.len(),
       String::from_utf8_lossy(&received[received.len().saturating_sub(120)..])
   );
   ```

   Both timeout spellings are accepted because `std` maps `SO_RCVTIMEO`'s `EAGAIN` to
   `WouldBlock` on Linux (`TimedOut` is the portable spelling); neither is a failure. On the
   green run the last read costs the full 5 s timeout — that is the terminator, not a hang.
   `TAIL-MARKER` is asserted **by presence**, not as a suffix: `replay_tail`
   (`ghostd/src/lib.rs:695-726`) snaps only the window's *first* line, so the bytes keep the
   log's own tail — `TAIL-MARKER\n` followed by the shell's prompt — and live output
   published after the replay can append too. `REPLAY_TAIL_BYTES + 4096` is the same slack
   the S2 test allows for the prompt and the command echo (`lifecycle.rs:1043-1050`);
   S2's byte bound is unchanged.
6. Run the **same, unchanged test file** against the pre-fix tree (it uses only the socket
   protocol and the public `REPLAY_TAIL_BYTES`, so it still compiles):
   `git stash push ghostd/src/main.rs ghostd/src/lib.rs`, then
   `CARGO_TARGET_DIR=$CTD nix-shell --run "bash ~/.hermes/scripts/build_gate.sh cargo test --manifest-path ghostd/Cargo.toml --test lifecycle a_client_is_heard_while_the_replay_drains -- --nocapture"`,
   paste that failure, then `git stash pop` and paste the green run. Both outputs go on the
   card: red before, green after. If the pre-fix run comes back **green**, that host buffered
   the whole replay — report it with `cat /proc/sys/net/core/wmem_default` and do **not**
   weaken the assertion (§4).

**Why the daemon blocks mid-replay — no `setsockopt`, no new dependency.** A 256 KiB replay
is larger than the queue an AF_UNIX stream peer is granted on a stock Linux. Measured on orac
with a `listen()`/`accept()` pair shaped exactly like `handle_client` (accepted fd
`O_NONBLOCK`, 8 KiB writes, `EAGAIN` → 1 ms retry — the loop at `ghostd/src/lib.rs:523-537`),
writer on the server side, peer reading nothing:

```
requested_rcvbuf=None effective_rcvbuf=212992 wrote_in_first_500ms=196608 first_block_at=196608 total_written=262144/262144 drained=262144
requested_rcvbuf=8192 effective_rcvbuf=16384  wrote_in_first_500ms=196608 first_block_at=196608 total_written=262144/262144 drained=262144
requested_rcvbuf=4096 effective_rcvbuf=8192   wrote_in_first_500ms=196608 first_block_at=196608 total_written=262144/262144 drained=262144
```

(probe: `~/.hermes/profiles/dev/cache/scratch/unixbuf_probe.py` → `python3 unixbuf_probe.py`;
kernel 6.18.38, `net.core.wmem_default` = 212992.) The writer stops at **196,608 B** of
262,144 B and never progresses until the peer drains, and the peer's `SO_RCVBUF` changes
nothing — AF_UNIX stream flow control is sender-side on this kernel. So the card's
`SO_RCVBUF` lever is a **no-op and is not used**: this test needs **no `setsockopt`, no
`nix::libc` call, no `nix` feature change and no `Cargo.toml` change**, and the surface stays
5 files / no new dependency. Headroom is 196,608 B of 262,144 B; if a host's
`wmem_default` differs, §4's fallback applies.

`replay_slices_covers_the_input_exactly` (unit, `ghostd/src/lib.rs`): empty → no slices; 1 B,
8 KiB, 8 KiB + 1 B and 201,593 B → every slice ≤ `REPLAY_SLICE_BYTES`, concatenation equals the
input byte for byte, slice count = `ceil(len / 8192)`.

**Reproduction, no GUI — Sitting B** (`src/session.rs` unit test, unique name under `dir()`):

`a_restore_paints_at_most_the_daemon_window`
1. `let name = unique_sess("test-restore-replay");` and write `pane_log_path(&name)`
   (`dir() = $XDG_DATA_HOME/ghostwave` or `~/.local/share/ghostwave`, `:70-79`) —
   `fs::create_dir_all(dir().join("panes"))` first — as **4 blocks of 256 KiB = 1 MiB**, each
   block exactly 256 KiB and closed by `BLOCK-<n>-END\r\n`.
   *1 MiB, not 4 × 64 KiB*: a 256 KiB log is exactly the cap, so the cap would drop nothing and
   the assertion could not fail on the pre-fix tree. A unique name under the real `dir()` is
   what the existing session tests already do (`save`/`load`); delete the file at the end.
   **Corrected after the CODE run (2026-12-06, `t_b5a17326`, probe recorded in its metadata):
   the 43-byte text filler this step first named cannot work.** `max_scrollback` is a **byte**
   budget, not a row count (ghostty `Screen::init`), and retention measured on libghostty-vt
   **0.2.2** is ~**893 rows** at 80×24 whatever the value asked for. With text filler the
   uncapped and the capped run both lose `BLOCK-0-END` to scrollback retention, so
   `!text.contains("BLOCK-0-END")` was vacuous and red-before-green unachievable. **The shipped
   fixture** (`write_blocked_pane_log`, `src/session.rs:740`) fills each block with an SGR run
   (`\x1b[38;5;214m`, 10 bytes) that paints no cells, so the whole log stays readable in one
   24-row screen. Every number the plan fixes is unchanged: 4 × 256 KiB, `max_scrollback:
   40_000`, cap 256 KiB, markers `BLOCK-<n>-END`.
2. `let mut term = Terminal::new(TerminalOptions { cols: 80, rows: 24, max_scrollback: 40_000 })
   .expect("a terminal")` — kept exactly as the plan fixes it. It does **not** hold the ~24,400
   rows an 80-column text paint would write (step 1's measurement); with the SGR filler nothing
   is scrolled out anyway, so a missing marker can still only mean "not painted", never
   "scrolled out of retention".
3. `let seed = replay_pane_log(&name, &mut term, 32 * 1024 * 1024, RESTORE_REPLAY_BYTES);`
4. Assert `seed.len() == 1024 * 1024` (retention unchanged) and read the painted text back —
   `term.select_all()` → `term.set_selection(Some(&sel))` → `term.format_selection_alloc(None,
   FormatOptions::new().with_trim(true).with_unwrap(true))` (the pattern at
   `src/term.rs:1103-1110`; `FormatOptions` is `libghostty_vt::selection::FormatOptions`) — and
   assert it contains `BLOCK-3-END` and **not** `BLOCK-0-END` / `BLOCK-1-END`: only the last
   window was painted.
5. **The pre-fix variant, named.** On the reverted tree the function takes **three** arguments,
   so the 4-arg test cannot be the red run. Run the same pane log through the 3-arg call:
   `git stash push src/session.rs src/pane.rs` (branch back to master's `replay_pane_log`),
   append the module below to the now-reverted `src/session.rs`, run
   `cargo test --lib restore_paint_prefix_repro -- --nocapture`, paste the failure, then
   `git checkout -- src/session.rs && git stash pop`. Expected: `!text.contains("BLOCK-0-END")`
   fails because the uncapped call painted all 1 MiB. Both outputs (red, then green) go on the
   card.

   ```rust
   #[cfg(test)]
   mod prefix_repro {
       use super::*;
       use libghostty_vt::{selection::FormatOptions, Terminal, TerminalOptions};

       #[test]
       fn restore_paint_prefix_repro() {
           let name = format!("test-restore-prefix-{}", std::process::id());
           let path = pane_log_path(&name);
           std::fs::create_dir_all(path.parent().expect("panes/")).expect("panes dir");
           let mut log: Vec<u8> = Vec::with_capacity(4 * 256 * 1024);
           let sgr = b"\x1b[38;5;214m"; // 10 bytes, paints nothing (see step 1)
           for block in 0..4u32 {
               let target = log.len() + 256 * 1024;
               let marker = format!("BLOCK-{block}-END\r\n");
               let body = target - marker.len();
               while log.len() + sgr.len() <= body {
                   log.extend_from_slice(sgr);
               }
               while log.len() < body {
                   log.push(b' ');
               }
               log.extend_from_slice(marker.as_bytes());
               assert_eq!(log.len(), target, "each block is exactly 256 KiB");
           }
           std::fs::write(&path, &log).expect("the pane log is written");
           let mut term = Terminal::new(TerminalOptions { cols: 80, rows: 24, max_scrollback: 40_000 })
               .expect("a terminal");
           let seed = replay_pane_log(&name, &mut term, 32 * 1024 * 1024); // pre-fix: 3 args
           assert_eq!(seed.len(), 1024 * 1024, "the whole log is still retained");
           let sel = term.select_all().expect("select_all").expect("a selection");
           term.set_selection(Some(&sel)).expect("install the selection");
           let opts = FormatOptions::new().with_trim(true).with_unwrap(true);
           let bytes = term.format_selection_alloc(None, opts).expect("format").expect("text");
           let text = String::from_utf8_lossy(bytes.as_ref()).into_owned();
           let _ = std::fs::remove_file(&path);
           assert!(!text.contains("BLOCK-0-END"), "the uncapped restore painted the oldest block");
           assert!(text.contains("BLOCK-3-END"), "the newest block is painted");
       }
   }
   ```

6. Plus `synthetic log of the measured shape` (200 KB, 888 `\n`, 752 `\r`, 20,280 CSI in the
   §0 proportions, one 23.5 KB line) fed through `replay_pane_log` with the cap: the paint is
   ≤ 256 KiB and the parser accepts it (no panic, no error).

**What still needs the owner's laptop (`NEEDS-VULCAN`, not verified here):** the GUI symptom
itself — a pane that shows the same scrollback again after a reconnect and answers no key.
Checks to run there, named so stage 4 does not have to invent them:
`ls -l ~/.local/share/ghostwave/panes/*.log | sort -k5 -n | tail` around the session (a log
holding N × 201,593 B confirms the restore-amplification path); and with `GHOST_ICED_DEBUG=1`,
whether a keystroke after a reconnect reaches the pane. Both are observations, not fixes.

**Disk, before anything is compiled — two filesystems, and only one of them is the build's.**
On orac `/var/build` (where the CTD lives, and where the stale per-card build dirs are) is a
**separate filesystem** from `/` (where the worktree, its git objects and the lifecycle tests'
`/tmp` sandboxes live), so both are checked:
`df -h /var/build` **and** `df -h /`. Stale per-card build dirs from finished jobs hold
~14 GB — `/var/build/t_983c9289` (3.2 G), `/var/build/t_5d2812c6` (5.4 G),
`/var/build/t_c3c8ad28` (5.3 G) — and deleting them frees `/var/build`, **not** `/`. Stage 3
frees those **first** (build artifacts, not user data), then blocks the card if
`/var/build` cannot reach ~10 GB free (one incremental iced + libghostty build) or `/`
cannot reach ~2 GB free (source, git, the test sandboxes) — instead of half-building. Free
numbers on this box move by gigabytes between checks: read them, never trust a quoted figure.

### 3. Scope edges

Done: a named per-slice bound on the daemon's replay with the client's input serviced between
slices (`REPLAY_SLICE_BYTES = 8 KiB`), and a named paint bound on the app's restore replay
(`RESTORE_REPLAY_BYTES = 256 KiB`, mirroring `REPLAY_TAIL_BYTES`), with tests for both that
fail on the pre-fix tree.

Explicitly **not** done, and why:
- **Replay resume offsets** (continuing from a saved byte position) — excluded by the card.
- **The retry loop itself** (`reconnect_pass`, 5 attempts at doubling delays) — bounded
  already; the fix makes one attempt cheap, it does not change how many happen.
- **Dropping the app's pane-log retention** (`max_log_mb`) or de-duplicating replays inside
  the pane log — that is the data model behind session restore, and a copy is what makes
  history survive; the paint cap is the screen half and is enough for this report.
- **Deferring `spawn_child` to drain a restore incrementally** — see §1/B: it adds a pane
  lifecycle state for no measured gain.
- **`COALESCE_QUEUE` 64 → 8** (2 MiB → 256 KiB in flight): looked at and rejected for scope.
  2 MiB is 64 updates of ≤ 32 KiB, ~tens of milliseconds of parse on this hardware, and the
  queue only fills when the UI is already behind; it is not the reported failure. Recorded
  here so stage 4 sees it was considered, not missed.
- **The daemon's live-phase `client_out` and its unbounded `mpsc::channel`** (`main.rs:232`)
  while a client is slow during *live* output — a real unbounded queue, a different defect,
  and S2 already excluded it.
- The `OK\n` handshake, tombstone/kill semantics, session-file format, `config.toml` keys,
  upstream, any new dependency.
- `force_repaint` being written in 25 places and read in none — dead state, unrelated; noted
  for whoever cleans it up.

### 4. Risks / unknowns

| Risk | The check that resolves it |
|---|---|
| A single 201 KB replay is milliseconds of VT parse on this box, so it may not be the owner's wedge at all. | The plan does not claim it is. The two unbounded paths in §0 are defects on their own (input dead during replay; 32 MB painted on restore); the installer check in §2 (pane-log sizes on the laptop) is what confirms the compounding hypothesis. If CODE finds the lifecycle test cannot be made red-then-green, it says so instead of weakening the assertion. |
| The non-reading client's queue might hold the whole 256 KiB replay, so the pre-fix daemon never blocks and step 4 passes before the fix. | Measured on this kernel: a 256 KiB AF_UNIX stream write to a peer that never reads stops at **196,608 B**, and the peer's `SO_RCVBUF` changes nothing (probe pasted in §2). If a host grants more (`cat /proc/sys/net/core/wmem_default`), the pre-fix run comes back green — report that honestly with both outputs and the sysctl value; never turn the assertion into a sleep or weaken it. |
| The post-fix green could race the socket buffer filling: once it does, the daemon is parked in `write_all_blocking` (`ghostd/src/lib.rs:523-537`) for the next slice and services no input until the client drains. | The test cannot lose that race: the command shares the `SIZE` write and is left queued by the size reader, so the first `service_client_input` after the first slice reads it — the green does not depend on beating the buffer. If it still fails for this reason, report it; never weaken the assertion. (For a real client the fix still only bounds the gap *between* input visits: a socket that is full parks it until the peer drains.) |
| Servicing input during the replay interleaves client bytes with history. | Harmless and correct: the client's bytes go to the **pty**, not to the socket; the socket still carries replay-then-live. A resize (`SIZE`/DCS) during a replay is applied, which is what a reattaching laptop needs. |
| Moving the DCS machine into `ClientInput` regresses input handling. | It is a move, not a rewrite: the existing DCS/size tests and `a_busy_attach_is_not_reported_as_ended` must pass untouched, and a table test on `ClientInput::feed` (split DCS across chunks, `ESC` + non-`P`, 64-byte overflow) pins the three subtle branches. |
| Capping the restore paint loses scrollback the user could see before. | Retention is unchanged (the full tail is still read and still seeds the new log); only the *paint* is capped. A remote pane's daemon can only ever send 256 KiB back anyway. Covered by the seed assertion in §2/B. |
| Disk is full before the build starts. | §2's check covers **both** filesystems: free the three stale target dirs on `/var/build`, then re-check `df -h /var/build` and `df -h /`; block if either is short. |
| Test flakiness on a 4-core shared box. | Every new assertion is on ordering and byte counts, not wall clock; the only timing is a 5 s poll bound. |

### 5. What stage 3 (CODE) must do — ordered

1. `df -h /var/build` and `df -h /` — **two filesystems**: the CTD and the stale dirs are on
   `/var/build`, the worktree and the tests' `/tmp` sandboxes on `/`. Free
   `/var/build/t_983c9289 /var/build/t_5d2812c6 /var/build/t_c3c8ad28`, then re-check both and
   block if either is short (§2 "Disk").
2. Run the two suites once, record the passing counts as the baseline.
3. `ghostd/src/lib.rs`: `REPLAY_SLICE_BYTES`, `replay_slices`, its unit test; run
   `cargo test --manifest-path ghostd/Cargo.toml --lib`.
4. `ghostd/src/main.rs`: `ClientInput` (a move of `:257-304`), `service_client_input`, the
   sliced replay loop in `handle_client`; run the ghostd suite — every existing lifecycle test
   must stay green before the new test is added.
5. `ghostd/tests/lifecycle.rs`: `a_client_is_heard_while_the_replay_drains` — test-owned
   `UnixStream`, the command sent in the same write as the `SIZE` line, the **busy retry** of
   §2/A step 2 (only a granted `OK\n` is asserted; anything else is dropped and retried at
   200 ms under a 20 s deadline, re-sending both lines), and the **bounded drain** of §2/A
   step 5 (no `read_to_end`/EOF — the 5 s read timeout or the byte bound ends it, and
   `TAIL-MARKER` is asserted by presence). Run it alone, then the suite; then the pre-fix run
   `git stash push ghostd/src/main.rs ghostd/src/lib.rs` → run the same test → paste the red
   result → `git stash pop` → paste the green one. Both on the card. The red run must fail at
   step 4's log assertion (input unserviced during the replay), not at the retry deadline or
   the drain: if it fails there instead, the pre-fix daemon refused for a different reason —
   report that, never weaken the retry or the assertion.
6. `src/session.rs`: `RESTORE_REPLAY_BYTES` + the paint cap +
   `a_restore_paints_at_most_the_daemon_window` and the measured-shape case; `src/pane.rs`: the
   two call sites (`restore` full, `restore_remote` capped). Then the pre-fix run:
   `git stash push src/session.rs src/pane.rs`, append the `prefix_repro` module from §2/B to
   the reverted `src/session.rs` (3-arg call), `cargo test --lib restore_paint_prefix_repro --
   --nocapture`, paste the failure, then `git checkout -- src/session.rs && git stash pop` and
   paste the green run. Both on the card.
7. Full gate (§2) on both manifests; reconcile counts against the step-2 baseline; paste output.
8. Commit in that order (const+slicer → daemon loop → lifecycle test → restore cap → call
   sites), push `wt/fix-replay-screen-updates`, add the `NEEDS-VULCAN` GUI caveat and the
   disk note to the PR body. No PR at PLAN stage; stage 3 opens it.

### 6. Bite-size split

**Two sittings, and they do not share a file.**

- **Sitting A — daemon** (`ghostd/src/lib.rs`, `ghostd/src/main.rs`,
  `ghostd/tests/lifecycle.rs`): one behaviour, "the replay is sliced and the client is heard
  while it drains", ~140 changed lines, one suite (`--manifest-path ghostd/Cargo.toml`).
- **Sitting B — app** (`src/session.rs`, `src/pane.rs`): one behaviour, "a restore paints at
  most one daemon replay window", ~40 changed lines, the root suite.

A sits first because it is the report's own path (the reconnect), B is the compounding path.
If the manager wants one CODE card, it is two clear commits on one branch and one gate run; if
it wants two, B does not depend on A's code, only on the branch.

### 7. Round 2 — what changed, and only this

Plan-review round 1 (`t_f922a8e0`) required three changes; nothing else was re-opened.

- **F1 (blocker) — Sitting A's reproduction is now executable and red before the fix.** The
  client is a **test-owned `UnixStream`** the test opens and never reads after the 3-byte `OK\n`
  ack (the `attach_raw` drain thread is gone from the path), and the command rides in the same
  write as the `SIZE` line so it is already queued when the replay starts. `setsockopt` is
  **not** used anywhere: measured on this kernel, a peer's `SO_RCVBUF` does not bound an AF_UNIX
  stream writer at all (196,608 B of 262,144 B in three configurations; probe output pasted in
  §2), so the "shrink the client's receive buffer" step is deleted rather than re-specified, and
  with it any `nix::libc`/`Cargo.toml` question — the surface stays 5 files / no new dependency.
  Red-then-green is still required, both outputs pasted (`§2/A` step 6, `§5` step 5).
- **F2 (major) — Sitting B names its pre-fix run.** The 4-arg cap test cannot be the red run;
  the pre-fix variant is the **3-arg** call on the same 1 MiB pane log, with its stash set
  (`git stash push src/session.rs src/pane.rs`), the exact module to append, and the restore
  step back to the branch — in `§2/B` step 5 and `§5` step 6. The log is 4 × 256 KiB rather
  than 4 × 64 KiB because 256 KiB is exactly the cap and would have dropped nothing, and the
  blocks are filled with an SGR run that paints no cells: `max_scrollback` is a byte budget
  (~893 rows at 80×24 on 0.2.2), so a text filler lets scrollback retention mask the paint
  (§2/B step 1, corrected by round 3).
- **F3 (major) — the disk check names both filesystems.** Build space (`df -h /var/build`, where
  the CTD and the stale target dirs are) and workspace/scratch space (`df -h /`, where the
  worktree and the `/tmp` sandboxes are) are checked separately; the stale-dir cleanup and the
  block-if-short rule stay, and no free-space number is asserted (`§2` "Disk", `§5` step 1,
  `§4`).
- **Note taken (not a defect):** `§4` gains the opposite risk to the pre-fix one — the post-fix
  green racing a full socket buffer, where the daemon is parked in `write_all_blocking` and
  services no input until the client drains — with the existing "report honestly, never weaken
  the assertion" fallback, plus the reason this test cannot lose that race.

### 8. Round 3 — the DCS size parse, and the fixture measurement (CODE review round 1)

Two review findings, both fixed on this branch; nothing else was re-opened.

- **F1 (code) — a mid-session resize could never reach the pty.** `ClientInput::feed`'s
  complete-DCS branch had two stacked defects, both inherited from the pre-branch inline
  machine: the prefix was `b"Pgw-size "` while `dcs_buf` always begins with the `ESC`
  introducer (so it never matched), and the collected buffer's 2-byte ST (`ESC \`) was never
  stripped (so `<rows>\` failed `u16::parse`). The initial `SIZE c r\n` handshake was
  unaffected; only resize during a live attach was dead. Fixed by parsing against the shared
  `ghostd::DCS_SIZE_HEAD` (`\x1bPgw-size `, now also used by `strip_dcs_sizes`) and slicing
  the terminator off before parsing. The behaviour is now pinned by
  `client_input_applies_a_size_message_to_the_pty` (`ghostd/src/main.rs`), which feeds the
  split message into a real `nix::pty::openpty` master and asserts `TIOCGWINSZ` reads back
  120×40; it fails at `Some((80, 24))` before the fix and passes after. The file-sink test
  keeps the "never forwarded" half and no longer claims the applied half it cannot observe.
- **F2 (docs) — §2/B's filler premise is measured false.** Corrected in §2/B step 1–2, in
  the `prefix_repro` module, and in §7's F2 echo: `max_scrollback` is a byte budget
  (~893 rows at 80×24 on libghostty-vt 0.2.2), and the shipped fixture is the SGR filler.
  No number the plan fixes changed.
