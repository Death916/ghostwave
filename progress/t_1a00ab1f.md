# t_1a00ab1f — kitty graphics: bounds overflow, grayscale PNG ingest, thread-local decoder

Card 4 of the 12-card fix wave (findings C7, H9, H10). All three live in
`src/term.rs` and all three were reachable from a remote client's APC payload:
the crop rectangle, the PNG colour type, and the thread that builds a pane.

## C7 — `crop_rgba` / `widen_rgba` arithmetic

`crop_rgba` tested the source rectangle with `sx + sw > w || sy + sh > h`. Under
`cfg(test)`/debug that is an `attempt to add with overflow` panic; under release
it wraps, so a placement of `sx = u32::MAX, sw = 1` passed the bounds check and
then indexed `full[start..start + row_len]` past the end of the buffer — a panic
from a payload a client controls. The fix is the checked form the guide gives:
`sx.checked_add(sw).is_none_or(|end| end > w)`, and the same for the y axis.

The rest of the function was added alongside it because the same class of bug
sits one line down: `stride`, `row_len`, `row_len * sh` and the row start were
all plain `usize` products, and `full`'s length was never checked at all — the
only thing keeping `start + row_len` inside the slice was that callers happened
to pass a buffer exactly `w * h * 4` long. Every one of those is now `checked_*`
and `full.len()` is compared against `w * h * 4` up front, so `crop_rgba` is
safe against any `full` it is handed, not just the one `placement_rgba` builds.
`widen_rgba` got the same treatment for `px * 4`, `px * 3`, `px * 2` and the
`Vec::with_capacity`.

## H9 — grayscale PNGs were stored as a 1-byte-per-pixel buffer

`PngDecoder::decode_png` copied `buf[..info.buffer_size()]` straight into the
`DecodedImage`, i.e. it handed libghostty whatever layout the `png` crate
produced. `Transformations::ALPHA | STRIP_16` expands palette images and sub-8-
bit gray to one byte per channel and strips 16-bit, but it does **not** convert
gray to RGBA: an 8-bit grayscale PNG decodes to `w * h` bytes, and libghostty
stores RGBA8 only, so the image was rejected outright. Measured before the fix:
a 2×2 grayscale PNG fed through `TermPane` was not stored at all
(`child: the grayscale PNG was not stored`).

The transformations stay as they are — they are what guarantees the output is
one byte per channel and that palette images arrive as RGB(A) rather than as
`ColorType::Indexed` — and the decoder now widens the four layouts that can
survive that step (RGBA, RGB, gray+alpha, gray) into `w * h * 4` bytes, and
returns `None` for anything else. The resulting length is checked against
`w * h * 4` before it is copied, so a 16-bit image that somehow escaped
`STRIP_16` is rejected instead of being handed to libghostty with a length its
geometry does not match.

## H10 — `Once` made the decoder process-global, but registration is thread-local

`install_png_decoder_once` used a process-wide `Once`. libghostty's
`set_png_decoder` is per-thread, so the first thread to build a pane decided
whether *every* thread got a decoder: any later pane built on another thread
called `install_png_decoder` zero times and its `kitten icat` payloads were
rejected. `PNG_DECODER_STATE` is a `thread_local!` `RefCell<Option<Result<(),
String>>>`, so each thread runs the install exactly once and replays its own
outcome on later calls. The `Mutex<Option<String>>` that had been carrying the
error across the process went with it — the error is now per-thread, which is
what the registry it describes actually is.

One consequence for the tests: the decoder can no longer be installed once and
seen by everything, so the grayscale test re-execs itself like
`a_fresh_process_accepts_a_kitty_png` does. Installing on the shared test thread
would poison `png_payload_is_rejected_without_a_decoder`, which asserts a
decoder-less thread rejects PNGs.

## Proof

RED, before the fix (build gate, `nix-shell`, `CARGO_TARGET_DIR=/var/build/ghostwave`):

```
test term::tests::crop_rgba_rejects_u32_overflow ... FAILED
thread 'term::tests::crop_rgba_rejects_u32_overflow' panicked at src/term.rs:753:30:
attempt to add with overflow

test term::tests::png_decoder_widens_grayscale_png_to_rgba8 ... FAILED
thread 'term::tests::png_decoder_widens_grayscale_png_to_rgba8' panicked at src/term.rs:2333:14:
child: the grayscale PNG was not stored
```

GREEN, after: `4 passed; 0 failed` for the two new tests plus the two existing
kitty-graphics tests (`a_fresh_process_accepts_a_kitty_png`,
`a_stored_placement_becomes_one_box`), and the full suite below.

`png_decoder_widens_grayscale_png_to_rgba8` encodes a 2×2 grayscale PNG with
samples `[0, 85, 170, 255]`, sends it as `i=3,a=T,f=100` to a `TermPane` built in
a child process, and asserts the stored image is 2×2 and that `placement_rgba`
returns exactly 16 bytes of `[g, g, g, 255]`.
