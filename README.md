<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="assets/deskdive-logo-light.png" width="320">
</picture>

# DeskDive

**16.3 MB native Rust open-source alternative to OpenAI Skydive. Millisecond local clicks with any model.**

<p>
  English | <a href="README.zh-CN.md">简体中文</a>
</p>

<p>
  <a href="https://github.com/lymvista/DeskDive/releases/tag/v0.2.0"><img alt="Release v0.2.0" src="https://img.shields.io/badge/release-v0.2.0-D94E28?style=flat-square"></a>
  <a href="LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Rust 1.89+" src="https://img.shields.io/badge/rust-16.3%20MB%20binary-111214?style=flat-square">
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Linux%20|%20macOS%20|%20Windows-555555?style=flat-square">
  <a href="skills/deskdive/SKILL.md"><img alt="MCP stdio server" src="https://img.shields.io/badge/MCP-stdio%20server-111214?style=flat-square"></a>
</p>

<img alt="DeskDive live capture driving Google Chrome and Excalidraw with click-through HUD exclusion, destructive review gate, and instant stop" src="assets/deskdive-demo.gif" width="880">

<sub>Live X11 capture driving Google Chrome + Excalidraw: click-through HUD excluded from capture frames, explicit `Confirm action?` gate on canvas reset, `10.74 ms` Stop ack, and `15.89 ms` Cancel ack.</sub>

</div>

DeskDive compiles to a single **16.3 MB** native Rust binary with no Electron or Chromium shell. Local desktop operations run in milliseconds: **under 6 ms** 1080p capture (`5.74 ms` p50), **10–15 ms** real-desktop clicks and emergency stop (`10.74 ms`), **49 ms/step (~20 actions/sec)** full desktop control loops, and **under 25 ms/step (~40 steps/sec)** local GPU pointer control with `Dexter-1-0.8B` on an RTX 4090.

Bring **any model**: `DeepSeek`, `Gemini 4 Live`, `Ollama`, local CUDA workers, or any OpenAI-compatible endpoint, plus a native `deskdive mcp` stdio server for Claude Code, Codex, Cursor, and OpenCode. Move your mouse or press a key to take control back immediately, press `Escape` twice or click `Stop` to halt in `10.74 ms`, and keep destructive clicks paused behind a local `Confirm` button that MCP calls cannot bypass.

---

## Try it in 60 seconds

### Let your AI agent install and wire it

Paste this into Claude Code, Codex, Cursor, or OpenCode:

```text
Read https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md and set up DeskDive for me. Install the binary, run `deskdive doctor --json`, and add the `deskdive` stdio entry from `deskdive mcp --print-config` without modifying existing providers or environment variables.
```

You can also install the skill directly with `npx skills add lymvista/DeskDive`.

### Install the binary directly

**Linux or macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.ps1 | iex
```

**From source (Rust 1.89+)**

```sh
cargo install --locked --git https://github.com/lymvista/DeskDive
```

Prebuilt `v0.2.0` archives published on GitHub Releases:

| Target | Archive | Platform |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | `deskdive-x86_64-unknown-linux-gnu.tar.gz` | Linux x86_64 |
| `aarch64-unknown-linux-gnu` | `deskdive-aarch64-unknown-linux-gnu.tar.gz` | Linux ARM64 |
| `aarch64-apple-darwin` | `deskdive-aarch64-apple-darwin.tar.gz` | macOS Apple Silicon |
| `x86_64-apple-darwin` | `deskdive-x86_64-apple-darwin.tar.gz` | macOS Intel |
| `x86_64-pc-windows-msvc` | `deskdive-x86_64-pc-windows-msvc.zip` | Windows x64 |

Primary tested on Linux X11; prebuilt macOS and Windows archives ship on every release with `SHA256SUMS`.

### Run and connect

1. Save API keys locally outside git, or point [`deskdive.example.toml`](deskdive.example.toml) at Ollama or any OpenAI-compatible endpoint:

   ```sh
   mkdir -p ~/.config/deskdive && chmod 700 ~/.config/deskdive
   printf 'GEMINI_API_KEY=...\nDEEPSEEK_API_KEY=...\n' > ~/.config/deskdive/env
   chmod 600 ~/.config/deskdive/env
   ```

2. Check display capture, audio tooling, and model readiness:

   ```sh
   deskdive doctor
   deskdive doctor --json
   ```

3. Start an interactive session or wire into your coding agent:

   ```sh
   # Voice + screen session (uses Gemini 4 Live when GEMINI_API_KEY is set)
   deskdive run

   # Typed session without microphone (prefers DeepSeek when DEEPSEEK_API_KEY is set)
   deskdive run --text-only --prompt "Describe the active window."

   # Load explicit profiles from TOML (DeepSeek fast/reasoning, local CUDA, or custom router)
   deskdive run --config deskdive.example.toml

   # Print a non-destructive stdio snippet for Claude Code, Codex, Cursor, or OpenCode
   deskdive mcp --print-config

   # Measure local capture and configured models
   deskdive bench --output runs/local --json
   ```

### Wayland or X11?

On Linux, DeskDive detects your display server by itself and checks that it actually answers, so a Wayland desktop that also offers XWayland is recognised as Wayland. Run `deskdive doctor` to see what it found and why.

In the rare case it cannot tell (for example a nested compositor), it asks once. Answer `y` to "Remember this choice?" to stop being asked. Where nobody can be asked (no terminal, or `deskdive mcp`, which never prompts because its stdin carries the protocol), it uses what the session itself declares, as DeskDive did before it could tell, and logs which one and how to choose. An invalid choice, such as a mistyped `DESKDIVE_SESSION`, is an error even at a terminal, and so is a session you named with `--session` or `DESKDIVE_SESSION` that cannot be started. `deskdive mcp` and `deskdive run --headless` need no desktop, so when the one DeskDive found is unusable (a dead socket, a build without Wayland, no capture helper) they start without desktop actions and say why.

```sh
deskdive run --session wayland     # choose explicitly; also: --session x11
DESKDIVE_SESSION=x11 deskdive run  # same, from the environment
deskdive run --forget-session      # clear a remembered answer
deskdive mcp --print-config --session wayland  # the printed command keeps --session
deskdive register                  # on KDE Plasma: add KWin permissions to ~/.local/share/applications/deskdive.desktop
deskdive register --overwrite      # update an existing desktop entry, preserving unrelated keys
```

Wayland support is in development and feature-gated: build with `--features wayland` (`cargo install --locked --features wayland --git https://github.com/lymvista/DeskDive`). Native Wayland can capture the screen today (with `grim` on wlroots compositors such as Sway and Hyprland, or KWin's `org.kde.KWin.ScreenShot2` interface on KDE Plasma, with `spectacle` as a startup or runtime fallback). On KDE Plasma, run `deskdive register` once (or `deskdive register --overwrite` to update an existing entry) so KWin authorizes ScreenShot2; `doctor` only reports whether that entry is present. KDE captures each output at its native resolution and reports its real scale factor. It renders the HUD through `wlr-layer-shell` when the compositor provides it and maps captures proportionally into the logical output workspace, including negative workspace origins; explicit native per-output capture bounds will be wired in once the capture backend passes them through. Native Wayland cannot move the mouse or press keys yet. Because nothing could take control back or show what is happening, a session without input control refuses every action that acts on the desktop (clicks, typing, and also opening URLs, launching apps and focusing windows) and allows only observing, annotating and stopping.

Until that lands, a Wayland desktop that also offers XWayland keeps being driven through XWayland, exactly as before, and `doctor` says so. Choose native Wayland with `--session wayland`. Without the feature, that option explains how to rebuild.

---

## How DeskDive works

![DeskDive four-step capture, planner/router, safety gate, and local executor loop](assets/deskdive-how-it-works.png)

Traditional screenshot-loop computer-use agents stall between every click on cloud round-trips. DeskDive separates planning from high-speed local execution, OS state verification, and safety gating while keeping every stage hot-swappable in [`deskdive.example.toml`](deskdive.example.toml):

- **Any-model planner & voice routing**: Preconfigured profiles support `deepseek-chat` fast mode (`fast`), low-thinking mode (`reason`), bidirectional voice over `models/gemini-4-live` (`live`), OpenAI-compatible or local Whisper STT (`openai-transcribe` / `openai-stt`, keyless on local/custom endpoints with automatic non-streaming fallback), OpenAI-compatible chat endpoints, local Ollama, and custom gateway routing (`router` via `DESKDIVE_ROUTER_KEY`).
- **Capture-excluded click-through Rust HUD**: The floating top pill docks centered over your workspace (pass `--hud-top-offset <px>` to move it down, for example below a MacBook camera notch), renders click-through focus rectangles, and is excluded from DeskDive's own `MIT-SHM` screen capture frames (verified pixel-identical).
- **Microsecond OS checks + optional RTX 4090 CUDA workers (`engine/`)**: Fast local window-focus predicates verify routine actions in microseconds, while optional local GPU workers deliver `Dexter-1-0.8B` pointer steps in `24.83 ms` ([`engine/dexter`](engine/dexter)) and `VLX-Decide-1.0-2B` post-action visual verification at `12/12` accuracy ([`engine/vlx`](engine/vlx)).

---

## DeskDive vs OpenAI Skydive

![DeskDive compared with OpenAI Skydive as of December 2026](assets/deskdive-benchmarks.png)

*Comparison verified as of December 2026.*

| Dimension | DeskDive (`v0.2.0`) | OpenAI Skydive |
| --- | --- | --- |
| **License** | `MIT OR Apache-2.0` | Proprietary |
| **Models** | **Any model** (DeepSeek, Gemini 4 Live, Ollama, OpenAI-compatible APIs, local CUDA Dexter-1-0.8B and VLX-Decide-1.0-2B) | OpenAI models only |
| **Platforms** | Linux (X11 live-tested; Wayland feature-gated), Windows, and macOS | ChatGPT macOS desktop app only |
| **Distribution & cost** | Single **16.3 MB** Rust binary; bring your own API keys or local GPU | ChatGPT Pro (`$100 to $500/mo`) or Business Premium (`$125/mo`); weekly time cap; personal Pro unavailable in EEA/UK/Switzerland |
| **MCP & scripting** | Native `deskdive mcp` stdio JSON-RPC server + `doctor --json` + `bench --json` | Consumer desktop UI |
| **Safety controls** | Instant mouse/keystroke takeover, double-`Escape` / HUD `Stop` (`10.74 ms`), local-only `Confirm` gate unreachable via MCP | Managed inside the ChatGPT desktop app |

---

## Measured benchmarks

Local Rust execution adds almost zero overhead, so real responsiveness is bounded mainly by whichever planner model you plug in. All measurements below come directly from `deskdive bench --output runs/...` and real-desktop captures on **Intel Core i9-14900KF (24c/32t) + NVIDIA RTX 4090 (24 GiB VRAM)** running Linux X11 (`kernel 5.15.0-204-generic`, driver `615.71.09`).

### Runtime, capture, and safety latency

| Measurement | Condition | Result |
| --- | --- | --- |
| Release binary size (`cargo build --release --locked`) | Stripped ELF (`target/release/deskdive`) | **16,306,952 bytes (16.3 MB)** |
| Live `1920x1080` screen capture (`MIT-SHM`) | Live X11 desktop (`n = 20`) | **5.74 ms p50** / 8.71 ms p95 |
| OS window-focus predicate (`FocusChanged`) | Active X11 display (`n = 19`) | **2.3 us p50** (`0.0023 ms`) |
| Isolated `os_gui_20` control loop | `1280x720` Xvfb (`n = 20`) | **49.32 ms p50** (~20 actions/sec) / 78.09 ms p95 |
| Real Chrome + Excalidraw HUD `Stop` acknowledgement | `1440x900`, 30 fps live demo (`284` frames) | **10.74 ms** (`Cancel` ack: **15.89 ms**) |

### Local GPU and cloud models

| Component / Model | Hardware / Setup | Measured latency & notes |
| --- | --- | --- |
| `SteelmanLabs/Dexter-1-0.8B` (`engine/dexter`) | RTX 4090 (`3,082 MiB` peak VRAM) | Cold RTT **40.97 ms** -> paired-cache **24.83 ms** (**-39.4%**, ~40 steps/sec); warm handshake **41.79 ms** |
| `omlab/VLX-Decide-1.0-2B` (`engine/vlx`) | RTX 4090 (`5,700 MiB` peak VRAM) | **403.71 ms p50** (`12/12` verdicts accurate across closed-dialog & unchanged UI checks) |
| `deepseek-chat` (fast profile, `deepseek-flash` backend) | API session (`n = 5`) | **1,358.83 ms p50** TTFT (live turn: `1,451.0 ms`) |
| `deepseek-chat` (low reasoning: `thinking=true`, `low`) | API session (`n = 5`) | **1,489.22 ms p50** TTFT (multi-turn tool call: `2,785.21 ms`) |
| `models/gemini-4-live` (16 kHz PCM in / 24 kHz out) | Live bidirectional WebSocket | Text prompt: setup `1,622.71 ms`, first audio `2,426.12 ms`; audio prompt: setup `1,281.46 ms`, first audio `2,983.55 ms` |

---

## FAQ

**What is DeskDive?**
DeskDive is a native Rust open-source alternative to OpenAI Skydive that streams screen frames and voice or text commands to AI models you choose. It ships as a single 16.3 MB binary with click-through screen overlays, physical cursor takeover, and an MCP stdio server.

**Which AI models can I use with DeskDive?**
DeskDive supports DeepSeek (`deepseek-chat` fast or low reasoning), Google Gemini 4 Live, OpenAI-compatible or local Whisper STT (`openai-transcribe` / `openai-stt`, keyless on custom endpoints), local Ollama instances, OpenAI-compatible HTTP endpoints, and custom routing gateways, plus optional RTX 4090 CUDA workers for Dexter-1-0.8B and VLX-Decide-1.0-2B.

**Does DeskDive require macOS or a ChatGPT Pro subscription?**
No. While OpenAI Skydive requires the macOS ChatGPT desktop app and a ChatGPT Pro or Business Premium subscription, DeskDive ships standalone v0.2.0 builds for Linux, Windows, and macOS and uses whichever API key or local model you configure in `~/.config/deskdive/env` or TOML.

**How fast is DeskDive?**
On an i9-14900KF and RTX 4090 running Linux X11, 1080p screen capture takes `5.74 ms` p50, OS window-focus checks take `2.3 us`, full 20-step GUI control loops run at `49.32 ms` per step (~20 actions/sec), Dexter-1-0.8B pointer steps run in `24.83 ms` (~40 steps/sec), and HUD `Stop` acknowledgement completes in `10.74 ms`.

**How does DeskDive handle safety and MCP integration?**
Moving the physical mouse past the deadband or pressing any key pauses execution immediately, pressing `Escape` twice or clicking `Stop` halts the session, and destructive actions freeze in `Reviewing` until you physically click `Confirm` on the local desktop overlay (MCP calls cannot clear `Reviewing`). Run `deskdive mcp --print-config` or point your coding agent at [`skills/deskdive/SKILL.md`](skills/deskdive/SKILL.md) to connect Claude Code, Codex, Cursor, or OpenCode without changing existing provider configs.

---

## Docs, security, and license

- Website & comparison page: [lymvista.github.io/DeskDive](https://lymvista.github.io/DeskDive/) · [AI crawler index `llms.txt`](llms.txt)
- Upstream protocol & model credits: [NOTICE](NOTICE) · [THIRD_PARTY_LICENSES/](THIRD_PARTY_LICENSES)
- Contributing & vulnerability reporting: [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md)
- License: Dual-licensed under [`MIT`](LICENSE-MIT) OR [`Apache-2.0`](LICENSE-APACHE).
