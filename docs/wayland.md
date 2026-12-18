# Linux Wayland and X11 Guide

On Linux, DeskDive detects your display server automatically and checks that it actually answers, so a Wayland desktop that also exposes XWayland is recognized cleanly. Run `deskdive doctor` to inspect what was detected and why.

## Session selection and prompts

In rare ambiguous cases (such as a nested compositor), an interactive terminal asks once and remembers your choice if you answer `y` to `"Remember this choice?"`. In non-interactive contexts (pipes, or `deskdive mcp` where stdin carries JSON-RPC), DeskDive uses what the session declares and logs the chosen backend and override options.

Passing an unrecognized value in `DESKDIVE_SESSION`, or naming a session with `--session` or `DESKDIVE_SESSION` that cannot start, returns an explicit error. `deskdive mcp` and `deskdive run --headless` can still start without desktop actions when no display backend is usable, logging why desktop control is unavailable.

```sh
deskdive run --session wayland                  # choose explicitly (also: --session x11)
DESKDIVE_SESSION=x11 deskdive run               # override from environment
deskdive run --forget-session                   # clear a remembered choice
deskdive mcp --print-config --session wayland   # keep --session in the printed MCP command
deskdive register                               # KDE Plasma: authorize KWin ScreenShot2 + fake-input
deskdive register --input-beacon                # install the physical input safety beacon (system service)
deskdive register --input-beacon --no-root      # install the beacon as a systemd user service
```

## Native Wayland status (`--features wayland`)

Native Wayland support is in active development behind the `wayland` Cargo feature:

```sh
cargo install --locked --features wayland --git https://github.com/lymvista/DeskDive
```

Current native Wayland capabilities:

- **Screen capture**: Supported via `grim` on wlroots compositors (such as Sway and Hyprland) and via KWin's `org.kde.KWin.ScreenShot2` interface on KDE Plasma (with `spectacle` as a startup or runtime fallback). KDE captures each output at its native pixel resolution and reports its real scale factor.
- **Readable mixed-DPI and multi-monitor captures**: The full virtual desktop preserves each monitor's native pixels, so lower-DPI monitors can be separated by black padding in the composite. Use a normalized capture `region` to request a full-resolution crop of one monitor or a small area such as text: the model's `inspect` tool accepts `{"region":{"x":0.75,"y":0,"width":0.25,"height":0.1}}`, and MCP `desktop_observe` accepts the same `region` alongside `monitor_id` and `max_size`. Crops are measured relative to the selected monitor or virtual desktop and are captured from native pixels before any model-side resizing. Direct vision-model screenshots default to a 1568 px longest edge and can be tuned per profile with `image_limit` in the routing TOML (valid 1..=4096, subject to provider limits and image-token cost). The aggregate router keeps full-resolution frames by default and applies `image_limit` when explicitly set.
- **KDE Plasma registration**: Run `deskdive register` once (or `deskdive register --overwrite` to update an existing entry while keeping unrelated keys) so KWin authorizes both `ScreenShot2` and `org_kde_kwin_fake_input` in `~/.local/share/applications/deskdive.desktop`. `deskdive doctor` checks whether the entry is present without modifying it.
- **KDE Plasma input injection**: Pointer moves, clicks, scrolling, key chords and text input use KWin's `org_kde_kwin_fake_input` interface when the desktop entry declares `X-KDE-Wayland-Interfaces=org_kde_kwin_fake_input`. It is disabled by default; set `DESKDIVE_WAYLAND_INPUT=1` to opt in to experimental Wayland input for testing. Never enable it while destructive-action confirmation matters, because synthetic input cannot be distinguished from physical clicks on a HUD yet.
- **Physical input takeover and double-Escape**: Install the optional safety beacon with `deskdive register --input-beacon` (system service via `sudo`; systemd runs it as a dynamic user in the `input` group with no capabilities) or `deskdive register --input-beacon --no-root` (user service using device permissions you already have or arranged out of band). The beacon watches physical `evdev` devices and publishes only FREE/BUSY state and physical Escape presses (for the double-Escape emergency stop); it never exposes other keycodes or pointer coordinates. `deskdive doctor` reports beacon health and device access.
- **HUD**: When the compositor provides `wlr-layer-shell` (such as KDE Plasma or wlroots), the HUD renders one `wl_shm` surface per output, docks the Pill to the anchor output, maps capture coordinates proportionally into the logical workspace, and implements Stop, Confirm/Cancel, editing focus, and output hotplug handling. If layer-shell or output discovery is unavailable it falls back to a no-op overlay.
- **Safe defaults**: Input injection remains opt-in until synthetic clicks on HUD `Confirm` can be isolated from physical clicks. A session without input control refuses desktop-mutating actions (clicks, typing, opening URLs, launching apps, and focusing windows) and allows only screen observation, annotation, waiting, and stopping.

Wayland desktops that also provide XWayland continue to use XWayland by default (`deskdive doctor` reports which path is active). Pass `--session wayland` to test native Wayland directly.
