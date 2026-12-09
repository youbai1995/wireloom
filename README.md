# WireLoom

WireLoom 是一个面向本地 AI 编码工具的一站式桌面管理与协议路由工作台，使用 **Rust、Tauri 2 和原生静态 HTML** 构建（无需 Node.js 构建链），界面以中文为主。项目尚处于发布前阶段；当前公开源码不代表已提供正式签名发行版。

> 本项目为独立社区项目，与 Anthropic、OpenAI、DeepSeek、Google 或其他工具及模型服务的提供方没有隶属、赞助或官方合作关系。相关名称仅用于说明兼容对象。

## 界面预览

<p align="center">
  <img src="docs/screenshots/overview-routing.svg" alt="WireLoom 工具管理与本地协议路由" width="100%" />
</p>

<p align="center">
  <img src="docs/screenshots/mcp-skills-sync.svg" alt="MCP 服务与 Skill 跨工具同步矩阵" width="49%" />
  <img src="docs/screenshots/sessions-analytics.svg" alt="跨工具会话历史与可观测看板" width="49%" />
</p>

## 核心亮点与定位

WireLoom 将**「跨客户端配置/资产同步」**与**「本机回环协议转换网关」**融合在同一个轻量桌面应用中，覆盖从 CLI / 桌面端安装、第三方模型接入、MCP / Skill 跨工具分发，到会话历史恢复与 Token 统计的全生命周期：

1. **深度跨协议双向转换 + 原生直通自适应**
   - 本地网关仅监听 `127.0.0.1`，支持保存任意 OpenAI Chat Completions、原生 Anthropic Messages 或原生 OpenAI Responses 协议的供应商。
   - **Anthropic Messages (`/v1/messages`) ↔ Chat Completions**：支持 `thinking` / `output_config.effort` 思考强度映射。
   - **OpenAI Responses API (`/v1/responses`) ↔ Chat Completions**：让仅提供传统 Chat Completions 接口的第三方供应商也能驱动要求 `wire_api = "responses"` 的新版 Codex CLI / 桌面版，完整桥接 `function_call`、`custom_tool_call`、`tool_search` 与推理流事件。
   - **Gemini `thought_signature` 跨轮次持久化**：自动缓存并回填 Gemini 思考模型在多轮工具调用中的 `thought_signature`，避免跨协议转发时因签名丢失导致多轮工具调用报错。
   - **原生协议零损直通（Verbatim Pass-through）**：当客户端与上游供应商协议一致（如 Claude Code 搭配原生 Anthropic 上游、Codex 搭配原生 Responses 上游）时自动切换为原生字节流直通。
2. **CLI 与官方桌面端双栖模型注入**
   - **Claude Code CLI（`~/.claude/settings.json`）**：写入 `model`、`modelPicker`（使 CLI 内 `/model` 菜单直接列出全部勾选模型）、`ANTHROPIC_BASE_URL`、三档模型变量、`CLAUDE_CODE_MODEL_CAPABILITIES`（解锁 `/effort` 思考强度档位与 `[1m]` 百万上下文标记）。
   - **Codex CLI 与 Codex 桌面版（`~/.codex/config.toml` + `~/.codex/agent-hub-models.json`）**：配置 `wire_api = "responses"` 与自定义 `model_catalog_json` 模型目录，关闭代理时保留 `[model_providers.agent-hub]` 段以确保历史会话可正常打开。
   - **Claude Desktop（本地 3P profile）**：按位置将勾选模型映射为合法家族路由名（`claude-sonnet-5`、`claude-opus-5`、`claude-haiku-4-5`、`claude-sonnet-5-r2`…）并通过 `labelOverride` 显示真实模型名，经由带独立令牌认证的 `/claude-desktop/v1/messages` 与 `/claude-desktop/v1/models` 转发；支持一键关闭并无损恢复原有配置。
   - **DeepSeek Harness 桌面版（`~/.dsh/profiles/desktop/cordis.patch.yml`、`~/.dsh/.env`、`~/.dsh/.credentials.yaml`）**：向 `@deepseek-ai/dsh-llm-pi-ai` 注入供应商路由与全部勾选模型，自动按上下文窗口计算安全 `maxTokens` 预留压缩空间，并同步桌面端 `.credentials.yaml` 密钥库与默认模型，经由 `/dsh/v1/chat/completions` 转发。
   - **Google Antigravity CLI 与桌面版（`~/.gemini/config/config.json`）**：写入顶层 `gateway` 与 `models` 列表（自动配置 `maxTokens` / `maxOutputTokens` 与思考支持），同时作用于 `agy` CLI 与 Antigravity 桌面版，经由 `/agy/v1/chat/completions` 转发；切换回官方模式时清除网关字段以回归原生 Google 账号登录。
3. **跨工具 CLI 与桌面应用管理**
   - **CLI 管理**：检测、安装、卸载与终端启动 **Claude Code、Codex、Google Antigravity (`agy`)、Gemini CLI、OpenCode、OpenClaw**。其中 Claude Code、Codex 与 Antigravity 直接拉取平台原生二进制包（含 SHA-512 完整性校验）解包到私有目录，无需本机预装 Node.js，且绝不覆盖或删除用户的外部安装。
   - **桌面应用管理**：提供 **Claude Desktop、Codex 桌面版、Google Antigravity 桌面版、DeepSeek Harness** 的下载/导入（含安装包发布者签名校验）与网关配置，以及 **Cursor、Windsurf、Trae、OpenCode 桌面版** 的本地检测与快捷启动。
4. **MCP 与 Skill 统一注册表（SSOT）同步**
   - **MCP 同步**：支持 `stdio` / `http` / `sse` 传输协议，一键同步至 **Claude Code、Codex、Claude Desktop、Google Antigravity (`~/.gemini/config/mcp_config.json`)、Cursor、Trae、CodeBuddy**，保留用户手写的原有非托管配置。
   - **Skill 同步**：支持从本地文件夹或 GitHub 仓库安装 Skill 至 `~/.agent-hub/skills/` 单一事实源，并按勾选分发至 **Claude Code、Codex、Google Antigravity (`~/.gemini/config/skills/`)、DeepSeek Harness、`.agents`、Cursor、Windsurf、Trae、CodeBuddy、WorkBuddy、OpenClaw、Gemini CLI**（采用目录复制而非符号链接，Windows 下无需管理员权限或开发者模式）。
5. **跨工具本地会话历史（Session Hub）与可观测看板**
   - 解析本机 **Claude Code、Codex、Google Antigravity (CLI / 桌面版)、DeepSeek Harness、Gemini CLI、OpenClaw** 的本地会话记录，支持按项目检索、查看完整对话与 Token 消耗明细，并支持在终端一键恢复（Resume）Claude Code、Codex 与 Antigravity 会话。
   - 内置每日 Token 用量统计与本地代理请求元数据日志（状态码、耗时、输入/输出 Token、错误分类）。

**提示：**不同客户端及供应商的协议、认证方式可能变化；兼容性不能由本项目保证。下载的第三方程序和用户选装的 Skill 受各自条款约束，不因本仓库采用 GPL 而改变其授权。

## 平台与状态

- **Windows x64：**主要开发与测试环境，支持通过 [GitHub Releases](https://github.com/youbai1995/wireloom/releases) 获取 NSIS 安装包（`WireLoom_<version>_x64-setup.exe`）与免安装便携版（`WireLoom-<version>-windows-x64-portable.exe`）。
- **macOS：**包含 macOS 构建配置与平台实现，发版流水线同步构建 Universal（Apple Silicon + Intel）`.dmg` 安装包。
- **Linux：**部分代码包含平台分支，目前暂不提供经过验证的 Linux 桌面分发包。

发版通过 `.github/workflows/release.yml` 自动完成（推送 `v*.*.*` tag 或在 Actions 中手动触发）：当仓库配置了 `TAURI_SIGNING_PRIVATE_KEY` Secret 时，会自动生成更新签名文件与 `latest.json` 以支持应用内“检查更新”；未配置商业代码签名证书时，Windows SmartScreen / macOS Gatekeeper 首次启动可能弹出安全提示。

## 本地构建

准备 Rust stable 工具链及 [Tauri 2 平台依赖](https://v2.tauri.app/start/prerequisites/)（Windows 需要 WebView2；macOS 需要 Xcode Command Line Tools）。前端为原生静态 HTML，**构建 WireLoom 本身不需要 Node.js 或 npm**。

在项目根目录运行：

```sh
cargo test --workspace
cargo run -p agent-hub-gui
```

创建 Windows 安装包时，在 `crates/agent-hub-gui` 目录运行（需先安装 `tauri-cli`）：

```sh
cargo tauri build --bundles nsis
```

项目结构：
- `crates/agent-hub-core`：代理网关、协议转换、CLI/桌面端管理、配置注入、MCP/Skill 同步与会话解析核心库。
- `crates/agent-hub-gui`：Tauri 2 桌面端命令层与 `ui/index.html` 界面。

## 本地数据与隐私

本地状态统一存放在 `~/.agent-hub/` 目录下：

- `~/.agent-hub/providers.json` 保存供应商配置（含 **明文 API Key**），`~/.agent-hub/launch_config.json` 保存用户自定义的 CLI 启动参数与环境变量（同样为**明文存储**）。目前未使用系统钥匙串加密，请妥善保护本机账户及备份文件，切勿上传至公开仓库。
- 应用在修改 Claude Code / Codex / Claude Desktop / DeepSeek Harness 配置以切换代理或同步 MCP 前，会在 `~/.agent-hub/backups/` 留存原配置备份。
- 本地代理仅监听 `127.0.0.1` 并将端口写入 `~/.agent-hub/proxy.port`，下次启动优先复用原端口。Claude Desktop 3P 网关使用独立随机令牌鉴权；已有 Windows 企业管理策略优先于本地 profile，WireLoom 不会绕过受保护注册表策略。
- 请求日志位于 `~/.agent-hub/request-log.jsonl`，仅记录时间、工具、供应商、模型、状态码、时延和 Token 数量等元数据，**不记录请求或响应正文**。
- 下载 CLI、桌面应用或从 GitHub 安装 Skill 时会直接与对应官方源 / GitHub 通信，不包含任何遥测上报。

## 参与与许可

欢迎通过 Issue 讨论问题并提交 Pull Request。向本项目提交代码前，请确认你拥有提交内容的相应授权，且同意以本项目相同的许可证提供贡献；第三方素材与依赖应保留其原有许可证和声明。

本项目自身的原创源码采用 **GNU GPL v3.0 only**（SPDX：`GPL-3.0-only`）；完整条款见 [LICENSE](LICENSE)。

Copyright (C) 2026 WireLoom contributors. 本软件不提供任何担保；详情见许可证第 15–17 节。
