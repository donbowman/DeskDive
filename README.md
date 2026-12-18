<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="assets/deskdive-logo-light.png" width="320">
</picture>

# DeskDive

**~17 MB native Rust open-source alternative to OpenAI Skydive. Millisecond local clicks with any model.**

<p>
  English |
  <a href="README.zh-CN.md">简体中文</a> |
  <a href="docs/i18n/README.ja.md">日本語</a> |
  <a href="docs/i18n/README.ko.md">한국어</a> |
  <a href="docs/i18n/README.es.md">Español</a> |
  <a href="docs/i18n/README.pt-BR.md">Português</a>
</p>

<p>
  <a href="#download">Download</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#models-and-cost">Models &amp; Cost</a> ·
  <a href="#use-deskdive-from-coding-agents-mcp">MCP</a> ·
  <a href="#safety-and-what-leaves-your-computer">Safety</a> ·
  <a href="#measured-benchmarks">Benchmarks</a> ·
  <a href="#faq">FAQ</a>
</p>

<p>
  <a href="https://github.com/lymvista/DeskDive/discussions">Discussions</a> ·
  <a href="CONTRIBUTING.md">Contributing</a> ·
  <a href="GOVERNANCE.md">Governance</a> ·
  <a href="SECURITY.md">Security</a> ·
  <a href="https://lymvista.github.io/DeskDive/">Website</a> ·
  <a href="https://lymvista.github.io/DeskDive/notes/v0-3-and-protocol/">Engineering Notes</a>
</p>

<p>
  <a href="https://github.com/lymvista/DeskDive/releases/tag/v0.3.0"><img alt="Release v0.3.0" src="https://img.shields.io/badge/release-v0.3.0-D94E28?style=flat-square"></a>
  <a href="LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Rust 1.89+" src="https://img.shields.io/badge/rust-~17%20MB%20binary-111214?style=flat-square">
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Linux%20|%20macOS%20|%20Windows-555555?style=flat-square">
  <a href="skills/deskdive/SKILL.md"><img alt="MCP stdio server" src="https://img.shields.io/badge/MCP-stdio%20server-111214?style=flat-square"></a>
</p>

<img alt="DeskDive live capture driving Google Chrome and Excalidraw with click-through HUD exclusion, destructive review gate, and instant stop" src="assets/deskdive-demo.gif" width="880">

<sub>Live X11 capture driving Google Chrome + Excalidraw: click-through HUD excluded from capture frames, explicit `Confirm action?` gate on canvas reset, `10.74 ms` Stop ack, and `15.89 ms` Cancel ack.</sub>

</div>

DeskDive compiles to a single **~17 MB** native Rust binary with no Electron or Chromium shell. Local desktop operations run in milliseconds: **under 6 ms** 1080p capture (`5.74 ms` p50), **10–15 ms** real-desktop clicks and emergency stop (`10.74 ms`), **49 ms/step (~20 actions/sec)** full desktop control loops, and **under 25 ms/step (~40 steps/sec)** local GPU pointer control with `Dexter-1-0.8B` on an RTX 4090.

Bring **any model** (`DeepSeek`, `Gemini 4 Live`, `Ollama`, local GPU workers, or any OpenAI-compatible API), or attach `deskdive mcp` straight to Claude Code, Codex, Cursor, or OpenCode. Common everyday tasks:

- Ask by voice or text to inspect an open window, summarize a UI error, or fill out a form across desktop apps.
- Point a coding agent at your live browser via MCP to reproduce a layout bug, apply a fix, and verify the rendered result.
- Run fully offline with local `Ollama` + local Whisper STT (`openai-transcribe`) so screen frames and audio never leave your machine.
- Step in physically with your mouse or keyboard at any time to pause, or lock destructive clicks behind a local `Confirm` button.

---

## Download

### Let your coding agent install and wire it

Paste this into Claude Code, Codex, Cursor, or OpenCode (or install the skill directly with `npx skills add lymvista/DeskDive`):

```text
Read https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md and set up DeskDive for me. Install the binary, run `deskdive doctor --json`, and add the `deskdive` stdio entry from `deskdive mcp --print-config` without modifying existing providers or environment variables.
```

### Install directly or download a release binary

```sh
# Linux or macOS
curl -fsSL https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.sh | sh

# From source (Rust 1.89+)
cargo install --locked --git https://github.com/lymvista/DeskDive
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.ps1 | iex
```

Direct [`v0.3.0` release](https://github.com/lymvista/DeskDive/releases/tag/v0.3.0) downloads ([`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/SHA256SUMS)):

| Platform | Direct download | Target triple |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows first run**: Binaries are not Authenticode-signed yet. Verify the archive against `SHA256SUMS` if desired, and click **More info -> Run anyway** if SmartScreen prompts.
- **macOS setup**: See [docs/macos.md](docs/macos.md) for Gatekeeper clearance (`xattr -d com.apple.quarantine`), Screen Recording + Accessibility permissions, notch placement, and macOS 14+ `ScreenCaptureKit` details.
- **Linux X11 / Wayland**: Primarily tested on Linux X11; Wayland desktops with XWayland work automatically, and `--features wayland` capture is documented in [docs/wayland.md](docs/wayland.md) (`v0.3.0` Linux x86_64 binaries are built on Ubuntu 24.04 for `GLIBC 2.39` compatibility).

---

## Quick start

### Try it first with zero API keys

You can inspect display/audio readiness, print your local MCP entry, and benchmark local capture with no accounts or keys:

```sh
deskdive doctor --json
deskdive mcp --print-config
deskdive bench --output runs/local --json
```

### Connect a model and run

1. Store API keys locally outside git (skip this step if using local `Ollama` + [`deskdive.example.toml`](deskdive.example.toml)):

   ```sh
   mkdir -p ~/.config/deskdive && chmod 700 ~/.config/deskdive
   printf 'GEMINI_API_KEY=...\nDEEPSEEK_API_KEY=...\n' > ~/.config/deskdive/env
   chmod 600 ~/.config/deskdive/env
   ```

2. Launch an interactive session:

   ```sh
   # Voice + screen session (uses Gemini 4 Live when GEMINI_API_KEY is set)
   deskdive run

   # Typed session without microphone (prefers DeepSeek when DEEPSEEK_API_KEY is set)
   deskdive run --text-only --prompt "Describe the active window."

   # Explicit TOML routing (Ollama, DeepSeek fast/reason, local GPU workers, or gateway router)
   deskdive run --config deskdive.example.toml
   ```

---

## Models and cost

DeskDive's default runtime (`motor = "direct"`, `verify = "os"`) has **zero CUDA dependency** and works on AMD GPUs, Apple Silicon, Intel integrated graphics, and CPU-only machines. Local PyTorch workers in `engine/` are strictly optional.

| Use case | Recommended setup | Cost vs. Skydive (`$100–$500/mo`) | Required env / config |
| --- | --- | --- | --- |
| **Free & fully offline** | Local `Ollama` + local Whisper (`openai-transcribe`) + `direct` / `os` | **$0** (runs on your hardware; zero CUDA required) | Point `[profiles.*]` in [`deskdive.example.toml`](deskdive.example.toml) at `127.0.0.1` (no key needed on localhost) |
| **Low-cost daily driver** | `DeepSeek` (`deepseek-chat` fast or low reasoning) + `direct` / `os` | **Pennies per hour** of typical token usage (pay-as-you-go) | `DEEPSEEK_API_KEY` |
| **Real-time voice + screen** | `Gemini 4 Live` (`models/gemini-4-live`) + `passthrough` | **Per-minute API billing** while a live session is active | `GEMINI_API_KEY` |
| **High-rate local GPU** | `Dexter-1-0.8B` (`24.83 ms` pointer) + `VLX-Decide-1.0-2B` | **$0** API fees (`~3.1 GiB` / `~5.7 GiB` VRAM) | Optional [`engine/dexter`](engine/dexter) & [`engine/vlx`](engine/vlx) (`OPENAI_API_KEY` / `DESKDIVE_ROUTER_KEY` for cloud planners) |

---

## Use DeskDive from coding agents (MCP)

`deskdive mcp` exposes desktop observation, gated actions, and overlays over newline-delimited JSON-RPC on `stdin`/`stdout` (pass `deskdive mcp --headless` to keep desktop tools active without rendering the HUD pill). Run `deskdive mcp --print-config` to get your canonical binary path:

- **OpenCode**: Paste the `mcp.servers.deskdive` block printed by `deskdive mcp --print-config`.
- **Claude Code (`.mcp.json`) / Cursor (`.cursor/mcp.json`)**:
  ```json
  { "mcpServers": { "deskdive": { "command": "/abs/path/to/deskdive", "args": ["mcp"] } } }
  ```
- **Codex (`~/.codex/config.toml`)**:
  ```toml
  [mcp_servers.deskdive]
  command = "/abs/path/to/deskdive"
  args = ["mcp"]
  ```

| MCP tool | Purpose |
| --- | --- |
| `desktop_observe` | Capture a HUD-excluded PNG screenshot and display geometry (`monitor_id`, `max_size`, and normalized `region` optional). |
| `desktop_act` | Submit one pointer/key/wait action or semantic update (`envelope` fences stale coordinates; destructive clicks pause at `Confirm`). |
| `overlay_annotate` | Draw temporary click-through highlights (`circle`, `box`, `arrow`, `label`) or clear the canvas with an empty list. |
| `session_status` | Read the current control state (`Active`, `Paused`, `Reviewing`, etc.) and revision counters. |
| `session_resume` | Resume a paused or stopped session explicitly. |
| `session_stop` | Halt automation, release held keys/buttons, and flush pending audio immediately. |

---

## Safety and what leaves your computer

- **Physical takeover**: Moving your physical mouse past the deadband or pressing any key pauses automation immediately.
- **Instant kill switch**: Pressing `Escape` twice or clicking HUD `Stop` halts the session and releases held inputs (`10.74 ms` measured).
- **Local `Confirm` lock**: Destructive clicks freeze in `Reviewing` until you physically click `Confirm` on the local desktop overlay; MCP calls and synthetic inputs cannot bypass it.
- **HUD exclusion**: The floating overlay is excluded from DeskDive's own screenshot frames.

| Mode | What leaves your computer | Sent to | When |
| --- | --- | --- | --- |
| `deskdive doctor` / `bench` (local) | Nothing | Local machine only | Local checks (`doctor` only TCP-probes configured model hosts) |
| Local `Ollama` + Whisper + `os` | Nothing | `127.0.0.1` / LAN endpoint you configure | Only during active commands |
| Cloud turn-based (`DeepSeek` / OpenAI-compat) | HUD-excluded screenshots + text prompts/history | Configured API endpoint | Once per turn when you submit a command |
| Live audio + screen (`Gemini 4 Live`) | Microphone PCM audio + periodic screenshots | Google Gemini Live API | Continuously while the live session is active |

> [!IMPORTANT]
> When running **Gemini Live**, your microphone audio and periodic screen captures stream continuously while the session is active. Close sensitive windows beforehand, and press `Escape` twice or click `Stop` to cut capture and audio immediately. Local `Ollama` + Whisper setups send zero frames or audio off-device.

---

## How DeskDive works

![DeskDive four-step capture, planner/router, safety gate, and local executor loop](assets/deskdive-how-it-works.png)

Traditional screenshot loops stall between clicks on cloud round-trips. DeskDive keeps planning swappable in [`deskdive.example.toml`](deskdive.example.toml) while running capture, OS window-focus checks, and safety gating locally in Rust.

---

## DeskDive vs OpenAI Skydive

![DeskDive compared with OpenAI Skydive as of December 2026](assets/deskdive-benchmarks.png)

*Comparison verified as of December 2026.*

| Dimension | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| **License** | `MIT OR Apache-2.0` | Proprietary |
| **Models** | **Any model** (`DeepSeek`, `Gemini 4 Live`, `Ollama`, OpenAI-compatible APIs, optional CUDA `Dexter` / `VLX`) | OpenAI models only |
| **Platforms** | Linux (X11 live-tested; Wayland feature-gated), Windows, and macOS | ChatGPT macOS desktop app only |
| **Cost & limits** | Single **~17 MB** binary; $0 local or bring your own API keys | ChatGPT Pro (`$100 to $500/mo`) or Business Premium (`$125/mo`); weekly cap; personal Pro unavailable in EEA/UK/Switzerland |
| **MCP & scripting** | Native `deskdive mcp` stdio JSON-RPC server + `doctor --json` + `bench --json` | Consumer desktop UI |
| **Safety controls** | Physical mouse/key takeover, double-`Escape` / `Stop` (`10.74 ms`), local `Confirm` unreachable via MCP | Managed inside the ChatGPT desktop app |

---

## Measured benchmarks

Measured with `deskdive bench --output runs/...` and real-desktop captures on **Intel Core i9-14900KF (24c/32t) + NVIDIA RTX 4090 (24 GiB VRAM)** running Linux X11 (`kernel 5.15.0-204-generic`, driver `615.71.09`).

| Measurement | Condition | Result |
| --- | --- | --- |
| Release binary size (`v0.3.0` Linux x86_64) | Release ELF (`deskdive-x86_64-unknown-linux-gnu`) | **17,913,624 bytes (17.1 MiB)** |
| Live `1920x1080` screen capture (`MIT-SHM`) | Live X11 desktop (`n = 20`) | **5.74 ms p50** / 8.71 ms p95 |
| OS window-focus predicate (`FocusChanged`) | Active X11 display (`n = 19`) | **2.3 us p50** (`0.0023 ms`) |
| Isolated `os_gui_20` control loop | `1280x720` Xvfb (`n = 20`) | **49.32 ms p50** (~20 actions/sec) / 78.09 ms p95 |
| Real Chrome + Excalidraw HUD `Stop` ack | `1440x900`, 30 fps live demo (`284` frames) | **10.74 ms** (`Cancel` ack: **15.89 ms**) |
| `SteelmanLabs/Dexter-1-0.8B` (`engine/dexter`) | RTX 4090 (`3,082 MiB` peak VRAM) | Cold RTT **40.97 ms** -> paired-cache **24.83 ms** (**-39.4%**, ~40 steps/sec); warm handshake **41.79 ms** |
| `omlab/VLX-Decide-1.0-2B` (`engine/vlx`) | RTX 4090 (`5,700 MiB` peak VRAM) | **403.71 ms p50** (`12/12` verdicts accurate across closed-dialog & unchanged UI checks) |
| `deepseek-chat` (`fast` / `reason` low thinking) | API session (`n = 5`) | **1,358.83 ms p50** TTFT (fast) / **1,489.22 ms p50** TTFT (`thinking=true`, `low`) |
| `models/gemini-4-live` (16 kHz in / 24 kHz out) | Live bidirectional WebSocket | Text prompt: setup `1,622.71 ms`, first audio `2,426.12 ms`; audio prompt: setup `1,281.46 ms`, first audio `2,983.55 ms` |

---

## Roadmap and architecture notes

`v0.3.0` ships local interaction and platform fixes across every layer: eased pointer travel, native Holo `norm1000` decoding, `engine/grounder/serve.py --device`, X11 composited capture exclusion (no HUD blinking), a 5-stage animated HUD with frosted-glass cues and `--hud-scale`, reworked `SpeechOnset` handling for Windows laptop microphones, motor-aware Brain schemas with early turn finish and Gemini Live coalescing, macOS 14+ `ScreenCaptureKit`, Win32 Unicode typing pacing, `mcp --headless`, the `openai-responses` adapter, and Ubuntu 24.04 (`GLIBC 2.39`) Linux x86_64 release builds.

Next, I am prototyping ways to cut turn-based HTTP screenshot latency (click-region ROI deltas, active-monitor scoping, persistent KV-cache-friendly visual layouts for local engines like Ollama, llama.cpp, and vLLM, plus lightweight OS state alongside pixels), keep physical takeover and local `Confirm` unchanged while lowering confirmation friction and adding tunable pacing, and advance native Wayland, macOS, and Windows support with contributors. Read the [v0.3.0 and protocol notes](https://lymvista.github.io/DeskDive/notes/v0-3-and-protocol/) (6 languages) or share benchmarks in [GitHub Discussions](https://github.com/lymvista/DeskDive/discussions).

---

## FAQ

**Does DeskDive require an NVIDIA GPU or CUDA?**
No. Default pointer execution (`motor = "direct"`) and verification (`verify = "os"`) run without CUDA on AMD GPUs, Apple Silicon, or CPU-only machines using DeepSeek, Gemini, or Ollama. CUDA (`--device cuda:0`) only applies if you run the optional Python workers in `engine/dexter` or `engine/vlx`.

**Does DeskDive require macOS or a ChatGPT Pro subscription?**
No. DeskDive ships standalone Linux, Windows, and macOS builds and works with local models or whichever API key you configure in `~/.config/deskdive/env` or TOML.

**Where do platform guides and contribution docs live?**
- Platform guides: [macOS guide](docs/macos.md) · [Linux Wayland & X11 guide](docs/wayland.md) · [Website](https://lymvista.github.io/DeskDive/) · [AI crawler index `llms.txt`](llms.txt)
- Community & governance: [GitHub Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](CONTRIBUTING.md) · [GOVERNANCE.md](GOVERNANCE.md) · [SECURITY.md](SECURITY.md) · [Code signing policy](SECURITY.md#code-signing-policy)
- Credits & license: [NOTICE](NOTICE) · [THIRD_PARTY_LICENSES/](THIRD_PARTY_LICENSES) · [`MIT`](LICENSE-MIT) OR [`Apache-2.0`](LICENSE-APACHE)
