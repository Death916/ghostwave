# t_74a91bae — card 8: `split_toward`, input mode/repeat/release, `FocusTab` sync

Findings H16, H17, H18, M16 and O8 (`Shift+Home`) of `REVIEW-FINDINGS.md`, at master
`6bdc501`. Branch cut from `origin/master` `8f21261`. Files: `src/app.rs`, `src/input.rs`,
`src/keymap.rs`, `src/main.rs`.

## What was wrong (measured at 8f21261)

- `split_toward` returned on the **first** split whose axis matched, top-down, so in
  `A | (B | C)` a resize of B or C moved the root divider two columns away. The new test
  reproduced it: `left: Split(3)` (the root) where the inner `B | C` split was expected.
- `key_press` in `Mode::Locked` unlocked on `m.contains(CTRL)`, so `Ctrl+Shift+G` (and
  `Ctrl+Alt+G`) unlocked too — the new test failed with `left: Normal`.
- `entry_bind` ran before `keymap::handle` in **every** mode, so `Ctrl+p` inside
  `RenameTab` swapped the prompt into Pane mode without touching `rename_buf`
  (`left: Pane`), and `Ctrl+s` inside `Search` left search for Scroll.
- `Mode::Resize` sat in `was_modal`, so one resize key dropped out of the mode
  (`left: Normal`); `Move`, `Scroll` are sticky, so resize now matches them.
- `repeat()` returned early for every non-Normal/Locked mode (holding a resize or scroll
  key never repeated, a held key in a rename prompt never typed) and, in Normal, bypassed
  `remote_dead_key`, `global_binds` and the `Shift+ArrowUp/Down` scroll binds.
- `key_release()` sent straight to `input_pane()`, so with `sync_panes` on the press
  reached every terminal and the release only one — an unbalanced kitty
  press/release pair per pane — and it forwarded releases of `Shift+Arrow*` and of keys
  belonging to a disconnected remote pane.
- `Message::FocusTab` set `active_tab` directly instead of `goto_tab`, losing `last_tab`,
  the scratchpad keyboard hand-back and leaving a rename prompt open on the old tab;
  `Tab::focus_id` moved `Tab::active` but not the cell's `active`, so focusing another
  member of a stack left the cell showing the previous one.
- `Shift+Home` was wired to `ScrollToBottom`, the same as `Shift+End` (O8).

## What changed

- `split_toward` walks to the leaf, keeping the **last** split on the axis (`best`), and
  returns it at `Node::Pane` — the nearest ancestor, i.e. the boundary next to the pane.
- `key_press`: exact `m == Mods::CTRL` for the Locked unlock; the entry-chord lookup is
  skipped in `prompt_mode()` (the three rename prompts, `EnterSearch`, `Search`); `Resize`
  is out of `was_modal`, so `Esc`/`Ctrl+n` are what leave it.
- `repeat()` dispatches modal repeats through `keymap::handle` (so a held `l` in Resize
  keeps resizing, a held character in a prompt keeps typing) and repeats Normal by the
  press's own dispatch — global binds and the Shift+Arrow scroll lines included.
- `key_release()` goes through `send()` (scratchpad, then every terminal when sync is on),
  and drops releases for a disconnected remote pane and for the two Shift+Arrow keys whose
  press was consumed as scroll.
- `Message::FocusTab` calls `goto_tab` and leaves `RenameTab`/`RenamePane`;
  `Tab::focus_id` also sets `cell.active` to the pane's position in the stack.
- `Shift+Home` → new `Action::ScrollToTop`.

## Where the ScrollToTop call sits

`Pane::scroll_to_bottom` and `TermPane::scroll_to_bottom` are thin wrappers around
`Terminal::scroll_viewport(ScrollViewport::…Top/Bottom)`; there was no top wrapper and
`src/pane.rs` / `src/term.rs` are not this card's files. `Action::ScrollToTop` therefore
calls the public `pane.term.term.scroll_viewport(ScrollViewport::Top)` and sets the same
two flags the wrappers set (`TermPane::force_repaint`, `Pane::dirty`). If a later card
touches `pane.rs`, folding this into `Pane::scroll_to_top` is a two-line change.

## Tests

RED first, on the base tree (before any fix), each for the right reason:

| test | base failure |
|---|---|
| `split_toward_picks_nearest_ancestor_in_three_column_layout` | `left: Split(3)` (root) |
| `locked_mode_ignores_ctrl_shift_g` | `left: Normal` — it unlocked |
| `resize_mode_is_sticky` | `left: Normal` after one `l` |
| `entry_bind_does_not_hijack_rename_tab` | `left: Pane` |
| `shift_home_scrolls_to_the_top` (O8, added with the fix) | offset stayed above the top |

Green after: bin suite 256 passed (252 tests on `8f21261` + 4 new; `shift_home` makes 257).
No pre-existing test changed contract: `mode_entry_binds_enter_and_leave_each_mode`,
`resize_and_move_modes_change_the_tree` and `locked_mode_swallows_binds_and_only_ctrl_g_unlocks`
still pass unmodified.
