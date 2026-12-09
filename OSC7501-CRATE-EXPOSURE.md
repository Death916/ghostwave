# OSC 7501 exposure in the `libghostty-vt` crates — independent re-verification

Card: `t_29972fbe` (verification only; no code changed). Checked 2026-12-08 ~02:35 PST.

Question: does any **published** `libghostty-vt` / `libghostty-vt-sys` crate expose OSC 7501
(the Program Status Protocol) in its Rust API? Verdict below.

## 1. Registry state (crates.io API, `User-Agent` set)

`GET https://crates.io/api/v1/crates/<name>` — both crates, every version:

| version | `libghostty-vt` published | `libghostty-vt-sys` published | yanked |
|---|---|---|---|
| 0.1.0 | 2026-03-28T19:13:41Z | 2026-03-28T19:12:50Z | no |
| 0.1.1 | 2026-03-28T19:46:12Z | 2026-03-28T19:45:41Z | no |
| 0.2.0 | 2026-06-16T16:26:04Z | 2026-06-16T16:22:58Z | no |
| 0.2.1 | 2026-07-18T18:04:40Z | 2026-07-18T18:04:37Z | no |
| **0.2.2** | **2026-09-28T12:46:33Z** | **2026-09-28T12:46:31Z** | no |

- `libghostty-vt`: `max_version = newest_version = max_stable_version = 0.2.2`,
  `updated_at = 2026-09-28T12:46:33Z`, 230,765 downloads, 5 versions.
- `libghostty-vt-sys`: identical shape — newest **0.2.2**, 2026-09-28, 115,095 downloads.
- No 0.3, no 1.x, no prerelease, nothing yanked. Newest crate as of this check: **0.2.2, 2026-09-28**.

## 2. Per-version: is OSC 7501 exposed in the Rust API?

Method: every one of the 10 published `.crate` tarballs downloaded from
`https://crates.io/api/v1/crates/<name>/<version>/download`, unpacked, grepped
(`grep -rn '7501'` over the whole tree; `program_status|PROGRAM_STATUS` likewise).

| version | 7501 in the crate tree | OSC command enum covers 7501? | exposed in Rust API |
|---|---|---|---|
| `libghostty-vt` 0.1.0 | 0 hits | no `OscCommandType` module exists in that version | **no** |
| `libghostty-vt` 0.1.1 | 0 hits | no `OscCommandType` module exists | **no** |
| `libghostty-vt` 0.2.0 | 0 hits | 22 commands, none for 7501 | **no** |
| `libghostty-vt` 0.2.1 | 0 hits | 22 commands, none for 7501 | **no** |
| `libghostty-vt` 0.2.2 | 0 hits | 22 commands, none for 7501 | **no** |
| `libghostty-vt-sys` 0.2.0 / 0.2.1 / 0.2.2 | 0 hits | same 22-constant `OscCommandType` | **no** |
| `libghostty-vt-sys` 0.1.0 / 0.1.1 | 0 hits | no `OscCommandType` module | **no** |

The public OSC command enum, `libghostty-vt-sys-0.2.2/src/bindings.rs:3101` (bindgen output),
verbatim and abbreviated only by eliding the middle:

```rust
pub mod OscCommandType {
    #[doc = " OSC command types.\n"]
    pub type Type = ::std::os::raw::c_uint;
    pub const INVALID: Type = 0;
    pub const CHANGE_WINDOW_TITLE: Type = 1;
    …
    pub const KITTY_TEXT_SIZING: Type = 22;
    pub const TYPE_MAX_VALUE: Type = 2147483647;
}
```

The safe wrapper, `libghostty-vt-0.2.2/src/osc.rs:117-149` maps every one of those and then
discards anything else:

```rust
            Type::KITTY_TEXT_SIZING => CommandType::KittyTextSizing,

            _ => return None,
```

and `libghostty-vt-0.2.2/src/osc.rs:192` `pub enum CommandType<'p>` ends at the same 22
variants (`… ConemuComment, KittyTextSizing,`). There is no 7501 variant, no
`ProgramStatus` variant, and no `on_program_status`-style terminal effect — the effect
callbacks in `src/terminal.rs` are exactly `on_pty_write`, `on_bell`, `on_enquiry`,
`on_xtversion`, `on_title_changed`, `on_pwd_changed`, `on_size`, `on_color_scheme`,
`on_device_attributes`, `on_clipboard_write`.

## 3. `libghostty-vt-sys` engine pin — 0.2.2 did NOT move the engine

`libghostty-vt-sys-0.2.2/build.rs:8`:

```rust
const GHOSTTY_COMMIT: &str = "a887df42c56f6de86c0fe6da9c4eeca37931e083";
```

Byte-for-byte the same constant as `libghostty-vt-sys-0.2.1/build.rs` (line 7). Diffing the two
published crates confirms the release is a build-script fix, not an engine bump:

- `src/bindings.rs`: 4068 lines in both, `diff` → empty.
- `src/osc.rs`: identical in both safe wrappers, `diff` → empty.
- `build.rs` differs only in Windows static-lib naming (`static:+verbatim=ghostty-vt-static.lib`)
  and the new `LIBGHOSTTY_VT_SYS_CPU` option.

So "newest crate" and "newest engine" are not the same thing: 0.2.2 ships the July engine.

## 4. Where 7501 actually lives upstream, and why the pin cannot see it

- ghostty PR **#14560** "libghostty-vt: program status protocol (OSC 7501)" — author mitchellh,
  **merged 2026-10-06T21:59:44Z**, merge commit `a4aacd918ba9e79929ff608034c60a4341773ef0`.
- `https://raw.githubusercontent.com/ghostty-org/ghostty/a887df42…/src/terminal/osc/parsers/program_status.zig`
  → **HTTP 404** (the pinned commit predates the merge; 2026-07-11).
  Same path on `main` → **HTTP 200**, 29,048 bytes, header
  `//! OSC 7501: Program Status Protocol`.
- The released **C** API on `main` carries the feature — `include/ghostty/vt/osc.h:107`
  `GHOSTTY_OSC_COMMAND_PROGRAM_STATUS = 28`, `include/ghostty/vt/terminal.h:2644`
  `GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS = 47`, struct `GhosttyTerminalProgramStatus`
  (terminal.h:1391) and callback typedef `GhosttyTerminalProgramStatusFn` (terminal.h:1469).
- **None** of `7501`, `program_status`, `PROGRAM_STATUS`, `GhosttyTerminalProgramStatus` occurs
  anywhere in the published `libghostty-vt-sys 0.2.2` tree. The bindings were generated from the
  July engine, so the new constants do not exist to bind.

## 5. ghostwave's own state (card premises checked, two are stale)

- `Cargo.toml:18` — `libghostty-vt = { version = "0.2.2", features = ["png"] }`; `Cargo.lock`
  pins `libghostty-vt 0.2.2` / `libghostty-vt-sys 0.2.2`. The card expected 0.2.1: **stale**,
  master moved to 0.2.2 in `9b0164c` ("deps(libghostty): bump to 0.2.2, the empty-OSC-52
  clipboard soundness fix").
- `src/program_status.rs` on `wt/osc7501`: **no branch named `wt/osc7501` exists.** The file
  exists on exactly one ref, `origin/test/osc7501-58ba551` @ `14a315a` (2026-10-15), 1685 lines,
  and is **not** an ancestor of master (`git merge-base --is-ancestor` → false). On master
  (`cf95ad2`), `git grep 'program_status|7501' master -- src tests Cargo.toml` → no hits. Re-checked
  on `origin/master` `4f7f310` after merging forward: still no `program_status.rs`, still no 7501
  hit, `Cargo.toml:18` still `0.2.2`, `Cargo.lock` still `libghostty-vt 0.2.2` / `-sys 0.2.2`.

Correcting the record: the 2026-10-14 `PROGRESS.md` note said *"`libghostty-vt-sys` — the crate
that carries the engine — is still 0.2.1 (2026-07-18)"*. That bullet is out of date — **0.2.2 of
`-sys` has been published since 2026-09-28** — but the conclusion it supported survives for a
stronger reason: 0.2.2 pins the *same* ghostty commit, so the newer crate still cannot parse 7501.

## 6. Out of scope but material (recorded so nobody re-derives it)

crates.io `q=libghostty` turned up forks that **do** ship the API. Spot-checked by downloading
and reading:

- `vtmux-ghostty-vt 3.8.0-rc.3` (safe wrapper, "vtmux's fork of libghostty-vt-sys"): full API —
  `src/terminal.rs:1862 pub fn on_program_status`, `:2003 clear_program_status`,
  `:1951 pub struct ProgramStatusReport { state, kind, progress, id, app, title, message }`,
  `ProgramStatusState`/`ProgramStatusKind`; `-sys` has `OscCommandType::PROGRAM_STATUS = 28` and
  `TerminalOption::PROGRAM_STATUS = 47`.
- `ghostty-vt 0.9.0+ghostty-vt.1.0.1` (safe wrapper): identifier only —
  `src/osc.rs:146 Type::PROGRAM_STATUS => CommandType::ProgramStatus`, payload-less variant at
  `:203`, no report callback anywhere in the crate.

That does **not** re-arm anything for `libghostty-vt`; it is a different dependency decision.

## Verdict

**STILL BLOCKED.** No published version of `libghostty-vt` or `libghostty-vt-sys` — through
newest **0.2.2 (2026-09-28)** — exposes OSC 7501 in any form: the OSC command enum stops at
`KITTY_TEXT_SIZING = 22`, the safe wrapper maps that enum and returns `None` for everything else,
and the crate's vendored ghostty engine is pinned at `a887df42` (2026-07-11), three months before
PR #14560 merged (2026-10-06). The public C symbols that would be bound
(`GHOSTTY_OSC_COMMAND_PROGRAM_STATUS`, `GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS`,
`GhosttyTerminalProgramStatusFn`) do not appear in the 0.2.2 bindings.

Re-arm condition, unchanged: a published `libghostty-vt` release whose `OscCommandType` carries
7501 / `PROGRAM_STATUS`.

### Not verified here

- No compile or test run (this card forbids code changes); nothing is claimed about aarch64.
- The engine commit inside the vtmux fork was not read; only its published Rust surface.
- `uzaaft/libghostty-rs` repository tags/branches were not queried this run — the registry is
  the authority for "published" anyway.
