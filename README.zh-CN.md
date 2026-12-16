<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="assets/deskdive-logo-light.png" width="320">
</picture>

# DeskDive

**~17 MB 原生 Rust 打造的 OpenAI Skydive 开源替代方案，毫秒级本地点击，支持接入任意模型。**

<p>
  <a href="README.md">English</a> |
  简体中文 |
  <a href="docs/i18n/README.ja.md">日本語</a> |
  <a href="docs/i18n/README.ko.md">한국어</a> |
  <a href="docs/i18n/README.es.md">Español</a> |
  <a href="docs/i18n/README.pt-BR.md">Português</a>
</p>

<p>
  <a href="#下载与安装">下载安装</a> ·
  <a href="#快速上手">快速上手</a> ·
  <a href="#模型选型与成本">模型与成本</a> ·
  <a href="#在-coding-agent-中接入-mcp">MCP 接入</a> ·
  <a href="#安全门控与数据出境说明">安全与隐私</a> ·
  <a href="#实测基准数据">实测基准</a> ·
  <a href="#常见问题">常见问题</a>
</p>

<p>
  <a href="https://github.com/lymvista/DeskDive/discussions">Discussions</a> ·
  <a href="CONTRIBUTING.md">参与贡献</a> ·
  <a href="GOVERNANCE.md">社区治理</a> ·
  <a href="SECURITY.md">安全声明</a> ·
  <a href="https://lymvista.github.io/DeskDive/">在线主页</a> ·
  <a href="https://lymvista.github.io/DeskDive/notes/v0-3-and-protocol/zh-cn/">技术笔记</a>
</p>

<p>
  <a href="https://github.com/lymvista/DeskDive/releases/tag/v0.3.0"><img alt="Release v0.3.0" src="https://img.shields.io/badge/release-v0.3.0-D94E28?style=flat-square"></a>
  <a href="LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Rust 1.89+" src="https://img.shields.io/badge/rust-~17%20MB%20%E5%8D%95%E4%BA%8C%E8%BF%9B%E5%88%B6-111214?style=flat-square">
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Linux%20|%20macOS%20|%20Windows-555555?style=flat-square">
  <a href="skills/deskdive/SKILL.md"><img alt="MCP stdio server" src="https://img.shields.io/badge/MCP-stdio%20server-111214?style=flat-square"></a>
</p>

<img alt="DeskDive 真实驱动 Google Chrome 与 Excalidraw 的实机录制，包含点击演示、清空画布前确认拦截与急停" src="assets/deskdive-demo.gif" width="880">

<sub>X11 实机采集演示（Google Chrome + Excalidraw），悬浮窗自动避开屏幕抓帧，高危点击停在 `Confirm action?` 人工确认，`Stop` 响应 `10.74 ms`，`Cancel` 响应 `15.89 ms`。</sub>

</div>

DeskDive 编译后只有一个 **~17 MB** 的原生 Rust 二进制文件，不带 Electron 或内置 Chromium 壳。本地底座全部做到毫秒级响应，1080p 截屏 **不到 6 ms**（p50 `5.74 ms`），真机点击加系统校验只要 **10 到 15 ms**，急停响应 **`10.74 ms`**，隔离桌面完整操控循环 **每步 49 ms**（约每秒 20 步），挂 RTX 4090 跑 `Dexter-1-0.8B` 做连续指针微调单步 **不到 25 ms**（约每秒 40 步）。

你可以自由接入**任意模型**（`DeepSeek`、`Gemini 4 Live`、`Ollama`、本地 GPU 动作模型或任意 OpenAI 兼容接口），也可以通过 `deskdive mcp` 直接挂进 Claude Code、Codex、Cursor 或 OpenCode。常见日常用法如下。

- 语音或文字直接吩咐整理窗口内容、查报错或跨应用填表。
- 让 Coding Agent 通过 MCP 实时看浏览器画面、复现前端 Bug、改完代码后刷新核验。
- 用本地 `Ollama` 配本地 Whisper（`openai-transcribe`）完全离线运行，屏幕画面和录音不出本机。
- 执行中途动一下鼠标或键盘立刻接管暂停，高危操作停在本地 `Confirm` 按钮等待亲手确认。

---

## 下载与安装

### 让你的 Coding Agent 一句话安装并接入 MCP

把下面这段发给 Claude Code、Codex、Cursor 或 OpenCode（也可以先执行 `npx skills add lymvista/DeskDive` 安装技能目录）。

```text
请读取 https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md 帮我安装 DeskDive，完成二进制安装后运行 deskdive doctor --json 检查环境，再用 deskdive mcp --print-config 把 deskdive stdio MCP 项写进宿主配置，不要改动现有任何模型供应商或环境变量。
```

### 一键脚本或直接下载预编译包

```sh
# Linux 或 macOS
curl -fsSL https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.sh | sh

# 从源码编译（需要 Rust 1.89+）
cargo install --locked --git https://github.com/lymvista/DeskDive
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.ps1 | iex
```

以下是 [`v0.3.0` Release](https://github.com/lymvista/DeskDive/releases/tag/v0.3.0) 五端预编译包直链与校验文件 [`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/SHA256SUMS)。

| 运行平台 | 直链下载 | 目标架构 |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.3.0/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows 首次运行**，二进制暂未做商业代码签名，若 SmartScreen 弹窗拦住，核对 `SHA256SUMS` 后点「更多信息 -> 仍要运行」即可。
- **macOS 放行与权限**，下载后若遇 Gatekeeper 提示或需要屏幕录制/辅助功能权限、刘海屏避让与 macOS 14+ `ScreenCaptureKit` 说明，见 [docs/macos.md](docs/macos.md)。
- **Linux X11 / Wayland**，主力在 Linux X11 验证；Wayland 桌面默认经 XWayland 驱动，原生 `--features wayland` 特性说明见 [docs/wayland.md](docs/wayland.md)（`v0.3.0` 的 Linux x86_64 预编译包基于 Ubuntu 24.04 构建以兼容 `GLIBC 2.39`）。

---

## 快速上手

### 零密钥先自检与体验

不用配置任何 API Key，就能直接体检本机环境、导出 MCP 配置并实测抓屏耗时。

```sh
deskdive doctor --json
deskdive mcp --print-config
deskdive bench --output runs/local --json
```

### 配置模型并启动

1. 把 API 密钥存在本地目录（如改用本地 `Ollama`，直接在 [`deskdive.example.toml`](deskdive.example.toml) 里改端点即可，无需填 Key）。

   ```sh
   mkdir -p ~/.config/deskdive && chmod 700 ~/.config/deskdive
   printf 'GEMINI_API_KEY=...\nDEEPSEEK_API_KEY=...\n' > ~/.config/deskdive/env
   chmod 600 ~/.config/deskdive/env
   ```

2. 启动交互会话。

   ```sh
   # 语音 + 屏幕交互（检测到 GEMINI_API_KEY 时默认走 Gemini 4 Live）
   deskdive run

   # 纯文字交互，不占麦克风（优先使用 DEEPSEEK_API_KEY）
   deskdive run --text-only --prompt "Describe the active window."

   # 使用 TOML 自定义路由（Ollama、DeepSeek 极速/低档思考、本地 GPU 动作模型、自建网关）
   deskdive run --config deskdive.example.toml
   ```

---

## 模型选型与成本

DeskDive 默认模式（`motor = "direct"`、`verify = "os"`）**不依赖 CUDA**，AMD 显卡、Apple Silicon、核显或纯 CPU 机器都能开箱使用；只有手动挂接 `engine/` 里的本地 PyTorch 动作或复核模型时才会用到 GPU 设备参数。

| 常见场景 | 推荐组合 | 对比 Skydive（每月 `$100–$500`） | 对应环境变量或配置 |
| --- | --- | --- | --- |
| **完全免费离线** | 本地 `Ollama` + 本地 Whisper（`openai-transcribe`）+ `direct` / `os` | **$0**（全程跑在自己机器上，免 CUDA） | 在 [`deskdive.example.toml`](deskdive.example.toml) 指向 `127.0.0.1`（本地端点免密钥） |
| **低成本日常主力** | `DeepSeek`（`deepseek-chat` 极速或低档思考）+ `direct` / `os` | 按量计费，**每小时通常仅几美分** | `DEEPSEEK_API_KEY` |
| **实时语音看屏** | `Gemini 4 Live`（`models/gemini-4-live`）+ `passthrough` | 按实时会话分钟计费 | `GEMINI_API_KEY` |
| **本地 GPU 极速微调** | `Dexter-1-0.8B`（`24.83 ms`）+ `VLX-Decide-1.0-2B` | **$0** 接口费（峰值显存约 `3.1 GiB` / `5.7 GiB`） | 可选 [`engine/dexter`](engine/dexter) 与 [`engine/vlx`](engine/vlx)（云端规划按需配 `OPENAI_API_KEY` / `DESKDIVE_ROUTER_KEY`） |

---


## 在 Coding Agent 中接入 MCP

`deskdive mcp` 通过标准输入输出提供换行分隔 JSON-RPC 服务（也可传 `deskdive mcp --headless` 参数，可在不弹悬浮条的情况下保留桌面工具）。先执行 `deskdive mcp --print-config` 拿到实际可执行文件路径，再按宿主粘贴最小片段。

- **OpenCode**，直接把 `deskdive mcp --print-config` 输出的 `mcp.servers.deskdive` 段贴入配置。
- **Claude Code（`.mcp.json`）/ Cursor（`.cursor/mcp.json`）**
  ```json
  { "mcpServers": { "deskdive": { "command": "/abs/path/to/deskdive", "args": ["mcp"] } } }
  ```
- **Codex（`~/.codex/config.toml`）**
  ```toml
  [mcp_servers.deskdive]
  command = "/abs/path/to/deskdive"
  args = ["mcp"]
  ```

| MCP 工具名 | 用途 |
| --- | --- |
| `desktop_observe` | 截取剔除悬浮窗的 PNG 桌面画面与显示器几何信息（支持 `monitor_id`、`max_size`）。 |
| `desktop_act` | 下发单次键鼠/等待动作或语义更新（带 `envelope` 防止陈旧坐标误点，高危点击会停在 `Confirm`）。 |
| `overlay_annotate` | 在桌面绘制点击穿透的高亮标注（`circle`、`box`、`arrow`、`label`），传空数组清空画布。 |
| `session_status` | 读取当前会话状态与版本号。 |
| `session_resume` | 显式恢复被暂停或停止的会话。 |
| `session_stop` | 立刻停止自动化、释放按住的键鼠按键并清空音频队列。 |

---

## 安全门控与数据出境说明

- **物理键鼠即刻接管**，实体鼠标移出死区或按下任意键会立刻暂停执行。
- **毫秒级急停**，连按两次 `Escape` 或点击悬浮条 `Stop` 会立即终止并释放按键（实测 `10.74 ms`）。
- **本地 `Confirm` 硬锁**，涉及删改或外发等破坏性操作会冻结在本地确认框，必须亲手点击 `Confirm` 才放行，MCP 调用无法绕过。
- **抓帧避让悬浮窗**，自身截屏会自动隐藏或排除悬浮条，避免视觉模型误点浮窗本身。

| 运行模式 | 离开本机的数据 | 发送目标 | 发送时机 |
| --- | --- | --- | --- |
| `deskdive doctor` / `bench` | 无 | 仅本机（`doctor` 仅对配置端点做 TCP 连通探测） | 本地命令执行期间 |
| 本地 `Ollama` + Whisper + `os` | 无 | 仅本机或你指定的内网地址 | 仅在交互命令运行期间 |
| 云端对话模式（`DeepSeek` / OpenAI 兼容） | 剔除浮窗后的截图 + 文字指令 | 你配置的 API 地址 | 每次你发出指令、每轮请求时发送 |
| 实时语音看屏（`Gemini 4 Live`） | 麦克风 PCM 音频 + 周期性桌面截图 | Google Gemini Live 接口 | 实时会话开启期间持续流式传输 |

> [!IMPORTANT]
> 开启 **Gemini Live** 期间，麦克风音频和周期性桌面截图会持续上传；开始前请先关闭含敏感信息的窗口，不需要时连按两次 `Escape` 或点 `Stop` 即可立刻切断传输。采用本地 `Ollama` + Whisper 模式时，没有任何画面或声音会离开本机。

---

## 工作原理

![DeskDive 四步工作流，包含采集语音与画面、任意模型路由、安全门槛与本地执行校验](assets/deskdive-how-it-works.png)

传统截图循环 Agent 每次点击都要等云端来回往返。DeskDive 把模型路由留在 [`deskdive.example.toml`](deskdive.example.toml) 按需替换，把高速抓屏、系统窗口焦点校验和安全确认全留在本地 Rust 执行。

---

## DeskDive vs OpenAI Skydive

![DeskDive 与 OpenAI Skydive 对比（截至 2026 年 12 月）](assets/deskdive-benchmarks.png)

*以下对比项核对于 2026 年 12 月。*

| 对比项 | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| **开源协议** | `MIT OR Apache-2.0` | 闭源专有软件 |
| **可用模型** | **支持任意模型**（`DeepSeek`、`Gemini 4 Live`、`Ollama`、OpenAI 兼容接口，可选 CUDA `Dexter` / `VLX`） | 仅限 OpenAI 自家模型 |
| **运行平台** | Linux（X11 实机验证，Wayland 带特性开关）、Windows 与 macOS | 仅限 macOS ChatGPT 桌面端 |
| **获取与成本** | **~17 MB** 单文件原生 Rust 程序；本地 $0 或自备 API 密钥 | ChatGPT Pro（每月 `$100` 至 `$500`）或 Business Premium（每月 `$125`），有每周额度限制且 EEA/英国/瑞士个人 Pro 不支持 |
| **MCP 与自动化** | 原生 `deskdive mcp` stdio 服务、`doctor --json` 与 `bench --json` | 面向普通用户的桌面聊天客户端 |
| **急停与安全确认** | 实体键鼠接管、双 `Escape` / `Stop` 急停（`10.74 ms`）、本地 `Confirm` 防 MCP 绕过 | 由 ChatGPT 客户端统一托管 |

---

## 实测基准数据

下列数据全部来自实机运行的 `deskdive bench --output runs/...` 与实拍录制，测试平台为 **Intel Core i9-14900KF（24 核 32 线程）+ NVIDIA RTX 4090（24 GiB 显存）**，Linux X11（内核 `5.15.0-204-generic`，驱动 `615.71.09`）。

| 测试项 | 测试条件与硬件 | 实测结果 |
| --- | --- | --- |
| Release 二进制体积（`v0.3.0` Linux x86_64） | Release ELF（`deskdive-x86_64-unknown-linux-gnu`） | **17,913,624 字节（17.1 MiB）** |
| `1920x1080` 实时抓屏（`MIT-SHM`） | 真实 X11 桌面（`n = 20`） | **5.74 ms p50** / 8.71 ms p95 |
| 系统窗口焦点谓词（`FocusChanged`） | 真实 X11 会话（`n = 19`） | **2.3 us p50**（`0.0023 ms`） |
| 隔离桌面 `os_gui_20` 控制循环耗时 | `1280x720` Xvfb（`n = 20`） | **49.32 ms p50**（约每秒 20 步）/ 78.09 ms p95 |
| 实机 Chrome + Excalidraw 急停确认 | `1440x900` 30 fps 录制（`284` 帧） | `Stop` 响应 **10.74 ms**，`Cancel` 响应 **15.89 ms** |
| `SteelmanLabs/Dexter-1-0.8B`（`engine/dexter`） | RTX 4090（峰值显存 `3,082 MiB`） | 冷帧往返 **40.97 ms** -> 精确配对缓存 **24.83 ms**（降幅 **39.4%**，约每秒 40 步），热握手 **41.79 ms** |
| `omlab/VLX-Decide-1.0-2B`（`engine/vlx`） | RTX 4090（峰值显存 `5,700 MiB`） | **403.71 ms p50**，关窗与无变化用例 **12/12** 全部判准 |
| `deepseek-chat`（极速 / 低档思考） | 云端对话（`n = 5`） | 首 Token 延迟 **1,358.83 ms p50**（极速）/ **1,489.22 ms p50**（`thinking=true`, `low`） |
| `models/gemini-4-live`（16 kHz 入 / 24 kHz 出） | 双向语音 WebSocket | 文字输入建连 `1,622.71 ms` / 首包音频 `2,426.12 ms`，语音输入建连 `1,281.46 ms` / 首包音频 `2,983.55 ms` |

---

## 路线图与架构说明

`v0.3.0` 把近期积累的端侧体感和真机兼容修复一起收进发版，包括缓动指针移动、Holo 原生 `norm1000` 坐标解码、`engine/grounder/serve.py --device`、X11 合成器级 HUD 截屏排除（不再闪烁）、5 阶段动效与 `--hud-scale`、面向 Windows 笔记本麦克风重写的 `SpeechOnset`、工具定义裁剪与 Gemini Live 队列合并、macOS 14+ `ScreenCaptureKit`、Win32 Unicode 输入节拍、`mcp --headless`、`openai-responses` 适配器，以及固定在 Ubuntu 24.04（`GLIBC 2.39`）构建的 Linux x86_64 预编译包。

下一阶段打算继续压缩回合制 HTTP 截屏的等待开销（点击区域局部变化、仅采集活动屏、面向本地引擎的 KV-cache 复用与长连接以及传给模型的轻量 OS 状态），在保持实体键鼠接管和本地 `Confirm` 安全边界不变的前提下降低确认阻碍感并做成可调介入节奏，同时与社区一道完善 Wayland、macOS 和 Windows 原生支持。详细内容见 [v0.3.0 改动与后续协议笔记](https://lymvista.github.io/DeskDive/notes/v0-3-and-protocol/zh-cn/)，也欢迎在 [GitHub Discussions](https://github.com/lymvista/DeskDive/discussions) 讨论或提交实测结果。

---

## 常见问题

**运行 DeskDive 必须有 NVIDIA 显卡或装 CUDA 吗？**
不需要。默认点击（`motor = "direct"`）和系统校验（`verify = "os"`）完全不依赖 CUDA，AMD 显卡、Apple Silicon 或纯 CPU 配 DeepSeek、Gemini、Ollama 都能直接跑。只有单独启动 `engine/dexter` 或 `engine/vlx` 本地 Python 推理服务时才涉及 GPU 设备参数。

**不用 macOS 客户端或 ChatGPT Pro 订阅能用吗？**
可以。DeskDive 提供 Linux、Windows 和 macOS 独立程序，模型按你自己在 `~/.config/deskdive/env` 或 TOML 文件里的配置运行。

**平台文档、贡献与许可协议在哪里？**
- 平台文档见 [macOS 使用指南](docs/macos.md) · [Linux Wayland 与 X11 指南](docs/wayland.md) · [在线主页](https://lymvista.github.io/DeskDive/) · [AI 索引 `llms.txt`](llms.txt)
- 社区协作见 [GitHub Discussions](https://github.com/lymvista/DeskDive/discussions) · [参与贡献 `CONTRIBUTING.md`](CONTRIBUTING.md) · [社区治理与平台维护者 `GOVERNANCE.md`](GOVERNANCE.md) · [安全声明 `SECURITY.md`](SECURITY.md)
- 致谢与协议见 [上游协议与模型致谢 `NOTICE`](NOTICE) · [第三方依赖许可 `THIRD_PARTY_LICENSES/`](THIRD_PARTY_LICENSES) · [`MIT`](LICENSE-MIT) OR [`Apache-2.0`](LICENSE-APACHE)
