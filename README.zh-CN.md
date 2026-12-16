<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="assets/deskdive-logo-light.png" width="320">
</picture>

# DeskDive

**16.3 MB 原生 Rust 打造的 OpenAI Skydive 开源替代方案，毫秒级本地点击，支持接入任意模型。**

<p>
  <a href="README.md">English</a> | 简体中文
</p>

<p>
  <a href="https://github.com/lymvista/DeskDive/releases/tag/v0.2.0"><img alt="Release v0.2.0" src="https://img.shields.io/badge/release-v0.2.0-D94E28?style=flat-square"></a>
  <a href="LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Rust 1.89+" src="https://img.shields.io/badge/rust-16.3%20MB%20%E5%8D%95%E4%BA%8C%E8%BF%9B%E5%88%B6-111214?style=flat-square">
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Linux%20|%20macOS%20|%20Windows-555555?style=flat-square">
  <a href="skills/deskdive/SKILL.md"><img alt="MCP stdio server" src="https://img.shields.io/badge/MCP-stdio%20server-111214?style=flat-square"></a>
</p>

<img alt="DeskDive 真实驱动 Google Chrome 与 Excalidraw 的实机录制，包含点击演示、清空画布前确认拦截与急停" src="assets/deskdive-demo.gif" width="880">

<sub>X11 实机采集演示（Google Chrome + Excalidraw），悬浮窗自动避开屏幕抓帧，高危点击停在 `Confirm action?` 人工确认，`Stop` 响应 `10.74 ms`，`Cancel` 响应 `15.89 ms`。</sub>

</div>

DeskDive 编译后只有一个 **16.3 MB** 的原生 Rust 二进制文件，不带 Electron 或内置 Chromium 壳。本地底座全部做到毫秒级响应，1080p 截屏 **不到 6 ms**（p50 `5.74 ms`），真机点击加系统校验只要 **10 到 15 ms**，急停响应 **`10.74 ms`**，隔离桌面完整操控循环 **每步 49 ms**（约每秒 20 步），挂 RTX 4090 跑 `Dexter-1-0.8B` 做连续指针微调单步 **不到 25 ms**（约每秒 40 步）。

你可以自由接入**任意模型**，包括 `DeepSeek`、`Gemini 4 Live`、`Ollama`、本地 CUDA 动作模型以及任意 OpenAI 兼容接口，同时内置 `deskdive mcp` 原生标准输入输出服务，直接连进 Claude Code、Codex、Cursor 和 OpenCode。实机使用时动一下鼠标或按键盘就能立刻夺回控制权，连按两次 `Escape` 或点 `Stop` 在 `10.74 ms` 内终止，涉及删改的高危点击会冻结在本地 `Confirm` 按钮，MCP 远程调用无法绕过。

---

## 60 秒上手

### 让你的 Coding Agent 一句话安装并接入 MCP

把下面这段发给 Claude Code、Codex、Cursor 或 OpenCode，它会自动完成二进制安装与 MCP 配置（也可以先用 `npx skills add lymvista/DeskDive` 安装技能目录）。

```text
请读取 https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md 帮我安装 DeskDive：完成二进制安装后运行 deskdive doctor --json 检查环境，再用 deskdive mcp --print-config 把 deskdive stdio MCP 项写进宿主配置，不要改动现有任何模型供应商或环境变量。
```

### 一键下载或源码编译

**Linux 或 macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.ps1 | iex
```

**从源码编译（需要 Rust 1.89+）**

```sh
cargo install --locked --git https://github.com/lymvista/DeskDive
```

GitHub Releases `v0.2.0` 已发布以下五个目标架构的预编译归档包。

| 目标架构 | 发布包文件名 | 平台 |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | `deskdive-x86_64-unknown-linux-gnu.tar.gz` | Linux x86_64 |
| `aarch64-unknown-linux-gnu` | `deskdive-aarch64-unknown-linux-gnu.tar.gz` | Linux ARM64 |
| `aarch64-apple-darwin` | `deskdive-aarch64-apple-darwin.tar.gz` | macOS Apple Silicon |
| `x86_64-apple-darwin` | `deskdive-x86_64-apple-darwin.tar.gz` | macOS Intel |
| `x86_64-pc-windows-msvc` | `deskdive-x86_64-pc-windows-msvc.zip` | Windows x64 |

主力在 Linux X11 环境完成实机验证，每个正式版本都会同步发布带 `SHA256SUMS` 校验清单的 macOS 与 Windows 预编译包。

### 运行与连接

1. 把 API 密钥存在本地配置文件，或通过 [`deskdive.example.toml`](deskdive.example.toml) 指向本地 Ollama 与兼容接口。

   ```sh
   mkdir -p ~/.config/deskdive && chmod 700 ~/.config/deskdive
   printf 'GEMINI_API_KEY=...\nDEEPSEEK_API_KEY=...\n' > ~/.config/deskdive/env
   chmod 600 ~/.config/deskdive/env
   ```

2. 先做环境体检，输出缺漏项和单行修复命令。

   ```sh
   deskdive doctor
   deskdive doctor --json
   ```

3. 启动会话、接入 MCP 或运行本地基准测试。

   ```sh
   # 语音 + 屏幕交互（检测到 GEMINI_API_KEY 时默认走 Gemini 4 Live）
   deskdive run

   # 纯文字交互，不占麦克风（优先使用 DEEPSEEK_API_KEY）
   deskdive run --text-only --prompt "Describe the active window."

   # 指定模型路由（如 DeepSeek 极速/低档思考、本地 CUDA、自建聚合网关）
   deskdive run --config deskdive.example.toml

   # 输出最小化 MCP stdio JSON 配置片段
   deskdive mcp --print-config

   # 实测抓屏耗时与已配置模型延迟
   deskdive bench --output runs/local --json
   ```

### Wayland 还是 X11？

在 Linux 上，DeskDive 会自动探测并验证显示服务是否真实响应，因此同时提供 XWayland 的 Wayland 桌面也会被准确识别为 Wayland。运行 `deskdive doctor` 可以查看探测结果与判定依据。

遇到少数无法直接判定的场景（例如嵌套合成器）时，交互式命令行会询问一次；在“是否记住此次选择？”（`Remember this choice?`）提示下回答 `y` 即可免去后续重复确认。在无法提问的场景下（非交互终端，或标准输入承载 JSON-RPC 协议的 `deskdive mcp`），程序会沿用桌面会话自身声明的类型，并在日志中写明选用的后端与手动覆盖方式。输入无效的选项（例如拼写错误的 `DESKDIVE_SESSION`）即使在终端上也会直接报错，通过 `--session` 或 `DESKDIVE_SESSION` 显式指定了无法启动的会话同样如此。`deskdive mcp` 与 `deskdive run --headless` 无需图形桌面也能使用，因此当自动探测到的桌面不可用时（套接字失活、未启用 Wayland 编译特性或缺少截屏工具），仍会退化启动并禁用桌面动作，同时说明原因。

```sh
deskdive run --session wayland                  # 显式指定后端；也支持 --session x11
DESKDIVE_SESSION=x11 deskdive run               # 通过环境变量指定
deskdive run --forget-session                   # 清除已记住的会话选择
deskdive mcp --print-config --session wayland   # 生成的 MCP 配置命令会保留 --session
deskdive register                               # 在 KDE Plasma 上向 ~/.local/share/applications/deskdive.desktop 写入 KWin 权限
deskdive register --overwrite                   # 更新已有桌面项，同时保留无关字段
```

原生 Wayland 支持仍在开发中，目前受 `--features wayland` 编译特性开关控制（可通过 `cargo install --locked --features wayland --git https://github.com/lymvista/DeskDive` 安装）。启用后原生 Wayland 已经支持抓屏（在 Sway、Hyprland 等 wlroots 合成器上使用 `grim`，在 KDE Plasma 上通过 KWin 的 `org.kde.KWin.ScreenShot2` 接口抓屏；`spectacle` 可作为启动时或运行时的回退）。在 KDE Plasma 上请先运行一次 `deskdive register`（已有桌面项时使用 `deskdive register --overwrite`）以授权 ScreenShot2；`doctor` 只检查并报告桌面项是否就绪，不会修改桌面项。KDE 会按每个显示器的原生分辨率抓屏并报告真实缩放比例。若合成器提供 `wlr-layer-shell`（例如 KDE Plasma 与 wlroots 合成器），原生 Wayland 会显示桌面悬浮 HUD，并将抓屏画面按比例映射到合成器的逻辑工作区，支持负工作区原点；后续将由抓屏后端显式传入逐显示器原生像素边界。原生 Wayland 暂不支持移动鼠标与按键。由于此时无法通过物理键鼠接管或悬浮窗展示状态，不具备输入控制能力的会话会拒绝所有会改动桌面的动作（点击、输入，以及打开链接、启动应用与切换窗口焦点），仅允许截屏观察、画框标注、等待与急停。

在原生控制与 HUD 补齐前，同时提供 XWayland 的 Wayland 桌面默认仍通过 XWayland 驱动（与此前行为一致），`deskdive doctor` 也会给出明确说明。如需强制试用原生 Wayland，请加上 `--session wayland`；若当前二进制未开启 Wayland 编译特性，系统会提示如何重新编译启用。

---

## 工作原理

![DeskDive 四步工作流，包含采集语音与画面、任意模型路由、安全门槛与本地执行校验](assets/deskdive-how-it-works.png)

传统截图循环 Agent 每次点击都得等云端来回一趟。DeskDive 把规划思考拆出去，本地只保留高速抓屏、原生键鼠点击、系统层校验与安全确认，所有模型都能在 [`deskdive.example.toml`](deskdive.example.toml) 里按需切换。

- **任意模型与语音直连**。默认配置已经写好 `deepseek-chat` 极速档（`fast`）与低档思考模式（`reason`）、`models/gemini-4-live` 实时双向语音（`live`）、OpenAI 兼容或本地 Whisper 语音识别（`openai-transcribe` / `openai-stt`，本地和自定义接口默认免密钥，且会自动回退到非流式模式）、OpenAI 兼容文本接口、本地 Ollama 以及自建网关路由（`router`，读取 `DESKDIVE_ROUTER_KEY`）。
- **截屏自动剔除的点击穿透 HUD**。悬浮控制条自动居中停靠在工作区顶部并绘制点击穿透高亮框，同时在 `MIT-SHM` 抓屏画面里被完整排除，视觉模型完全看不到浮窗本身。
- **微秒级系统校验加可选 RTX 4090 本地动作模型（`engine/`）**。拿到坐标后直接触发原生点击并瞬间用系统层窗口焦点校验结果，遇到连续高精度微调指针场景可挂载 [`engine/dexter`](engine/dexter) 加载 `SteelmanLabs/Dexter-1-0.8B`（步长 `24.83 ms`），复杂界面状态兜底复核可挂载 [`engine/vlx`](engine/vlx) 加载 `omlab/VLX-Decide-1.0-2B`（`12/12` 全对）。

---

## DeskDive vs OpenAI Skydive

![DeskDive 与 OpenAI Skydive 对比（截至 2026 年 12 月）](assets/deskdive-benchmarks.png)

*以下对比项核对于 2026 年 12 月。*

| 对比项 | DeskDive (`v0.2.0`) | OpenAI Skydive |
| --- | --- | --- |
| **开源协议** | `MIT OR Apache-2.0` | 闭源专有软件 |
| **可用模型** | **支持任意模型**（DeepSeek、Gemini 4 Live、Ollama、OpenAI 兼容 API、本地 CUDA Dexter-1-0.8B 与 VLX-Decide-1.0-2B） | 仅限 OpenAI 自家模型 |
| **运行平台** | Linux（X11 实机验证，Wayland 带特性开关）、Windows 与 macOS | 仅限 macOS ChatGPT 桌面端 |
| **获取与成本** | **16.3 MB** 单文件原生 Rust 程序，自备密钥或本地显卡 | ChatGPT Pro（每月 `$100` 至 `$500`）或 Business Premium（每月 `$125`），受每周额度限制，EEA/英国/瑞士个人 Pro 不支持 |
| **MCP 与自动化** | 原生 `deskdive mcp` stdio 服务、`doctor --json` 与 `bench --json` | 面向普通用户的桌面聊天客户端 |
| **急停与安全确认** | 实体键鼠直接接管暂停、双 `Escape` / `Stop` 急停（`10.74 ms`）、本地 `Confirm` 防 MCP 绕过 | 由 ChatGPT 客户端统一托管 |

---

## 实测基准数据

本地 Rust 底座几乎没有额外开销，整体响应速度上限主要由你挂接的云端或本地规划模型决定。下列数据全部来自实机运行的 `deskdive bench --output runs/...` 与实拍录制，测试平台为 **Intel Core i9-14900KF（24 核 32 线程）+ NVIDIA RTX 4090（24 GiB 显存）**，Linux X11（内核 `5.15.0-204-generic`，驱动 `615.71.09`）。

### 运行时、采帧与急停延迟

| 测试项 | 测试条件 | 实测结果 |
| --- | --- | --- |
| Release 二进制体积（`cargo build --release --locked`） | 已裁剪 ELF（`target/release/deskdive`） | **16,306,952 字节（16.3 MB）** |
| `1920x1080` 实时抓屏（`MIT-SHM`） | 真实 X11 桌面（`n = 20`） | **5.74 ms p50** / 8.71 ms p95 |
| 系统窗口焦点谓词（`FocusChanged`） | 真实 X11 会话（`n = 19`） | **2.3 us p50**（`0.0023 ms`） |
| 隔离桌面 `os_gui_20` 控制循环耗时 | `1280x720` Xvfb（`n = 20`） | **49.32 ms p50**（约每秒 20 步）/ 78.09 ms p95 |
| 实机 Chrome + Excalidraw 急停确认 | `1440x900` 30 fps 录制（`284` 帧） | `Stop` 响应 **10.74 ms**，`Cancel` 响应 **15.89 ms** |

### 本地 GPU 与云端模型表现

| 组件 / 模型 | 硬件与模式 | 实测延迟与显存 |
| --- | --- | --- |
| `SteelmanLabs/Dexter-1-0.8B`（`engine/dexter`） | RTX 4090（峰值显存 `3,082 MiB`） | 冷帧往返 **40.97 ms** -> 精确配对缓存 **24.83 ms**（降幅 **39.4%**，约每秒 40 步），热握手 **41.79 ms** |
| `omlab/VLX-Decide-1.0-2B`（`engine/vlx`） | RTX 4090（峰值显存 `5,700 MiB`） | **403.71 ms p50**，关窗与无变化用例 **12/12** 全部判准 |
| `deepseek-chat`（极速档，`deepseek-flash` 后端） | 云端对话（`n = 5`） | 首 Token 延迟 **1,358.83 ms p50**（单轮实测 `1,451.0 ms`） |
| `deepseek-chat`（低档思考，`thinking=true`, `low`） | 云端对话（`n = 5`） | 首 Token 延迟 **1,489.22 ms p50**（多轮工具调用 `2,785.21 ms`） |
| `models/gemini-4-live`（16 kHz 入 / 24 kHz 出） | 双向语音 WebSocket | 文字输入建连 `1,622.71 ms` / 首包音频 `2,426.12 ms`，语音输入建连 `1,281.46 ms` / 首包音频 `2,983.55 ms` |

---

## 常见问题

**DeskDive 是什么？**
DeskDive 是原生 Rust 编写的 OpenAI Skydive 开源替代方案，把桌面画面和语音或文字指令流式送给自选大模型，在本机完成悬浮框标注、毫秒级键鼠动作执行与高危拦截，整套核心只打包成一个 16.3 MB 二进制文件。

**DeskDive 可以接哪些大模型？**
支持接入 DeepSeek（极速档与低档思考模式）、Google Gemini 4 Live、OpenAI 兼容或本地 Whisper 语音识别（`openai-transcribe` / `openai-stt`，自定义端点默认免密钥）、本地 Ollama、任意兼容 OpenAI 接口的服务以及自建网关路由，还可以按需挂载 RTX 4090 上的 Dexter-1-0.8B 和 VLX-Decide-1.0-2B。

**不用 macOS 或 ChatGPT Pro 订阅能用吗？**
可以。OpenAI Skydive 仅限 macOS 客户端及高价 Pro 订阅，而 DeskDive 已发布 Linux、Windows 和 macOS 三端 v0.2.0 安装包，模型按你自己在 `~/.config/deskdive/env` 或 TOML 文件里的密钥和本地显卡运行。

**DeskDive 有多快？**
在 i9-14900KF + RTX 4090 的 Linux X11 环境实测中，`1080p` 抓帧中位数只要 `5.74 ms`，X11 窗口焦点校验只需 `2.3 us`，完整 20 步桌面操作循环每步 `49.32 ms`（约每秒 20 次操作），Dexter-1-0.8B 缓存步速 `24.83 ms`（约每秒 40 步），HUD `Stop` 急停响应 `10.74 ms`。

**如何防止误点并接入 Claude Code、Codex、Cursor 或 OpenCode？**
实体鼠标移出死区或按下任意键会立刻暂停执行，连按两次 `Escape` 或点悬浮窗 `Stop` 立即终止，破坏性动作会停在 `Reviewing` 确认态，必须本机亲手点击 `Confirm` 才能放行（MCP 无法绕过）。运行 `deskdive mcp --print-config` 或让 Agent 读取 [`skills/deskdive/SKILL.md`](skills/deskdive/SKILL.md) 即可无损接入宿主配置，不会改动原有服务商环境变量。

---

## 文档、安全与开源协议

- [在线主页与对比说明](https://lymvista.github.io/DeskDive/) · [AI 索引 `llms.txt`](llms.txt)
- [上游协议与模型致谢 `NOTICE`](NOTICE) · [第三方依赖许可 `THIRD_PARTY_LICENSES/`](THIRD_PARTY_LICENSES)
- [参与贡献 `CONTRIBUTING.md`](CONTRIBUTING.md) · [安全声明 `SECURITY.md`](SECURITY.md)
- 开源许可采用 [`MIT`](LICENSE-MIT) OR [`Apache-2.0`](LICENSE-APACHE) 双许可
