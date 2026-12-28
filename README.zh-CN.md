<div align="center">

[English](README.md) | [简体中文](README.zh-CN.md)

<img src="site/public/ferryx-icon.png" alt="Ferryx" width="88" height="88" />

# Ferryx

<p><strong>所有编码智能体，都在一个窗口里。支持 macOS、Windows 和 Linux。</strong></p>

运行 Claude Code、Codex 及任意 CLI 智能体，旁边就是浏览器、远程桌面和邮件。
关闭应用后智能体继续运行。无需 SSH 即可连接远程 Linux 机器，
并在每个标签页直观看到谁在等你。原生 Rust 与 libghostty，不使用 Electron。

[**下载**](https://github.com/Indosaram/ferryx/releases/latest) &nbsp;·&nbsp;
[**网站**](https://ferryx.dev/zh-cn/) &nbsp;·&nbsp;
[**文档**](https://ferryx.dev/docs/introduction/) &nbsp;·&nbsp;
[**Discord**](https://discord.gg/Z2hBkQEHUG)

<img src="site/public/demo.png" alt="Ferryx 中 Claude Code 请求运行测试，旁边是它修改的价格页面" width="960" />

<sub>聊天视图中的 Claude Code，旁边是它正在修改的页面。<a href="https://ferryx.dev/zh-cn/#preview">在浏览器中试用此界面</a>。</sub>

</div>

---

## 下载

| 平台 | 软件包 | 链接 |
| :--- | :--- | :--- |
| **macOS** | Apple Silicon（arm64）DMG，已签名并经过公证 | [`.dmg`](https://github.com/Indosaram/ferryx/releases/latest/download/Ferryx_aarch64.dmg) |
| **Windows** | Microsoft Store（已签名；或 `winget install --source msstore 9NLHQL5JNLM4`），或 x64 安装程序 | [Store](https://apps.microsoft.com/detail/9NLHQL5JNLM4) · [`.exe`](https://github.com/Indosaram/ferryx/releases/latest/download/Ferryx_x64-setup.exe) |
| **Linux** | 便携式 AppImage（x64） | [`.AppImage`](https://github.com/Indosaram/ferryx/releases/latest/download/Ferryx_amd64.AppImage) |
| **Linux** | Debian / Ubuntu 软件包（x64） | [`.deb`](https://github.com/Indosaram/ferryx/releases/latest/download/Ferryx_amd64.deb) |
| **无头 CLI** | 无头守护进程和 CLI（Linux x64/arm64、macOS、Windows x64；其他目标请[从源码构建](CONTRIBUTING.md#build-prerequisites)） | [`install.sh`](https://relay.ferryx.dev/install.sh)，参见[连接远程机器](#连接远程机器无需-ssh) |
| **移动端（iOS 与 Android）** | Tauri v2 原生伴侣应用（`com.ferryx.mobile`；商店尚未上架，当前需从源码构建） | [`mobile/README.md`](mobile/README.md) |

桌面端与 CLI 链接均指向最新版本。GitHub 上的 `.exe` 安装程序（可能触发 SmartScreen 提示）、`.AppImage` 和 `.deb` 未进行代码签名，请使用与发行版一同发布的 `SHA256SUMS.txt` 进行校验：

```bash
sha256sum -c SHA256SUMS.txt
```

<details>
<summary>无头安装程序如何选择二进制文件</summary>

进行本地发行版组装时，会将无头版 `ferryx-cli` 放在 Linux AppImage 和 `.deb` 旁边（文件名为 `ferryx-cli-linux-amd64`）；如果存在 macOS CLI，也会以 `ferryx-cli-darwin-arm64` 一同放置。Linux arm64、Intel macOS 和 Windows x64 分别提供不含远程桌面功能的 `ferryx-cli-linux-arm64`、`ferryx-cli-darwin-amd64` 和 `ferryx-cli-windows-amd64.exe`。发行版包含当前构建产物时，安装程序会解析到该产物，否则会安全失败。其他架构没有预构建的 `ferryx-cli`；安装程序会以退出码 2 结束并提示从源码构建。安装程序会根据发行版的 `SHA256SUMS.txt` 校验下载的 `ferryx-cli`，不匹配时拒绝安装。

</details>

## 功能一览

- **并行运行智能体**：在分屏窗格中运行 Claude Code、Codex、OpenCode、OmO 或任意 CLI 智能体，每个智能体使用独立的 Git worktree，并可直接从标签栏启动。
- **谁在等你**：每个窗格的实时状态（工作中、等待中、空闲）驱动标签指示、桌面通知与督导队列（桌面端 `InboxPopover`、移动端 `PhoneSupervisorHome`），集中汇总待审批、待提问与计划确认等需要你介入的事项。
- **会话比窗口活得更久**：无头 Rust PTY 守护进程拥有所有终端并自动生成工作区快照。关闭 GUI 后智能体继续运行；重新打开时会重新连接并重放错过的输出（停止守护进程或重启主机仍可能终止正在运行的 PTY）。每个版本实测的会话存续、内存占用、吞吐量以及哪些升级会保留实时会话，请见[可靠性页面](https://ferryx.dev/docs/reliability/)。
- **通道监督者（Slack 与 Discord）**：发行版内置监督者，可从 Slack 或 Discord 发起智能体任务，并在汇报前进行检查。
- **无需 SSH 的远程机器**：通过仅向外发起的中继隧道配对 Linux 服务器、VPS 和云主机：无需入站 SSH、开放端口或公网 IP。
- **把手机当遥控器（原生伴侣应用）**：在 iOS 与 Android 的 Ferryx 移动伴侣应用（`com.ferryx.mobile`）中登录，即可在 `MobileChatWorkspace` 结构化聊天工作区与终端视图间切换，直接处理交互式审批、提问、计划确认与菜单选择，发送附件，使用语音输入与滑动手势快捷操作，并支持 iOS Live Activities、锁屏回复、CarPlay 与加密推送，以及 Android FCM、实时更新、触觉反馈与生物识别。
- **原生渲染**：libghostty-vt 解析输出，Ferryx 自有的 wgpu 管线负责渲染。Tauri v2 使用平台 WebView，不使用 Electron。
- **随需分屏**：垂直和水平分屏、指针拖动调整大小，标签可拖到任意窗格。

<details>
<summary>支持的内置智能体配置（16 个）</summary>

Aider、Antigravity、Claude Code、Cline、Codex、Crush、Cursor CLI、Droid、GitHub Copilot CLI、GJC、Grok、Kimi、OmO、omp、OpenCode、pi。

</details>

核心支持 macOS、Windows 和 Linux。Dock 徽章和透明原生表面窗口等部分操作系统集成仍以 macOS 为主，Windows 上的 emoji 不显示颜色。离屏 WGPU 渲染基准见[性能](#性能)。

### 连接远程机器（无需 SSH）

Ferryx 将无头 Linux 服务器、VPS 和云实例配对为拥有项目的机器。中继隧道仅向外发起，因此位于 NAT 或防火墙之后、没有公网 IP 的机器也能连接。当两台机器可以通过 UDP 互通时，已配对的会话还会在不中断终端的情况下切换到直连、端到端加密的 QUIC 路径；该路径中断时会回退到中继。中继始终是基础通道，直连路径是机会性的。

无头 `ferryx-cli` 不需要显示服务器，也不链接 GTK、WebKitGTK 或 JavaScriptCore；在 Linux 上只需要 glibc（`libc`、`libm`、`libgcc_s`）。原生终端分屏和远程 Git worktree 可直接在该机器上运行。

```bash
# 在远程机器上通过一行命令安装（Linux x64/arm64、macOS）。安装后会运行 `ferryx-cli up`：
# 它会输出账户批准链接，并安装一个让守护进程持续运行的服务。
# 只想安装二进制文件时，在 `bash` 后加上 `-s -- --no-up`。
curl -fsSL https://relay.ferryx.dev/install.sh | bash
```

<details>
<summary>手动远程配置（使用了 <code>--no-up</code> 或非交互式安装后）</summary>

```bash
# 1. 在专用服务或单独的终端中启动无头 PTY 守护进程。
ferryx-cli --daemon

# 2. 在第二个终端中，通过电子邮件 magic link 将机器关联到账户。
#    --origin 默认为 https://relay.ferryx.dev；环境变量、已保存的 origin 和
#    注册覆盖配置都会被保留。
ferryx-cli account login --email you@example.com --origin https://your-account-service.example
# 在电子邮件中打开授权链接；命令会等待批准。
```

</details>

如需使用自己的中继服务而不是默认服务，请遵循[自托管中继指南](https://ferryx.dev/docs/self-hosted-relay/)，了解 TLS、邮件投递、机器注册，以及独立的桌面账户和网关设置。已保存 SSH 机器的本地端口转发说明见 [docs/SSH_TUNNELS.md](docs/SSH_TUNNELS.md)。

### 崩溃或重启之后

运行窗格的那台机器上的 Ferryx 后台服务会恢复标签页、分屏和代理对话；如果某个 shell 被中断，
会打开一个新的 shell 并给出提示。限制如下：

- 服务崩溃或系统重启后，正在运行的程序不会保留，shell 命令不会重新执行，之前的回滚内容也不会恢复。
- macOS 和 Windows 在你登录后恢复。Linux 要在开机时启动，需要启用用户服务并开启 lingering；
  `ferryx-cli service status` 会报告这两项。
- 服务无法续接的代理（例如 antigravity、opencode 和 pi）要等应用打开后才会恢复。
- 仅当各机器登录同一账户时，项目列表及顺序才会同步。
- 旧版应用可能丢弃它无法显示的文件或浏览器标签页，关闭共享窗格时只关闭自己的那一份，
  替换被中断的 shell 时还可能多留下一个空闲 shell。仍显示被它关闭的会话的其他窗格，
  会在后台服务下次启动时消失。
- 回退到旧版本后如果该版本崩溃，你在其中关闭的窗格可能会重新出现。

## Ferryx 适合你吗？

如果你符合以下情况，Ferryx 会很合适：

- 在同一个仓库上运行多个 CLI 编码智能体（例如 Claude Code 和 Codex），并希望它们共用一套 worktree 约定；
- 希望关闭窗口后智能体会话继续运行，回来时重放错过的输出；
- 想在手机上查看或操控长时间运行的智能体任务；
- 是个人，或规模足够小、可以免费使用的公司（参见[许可证 FAQ](https://ferryx.dev/docs/license/)）。

如果你符合以下情况，Ferryx 可能暂时不适合你：

- 只使用单一厂商的智能体。`claude --worktree` 或 Codex 内置的 worktree 已经能隔离该厂商的会话，需要安装的东西更少；
- 需要 SSO、集中管理的账户或云托管服务。Ferryx 目前不提供这些；
- 需要预构建的 Linux 或 Windows ARM64 桌面二进制文件。目前尚不支持（无头 `ferryx-cli` 已提供 Linux arm64 预构建包）。没有 GPU 适配器的主机会回退到较慢的 DOM 终端渲染器。

## 性能

下面的数据是一次离屏测量，并非与其他终端的对比。

- 离屏 WGPU 渲染基准，50 帧，800x480 px：p50 3.10 ms，p95 4.34 ms。
- 硬件：Apple M4 Max（Metal，集成 GPU），macOS。
- 来源：[`bench/terminal/evidence/native-wgpu-phase2-summary.md`](bench/terminal/evidence/native-wgpu-phase2-summary.md)。

复现渲染数据：

```bash
cargo run --manifest-path src-tauri/Cargo.toml \
  --example native_terminal_renderer_poc -- \
  --headless --output bench/terminal/evidence/native-wgpu-phase2-latest.png
```

运行终端解析器和吞吐量基线套件（写入 `bench/terminal/evidence/baseline-*`）：

```bash
bun run bench/terminal/runner.ts
```

数据取决于硬件；在依赖这些数据之前，请先在自己的机器上运行这两项测试。

## 架构概览

Ferryx 原生 Ghostty 和 Rust 组件的实现清单。这不是与基于 Electron 的 AI IDE 或终端模拟器之间的性能基准比较。

| 架构组件 | Ferryx 实现 |
| :--- | :--- |
| 终端解析器 | libghostty-vt |
| 桌面渲染 | WGPU 原生子表面 |
| PTY 生命周期 | 带环形缓冲区输出重放的无头 Rust 守护进程 |
| 嵌入式浏览器 | 原生 WebView 分屏标签 |
| 移动端伴侣 | Tauri v2 原生伴侣应用（`com.ferryx.mobile`），通过账户登录网关提供结构化聊天与审批工作区（`MobileChatWorkspace`）、DOM 终端回退视图，以及 iOS/Android 原生桥接（加密推送、Live Activities、CarPlay、FCM、实时更新、触觉反馈与生物识别） |
| 智能体监控 | 基于清单的状态检测、通知及 Slack/Discord 监督者 |

## 指南与比较

实用操作指南：

- [并行运行编码智能体](https://ferryx.dev/use-cases/parallel-ai-agents/)：说明智能体为何会在共享工作目录中相互冲突，以及如何通过每个智能体独立使用一个 worktree 来解决
- [Git worktree 实践](https://ferryx.dev/use-cases/git-worktree-workflow/)：手动命令，以及手动流程何时会变得繁琐
- [远程终端访问](https://ferryx.dev/use-cases/remote-terminal-access/)：如何通过手机查看长时间运行的任务

基于架构和许可条款对比其他方案，不作未经测量的性能声明：

- [Ferryx 与 Warp 对比](https://ferryx.dev/compare/warp/)
- [Ferryx 与 Wave Terminal 对比](https://ferryx.dev/compare/wave-terminal/)
- [Ferryx 与 Conductor 对比](https://ferryx.dev/compare/conductor/)
- [Ferryx 与 Crystal / Nimbalyst 对比](https://ferryx.dev/compare/crystal/)
- [Ferryx 与 tmux + git worktree 对比](https://ferryx.dev/compare/tmux-git-worktree/)
- [Ferryx 与 Ghostty](https://ferryx.dev/compare/ghostty/)：Ferryx 嵌入 libghostty-vt，并非 Ghostty 的竞争产品

## 文档与支持

- [用户指南](https://ferryx.dev/docs/guide/)：首次运行、工作区与 worktree、窗格、远程访问和智能体
- [故障排查](https://ferryx.dev/docs/troubleshooting/)：按症状索引的指南
- [隐私声明](https://ferryx.dev/privacy/)
- [安全策略](SECURITY.md)：如何私下报告漏洞、受支持的版本、威胁模型
- [贡献指南](CONTRIBUTING.md)：构建前置条件、测试命令和贡献许可
- [更新日志](CHANGELOG.md)：每个发布标签的变更
- [路线图](ROADMAP.md)：当前、下一步和以后的工作
- 问题交流：[Discord](https://discord.gg/Z2hBkQEHUG)

## 从源码构建

### 前置条件

- [Bun](https://bun.sh/) 1.4+
- [Rust](https://www.rust-lang.org/) stable（至少 1.89）
- [Zig](https://ziglang.org/download/) 0.17.0（构建固定版本的 Ghostty 时需要）
- [Tauri CLI v2](https://v2.tauri.app/start/prerequisites/)
- Windows 上需要 LLVM（`libclang`，用于 FFmpeg 绑定；若未自动找到请设置 `LIBCLANG_PATH`）

无头 CLI 和中继无需任何桌面系统库即可构建：
`cargo build --manifest-path src-tauri/Cargo.toml --release --no-default-features --bin ferryx-cli`。

<details>
<summary>Linux 桌面系统库（Debian/Ubuntu）</summary>

在 Linux 上编译桌面应用之前，请安装 [Tauri](https://v2.tauri.app/start/prerequisites/) 所需的 GTK 3、WebKitGTK 4.1 和其他系统库，以及内置远程桌面需要链接的头文件：

```bash
sudo apt-get install clang libclang-dev libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev \
  libva-dev libdrm-dev libgbm-dev libegl-dev libgl-dev libxcb1-dev libxcb-shm0-dev \
  libxcb-randr0-dev libxcb-xfixes0-dev libx11-dev libxext-dev libxrandr-dev libxfixes-dev \
  libxtst-dev libxi-dev libevdev-dev libudev-dev
```

</details>

### 克隆、获取 FFmpeg 并运行

```bash
git clone https://github.com/Indosaram/ferryx.git
cd ferryx
git submodule update --init --recursive
bun install
bun install --cwd ui
bun install --cwd site
bun scripts/fetch-ffmpeg.mjs   # 在全新克隆中直接运行 cargo 命令前需要先执行
cd src-tauri && cargo tauri dev
```

<details>
<summary>FFmpeg SDK 详情与自定义构建</summary>

远程桌面是每个桌面构建的一部分，并链接 FFmpeg 9。无需自行安装 FFmpeg：`bun scripts/fetch-ffmpeg.mjs` 会从本仓库的预发行版下载适合本机的固定版本 LGPL FFmpeg 9 SDK（头文件与共享库，不含 GPL、nonfree 或 OpenH264 代码），校验其 sha256 与构建回执，然后放入已被 gitignore 的 `src-tauri/resources/ffmpeg/sdk/`。

`.cargo/config.toml` 会将 `FFMPEG_DIR` 指向该目录，因此 `cargo build`、`cargo test` 和 `cargo tauri dev` 会直接链接它，开发二进制文件也会在运行时从此处加载。`cargo tauri dev` 和 `cargo tauri build` 会自动执行获取；在全新克隆中运行普通 `cargo` 命令前请先手动执行。目前提供 Linux x86_64、macOS（arm64 与 x86_64）和 Windows x64 的预构建 SDK。在其他目标上，或如需使用自定义的 FFmpeg 9 构建，请将 `FFMPEG_DIR` 指向其前缀目录（包含 `include/` 和 `lib/`）；`scripts/build-ffmpeg-lgpl.sh` 可从固定源码构建。

</details>

<details>
<summary>智能体运行时（mhc + bun）与离线/Windows 打包</summary>

hub 通过 [mhc](https://github.com/Indosaram/mhc) 运行 Slack、定时任务和判定轮次，而 mhc 的 eval 和 bash 工具需要 [bun](https://github.com/oven-sh/bun)。它们的版本和 sha256 固定在 `src-tauri/resources/mhc/pin.json` 中。macOS 和 Linux 安装包不内置这两者：`ferryx hub setup` 会下载并校验固定版本，安装到 `~/.ferryx/hub/runtime/mhc/`。Windows 安装包则内置两者，因为 Microsoft Store 禁止应用自行下载可执行文件。

如需内置打包（Windows 发行版、离线包），一条命令即可从公开的 GitHub 发行版下载两者，校验 mhc 的 minisign 签名和两个文件的 sha256，然后放入已被 gitignore 的 `src-tauri/resources/mhc/payload/<target triple>/`：

```bash
bun scripts/fetch-mhc.mjs
```

该命令是幂等的：已存在且校验通过的下载会被跳过。`--target <triple>` 可为其他平台获取。Windows 发行构建会运行它；离线包可通过 `cargo tauri build --config src-tauri/tauri.offline-mhc.conf.json` 运行。开发构建不需要它。hub 依次使用设置了的 `FERRYX_HUB_MHC_BIN`、运行中可执行文件旁内置的 mhc、已安装的运行时，最后是 PATH 中的 `mhc`。

`bun scripts/bump-mhc.mjs` 会在用固定的 minisign 公钥校验后将 pin 更新到最新 mhc 发行版（`--check` 可报告是否落后）。发行版的 `prepare` 步骤会拒绝 pin 落后于最新 mhc 发行版的提交；详见[本地发行运行手册](docs/releases/LOCAL_RELEASE_RUNBOOK.md)。

</details>

### 运行网站和文档

Astro + Starlight，端口为 14173（`http://localhost:14173/`、`/docs/introduction/`、`/docs/shortcuts/`）：

```bash
bun run --cwd site dev
```

### 验证更改

```bash
bun run --cwd ui build
bun run --cwd ui test
BASE_URL=/ bun run --cwd site build
cargo check --manifest-path src-tauri/Cargo.toml
```

## 仓库结构

```text
ferryx/
├── src-tauri/   # Rust Tauri v2 核心：PTY 守护进程、worktree 租约、IPC、通知、Axum 中继网关
├── ui/          # WebKit/WebView2 中的 React 前端：窗格平铺、智能体检测、快捷键、搜索
├── site/        # Astro + Starlight 首页、文档与嵌入式产品演示（部署到 Cloudflare Workers）
└── docs/        # 规格说明、审计日志和参考资料
```

## 参与贡献

欢迎贡献代码。请从 `main` 创建分支，运行上述验证命令，签署 [CLA](CLA.md)，并在拉取请求中说明用户可见的结果。

欢迎通过 [Discord](https://discord.gg/Z2hBkQEHUG) 提出问题和想法。

## 许可证

本项目以 [Ferryx License](LICENSE) 提供源代码。常见的允许和不允许情形及对应条款请见[许可证 FAQ](https://ferryx.dev/docs/license/)。

- **免费适用：** 个人使用、在经认证的学校或大学中的教育用途、不由大型公司付费的开源工作、非营利组织，以及连同其关联组织计算员工和承包商少于 50 人且年收入低于 500 万美元的公司。
- **需要 Team 方案：** 更大的公司在工作中使用时需按席位订阅 Team（或更高）方案（过渡期在 Team 方案开放后 90 天结束）。
- **自托管中继、早期版本与 CLA：** 任何人都可以免费运行 `ferryx-relay`（桌面应用、CLI 以及移动客户端仍遵循公司规模规则）。改用 Ferryx License 之前的版本仍适用 SUL-1.0。贡献代码需签署 [CLA](CLA.md)；参见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 代码签名政策

- **维护者**：[@Indosaram](https://github.com/Indosaram)
- **签名**：macOS DMG 已签名并经过公证。在 Windows 上，Microsoft Store 会对其发布的安装包签名；GitHub 上的 `.exe` 安装程序以及 Linux AppImage 和 `.deb` 未进行代码签名，请根据发行版的 `SHA256SUMS.txt` 校验。
- **隐私**：Ferryx 会在本地存储工作区数据。远程访问、嵌入式网站、外部编码智能体和更新服务可能通过网络交换数据。有关数据处理和删除选项，请参阅 [Ferryx 隐私政策](https://ferryx.dev/privacy/)。
