# Openterface KVM Essential 截图与 MCP 服务方案计划

> 目标：为目标机画面增加完整的**截图**能力（核心 API / GUI 按钮与快捷键 / CLI / 设置与日志），并实现 **MCP 服务**，让 Claude Code、Claude Desktop、Cursor 等任意 MCP 客户端通过 **stdio 或 HTTP** 对 target 执行「截图 → 观察 → 移动/点击鼠标、输入文字/快捷键 → 再截图」的闭环操作。
> 日期：2026-12-22　状态：待评审（仅方案，尚未开始编码）
> 参考实现：`../Openterface_QT/server/mcp/`（MCP 工具与传输）、`../Openterface_QT/docs/mcp_client_configuration.md`、`../Openterface_QT/host/cameramanager.cpp`（截图保存）、`../Openterface_QT/ui/initializer/mainwindowinitializer.cpp`（`Ctrl+Shift+S`）
> 相关文档：[总体计划](./Openterface-KVM-Essential_Plan.md)、[多键盘布局计划](./Keyboard_Layout_Plan.md)（`keyboard_type_text` 的布局/粘贴引擎直接复用）、[UI 多语言计划](./UI_MultiLanguage_Plan.md)（新增工具栏文案需补齐 13 种语言）

---

## 1. 现状与参考实现

### 1.1 Rust 侧现状

| 领域 | 现状 | 位置 |
|---|---|---|
| 帧模型 | `Frame { sequence, width, height, format: Rgba8/Bgra8/Rgb24, data }`；采集线程解码后发布到单槽 `SharedFrameSlot`（覆盖旧帧） | `crates/video/src/format.rs`、`pipeline.rs`、`slot.rs` |
| 帧消费 | GUI 每帧 `slot().take()` 取走唯一一帧后槽变空；`latest()` 只克隆当前槽内容，消费后即 `None`。BGRA/RGB24→RGBA 展开逻辑 `expand_bgra/expand_rgb24` 在 app 内 | `crates/app/src/preview.rs`（`consume_latest_frame`） |
| 「截图」现状 | **没有**目标机截图功能。`crates/app/src/preview/screenshot.rs` 是无头 UI 渲染测试（软件光栅器把 egui 界面写 PNG 到 `target/ui-screenshots/`），名同实异；`--video --save-frame` 仅输出二进制 PPM 诊断帧；无 PNG/JPEG 保存、无最近截图记录 | `crates/app/src/preview/screenshot.rs`、`crates/app/src/video.rs` |
| 输入 | `InputRouter`（布局感知 `handle_layout_key`/`sync_modifiers`、绝对鼠标 `pointer_move(viewport)` 依赖 egui `Viewport`、`pointer_button`、`wheel`、`motion_relative/flush_relative`、`release_all`）；`PasteJob::with_layout` 逐字符步骤含死键/AltGr；`HostInput` 持有 router + `SerialSession`，`emit` 逐包 `send_packet` | `crates/input/src/router.rs`、`paste.rs`；`crates/app/src/preview_input.rs` |
| 会话 | `SessionOrchestrator<SessionBackend>` 状态机 + 统一热插拔；`PreviewBackend` 实现串口/控制/视频/音频打开与重连（依赖 GUI 线程 tick）；**没有** headless 会话模式与本地服务 | `crates/kvm/src/orchestrator.rs`；`crates/app/src/preview_session.rs` |
| 依赖 | `image 0.25`（features `png`，已在 macOS/Windows/Linux 目标引入）与 `png`/`zune-jpeg` 已在 `Cargo.lock`；workspace 已有 `serde`/`serde_json`；无 tokio/axum/rmcp 直接依赖 | `Cargo.toml`、`crates/app/Cargo.toml`、`Cargo.lock` |

总计划当前把「MCP/本地服务、AI 聊天、录制/截图」列为非目标（`docs/Openterface-KVM-Essential_Plan.md` §1.3），本方案立项后需把「截图 + MCP 服务」移出非目标。

### 1.2 Openterface_QT 参考模型

- **MCP 结构**（`server/mcp/`，约 5400 行 C++）：
  - `mcpServer`：JSON-RPC 2.0 分发 `initialize`、`notifications/initialized`、`tools/list`、`tools/call`、`ping`；协议版本 `2024-11-05`，server name `openterface-kvm-essential-kvm`。
  - `mcpSseTransport`：HTTP SSE `GET /sse` + `POST /messages`，默认端口 8080，15 s keepalive，会话 30 min 超时，最多 16 会话；另有 stdio（`--mcp-stdio`，stdin/stdout 逐行 JSON）与 Windows 命名管道（`openterface-kvm-essential-mcp`）。
  - `mcpToolHandler`：25 个工具——鼠标 `mouse_move_absolute/click/move_relative/scroll`；键盘 `keyboard_press_key/type_text/send_keys/function_key/ctrl_alt_del/set_layout`；截图 `capture_screen/capture_last_image`；脚本 `execute_script/validate_script`；`system_status`、`usb_switch`；OCR/CV 类 `screen_to_markdown/detect_cursor/screen_diff/navigate_to_menu_item/run_command_and_wait`；固件/KeyMod 类 `firmware_check/update/keymod_scan/flash`。
  - 鼠标工具坐标用 **0–4096 归一化**（`MCP_x = pixel_x / screen_width * 4096`）；`keyboard_press_key` 接受 Qt key code/键名 + Qt 修饰位掩码整数；`keyboard_send_keys` 走 AutoHotkey 风格脚本引擎。
- **截图**：
  - `capture_screen`：从 CameraManager 取当前帧 QImage，JPEG（quality 1–100，默认 90）→ base64 → MCP `image` content（`mimeType: "image/jpeg"`），不落盘。
  - `capture_last_image`：读取 `<Pictures>/openterface/` 下最新的 jpg/png 并以 base64 返回。
  - GUI 截图：工具栏/角标按钮与 `Ctrl+Shift+S` → `MainWindow::takeImageDefault` → `CameraManager::takeImage`：写 `<Pictures>/openterface/<yyyyMMdd_HHmmss>.jpg`（JPEG 90；部分旧路径写 `<Pictures>/openterfaceCaptureImg/`）。
- **许可证**：Openterface_QT 为 AGPL v3，本仓库为 MIT。本方案只参考其**行为与工具命名兼容性**，代码、文案与描述全部独立实现，不复制 Qt 源码。

### 1.3 技术约束与依赖结论

- **MCP 规范**：主流客户端在 `initialize` 协商 `protocolVersion`（`2024-11-05` / `2025-03-26` / `2025-06-18`），只声明 `tools` 能力即可；`tools/call` 结果的 `content` 支持 `text` 与 `image`（`{type:"image", data:<base64>, mimeType}`）。HTTP 传输现行标准是 Streamable HTTP（`POST/GET /mcp`，可选 `Mcp-Session-Id`，`Accept` 协商 JSON 或 SSE），旧版 SSE（`/sse` + `/messages`）仍有旧配置在使用。
- **stdio 约束**：一行一个 JSON；**stdout 只能输出协议帧**，日志/进度必须走 stderr 或 `--log`；Windows 的 `hide_own_console_for_gui()`/`FreeConsole` 会破坏 stdio，`--mcp-stdio` 模式禁止隐藏控制台。
- **帧共享冲突（必须先解决）**：`LatestFrameSlot::take()` 后槽为空，GUI 消费与截图/MCP 抓图会互相抢帧（截图把帧拿走 → GUI 卡一帧；GUI 拿走 → 截图只能等下一帧或超时）。需要把槽改为「保留最新帧 + 按 `Arc` 共享 + 支持等待更新帧」。
- **编码依赖**：PNG 与 JPEG 编码都能用已锁定的 `image 0.25` 完成（`png` 已在用；`jpeg` 特性只引入锁文件已有的 `zune-jpeg`，JPEG 编码器在 `image` 内建），无需新增大 crate。BGRA/RGB24→RGBA 的逻辑下沉到 `openterface-kvm-essential-video::convert` 统一复用。
- **不引入异步运行时**：不引入 tokio/axum/rmcp/reqwest；MCP 协议核心为纯同步函数，HTTP/SSE 用 `std::net::TcpListener` + 有界线程，便于单测并减少构建/网络拉取成本。

---

## 2. 范围与决策

### 2.1 范围内

1. **截图核心**：Frame → PNG/JPEG（区域裁剪、缩放、质量参数），RGBA 归一化、错误处理；文件保存（默认目录/命名/原子写入/最近截图记录）。
2. **GUI**：工具栏截图按钮 + 快捷键 `Cmd/Ctrl+Shift+S`，保存成功 toast（显示路径）与失败错误横幅，`--log` 记录，设置持久化，13 种语言 i18n 文案。
3. **CLI**：`--screenshot [--output <path>] [--format png|jpg] [--quality] [--region x,y,w,h] [--max-width] [--device] [--timeout-ms] [--json]` 单次截图（无窗口）。
4. **MCP 服务**：协议核心（JSON-RPC 2.0 + MCP 子集）、stdio 与 Streamable HTTP（+ 旧版 SSE 兼容）传输、工具集（截图 / 鼠标 / 键盘 / 状态）、headless 宿主与 GUI 内嵌宿主、安全与审计日志。
5. **测试、文档与真机验收**：单元/集成/协议 golden 测试、`docs/mcp_client_configuration.md`、README/计划文档更新、真机矩阵。

### 2.2 非目标

- OCR/CV 类工具：`screen_to_markdown`、`screen_diff`、`detect_cursor`、`navigate_to_menu_item`、`run_command_and_wait`（需 Tesseract/OpenCV）。
- 脚本引擎：`execute_script`、`validate_script`（Rust 无 AutoHotkey 风格宏引擎）、固件检查/升级、KeyMod。
- 屏幕录制、音频相关。
- MCP `resources`/`prompts`/`sampling`/`roots`/`logging`/`elicitation`、OAuth、TLS、公网暴露；只做静态 token 认证。
- 多控制者协同/仲裁（MCP 客户端与用户同时操作时串行执行，不做自动抢占）。
- GUI 中的 MCP 设置页（先 CLI + 设置文件；可在后续扩展）。

### 2.3 关键设计决策

| 编号 | 决策 | 说明 |
|---|---|---|
| S1 | **截图编码放在 `openterface-kvm-essential-video::snapshot`** | 新增 `SnapshotRequest { region, format(png/jpeg), quality, max_width }`、`Snapshot { bytes, mime, width, height, source_width, source_height, sequence, age_ms }`、`encode_snapshot(&Frame, &SnapshotRequest)`。RGBA 归一化/裁剪/缩放/编码均在此；app 只负责保存目录、UI、CLI。`frame_to_rgba` 从 `preview.rs` 的 `expand_bgra/expand_rgb24` 下沉合并。 |
| S2 | **`SharedFrameSlot` 改为 `Arc<Frame>` 保留最新帧** | 内部 `Option<Arc<Frame>>`：`publish` 每帧只做一次 `Arc::new`（零像素拷贝）；新增 `latest_arc()` 与 `wait_newer(after_seq, timeout)`（`Condvar` 通知，返回 `Arc<Frame>`）。保留 `take()/latest()/take_timeout()` 兼容签名（返回 owned clone，旧测试不变）。GUI `consume_latest_frame` 改为 `wait_newer(last_sequence, …)` / `latest_arc()`，**不再消费槽** → GUI、截图、MCP 可同时读同一帧。掉帧统计按 sequence 观察，更新 slot 单测断言。 |
| S3 | **截图输出与保存策略** | GUI/CLI 文件默认 PNG（文本/BIOS 无损）保存到 `<Pictures>/Openterface/openterface_<YYYYMMDD-HHMMSS-mmm>.png`；MCP `capture_screen` 默认返回 JPEG（q=85，体积/视觉 token 友好），`format:"png"` 可选；`max_width` 只缩小返回图，不改变坐标空间（metadata 带 `scale` 与原始 `video_width/video_height`）。目录优先级：CLI `--output` > 设置 `screenshot_dir` > 系统 Pictures 目录（macOS `$HOME/Pictures`；Windows `%USERPROFILE%\Pictures`；Linux `XDG_PICTURES_DIR`，否则 `$HOME/Pictures`，再回退当前目录）。写同目录临时文件后 `rename` 原子落盘；文件名冲突追加 `-1`、`-2`。记录「最近截图路径」供 `capture_last_image` 与 MCP `system_status` 使用（写 `last_screenshot.json` 或内存 + 扫描目录）。 |
| S4 | **截图触发入口** | GUI 工具栏新增快照图标按钮 + `Ctrl+Shift+S`（macOS 展示 `⌘⇧S`，与 Qt 一致；不与现有 `F9/F10/F11/Esc` 冲突），保存成功显示 toast 并在全屏模式下也生效；失败走错误横幅。CLI 新增 `--screenshot` 诊断模式（退出码沿用 `--video` 约定：0 成功 / 2 用法 / 3 权限 / 4 无设备 / 5 超时）。MCP `capture_screen` 默认只返回图像（不落盘），`save:true` 时额外写入截图目录并在 metadata 返回路径。 |
| S5 | **MCP 协议子集** | JSON-RPC 2.0：`initialize`（协议版本协商：客户端请求版本在白名单内则回显，否则返回最新支持 `2025-03-26`；`capabilities:{tools:{}}`、`serverInfo:{name:"openterface-kvm-essential-kvm", version}`）、`notifications/initialized`（无响应）、`ping`、`tools/list`（`{tools:[{name, description, inputSchema}]}`，静态 schema）、`tools/call`（`{content:[...], isError}`）。错误码：`-32700` 解析错误、`-32600` 非法请求、`-32601` 未知方法、`-32602` 参数错误、`-32603` 内部/后端错误；未知 notification 静默忽略；不支持 batch（按规范 2025-06-18 移除）→ 返回 `-32600`。参数手工校验 `serde_json::Value`，错误信息指明字段名。 |
| S6 | **传输与部署模式** | ① **headless stdio**：`openterface --mcp-stdio`（客户端拉起子进程，占设备，适合本机单客户端）；② **headless HTTP**：`openterface --mcp-http [--mcp-bind 127.0.0.1:8080] [--mcp-token <t>]`（常驻、多客户端共享，工具调用全局串行）；③ **GUI 内嵌 HTTP**：`openterface --preview --mcp-http …`（复用窗口的活动会话，MCP 操作在界面上实时可见；这是 GUI 与 MCP 同时使用的推荐方式）。HTTP 实现 Streamable HTTP：`POST /mcp`（JSON 响应；`Accept: text/event-stream` 时 SSE 单事件响应）、`GET /mcp`（SSE 流 + 15 s keepalive）、`DELETE /mcp`（结束会话），可选 `Mcp-Session-Id`；Phase 5 增加旧版 SSE 兼容路由 `GET /sse` + `POST /messages?sessionId=`。限制：≤16 会话、请求体 ≤4 MiB、请求头 ≤16 KiB、单请求读写超时 30 s、固定路径。**默认只绑定 `127.0.0.1`；绑定非回环地址必须同时提供 `--mcp-token`**（校验 `Authorization: Bearer <t>` 或 `X-Openterface-Token`，常量时间比较），否则启动失败。 |
| S7 | **会话宿主抽离与单线程所有权** | 把 `PreviewBackend` + 发现轮询 + orchestrator tick + `HostInput` 驱动从 `preview.rs` 抽成与 egui 无关的 `KvmHost`（app 内模块），GUI 与 headless 共用。`openterface-kvm-essential-mcp` 定义 `KvmController` trait（`status`、`screenshot`、`mouse_*`、`keyboard_*` 等），由 app 实现。**GUI 宿主**：MCP 线程把 `HostCommand` 经 mpsc 投递到 GUI，`update()` 开头集中 drain 执行并用 oneshot 回执（串口/输入只由 owner 线程接触）；**headless 宿主**：专用会话线程 60 Hz tick + drain 命令队列。会话未 Ready 时工具调用可等 `wait_ready_ms`（默认 5000，0=立即返回错误），超时返回结构化错误 `{code:"not_ready", state, error}`。 |
| S8 | **输入命令层（`openterface-kvm-essential-input::command`）** | 新增与 egui 无关的直控 API：键名/组合键解析（`KeyChord`，如 `"ctrl+shift+s"`、`"alt+F4"`、`"Enter"`、`"F5"`）、鼠标绝对坐标直接 0..4096（不经过 `Viewport`）、按钮、滚轮、相对位移、`release_all`；文本输入 `type_text` 复用 `PasteJob::with_layout`（布局 Shift/AltGr/死键步骤）。`HostInput` 暴露 `inject_*` 方法，复用同一 `InputRouter` 与 `emit` 写串口路径，保持 6 键上限、自动修饰追踪、失焦/断开全释放语义。 |
| S9 | **坐标与返回格式** | 鼠标工具默认 `space:"pixels"`：`x/y` 为当前视频**原始像素**（与 `capture_screen` metadata 的 `video_width/video_height` 一致），越界钳制并在结果回显实际落点；`space:"normalized"` 时用 0–4096（兼容 Qt 工具与旧提示词）。每个工具固定返回一个 `text` content（JSON 字符串：`ok`、实际动作、耗时、必要元数据）；`capture_screen` 额外带一个 `image` content；工具级失败返回 `isError:true` + 文本错误（参数错误走 JSON-RPC `-32602`）。 |
| S10 | **安全、并发与审计** | 工具调用全局互斥串行；单调用超时默认 10 s，`keyboard_type_text` 为 `max(10s, len × 30 ms + 5 s)`；`keyboard_key_down` 悬空的按键 5 s 无后续调用/连接关闭/会话退出时自动 `release_all`；`--mcp-tools <a,b>` 白名单裁剪暴露工具；`usb_switch` 等危险工具默认不暴露（`--mcp-enable-usb-tools` 才注册）；`--log` 写审计行 `mcp tool=<name> ok=<bool> ms=<n>`（不写图像/文本内容）。 |
| S11 | **依赖策略** | 新 crate `openterface-kvm-essential-mcp` 仅依赖 `serde`/`serde_json`（base64 编解码 ~30 行自实现，避免新增 crate）；HTTP/SSE 纯 std；`openterface-kvm-essential-video` 增 `image = { version = "0.25", default-features = false, features = ["png", "jpeg"] }`（锁文件已有 `png` 与 `zune-jpeg`，无需新拉包）；不引入 tokio/rmcp。 |

---

## 3. MCP 工具清单

工具名尽量与 Qt 对齐以便迁移现有提示词；参数改成 AI 更易用的现代 schema（组合键用 `"ctrl+shift+s"` 字符串，不再用 Qt 修饰位掩码整数与 AutoHotkey 语法）。

| # | 工具 | 参数（≥ 必需） | 行为 / 返回 | 阶段 |
|---|---|---|---|---|
| 1 | `system_status` | — | JSON：会话状态/错误、设备名与 profile、视频格式与分辨率、HDMI 状态、芯片/固件、串口/波特率、键盘布局、输入统计、最近截图路径、MCP 客户端数 | P4 |
| 2 | `capture_screen` | `format`="jpeg"\|"png"（默认 jpeg）、`quality` 1–100（默认 85）、`region` `{x,y,width,height}`（视频像素）、`max_width`（320–4096，可选）、`fresh`（默认 true：等待请求之后发布的新帧）、`timeout_ms`（默认 1500）、`save`（默认 false） | `image` content（base64）+ `text` metadata：`{ok, video_width, video_height, image_width, image_height, scale, sequence, age_ms, format, saved_path?}`；无帧/超时返回 `isError` | P4 |
| 3 | `capture_last_image` | `format` 可选（默认按文件原格式） | 返回最近一次保存的截图文件（base64 image + 路径）；无则 `isError` | P4 |
| 4 | `mouse_move_absolute` | `x`,`y`；`space`="pixels"\|"normalized"（默认 pixels） | 移动到目标绝对坐标（CH9329 绝对鼠标包）；返回实际像素/归一化坐标 | P4 |
| 5 | `mouse_click` | `x`,`y`（可省略=当前位置）、`button` left\|right\|middle（默认 left）、`count` 1–3、`interval_ms`（默认 80）、`hold_ms`（默认 30）、`space` | 先移动到 `(x,y)` 再点击 `count` 次（每次 down→hold→up）；拖动用 `mouse_drag` | P4 |
| 6 | `mouse_drag` | `from_x`,`from_y`,`to_x`,`to_y`、`button`、`steps`（默认 12）、`duration_ms`（默认 300）、`space` | 起点按下 → 线性插值移动 → 终点抬起（文本选择/拖拽窗口） | P4 |
| 7 | `mouse_scroll` | `direction` up\|down、`lines` 1–50（默认 3）、`x`,`y` 可选（先移动） | 滚轮分片发送（`InputRouter::wheel`） | P4 |
| 8 | `mouse_move_relative` | `dx`,`dy`（像素） | 相对移动（经相对鼠标报告；目标为绝对鼠标模式时可能无效，文档说明） | P4 |
| 9 | `keyboard_type_text` | `text`（≤4000 字符；`\n`→Enter、`\t`→Tab）、`interval_ms` 可选（默认 8） | 按当前目标布局逐字符输入（Shift/AltGr/死键），返回 `{ok, typed_chars, skipped_chars, unsupported:[chars], duration_ms}`；无法映射字符（如 CJK）跳过并报告 | P4 |
| 10 | `keyboard_press_key` | `key` 组合键字符串（`"Enter"`、`"ctrl+c"`、`"alt+F4"`、`"cmd+space"`；修饰：`ctrl/control/shift/alt/altgr/meta/win/cmd`）、`hold_ms`（默认 0，自动抬起）、`repeat`（1–20） | 按下→释放一个键或组合键；返回解析出的 HID usage 与实际发送包数 | P4 |
| 11 | `keyboard_send_keys` | `keys`: 组合键字符串或字符串数组（顺序发送，如 `["ctrl+a","ctrl+c"]`） | 顺序发送多个组合键（等价多次 `keyboard_press_key`，无需 AutoHotkey 语法） | P4 |
| 12 | `keyboard_function_key` | `key`: F1–F12 | 发送功能键（等同 `keyboard_press_key`） | P4 |
| 13 | `keyboard_ctrl_alt_del` | — | 发送 Ctrl+Alt+Delete 组合（安全注意屏幕） | P4 |
| 14 | `keyboard_key_down` / `keyboard_key_up` | `key`（单个键或单个修饰键） | 跨调用保持按住（如 Shift+点击选多行）；5 s 自动释放，或 `keyboard_release_all` 立即释放 | P4 |
| 15 | `keyboard_release_all` | — | 释放所有按键/鼠标按钮、取消进行中的文本输入 | P4 |
| 16 | `keyboard_set_layout` | `layout`（如 `qwerty_us`、`qwertz_de`、`japanese`） | 切换目标键盘布局（同步更新 GUI 状态与设置文件）；返回当前布局 | P4 |
| 17 | `usb_switch`（可选，默认不暴露） | `target`: host\|target | 切换 USB 角色（`--mcp-enable-usb-tools` 时注册） | P6 |

**`capture_screen` 响应示例**

```json
{
  "content": [
    { "type": "image", "data": "<base64 jpeg>", "mimeType": "image/jpeg" },
    { "type": "text", "text": "{\"ok\":true,\"video_width\":1920,\"video_height\":1080,\"image_width\":1280,\"image_height\":720,\"scale\":0.6667,\"sequence\":1234,\"age_ms\":12,\"format\":\"jpeg\",\"saved_path\":null}" }
  ],
  "isError": false
}
```

---

## 4. 文件改动清单

### 4.1 新增

- `crates/video/src/snapshot.rs`：`SnapshotRequest`/`Snapshot`/`SnapshotError`/`encode_snapshot`、区域裁剪、缩放、PNG/JPEG 编码。
- `crates/mcp/`（新 crate `openterface-kvm-essential-mcp`）：`Cargo.toml`；`src/lib.rs`；`src/jsonrpc.rs`（请求/响应/错误/单行 framing、base64）；`src/protocol.rs`（initialize/ping/tools 分发与版本协商）；`src/tools.rs`（工具 schema 表 + 参数解析/校验）；`src/controller.rs`（`KvmController` trait、`ToolError`、结果辅助）；`src/transport.rs`（`Transport` trait + 有界通道）；`src/transport/stdio.rs`；`src/transport/http.rs`（Streamable HTTP/SSE + token 鉴权）。
- `crates/input/src/command.rs`：`KeyChord`/键名解析、`NamedKey` 表、`InputCommand`、布局感知的组合键/文本计划（或扩展 `router.rs` + `paste.rs`）。
- `crates/app/src/snapshots.rs`：截图目录解析（3 平台）、文件名生成、原子写入、最近截图记录、JPEG/PNG 选择（避免与测试模块 `preview::screenshot` 混淆）。
- `crates/app/src/screenshot_mode.rs`：`--screenshot` 一次性诊断模式（复用 `video::prepare_preview` + `CapturePipeline`）。
- `crates/app/src/kvm_host.rs`：从 `preview_session.rs`/`preview.rs` 抽出的 UI 无关会话宿主（设备发现轮询、orchestrator tick、视频/音频/串口生命周期、状态快照、输入注入、截图帧获取）及 headless 60 Hz 循环。
- `crates/app/src/mcp_host.rs`：`KvmController` 的 app 实现、stdio/HTTP 宿主装配、GUI 命令桥（mpsc + oneshot）、CLI 参数校验。
- `docs/mcp_client_configuration.md`：Claude Code / Claude Desktop / Cursor / Windsurf / Cline / Continue / 通用 SDK 的 stdio 与 HTTP 配置示例、工具说明、workflow 示例（截图→点击→验证）、故障排查。
- `crates/mcp/tests/`：协议 golden、工具 schema 快照、HTTP/stdio 传输测试；`crates/app/tests/`：`--screenshot`、`--mcp-stdio` 子进程集成测试。

### 4.2 修改

- `crates/video/src/slot.rs`、`pipeline.rs`、`lib.rs`：`Arc<Frame>` 槽、`latest_arc`、`wait_newer`、`Condvar` 唤醒；兼容旧方法；单测更新。
- `crates/video/src/convert.rs`、`lib.rs`：`frame_to_rgba`（合并 app 的 `expand_bgra`/`expand_rgb24`）；`image` 依赖（png + jpeg 特性）。
- `crates/input/src/lib.rs`、`router.rs`（必要处 `mouse.rs`/`layout.rs`）：直控 API（绝对坐标直发、组合键、按住/释放、文本注入）与导出 `command` 模块。
- `crates/app/src/preview.rs`：`consume_latest_frame` 改用 `wait_newer`/`latest_arc`；工具栏截图按钮 + 快捷键；toast/错误；MCP 运行状态指示；持有 `KvmHost`。
- `crates/app/src/preview_input.rs`：`inject_*` 命令方法（鼠标绝对/按钮/滚轮/相对、组合键、down/up、文本输入、取消与全释放）、`summary()`/`log_fields()` 追加 MCP 字段。
- `crates/app/src/preview_session.rs`：适配 `KvmHost` 抽离（保持现有测试钩子与行为不变）。
- `crates/app/src/preview_settings.rs`：新增 `screenshot_dir`、`screenshot_format`、`mcp_port`/`mcp_bind`/`mcp_enabled`（旧设置文件兼容、sanitize）。
- `crates/app/src/main.rs`：`--screenshot`、`--mcp-stdio`、`--mcp-http`、`--mcp-bind`、`--mcp-token`、`--mcp-tools`、`--mcp-enable-usb-tools`、`--output`/`--format`/`--quality`/`--region`/`--max-width` 等参数解析、互斥校验、HELP；stdio 模式禁用 `hide_own_console_for_gui`。
- `crates/app/locales/*.json`（13 种）：新增截图按钮/快捷键/成功 toast/失败/目录错误/MCP 状态等 key（i18n 测试要求 13 目录完整覆盖）。
- `Cargo.toml`、`crates/app/Cargo.toml`：workspace 加入 `crates/mcp`、依赖声明。
- `docs/Openterface-KVM-Essential_Plan.md`（非目标与范围更新）、`README.md`、`docs/platform-notes.md`（实现与真机记录）。

---

## 5. 分阶段计划

> 约定：每个 Phase 完成即 `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 全绿，并补单测后 commit + push（`origin/main`）。截图/MCP 属新增能力，现有 113 张 UI 无头快照与 419+ 测试不得回归。

### Phase 0 — 规范对齐与 Spike（约 0.5 天） ✅ 已完成（2026-12-22）

- 核对 MCP 规范细节：各协议版本 `initialize` 结果字段、Streamable HTTP 的 `Accept`/`Mcp-Session-Id`/SSE 事件格式、stdio 换行 framing、`tools/call` 的 `image` content 字段；整理 Qt 工具对照表（本文件 §3 已初稿）。
- 确认 `image 0.25` `jpeg` 特性在锁文件依赖下可离线构建（`cargo metadata`/`cargo check`）。
- 确认 `SharedFrameSlot` 改造对 `preview.rs`、`preview/screenshot.rs` 113 张 UI 快照测试、`pipeline.rs`/`slot.rs` 测试的影响面。
- 产出：Spike 结论回填本文件 §7（见 §7.1）。

### Phase 1 — 截图核心与入口（`video` + `app`） ✅ 已完成（2026-12-22）

- `video::snapshot`：RGBA/BGRA/RGB24 归一、region 裁剪（越界/零尺寸报错）、等比缩小（`max_width`）、PNG（无压缩级别可调）与 JPEG（quality）编码；`Snapshot` 元数据。
- `slot.rs`：`Arc<Frame>` + `latest_arc()` + `wait_newer(after_seq, timeout)`（Condvar）；GUI `consume_latest_frame` 迁移，`expand_bgra/expand_rgb24` 移到 `video::convert::frame_to_rgba`。
- `app::snapshots`：3 平台 Pictures 目录解析、时间戳文件名（Unix `localtime_r` / Windows `GetLocalTime`，避免引入 chrono）、原子写入、最近截图记录（`last_screenshot.json`）、目录不存在自动创建。
- GUI：工具栏快照图标 + `Ctrl/Cmd+Shift+S`、toast/错误横幅、`--log` 行 `screenshot saved path=<…> bytes=<…>`、13 语言文案。
- CLI：`--screenshot`（`--output`、`--format`、`--quality`、`--region`、`--max-width`、`--device`、`--timeout-ms`、`--json`）。
- 验收：真机 `--screenshot` 输出 PNG/JPEG 与目标画面一致；GUI 按钮/快捷键保存成功且不打断视频流；`cargo test --workspace` 全绿。
- 测试：`snapshot` 各格式/裁剪/缩放/非法参数；slot 并发（1 生产者 + GUI/截图 2 消费者）与 `wait_newer` 超时；`snapshots` 命名/目录/冲突（临时目录注入）；`--screenshot` CLI 集成。
- 实现位置：`crates/video/src/snapshot.rs`、`crates/app/src/snapshots.rs`、`crates/app/src/screenshot_mode.rs`；`preview.rs` 工具栏 `IconKind::Snapshot` + `COMMAND|SHIFT+S`；`PreviewSettings.screenshot_dir`。真机验收留待 Phase 6 矩阵（当前环境无硬件，Fake 源 + 临时目录已覆盖）。

### Phase 2 — 输入命令层与 `KvmHost` 抽离（`input` + `app`） ✅ 已完成（2026-12-22）

- `input::command`：键名表（字母数字、Enter/Return、Esc、Tab、Backspace、Delete、Insert、Space、方向键、Home/End/PageUp/PageDown、F1–F12、CapsLock/NumLock/ScrollLock/PrintScreen/Pause/Menu、修饰键左右）、`KeyChord` 解析、直控绝对坐标（0..4096）、按钮/滚轮/相对、文本 `type_text`（复用 `PasteJob` 的布局步骤）、down/up 追踪与自动释放。
- `HostInput::inject_*`：不依赖 egui 事件，复用 router/emit；文本注入由 tick 驱动（hold/gap 可配），支持取消与进度。
- `KvmHost` 抽离：发现轮询、orchestrator 生命周期、视频/音频/串口、状态快照、最近帧获取、输入注入；`preview.rs` 改为使用 `KvmHost`（GUI 行为与 UI 快照保持不变）。
- 验收：mock 串口 golden 逐字节验证 `qwerty_us`/`qwertz_de`（`@`、`ä` 死键）/`azerty_fr`/`japanese`（`¥`）文本与 `ctrl+c`、`alt+F4`、鼠标点击/拖拽包；现有输入/预览测试全绿。
- 测试：chord 解析表、坐标钳制与归一化、拖拽插值、类型输入 skipped 统计、按住超时释放、`release_all`。
- 实现位置：`crates/input/src/command.rs`（chord 解析/键名/坐标/拖拽/`plan_text`）、`router.rs`（`press_chord`/`release_chord`/`pointer_absolute`/`pointer_button_injected`）、`crates/app/src/preview_input.rs`（`HostInput::inject_*`、5 s 自动释放、文本注入）、`crates/app/src/kvm_host.rs`（`KvmHost`：发现轮询/`tick`/状态轮询/视频失败重启/音频淡入/`pump_injection`/最近帧 `latest_frame`+`wait_newer_frame`/`HostStatus`/`inject_*`）、`preview.rs` 与 `preview/screenshot.rs` 迁移到 `host.session`/`host.latest_snapshot`。测试：`input` 72、`app` 114 + CLI 12；mock 串口逐字节验证 `ctrl+c`/`alt+F4`/鼠标点击拖拽，4 布局文本计划与跳过统计（DE `@ä`、FR `éàç€`、JP `¥`、US）；`fmt`/`clippy -D warnings`/`workspace test` 全绿。MCP 专用 `KvmHost::inject_*`/`status` 暂以 `allow(dead_code)` 保留供 Phase 4。

### Phase 3 — MCP 协议核心 crate（`crates/mcp`） ✅ 已完成（2026-12-22）

- JSON-RPC 2.0 编解码与错误码、单行 framing（容忍半行/多行粘包）、`initialize` 版本协商、`ping`、`notifications/initialized`、`tools/list`、`tools/call` 分发；`KvmController` trait 与内存 fake。
- 工具 schema 表（§3 的 16 个工具 + 可选 `usb_switch`），参数校验与友好错误；`capture_screen` 文本/图像 content 组装。
- stdio 传输（读线程 + 串行处理写回）。
- 验收：纯逻辑 crate 无平台依赖，Linux/Windows/macOS 都能编译测试；`tools/list` 快照稳定。
- 测试：各协议版本 `initialize` golden；`tools/list` 快照；`tools/call` 成功/未知工具/非法参数/后端错误；解析错误、未知方法、notification 不回包、batch 拒绝、超长行上限；stdio 半包/粘包/EOF。
- 实现位置：`crates/mcp`（加入 workspace members，纯协议 crate 仅依赖 `serde_json`，无平台/硬件依赖）：`src/jsonrpc.rs`（错误码、`Message`/`RpcError`、`parse_line`、`LineDecoder` 单行 framing）、`src/base64.rs`（RFC 4648 编码/严格解码，图像 content 内联）、`src/controller.rs`（`KvmController` trait、`CaptureRequest`/`ScreenCapture`/`SavedImage`/鼠标键盘请求类型、`ToolError`、`Content`/`ToolResult`、`FakeController` 调用记录）、`src/tools.rs`（17 个工具 schema 与参数校验、`ToolConfig` 白名单/`usb_switch` opt-in、`capture_screen`/`capture_last_image` 图像+元数据 content、控制器错误转 `isError:true`）、`src/protocol.rs`（`McpServer`：3 个协议版本协商与未知回退 `2025-06-18`、`ping`、`notifications/initialized`、未初始化 `-32002`、`tools/list`/`tools/call` 分发）、`src/transport.rs`（`serve`：读线程有界通道 + 调用线程串行解码/处理/写回、超长行/非法 UTF-8/解析错回 JSON-RPC 错误、EOF 刷新尾行；`write_response`）、`src/transport/stdio.rs`（`run_stdio` 绑定 stdin/stdout，stdout 仅协议帧）、`src/lib.rs`、`tests/golden.rs` + `tests/golden/*.json`（`initialize` 3 版本+未知回退、`tools/list` 默认与 `usb_switch`）、`tests/stdio_flow.rs`（11 字节分片下的完整会话流与 framing/协议错误恢复）。测试：`mcp` 37 单元 + 2 golden + 2 流程 = 41；`fmt`/`clippy -D warnings`/`cargo test --workspace` 全绿（`app` 114 + CLI 12 等既有测试无回归）。

### Phase 4 — Headless MCP 宿主与工具实现（`--mcp-stdio` / `--mcp-http`）

- `mcp_host`：headless `KvmHost` 线程（60 Hz tick + 命令队列），`KvmController` 实现全部工具；工具调用时会话未 Ready 的等待/超时策略；`--mcp-tools` 白名单。
- `capture_screen` 新帧语义：`fresh:true` 时等待 `sequence > 请求时刻已见最新 sequence` 的帧（超时返回 `frame_timeout`）；`save:true` 落盘并更新最近截图。
- CLI：`--mcp-stdio`、`--mcp-http`、`--mcp-bind`、`--mcp-token`、`--device`、`--keyboard-layout`、`--log`；stdio 模式 stdout 纯净（所有信息走 stderr/`--log`）。
- 验收：用 JSON 行通过子进程驱动 `--mcp-stdio`（fake/测试硬件或真机）完成 `initialize → tools/list → capture_screen → mouse_click → keyboard_type_text → system_status`；真机 KVM-GO 上完成截图→点击→输入。
- 测试：`mcp` 端到端（fake controller）；`app` 层用 `cfg(test)` 测试硬件 + 假视频源验证工具产生的串口字节与截图字节；CLI 子进程 `--mcp-stdio` 交互测试；断线/未 Ready/超时/释放所有键。

### Phase 5 — HTTP 传输、GUI 内嵌与安全加固

- `transport::http`：Streamable HTTP `POST/GET/DELETE /mcp`（可选 `Mcp-Session-Id`、JSON 或 SSE 响应、keepalive 15 s、会话超时 30 min、≤16 会话）、上限（4 MiB 请求体 / 16 KiB 头 / 30 s 超时）、token 鉴权（`Authorization: Bearer` / `X-Openterface-Token`）、非回环无 token 拒绝启动。
- 旧版 SSE 兼容：`GET /sse`（先发 `endpoint` 事件）+ `POST /messages?sessionId=`，供旧客户端配置使用。
- GUI 内嵌：`--preview --mcp-http` 启动 HTTP 服务，工具命令经 mpsc/oneshot 在 GUI owner 线程执行；工具栏/诊断栏显示 MCP 状态与客户端数（i18n）；`--preview` 期间的输入注入与指针捕获共存策略（文档说明 + 可选「MCP 活动时暂停本地输入」）。
- 验收：curl 与通用 SDK 客户端分别走 Streamable HTTP / 旧 SSE 完成握手与工具调用；Claude Code/Cursor 远程配置连接本机 8080；token 错误 401；GUI 内嵌模式下 MCP 操作在窗口实时可见。
- 测试：HTTP 解析（分块/Content-Length/超大头/超大 body）、并发会话与串行工具执行、SSE 事件格式、鉴权、非法绑定拒绝；GUI 桥接在无头 egui harness 中执行命令并回执。

### Phase 6 — 文档、客户端配置与真机验收（跨平台）

- `docs/mcp_client_configuration.md`（stdio / Streamable HTTP / 旧 SSE 三种配置、Claude Code `claude mcp add`、Claude Desktop/Cursor/Windsurf/Cline/Continue JSON 片段、Python/TS SDK 示例、工具表、坐标约定、workflow 示例、排障）。
- README 增加截图与 MCP 章节与 CLI 示例；`docs/Openterface-KVM-Essential_Plan.md` 更新范围与非目标；`docs/platform-notes.md` 记录真机结论。
- 真机矩阵：
  - 设备：KVM-GO（MS2130S + CH32V208，115200）、Mini-KVM（MS2109 + CH9329，9600/115200）。
  - 平台：macOS（主）、Windows、Linux。
  - 场景：GUI 按钮/快捷键截图；`--screenshot`；`--mcp-stdio` 与 `--mcp-http` 在 Claude Code / Cursor 中「截图→点击→输入→截图」；文字输入（US/DE 布局、死键、AltGr）；BIOS 菜单方向键；组合键（Ctrl+C/Alt+Tab/Ctrl+Alt+Del）；拖拽；滚动；断连重连后恢复；退出/断连自动全释放；非回环无 token 拒绝；MCP 与 GUI 内嵌同时操作。
- 可选：`usb_switch` 工具（`--mcp-enable-usb-tools`，默认关闭）。

---

## 6. 测试矩阵（累计）

| 层 | 用例 |
|---|---|
| `video::snapshot` | RGBA/BGRA/RGB24 → PNG/JPEG 魔数与可解码；region 裁剪像素值；`max_width` 等比缩放；零/越界 region、空帧、超大尺寸错误；`quality` 边界 |
| `video::slot` | 单生产者/多消费者无丢帧（`wait_newer`）；`latest_arc` 零拷贝共享；旧 `take/latest/take_timeout` 兼容；超时；统计字段 |
| `video::convert` | `frame_to_rgba` 对 BGRA/RGB24/RGBA 的像素 golden（从 app 迁移的 `expanders_convert_*` 测试保留） |
| `input::command` | 键名/组合键解析表；各布局 golden：US 大小写与符号、DE `ä`（死键）/`@`（AltGr）、FR AZERTY、JP（`¥`）；鼠标像素→0..4096 与钳制；拖拽步进；滚轮分片；相对分片；down/up 与超时释放；`release_all` |
| `mcp` 协议 | `initialize`（2024-11-05 / 2025-03-26 / 2025-06-18 / 未知版本回退）；`tools/list` 快照；`tools/call` 成功/未知工具/缺参/类型错/后端错误；-32700/-32600/-32601/-32602/-32603；notification 不回包；batch 拒绝；未 `initialize` 行为；base64 往返 |
| 传输 | stdio 半行/粘包/CRLF/EOF/超长行；HTTP `POST /mcp` JSON 与 SSE、`GET /mcp` keepalive（缩短间隔测试）、`DELETE`、会话头、401 token、413/431 上限、非回环无 token 启动失败、旧 `/sse`+`/messages` 握手 |
| app 集成 | `--screenshot`（临时目录、png/jpg、`--json`、无设备/超时退出码）；`snapshots` 目录/命名/冲突/原子写；`--mcp-stdio` 子进程完整往返；GUI 桥接（无头 harness）命令执行与回执；模拟串口验证 click/type 字节；`MCP` 未就绪等待/超时；断开自动释放 |
| 回归 | `preview/screenshot.rs` 113 张 UI 快照、`router_golden`、现有 419+ 测试全绿；13 语言 i18n 完整性与源码 key 扫描通过 |
| 真机 | §Phase 6 矩阵（见上） |

---

## 7. 风险与缓解

| 风险 | 缓解 |
|---|---|
| `SharedFrameSlot` 改 `Arc` 影响 GUI 渲染与 113 张 UI 快照测试 | 先保留 `take/latest/take_timeout` 兼容方法；GUI 仅在 `consume_latest_frame` 改用新 API；逐测试确认后再更新内部的掉帧统计断言 |
| MCP 注入与 GUI 用户输入互相干扰（同时操作同一串口） | 单 owner 线程 + 全局串行命令；GUI 捕获指针时 MCP 调用照常执行但可能混入用户输入 → 界面提示 MCP 活动状态并在文档说明；后续可加「MCP 活动时暂停本地输入」开关 |
| 设备独占：headless MCP 与 `--preview` 不能同时打开同一设备（串口/摄像头 busy） | 明确错误信息（`device_busy`）并推荐 `--preview --mcp-http`；headless 模式下由已实现的 orchestrator 负责热插拔重连 |
| stdio 协议被日志/panic 输出污染 | 协议帧只写 stdout；日志统一 stderr/`--log`；测试逐行解析 stdout 断言每行合法 JSON；`--mcp-stdio` 禁止隐藏控制台 |
| 自写 HTTP/SSE 的健壮性与安全 | 固定路由、大小上限、读写超时、线程/会话上限、默认回环绑定、非回环强制 token；只实现所需方法；文档明确「不要暴露公网」 |
| JPEG 文字清晰度 vs 图像体积/视觉 token | 默认 JPEG q85 可调至 100，`format:"png"` 无损；`max_width` 控制 token；不默认放大；文档建议先低分辨率定位再局部裁剪 |
| 长文本输入耗时长 / 超时 | 步进间隔可配、上限 4000 字符、按长度放宽工具超时、返回 `typed/skipped` 统计；新调用或 `keyboard_release_all` 可取消 |
| CJK/未映射字符无法键入 | `keyboard_type_text` 跳过并列出 `unsupported`，文档说明需目标 IME；与现有 Host Paste 行为一致 |
| Windows 控制台子系统与管道 | `--mcp-stdio` 保持 console 子系统、不 `FreeConsole`；CI 用 spawn 管道测试 |
| 新依赖拉取受网络限制 | 只用锁文件已有 crate（`image` 的 png/zune-jpeg 已缓存）；MCP crate 纯 `serde_json` + 自带 base64；不引入 tokio/rmcp |
| 许可证（Qt AGPL vs 本仓库 MIT） | 仅参考行为与命名，不复用 Qt 代码/文案；工具描述与配置文档自行撰写 |

### 7.1 Phase 0 Spike 结论（2026-12-22）

1. **依赖离线可构建**：`image 0.25.10` 已在锁文件内，启用 `png` + `jpeg`（zune-jpeg）特性后 `cargo check --offline` 通过；`crates/app` 新增的 `libc` 仅挂在 macOS/Linux target 依赖段；根 `Cargo.toml` 仅为 Windows 增加 `Win32_System_SystemInformation` feature。未引入 chrono/tokio 等新 crate。
2. **Slot 改造影响面**：`LatestFrameSlot` 新增 `retained: Option<Arc<Frame>>` 与 `published_at`，`publish` 同时更新 pending 与 retained；`SharedFrameSlot` 增加 `Condvar` 提供 `wait_newer(after_seq, timeout)`。旧 `take/take_timeout/latest` 保留兼容（`take` 先 `Arc::try_unwrap`，失败则 clone）。GUI `consume_latest_frame` 改为 `latest_arc()` + `Arc::ptr_eq` 去重，不再消费槽；`preview/screenshot.rs` 无头 UI 快照与 `pipeline.rs`/`slot.rs` 并发测试全部通过（app 110、CLI 12、video 61）。
3. **转换逻辑迁移**：`expand_bgra/expand_rgb24` 删除，统一走 `video::convert::frame_to_rgba_into`（BGRA 保留 alpha、RGB24 补 255），预览渲染与 UI 快照行为不变。
4. **GUI 入口**：`IconKind::Snapshot` 插入工具栏右对齐区（Diagnostics 前）；`COMMAND|SHIFT+S` 用 `input_mut(|i| i.consume_key(...))` 处理并置于 Esc/全屏快捷键检查之后，避免额外修饰键误匹配。13 语言新增 4 个 key 占位符一致，i18n 完整性/源码扫描测试通过。
5. **时间戳/路径**：`utc_from_unix_ms`（Howard Hinnant civil-from-days）用 2024-02-29 与 2024-03-01 验证；本地时间 macOS/Linux 用 `libc::localtime_r`，Windows 用 `GetLocalTime`；`--screenshot` 默认写入 `<Pictures>/Openterface/`，`--output` 原子覆盖写。
6. **平台范围**：本环境为 macOS，Linux 相关分支（`libc::localtime_r`、Linux 音频 WIP）仅静态检查；Windows `GetLocalTime`/Win32 feature 需 CI 或真机验证（Phase 6 真机矩阵）。
7. **MCP 协议细节**：`initialize` 版本表（2024-11-05 / 2025-03-26 / 2025-06-18）、stdio 单行 JSON、Streamable HTTP 的 `Accept`/`Mcp-Session-Id`/SSE 事件与 `image` content 字段在 Phase 3 实现前再按官方 schema 核对（见 §3、§Phase 3）。

---

## 8. 待确认事项（建议默认值）

| # | 问题 | 建议默认 | 备选 |
|---|---|---|---|
| Q1 | 工具命名与参数风格：与 Qt 完全同名同参（Qt keycode/修饰位掩码/AHK 语法）还是为 AI 优化的精简 schema？ | 工具名沿用 Qt（`capture_screen`/`mouse_click`/`mouse_move_absolute`/`keyboard_type_text`/`keyboard_set_layout`/`system_status` 等），参数现代化（`"ctrl+shift+s"` 组合键、整数像素坐标），额外增加 `mouse_drag`、`keyboard_key_down/up`、`keyboard_release_all` | 完全照搬 Qt 参数以直接复用旧提示词/脚本 |
| Q2 | 鼠标坐标默认空间？ | `space:"pixels"`（当前视频原始像素，直接来自截图）；`space:"normalized"`（0–4096）可选兼容 Qt | 默认 0–4096（Qt 一致） |
| Q3 | MCP `capture_screen` 默认图像格式？ | JPEG q85（体积小/视觉 token 省），`format:"png"` 可选；GUI/CLI 保存默认 PNG | 默认 PNG（文字更清晰，体积大） |
| Q4 | 部署形态优先级？ | 先 headless `--mcp-stdio` + `--mcp-http`（Phase 4），再 GUI 内嵌 `--preview --mcp-http` + 旧 SSE 兼容（Phase 5） | 只做 headless；或先 GUI 内嵌 |
| Q5 | HTTP 默认端口与安全？ | `127.0.0.1:8080`；非回环绑定必须 `--mcp-token`；`usb_switch` 默认不暴露 | 默认关闭 HTTP，仅显式 `--mcp-http` 启动（当前已按此设计） |
| Q6 | 截图保存目录/命名是否与 Qt 一致？ | `<Pictures>/Openterface/openterface_<YYYYMMDD-HHMMSS-mmm>.png`（PNG 默认；JPEG 可选 `.jpg`） | 与 Qt 完全一致：`<Pictures>/openterface/<yyyyMMdd_HHmmss>.jpg`（默认 JPEG 90） |
| Q7 | 是否需要在 Phase 1 同时支持 JPEG，还是先只做 PNG？ | 同时支持（`image` jpeg 特性不新增锁文件外依赖） | 先 PNG，JPEG 后补 |

---

## 9. 附录：Qt MCP 工具对照

| Qt 工具 | 本方案处理 | 说明 |
|---|---|---|
| `mouse_move_absolute`、`mouse_click`、`mouse_move_relative`、`mouse_scroll` | 采用（P4） | 同名；坐标默认像素 + `space:"normalized"` 兼容；新增 `mouse_drag` |
| `keyboard_press_key`、`keyboard_type_text`、`keyboard_send_keys`、`keyboard_function_key`、`keyboard_ctrl_alt_del`、`keyboard_set_layout` | 采用（P4） | 组合键字符串替代 Qt 修饰位掩码；`keyboard_send_keys` 改为组合键字符串/数组，不实现 AHK 引擎；新增 `keyboard_key_down/up`、`keyboard_release_all` |
| `capture_screen`、`capture_last_image` | 采用（P4） | 默认 JPEG q85，支持 `region`/`max_width`/`png`/`save`；`capture_last_image` 读最近保存截图 |
| `system_status` | 采用（P4） | 会话/设备/视频/串口/布局/最近截图/MCP 状态 |
| `usb_switch` | 可选（P6，默认关闭） | `--mcp-enable-usb-tools` |
| `execute_script`、`validate_script` | 不做 | 无脚本引擎 |
| `screen_to_markdown`、`screen_diff`、`detect_cursor`、`navigate_to_menu_item`、`run_command_and_wait` | 不做 | 依赖 OCR/CV/Tesseract |
| `firmware_check`、`firmware_update`、`keymod_scan`、`keymod_flash` | 不做 | 非目标（固件刷写/KeyMod） |

**传输对照**：Qt stdio（`--mcp-stdio`）、SSE（`--mcp-sse-port`，`/sse`+`/messages`）、Windows 命名管道；本方案 stdio（`--mcp-stdio`）、Streamable HTTP（`--mcp-http`，`/mcp`）+ 旧 SSE 兼容（`/sse`+`/messages`），命名管道不做。
