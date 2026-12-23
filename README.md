# ghostwave

A Wayland-first terminal multiplexer in Rust built on [libghostty-vt](https://github.com/Uzaaft/libghostty-rs) and [iced](https://iced.rs), with zellij-style modal keybindings and durable sessions.

[Website](https://ghostwave.death916.xyz)

![ghostwave](docs/media/ghostwave.gif)

## Features

- Tabs, split panes (right/down/stacked), zoom, resize, and move via modal keybinds (`Esc` exits any mode)
- **Durable SSH (`ds <host>`)**: runs `ghostd` on the remote host so sessions survive dropped connections, closed windows, and restarts (`dsp` / `dss` override placement for one command)
- **Named sessions (`Ctrl+o`)**: tabs, panes, and scrollback save to disk on switch/quit and restore on launch (`max_log_mb` caps pane logs)
- **Floating panes & scratchpad (`F12` / `Ctrl+~`)**: float, hide, and cycle panes without killing processes
- **CWD auto-inheritance**: new splits and tabs inherit the live directory via OSC 7 or `/proc/{pid}/cwd`
- **Clickable links & preview (`Ctrl+Click`)**: opens URLs via `xdg-open` and local paths in a preview pane
- **Broadcast input**: `Ctrl+p b` / `Ctrl+t s` syncs input across every pane in the tab (`[SYNC]`)
- **AI chat pane** (`Ctrl+Shift+P` → `New AI Chat`): talks to any OpenAI-compatible endpoint under `[ai]`
- Kitty graphics protocol, command palette (`Ctrl+Shift+P`), find (`Ctrl+Shift+F`), reactive status waveform (`visual_wave`), visualizer, themes (`tokyonight` default), and system font fallback

## Keybinds

| Bind | Action |
|---|---|
| `F12` / `Ctrl+~` | toggle dropdown scratchpad drawer |
| `Ctrl+Click` | open URL in browser or file path in preview pane |
| `Ctrl+p` | pane mode (`n` new, `d` down, `r` right, `s` stacked, `x` close, `h/j/k/l` focus, `p` cycle, `w` cycle stack, `f` float, `e` hide float, `E` cycle float, `b` sync, `z` zoom, `Z` frames, `c` rename) |
| `Ctrl+t` | tab mode (`n` new, `x` close, `r` rename, `s` toggle sync, `h/l` prev/next, `1-9` go to tab, `Tab` last tab) |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | next / previous tab |
| `Alt+n` / `Alt+f` | new split pane / toggle fullscreen pane |
| `Ctrl+n` / `Ctrl+h` / `Ctrl+s` | resize / move / scroll mode |
| `Ctrl+o` | session mode (`w` session manager, `d` detach) |
| `Ctrl+g` | lock (passthrough) |
| `Ctrl+q` | quit (saves session) |
| `Ctrl+M` | zoom pane |
| `Ctrl+Shift+P` / `Ctrl+Shift+F` | command palette / find |
| `Ctrl+Shift+C` / `V` | copy / paste |

## Build & run

Requires Rust (>= 1.90), Zig 0.15.2 (for the vendored `libghostty-vt` build), and a Wayland session.

```sh
nix-shell ./shell.nix     # pinned dev shell (NixOS)
cargo build --release
cargo run
```

## Configuration

`~/.config/ghostwave/config.toml` (written with defaults on first run; every key is optional). Session data lives in `~/.local/share/ghostwave/`.

```toml
font_family = "JetBrains Mono"
font_size = 12.0
theme = "tokyonight"
scrollback = 10000
max_log_mb = 32
padding = 6.0
row_gap = 4.0
cursor_style = "block"      # "block", "bar", "beam", "underline", "hollow"
# shell = "/bin/fish"       # defaults to $SHELL

visual_wave = true
wave_speed = 1.0
wave_amplitude = 1.0

[ai]
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key_env = "OPENAI_API_KEY"

[remote]
auto_reconnect = true
reconnect_attempts = 5
reconnect_delay_secs = 3
durable_ssh_placement = "own-session" # or "pane"
```

## License

MIT (see `Cargo.toml`). Bundled JetBrains Mono font is licensed under SIL OFL 1.1 (`assets/LICENSE-JetBrainsMono.txt`).
