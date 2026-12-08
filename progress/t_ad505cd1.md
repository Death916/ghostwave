# t_ad505cd1 — scratchpad visibility independent of any other pane

Stage 3 (CODE) of relay job t_ad505cd1, following the stage-1 plan (card t_983c9289,
comment 302). Base cf95ad2, branch `wt/fix-scratchpad-pane-independence`.

## What changed

The scratchpad terminal is no longer a tab pane. `ScratchpadState` owns it
(`pane`, `rect`, `is_open`, `keyboard_focus`) and the app paints it as its own
overlay layer for every tab, so nothing about its visibility depends on a tab's
`panes`, its grid or its active index.

- `src/scratchpad.rs` — `toggle()` no longer pushes into `tab.panes` or writes
  `tab.active`; it spawns into `self.pane`, resolves `self.rect` and sets
  `is_open`/`keyboard_focus`. `toggle_state()` only flips `is_open` (closing also
  gives the keyboard back). `pane()` → `pane_id()`, plus `pane_handle()`,
  `rect()`, `has_keyboard_focus()`. `ScratchpadState` has a hand-written `Debug`
  because the owned `Pane` is not `Debug`.
- `src/app.rs` — `pane_by_id()` resolves the scratchpad handle, the pty
  subscription and `relayout()` include it, `set_window()` records the window size
  for the overlay geometry, `input_pane()` routes terminal keys, and every focus
  change (focus/dir/next/index, split, stacked, content, new tab, goto tab, the
  last-tab reset) takes the keyboard back from the overlay without hiding it.
- `src/main.rs` — `float_layer` keeps painting user floats; the per-pane widget is
  factored into `pane_layer` and a new `scratchpad_layer` draws the scratchpad at
  its own rect on every tab (above the floats). New `Message::FocusScratchpad`
  (overlay click) takes the keys without touching layout focus. Search targets
  `input_pane()`.
- `src/input.rs` — key release, `send`, scrollback page keys, copy/paste/clear,
  search and scroll all target `input_pane()`; `content_key` refuses to take a
  key while the scratchpad holds the keyboard.

## Behaviour changes to call out in review

- The overlay now paints on every tab and survives closing the tab that spawned
  it — that is the requested independence.
- The grid's focus frame shows the layout pane focused underneath the overlay.
- Geometry is resolved again on every open, so a window resize while the scratchpad
  is hidden is picked up; a resize while it is open keeps the rect until the next
  open (same as the old float).
- Out of scope, unchanged: `remote_dead_key` (`src/input.rs:51-53`) still swallows
  every Normal-mode key, F12 included, while the focused layout pane is a
  disconnected remote pane.

## Verify (real output)

```
$ CARGO_TARGET_DIR=/var/build/t_5d2812c6 build_gate.sh nix-shell --run 'cargo check --all-targets'
    Finished `dev` profile [optimized + debuginfo] target(s) in 13.94s
   (2 pre-existing `unused_mut` warnings in src/input.rs tests, untouched by this change)

$ ... nix-shell --run 'cargo test --bin ghostwave -- scratchpad repro_ the_scratchpad'
running 14 tests
test result: ok. 14 passed; 0 failed; 0 ignored; 0 measured; 197 filtered out

$ ... nix-shell --run 'cargo test'
     Running unittests src/lib.rs
test result: ok. 96 passed; 0 failed
     Running unittests src/main.rs
test result: ok. 211 passed; 0 failed
     Running tests/flood_throughput.rs
test result: ok. 1 passed; 0 failed
     Running tests/term_core.rs
test result: ok. 6 passed; 0 failed
   Doc-tests ghostwave
test result: ok. 0 passed; 0 failed
```

Pre-fix evidence (stage 1, same assertions, cf95ad2) is in card t_983c9289:
grid 2→1 when a pane opened with the scratchpad open, `Ctrl+w` a no-op,
`Ctrl+p f` permanently killing the scratchpad's float, and close restoring
layout cell 0 instead of the focused pane.
