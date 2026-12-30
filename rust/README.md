# Qtile Rust port (Phase 1)

This directory holds the experimental Rust port of Qtile (`qtile-rs`). It is
pinned to Python baseline `621e266cf0440fee2d7ceb4e52ae6f59fe26924d`. The
Python tree (`libqtile/` and `test/`) stays frozen as the reference. Python is
not used at runtime; it runs only in reference and session-check tools.

Phase 1 proves a single-output development session for real Wayland terminals
in headless and nested modes. It is not the Wayland 1.0 release gate. See
[PARITY.md](PARITY.md) for current contract counts, and see
[AUTHORING.md](../AUTHORING.md) and [SHIPPING.md](../SHIPPING.md) for workflow
rules.

## Crates

- Portable (Linux and macOS, no Smithay, `#![forbid(unsafe_code)]`):
  `qtile-core`, `qtile-config`, `qtile-ipc`, `qtile-parity`, and the portable
  `qtile` CLI (`--no-default-features`).
- Linux only: `qtile-wayland` (Smithay `0.7.1`, Pixman headless and winit/GLES
  nested backends) and `qtile-rs start` (default `wayland` feature).

## Build and CI checks

Run all commands from `rust/` with the toolchain pinned in
`rust-toolchain.toml`:

```sh
./tools/ci portable
./tools/ci linux
./tools/ci dependencies
./tools/ci parity
./tools/ci workflow
```

`./tools/ci linux` builds the workspace, runs `rustfmt`, Clippy, and all
workspace tests (including headless, nested, and `qtile-rs start` tests) with
no display variables, checks `fixtures/slice.toml`, and verifies that the
production `qtile-rs` binary omits `QTILE_TEST_INPUT`. It does not require
`foot` or Sway. The F01 `probe` example is retired.

## Phase 1 acceptance commands

Run these commands from `rust/` on Linux with `foot` and `wayland-info`
installed (plus a Wayland session or `sway` and `swaymsg` for nested mode):

```sh
./tools/session headless acceptance
./tools/session headless pixels
./tools/session headless events
./tools/session nested acceptance
```

- `headless acceptance` builds `qtile-rs` without `test-input` and strips
  Python environment variables (`PYTHON*`, `VIRTUAL_ENV`, and `CONDA_PREFIX`
  plus their `bin` entries on `PATH`) and `QTILE_TEST_INPUT`. It kills a client
  during a layout-switch resize, runs a failing `foot` child (exit 42), rejects a broken
  config reload and bad IPC requests (unknown command, `eval`, `restart`, and
  malformed JSON), opens another terminal, and runs 100 real `foot`
  create/map/close cycles (each exiting 0) under a 9-minute (540 s) deadline. It checks
  monotonic IDs, live IPC and events, zero leaked compositor file descriptors
  or sockets, zero orphan children, and clean socket removal. This 100-cycle
  check is not the 24-hour soak.
- `headless pixels` runs the S11 frame-color check separately.
- `headless events` checks ordered live events and slow-subscriber eviction.
- `nested acceptance` runs the production `qtile-rs` binary with the same
  stripped environment. It repeats the S16 keyboard workflow, switches group
  `a` back to `max`, and runs `cmd-obj -o root -f reload_config` with both
  terminals alive. On a live `WAYLAND_DISPLAY` with a TTY, it pauses before
  closing both terminals for operator confirmation of text legibility and ghost
  pixels (default 30 s, configurable via `--inspect-seconds SECONDS`). Without a
  TTY or on isolated headless Sway (which uses `zwp_virtual_keyboard_v1`,
  triggers a failing compositor-spawned child to confirm reaping and continued
  input, and reports `SIMULATED` and `GAP:`), visual inspection is reported as
  `UNVERIFIED (non-interactive)`.

On failure, acceptance runs write the failed case, step, error, stderr, and
Wayland protocol traces to ignored `rust/tmp/acceptance/` with local paths,
user names, and hostnames redacted. Never commit files from `rust/tmp/`.

## Supported Phase 1 scope

- CLI: `qtile-rs check --config FILE`, `start --backend headless|nested
  --config FILE`, `cmd-obj`, and `subscribe`.
- Layouts and config: TOML files with bounded includes, single-pass text
  variables, `max` and `columns` layouts, and argv-only keybinding spawns.
  Invalid startup configs fall back to safe defaults; `reload_config` swaps
  atomically or keeps the last good config.
- IPC: JSON-only over `$XDG_CACHE_HOME/qtile/qtilesocket.<display>` (fallback
  `$HOME/.cache/qtile`, `0700` directory, `0600` socket). Explicit named calls
  (`status`, `windows`) work with `qtile-cmd-client` (`qticc`) `0.1.1`.
  If Python Qtile created `~/.cache/qtile` with mode `0755`, run `chmod 700 ~/.cache/qtile` (or `$XDG_CACHE_HOME/qtile`) before starting `qtile-rs`.
- Events: `client_managed`, `client_focus`, `client_killed`, and
  `layout_change` (emitted on IPC commands, keyboard-bound commands, and
  completed reloads that change a group layout or the active group). Slow
  subscribers drop on queue overflow.

## Unsupported and Phase 2+ boundaries

- Config and commands: no Python `config.py`, no Python marshal IPC, no `eval`
  (including `qticc` bulk help), no Wayland `restart`, no IPC `spawn`, and no
  `chord`, `rule`, `idle_timer`, `on`, `widget`, or `general` TOML fields.
  Reload rejects removal of an occupied group until a migration rule exists,
  and keeps the live output size.
- Layouts, bars, and widgets: only `max` and `columns` exist. The other 16
  baseline layouts, bars, widgets, and the four owner extras are not built; see
  [PARITY.md](PARITY.md).
- Input and rendering: no pointer or touch forwarding, no custom XKB keymap or
  `wl_input_rules`, no compositor bound-key repeat timer, no drag-and-drop,
  and no popup placement or grabs (popups dismiss at once). Output scale is
  fixed at 1, background and border colors are fixed, and only one output is
  supported.
- Backends, protocols, and tests: no DRM/GBM/libseat hardware session, no
  XWayland, no screencopy, output-control, foreign-toplevel, gamma, power, or
  `ext-workspace` protocols, no `wlcs` run, and no 24-hour soak.
- Future platforms: the macOS compositor backend follows Wayland 1.0, and the
  X11 backend follows macOS. Neither is part of Phase 1.
