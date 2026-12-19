# CLI, TUI Console, MCP, and Local ACP Guide

DeskDive `v0.4.0` gives you three interchangeable ways to work: an interactive terminal console (`deskdive ui`), 18 scriptable CLI subcommands (all supporting `--json`), and native MCP / local ACP integrations.

## 1. Terminal console (`deskdive ui`)

Run `deskdive ui` in any terminal (works locally and over SSH):

- **First-run wizard** (when no `deskdive.toml` exists yet):
  1. Choose interface language (auto-selects from your system locale across 6 languages).
  2. Pick a model provider preset, select an auto-detected local ACP CLI tool, or skip for later.
  3. Choose execution mode (`Standard`, `Confirm all`, `Dry run`) and pacing.
- **Four console views** (switch with `1`–`4` or `Tab`, exit with `q`):
  - **`1 Live`**: Resident daemon status, `[s] Start daemon`, active route, execution defaults, and most recent run.
  - **`2 Models`**: Manage named providers, assign the 5 roles (`Brain`, `Decide`, `Motor`, `Verify`, `Speech`), set credentials, and test reachability. When a shared provider omits a provider-level `model`, the detail pane displays `Model override`.
  - **`3 Activity`**: Recent 7-day execution history (`u` opens usage and estimated cost).
  - **`4 System`**: Persistent preferences (language, desktop HUD style/anchor/skin, execution mode, pacing), memory browser (`g`), diagnostics (`h`), and session reset (`x`).

![DeskDive v0.4 terminal console Models view](../assets/deskdive-tui-models.png)

## 2. Full CLI reference (18 commands)

Every command accepts `--json` for scripting and agent callers, plus `--config <TOML>`, `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, `--skin`, and `--session <wayland|x11>`.

| Group | Commands | Purpose |
| --- | --- | --- |
| **Console & interactive** | `deskdive ui`<br>`deskdive run [--prompt TEXT] [--text-only] [--headless]` | Open the terminal console or start a direct voice/text session. |
| **Daemon & session** | `deskdive daemon start\|stop\|status\|run\|logs`<br>`deskdive session status\|pause\|resume\|stop\|reset` | Manage the single-writer background service and inspect or control the live session. |
| **Config & models** | `deskdive config show\|migrate`<br>`deskdive provider list\|add\|edit\|remove\|route\|test`<br>`deskdive credential list\|set\|remove` | Inspect/migrate `deskdive.toml`, wire named providers to roles, test reachability without leaking secrets, and store keys privately via stdin. |
| **Host integration & MCP** | `deskdive connect <claude-code\|codex\|opencode\|cursor>`<br>`deskdive disconnect <host>`<br>`deskdive mcp [--headless] [--print-config]` | Register/remove DeskDive cleanly in coding agent configs, or serve the 6 desktop tools over JSON-RPC stdio. |
| **Local ACP uplinks** | `deskdive uplink list\|prompt\|cancel` | List auto-detected local ACP CLI agents, send jobs, or cancel running work. |
| **Memory & diagnostics** | `deskdive memory list\|add\|forget\|edit\|reload`<br>`deskdive self-check`<br>`deskdive doctor [--all-routes] [--auth]` | Manage private persistent memory, test local capture/HUD/input monitoring, and check environment health. |
| **Records & benchmarks** | `deskdive usage [--days N]`<br>`deskdive history [--days N]`<br>`deskdive bench --output <DIR> [--gui]`<br>`deskdive register [--overwrite]` | Summarize token usage and cost, list recorded runs, benchmark capture/models, or register KWin Wayland desktop authorization. |

> **Note**: Changing and persisting UI/pacing preferences (`locale`, `hud_style`, `hud_anchor`, `skin`, `execution_mode`, `pacing`) is currently done in `deskdive ui` (`4 System`) or by editing `deskdive.toml`. CLI flags apply per invocation.

### Common CLI examples

```sh
# Check host readiness in JSON
deskdive doctor --json

# Add an OpenAI-compatible provider (explicit --model required) and route brain to it
deskdive provider add local_vllm --kind openai-compat --endpoint http://127.0.0.1:8000/v1 --model my-model
deskdive provider route brain local_vllm

# Store a secret via stdin without placing it in shell argv
printf '%s\n' "$MY_API_KEY" | deskdive credential set work

# Register DeskDive inside Claude Code without touching other settings
deskdive connect claude-code

# Preview v0.3 -> v0.4 config migration before applying
deskdive config migrate
```

## 3. What local ACP uplinks are (`deskdive uplink`)

**ACP (Agent Client Protocol)** lets DeskDive talk to local command-line agents over stdin/stdout JSON-RPC without asking you to configure a separate API key.

During first-run setup, DeskDive checks `PATH` for five supported local CLIs:
- `codex-acp`
- `claude-agent-acp`
- `qwen` (invoked with `--acp`)
- `gemini` (invoked with `--acp`)
- `qodercli` (invoked with `--acp`)

If any are found, DeskDive lists them dynamically under setup step 2 (machines without them do not see those entries). Choosing one adds an `[uplinks.<name>]` entry so you can dispatch jobs via `deskdive uplink prompt` while permission requests route through DeskDive's native desktop approval card.

## 4. MCP desktop tools (`deskdive mcp`)

| Tool | Purpose |
| --- | --- |
| `desktop_observe` | Capture a HUD-excluded screenshot and display geometry (`monitor_id`, `max_size` optional). |
| `desktop_act` | Submit one pointer/key/wait action or semantic update (`envelope` fences stale coordinates; risky clicks wait at `Confirm`). |
| `overlay_annotate` | Draw click-through highlights (`circle`, `box`, `arrow`, `label`) or clear with an empty list. |
| `session_status` | Read current state (`Active`, `Paused`, `Reviewing`, etc.) and revision counters. |
| `session_resume` | Resume a paused or stopped session explicitly. |
| `session_stop` | Halt automation, release held inputs, and flush pending audio immediately. |

Pass `--headless` to keep desktop tools available without rendering the floating HUD pill.

### Normalized capture regions

`desktop_observe` and the model `inspect` tool accept an optional normalized `region`:

```json
{"x":0.75,"y":0,"width":0.25,"height":0.1}
```

Coordinates are fractions `[0,1]` of the full selected monitor or virtual desktop, never pixels and never nested inside a previous crop. On mixed-DPI desktops this captures the requested area at native pixels before `max_size` scaling. Regions that overshoot the right or bottom edge are clamped; pixel-scale extents, negative origins, zero dimensions and malformed values are rejected. `region` cannot be combined with pixel `roi`; `roi` keeps full-source normalized action bounds while a `region` observation makes normalized `desktop_act` points relative to the crop. Subsequent model point actions use the crop until `inspect` without a region resets the full view.
