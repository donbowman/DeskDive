# Linux Wayland and X11 Guide

On Linux, DeskDive detects your display server automatically and verifies that it answers, so a Wayland desktop that also exposes XWayland is recognized accurately. Run `deskdive doctor --json` to inspect the active backend and fix commands.

## Wayland is now built into official Linux releases

Starting with `v0.4.0`, both Linux release archives (`x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`, `GLIBC 2.39` baseline on Ubuntu 24.04) are compiled with `--features wayland`. If building from source, pass the feature flag explicitly:

```sh
cargo install --locked --features wayland --git https://github.com/lymvista/DeskDive
```

## Session selection

In rare ambiguous cases (such as nested compositors), an interactive terminal asks once and remembers your choice. In non-interactive contexts (pipes or `deskdive mcp`), DeskDive follows the declared session automatically.

```sh
deskdive run --session wayland                  # choose explicitly (also: --session x11)
DESKDIVE_SESSION=x11 deskdive run               # override from environment
deskdive run --forget-session                   # clear a remembered choice
deskdive mcp --print-config --session wayland   # keep --session in the printed MCP command
```

## Compositor matrix (`v0.4.0`)

| Compositor | Screen capture | Overlay & tray | Honest boundary |
| --- | --- | --- | --- |
| **KDE Plasma (KWin)** | `org.kde.KWin.ScreenShot2` (`21.24 ms` median on virtual KWin; `spectacle` fallback) | `wlr-layer-shell` Pill/Popover, 6 locales, `StatusNotifierWatcher` tray | Trusted `Confirm` / ACP approval cards refuse (`Unavailable`) without hardware input provenance |
| **Sway (wlroots)** | `grim` | `wlr-layer-shell` HUD, verified live `1.0 <-> 1.5` scale switching | Same hardware-origin boundary on trusted confirmation |
| **GNOME Shell** | `xdg-desktop-portal` ScreenCast (`266.5 ms` median nested) | No `wlr-layer-shell` on GNOME | Overlay unavailable; `doctor` and `self-check` report it explicitly |
| **Hyprland (wlroots)** | `grim` | `wlr-layer-shell` | Nested container test lacked a usable output; real-GPU reports and PRs welcome |

## KDE Plasma registration

Run `deskdive register` once (or `deskdive register --overwrite` to update an existing entry while keeping unrelated keys) so KWin authorizes `ScreenShot2` in `~/.local/share/applications/deskdive.desktop`. `deskdive doctor` checks whether the entry is present without modifying it.

## Safety boundary on native Wayland

Because current Wayland pointer backends do not expose physical input origin, `Confirm` and ACP permission cards return `Unavailable` on native Wayland (fail-closed). On Wayland desktops that provide XWayland, `--session x11` remains available for full interactive confirmation.

Wayland compositors vary across distributions and GPU drivers. Issues and PRs with `deskdive doctor --json` output are welcome in the issue tracker or the Wayland thread in GitHub Discussions.

## Normalized capture regions

On mixed-DPI or multi-monitor desktops the full virtual desktop preserves each monitor's native pixels, so lower-DPI monitors can be separated by black padding in the composite. Request a full-resolution crop of one monitor or a small area such as text with a normalized `region` (fractions `[0,1]` measured from the selected monitor or virtual desktop, never pixels):

- The model's `inspect` tool accepts `{"region":{"x":0.75,"y":0,"width":0.25,"height":0.1}}`, and subsequent point actions map within that crop until `inspect` with no region resets to the full view. Confirmation, risk checks and verification keep the active crop.
- MCP `desktop_observe` accepts the same `region` alongside `monitor_id` and `max_size`, but not together with pixel `roi`. Unlike `roi` (which keeps full-source action bounds), a `region` observation reports the crop as its bounds and subsequent `desktop_act` points are normalized within that cropped frame. Older attached daemons without region support reject the request instead of returning a silently widened frame.
- Crops are captured from native pixels before any model-side resizing. Regions that extend modestly past the right or bottom edge are clamped to the screen; pixel-scale extents, negative origins, zero dimensions and malformed regions are rejected.
