# 性能测试与预算（Performance Suite）

> 对应实现：`crates/perf/`（可执行文件 `openterface-kvm-essential-perf`）。
> 目标：把「60 Hz 预览帧 / 10 ms 音频块 / 每次按键与鼠标事件 / 串口报文framing / MCP JSON-RPC」这些实时性要求写成可重复运行的性能测试，并同时统计每次操作的堆分配次数与字节数，用来发现性能退化与实现缺陷。
> 最近一次全量结果与结论见 §4（本机 macOS arm64，Apple Silicon，rustc 1.100.1，release）；第一批修复复测见 §4.4，第二批见 §4.5，第三批见 §4.6。

## 1. 运行方式

性能测试是一个独立的 workspace 成员（默认不参与 `cargo test`，CI 只编译它）：

```sh
# 主套件（release：核心协议 / 输入 / 视频 / 音频）
cargo run --release -p openterface-kvm-essential-perf

# 常用参数
cargo run --release -p openterface-kvm-essential-perf -- --verbose            # 打印每个用例的工作负载与说明
cargo run --release -p openterface-kvm-essential-perf -- --quick              # 少采样，快速跑一遍
cargo run --release -p openterface-kvm-essential-perf -- --filter video       # 只跑名称包含子串的用例
cargo run --release -p openterface-kvm-essential-perf -- --check              # 预算违例时退出码 1（可用于夜间/自托管 CI）
cargo run --release -p openterface-kvm-essential-perf -- --json /tmp/perf.json # 机器可读结果

# MCP 套件：`crates/mcp` 是 debug-only（`#![cfg(debug_assertions)]`），
# 所以需要 `perf` 配置（继承 release + 打开 debug assertions）并启用 `mcp` feature
cargo run --profile perf -p openterface-kvm-essential-perf --features mcp -- --filter mcp
```

`--profile perf` 下所有 crate 都带 debug assertions（边界/溢出检查），只用于让 MCP 套件可编译；视频/输入/音频的绝对值请以 release 结果为准。

统计方式：

- 每个用例先 warmup，再采样 7 次（`--samples` 可调，重型用例限 3 次），报告**每次操作耗时的中位数**与最佳值；
- 通过全局分配器（`src/alloc_counter.rs`，线程本地计数）报告 **allocs/op** 与 **alloc bytes/op**；
- 预算按「真实需求」推导，而不是按当前实现推导：60 Hz 帧 = 16.67 ms，音频 10 ms 块必须远小于 10 ms，输入事件/报文 framing 为微秒级，热路径（复用缓冲的像素转换、按键解析）要求 0 分配；
- 状态含义：`PASS` 满足预算；`WARN` 已用到预算的 80% 以上；`FAIL` 超时或超分配预算；`INFO` 仅记录数据（如启动解析、截图编码）。

## 2. 覆盖范围与预算

| 组 | 用例 | 预算 | 说明 |
|---|---|---|---|
| core | `stream/parse_burst_1k`、`parse_burst_10k` | 0.5 µs/包 | 一次性 push 大量报文时，每包成本不应随缓冲规模增长（暴露 `drain` 的 O(n²)） |
| core | `stream/parse_64b_chunks` | 1 µs/包 | 真实串口 64 字节读节奏（参考值 ~50 ns/包） |
| core | `stream/garbage_resync_64k` | INFO | 乱码重新同步成本 |
| core | `protocol/parse_keyboard_packet`、`build_keyboard_packet`、`build_mouse_abs_packet` | 2 µs/包 | 收报解析与发包构建（FFI） |
| input | `router/key_physical_us` | 2 µs/事件 + **0 分配** | 纯物理键表基线 |
| input | `router/key_text_us` | 2 µs/事件 + **0 分配** | 布局感知按键（`text` + `logical_key`，egui 实际路径） |
| input | `router/key_logical_de` | 2 µs/事件 + **0 分配** | 仅逻辑键（`qwertz_de` 的 Y/Z 交换） |
| input | `router/pointer_move_absolute` | 2 µs/事件 + 0 分配 | 拖动时每显示帧多次的绝对指针映射 |
| input | `router/relative_accumulate_flush` | 2 µs/flush | 相对模式累积与 flush |
| input | `paste/build_job_1k_chars`、`10k_chars` | 16.67 ms/任务 | 粘贴开始同步跑在 UI 线程，不能掉帧 |
| input | `command/plan_text_1k_chars`、`10k_chars` | 16.67 ms/任务 | MCP `type_text` 的规划（`PasteJob` + 不支持字符扫描） |
| input | `layout/catalog_builtin_load` | 100 ms/次 | 解析全部内置布局 JSON 的一次性成本 |
| input | `layout/steps_for_char_us` | 5 µs/字符 + **0 分配** | 字符 → 键步骤解析（每次按键/粘贴字符都会调用） |
| video | `convert/yuy2_to_rgba`、`nv12_to_rgba`、`bgra_to_rgba`、`bgra_to_rgb24` | 16.67 ms/帧 | 1080p 像素转换，含 8.29 MB 输出分配 |
| video | `convert/frame_to_rgba_into_bgra`、`_rgb24` | 16.67 ms/帧 + **0 分配** | 预览渲染器的复用缓冲路径 |
| video | `decode/mjpeg_1080p_to_rgba`、`_bgra` | 16.67 ms/帧 | 默认偏好是 1080p60 MJPEG；素材为本仓库 `crates/perf/assets/frame_1080p.jpg`（1920×1080，~114 KB） |
| video | `snapshot/jpeg_1080p_q85`、`png_1080p` | 信息性（0.5 s / 2 s 上限） | MCP 截图编码路径 |
| video | `slot/latest_arc_1080p` | 5 µs/帧 + 0 分配 | 预览/截图共享最新帧 |
| video | `slot/publish_then_take_1080p` | 16.67 ms/帧 + **0 分配** | `take()` 应交接所有权，不应拷贝像素 |
| audio | `loopback/48k_stereo_pass_through`、`48k_to_44_1k_stereo`、`48k_mono_to_44_1k_stereo` | 1 ms/10 ms 块 | 音频块处理必须远低于 10 ms 实时预算；直通路径 0 分配 |
| audio | `format/resample_1s_48k_to_44_1k`、`convert_channels_2to1` | 10 ms/任务 | 1 秒音频处理成本预算为实时的 1% |
| audio | `ring/push_pop_10ms_chunk`、`gain/process_10ms_chunk` | 100 µs/块 + 0 分配 | 环形缓冲与增益/淡入 |
| audio | `matching/scan_64_devices` | 100 µs/次 | 热插拔时扫描 64 个音频设备 |
| mcp | `protocol/ping_line`、`tools_list_line`、`tools_call_system_status` | 100 µs / 1 ms / 1 ms | JSON-RPC 行解析、schema 生成、工具分发 |
| mcp | `base64/encode_1mb`、`decode_1mb` | 10 ms/MB | 手写 base64，下限 100 MB/s |

## 3. 结果解读与注意点

- 绝对耗时依赖机器性能与频率，预算留了较大余量（除了明确用来暴露缺陷的 0 分配预算）；`--check` 建议只放在自托管 runner 或夜间任务，公共 CI 上可能因共享机器抖动误报。
- 分配统计是「单次调用（已 warmup）分配次数 / 操作数」；`Vec` 首次扩容在 warmup 阶段完成，因此热路径上的非零分配均来自实现本身，而不是基准框架。
- 视频用例的 MJPEG 素材是合成测试图（`testsrc2`，q=2），解码耗时与真实桌面画面同量级但不代表最坏情况。

## 4. 本次实测与发现（2026-12-23）

环境：macOS arm64（Apple Silicon），rustc/cargo 1.100.1，`--release`（MCP 套件为 `--profile perf`）。
全量 38 个用例：**31 pass / 0 warn / 6 fail / 1 info**。

### 4.1 确认的缺陷 / 退化点

1. **`LatestFrameSlot::take()` 每帧拷贝整帧像素（中）**
   - 现象：1080p RGBA 下 `publish` + `take` 为 **186 µs/帧**、**2 次分配 / 8.29 MB 每帧**（60 fps 约 500 MB/s 堆流量）；对照 `latest_arc()` 为 **42 ns、0 分配**。
   - 原因：`crates/video/src/slot.rs:91-93` 的 `take()` 用 `Arc::try_unwrap(frame)` 试图避免克隆，但 `publish()` 同时把同一 `Arc` 存进 `retained`（供读写共享），引用计数恒为 2，`try_unwrap` 永远失败，于是每次都 `(*shared).clone()`。文档注释称「只有在其他读者持有引用时才克隆像素」，与实际行为不符。
   - 影响：当前预览与截图走 `latest_arc` / `wait_newer`，线上主路径不受影响；但 `take` / `take_timeout` 是公开 API，一旦被逐帧调用就是每帧 8 MB 分配 + 拷贝。
   - 建议：明确语义——若 `take` 仍要保留 `retained`，就在文档标注会拷贝并引导用 `latest_arc`；或拆出 `take_owned()` 直接取走 `retained`。

2. **`frame_to_rgba_into` 比等价的行式转换慢约 4.7 倍（中）**
   - 现象：1080p `frame_to_rgba_into(Bgra8 → Rgba8)` **886 µs/帧**，而 `convert_bgra`（同一转换，另分配输出）只需 **183 µs/帧**；`Rgb24` 路径 **1.53 ms/帧**。
   - 原因：`crates/video/src/convert.rs:68-76` 在逐像素循环里对每个像素 `out.extend_from_slice(&[..])`（每像素一次容量检查 + 小切片拷贝）；而 `convert_bgra_strided`（`convert.rs:185` 起）逐行 `chunks_exact_mut` 直接写入目标切片。
   - 影响：当前仍在 60 Hz 帧预算内（占 16.67 ms 的 5% / 9%），但 BGRA（macOS AVFoundation）与 RGB24 帧每次重绘都会走该函数，是渲染路径上最大的一块可优化 CPU 开销；在较慢的 x86 机器上会放大。
   - 建议：改成与 `convert_bgra_strided` 相同的写法：先按目标长度 `resize`，再 `out.chunks_exact_mut(4).zip(data.chunks_exact(4))` 直接赋值（RGB24 同理），保持 0 分配。

3. **输入按键热路径存在可避免的堆分配（低）**
   - 现象：
     - 纯物理键 `router/key_physical_us`：0.5 allocs/事件（每按/放一对 1 次）、23 ns/事件；
     - `text + logical_key`：2.5 allocs/事件、76 ns/事件；
     - 仅逻辑键（`qwertz_de`）：3.5 allocs/事件、98 ns/事件；
     - `layout/steps_for_char_us`：2 次分配 / 字符、63 ns/字符。
   - 原因：
     - `crates/input/src/router.rs:403,430` 每次按下/释放都 `self.keyboard.pressed_keys().to_vec()` 做前后比较；
     - `crates/input/src/layout.rs:260` 的 `steps_for_char` 每次返回新的 `Vec<ResolvedStep>`；
     - `resolve_step`（`layout.rs:328`）调用 `parse_unicode_ref`（`layout.rs:720-722`），后者无条件 `trimmed.to_ascii_lowercase()` 分配一个 `String`，即使 `key_name` 已是规范化的小写 `key_a` 且不含 `u+` 前缀。
   - 影响：单次 72–98 ns 的 CPU 成本可忽略，但属于无谓的堆分配；10k 字符粘贴因此产生 ~19,800 次分配（863 KB），`plan_text` 翻倍到 ~39,500 次分配。属于「能修就修」的低优先级问题。
   - 建议：`parse_unicode_ref` 先做零分配前缀判断（`bytes[0]` 忽略大小写等于 `b'u'` 且 `bytes[1] == b'+'` 才解析），仅非 ASCII/大写路径再处理；`keys_before` 改为比较长度 / `contains` 布尔值；`steps_for_char` 可增加写入调用方栈上固定数组的内部方法，让 `InputRouter` / `PasteJob` 不再分配。

4. **`StreamParser` 在大块缓冲下是 O(n²)（低，边界场景）**
   - 现象：一次性 push 后连续解析——1k 包缓冲 **109 ns/包**（PASS），10k 包（约 140 KB）升到 **684 ns/包**（FAIL，预算 0.5 µs/包，约为小缓冲的 6.3 倍）；真实 64 字节读节奏为 **51 ns/包**（PASS）。
   - 原因：`crates/core/src/stream.rs:91` 每取一个完整帧都 `self.buffer.drain(..total)`，把剩余所有字节前移；缓冲越大、包越多，总搬运量按平方增长。
   - 影响：当前串口读块小，正常路径没问题；但如果一次 `read()` 返回较大块或消费者落后导致缓冲堆积，解析耗时会明显上升。
   - 建议：用读偏移 `start` + 必要时压缩，或改用 `VecDeque`，把每包成本降到与缓冲规模无关。

### 4.2 次要观察（未设失败预算）

- **`plan_text` 对每个字符解析两次**（`crates/input/src/command.rs:630-650`）：先 `PasteJob::with_layout` 解析一遍，再为收集 `unsupported` 重新 `steps_for_char` 一遍。10k 字符：`build_job` 638 µs / 19,835 次分配，`plan_text` 1.22 ms / 39,479 次分配（约 2×）。仍在 16.67 ms 帧内，可顺手在 `PasteJob` 构建时记录不支持字符，消除重复扫描。
- **`LayoutCatalog::builtin()` 每次调用重新解析全部内置 JSON**：~1.0 ms、28,882 次分配、1.32 MB；目前只在启动和设置面板等低频位置调用，建议后续改为 `OnceLock` 缓存。
- **音频变采样/声道转换路径每 10 ms 块分配**：`loopback/48k_to_44_1k_stereo` 1 次分配 / 1.8 KB，`48k_mono_to_44_1k_stereo` 2 次 / 3.7 KB（来自 `resample_linear` / `convert_channels` 返回新 `Vec`）；处理耗时仅 3.0–3.5 µs/块（10 ms 实时预算的 0.03%），但实时音频线程最好复用缓冲。
- **`matching/scan_64_devices`**：7.0 µs/次但 309 次分配 / 3.0 KB（设备名/型号小写化与格式化），只在启动/热插拔调用。
- **MCP**：`ping` 414 ns/次但 12 次分配 / 1.3 KB；`tools/list` 30.8 µs、1,256 次分配 / 152.7 KB（每次调用重建 16 个工具的 schema JSON），可缓存 `list_result()`；`tools/call system_status` 1.2 µs。base64 手写实现表现良好：编码 412 µs/MB（~2.4 GB/s）、解码 902 µs/MB（~1.1 GB/s）。

### 4.3 表现良好的部分

- MJPEG 1080p 解码 1.44–1.46 ms/帧（~680 fps），远低于 16.67 ms 预算；YUY2/NV12→RGBA 3.88–3.89 ms/帧（~258 fps），PASS。
- 1000/10000 字符粘贴 job 构建 65 µs / 638 µs，`plan_text` 0.12 / 1.22 ms，均不会导致 UI 掉帧。
- 音频直通 2.1 µs/10 ms 块（0 分配）、瞬时 1 秒 48k→44.1k 线性重采样 130 µs、环形缓冲 1.4 µs/块、增益 248 ns/块。
- 协议包构建 2–4 ns、解析 21 ns；指针绝对移动 7 ns/事件、相对 flush 68 ns。
- 截图编码：JPEG q85 1080p 37 ms（~25 MB 临时分配）、PNG 1080p 12 ms（~92 MB 临时分配，合成图压缩率高），按需调用可接受。

### 4.4 第一批修复验证（2026-12-23 下午）

第一批处理低风险、不改行为的实现问题：像素转换为行式写入、流解析游标化、`parse_unicode_ref` 零分配、路由器按键快照改栈数组。复测环境同 §4（macOS arm64，release），全量 38 用例：**33 pass / 0 warn / 4 fail / 1 info**（修复前 31 / 0 / 6 / 1）；MCP 套件 5 pass。`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` 均通过。

| 用例 | 修复前 | 修复后 | 说明 |
|---|---|---|---|
| `convert/frame_to_rgba_into_bgra` | 886 µs/帧、0 分配 | **184 µs/帧、0 分配** | 改为 `resize` + `chunks_exact_mut(4).zip` 行式写入，约 4.8× |
| `convert/frame_to_rgba_into_rgb24` | 1.53 ms/帧、0 分配 | **162 µs/帧、0 分配** | 同上（`chunks_exact(3)` → `chunks_exact_mut(4)`），约 9.4× |
| `stream/parse_burst_10k` | 684 ns/包（FAIL）、2 分配 | **46.0 ns/包（PASS）**、2 分配 | `start` 游标 + 消费过半时 `copy_within` 压缩，消除 O(n²) |
| `stream/parse_burst_1k` | 109 ns/包 | **46.0 ns/包** | 与缓冲规模无关 |
| `stream/parse_64b_chunks` | 51 ns/包 | **48.0 ns/包** | 真实串口节奏 |
| `router/key_physical_us` | 23 ns/事件、0.5 allocs/事件（FAIL） | **17 ns/事件、0 分配（PASS）** | `pressed_keys().to_vec()` 改为 `[u8; MAX_PRESSED_KEYS]` 栈快照 |
| `router/key_text_us` | 76 ns/事件、2.5 allocs/事件 | **54 ns/事件、1.0 allocs/事件（FAIL）** | 剩 `steps_for_char` 返回 `Vec`，属第二批 |
| `router/key_logical_de` | 98 ns/事件、3.5 allocs/事件 | **84 ns/事件、2.0 allocs/事件（FAIL）** | `parse_unicode_ref` 已零分配；剩 `normalize_key_name` 返回 `String` 与 `steps_for_char`，属第二批 |
| `layout/steps_for_char_us` | 63 ns/字符、2.0 allocs/字符（FAIL） | **59 ns/字符、1.0 allocs/字符（FAIL）** | 分配减半，剩余 `Vec<ResolvedStep>` 返回值待第二批改为 `into`/单步接口 |
| `paste/build_job_10k_chars` | 638 µs、19,835 次分配 | **441 µs、10,013 次分配** | `resolve_step` 内 `parse_unicode_ref` 不再分配，每字符少 1 次 |
| `command/plan_text_10k_chars` | 1.22 ms、39,479 次分配 | **853 µs、19,835 次分配** | 同上；重复解析问题仍保留 |

仍为 FAIL 的 4 项：`router/key_text_us`、`router/key_logical_de`、`layout/steps_for_char_us`（第二批：`steps_for_char` 增加 `into`/单步接口、`normalize_key_name` 零分配、`PasteJob` 内联存储）与 `video/slot/publish_then_take_1080p`（第三批：帧槽共享取帧接口约定）。其中输入三项已在 §4.5 修复。

### 4.5 第二批修复验证（2026-12-23 下午）

第二批消除输入热路径的返回值分配与逻辑键名规范化分配：`steps_for_char` 改为返回内联存储的 `ResolvedSteps`（最多 4 步内联，超出才回退 `Vec`；实现 `Deref<Target=[ResolvedStep]>` 与 `PartialEq<Vec<ResolvedStep>>` 以兼容现有断言），新增无分配的 `single_step_for_char`；`usage_for_logical_key` / `key_usage` 通过 64 字节栈缓冲做键名截断+小写+前缀规范化，仅超长或非 ASCII 名称回退 `String`；`PasteJob` 的 `PasteItem` 直接存放 `ResolvedSteps`；路由器文本路径改用 `single_step_for_char`。`crates/input/tests/layout_matrix.rs` 与 `crates/mcp/tests/keyboard_layout_completeness.rs` 做了对应适配，并补充内联溢出（5 步）与 `single_step_for_char` 单元测试。

复测（release，全量 38 用例）：**36 pass / 0 warn / 1 fail / 1 info**；MCP 套件 5 pass。输入组全部 0 分配 PASS。

| 用例 | 第一批后 | 第二批后 | 说明 |
|---|---|---|---|
| `router/key_text_us` | 54 ns/事件、1.0 allocs/事件（FAIL） | **39.0 ns、0 分配（PASS）** | 文本单步解析不再分配 |
| `router/key_logical_de` | 84 ns/事件、2.0 allocs/事件（FAIL） | **48.0 ns、0 分配（PASS）** | 栈缓冲规范化键名 + 单步解析 |
| `layout/steps_for_char_us` | 59 ns/字符、1.0 allocs/字符（FAIL） | **43.0 ns、0 分配（PASS）** | `ResolvedSteps` 内联 4 步 |
| `paste/build_job_1k_chars` | 49.1 µs、1,009 次分配 | **39.9 µs、9 次分配** | 每字符不再分配 `Vec`，只剩 `VecDeque` 扩容 |
| `paste/build_job_10k_chars` | 440.5 µs、10,013 次分配 | **388.5 µs、13 次分配** | 同上 |
| `command/plan_text_1k_chars` | 88.7 µs、1,992 次分配 | **73.6 µs、9 次分配** | 两遍扫描均零字符分配 |
| `command/plan_text_10k_chars` | 852.5 µs、19,835 次分配 | **712.5 µs、13 次分配** | 同上（重复扫描仍保留，见 §4.2） |

剩余唯一 FAIL 为 `video/slot/publish_then_take_1080p`（第三批：需确定 `LatestFrameSlot::take()` 保留 `retained` 与零拷贝的接口约定）。`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` 均通过。

### 4.6 第三批修复验证（2026-12-23 下午）

第三批确定帧槽共享取帧的接口约定：`LatestFrameSlot` 内部由两份 `Arc` 合并为**单个 `Option<Arc<Frame>>` + `pending: bool`**，`take()` 不再通过 `Arc::try_unwrap` 获取所有权，而是清除 pending 并返回与 `retained` 共享的 `Arc<Frame>`（零拷贝，保留「take 后其他读者仍可共享」语义）。为了不破坏现有调用，`publish` 接受 `impl Into<Arc<Frame>>`（可传入新建 `Frame` 或已有 `Arc<Frame>`），`FramePipeline::take` / `take_timeout` 返回 `Option<Arc<Frame>>`；平台抓帧循环中 `frame.width`、`write_ppm(path, &frame)` 等用法通过自动解引用无需改动。全部 38 个用例最终结果：**37 pass / 0 warn / 0 fail / 1 info**（MCP 套件 5 pass），即所有设定了预算的用例均满足要求。

| 用例 | 第二批后 | 第三批后 | 说明 |
|---|---|---|---|
| `slot/publish_then_take_1080p` | 189.7 µs/帧、2 次分配 / 8.29 MB（FAIL） | **42.0 ns/帧、0 分配（PASS）** | `take()` 返回共享 `Arc`，不再克隆 1080p 像素 |
| `slot/latest_arc_1080p` | 0 分配、~42 ns | **0 分配、PASS** | 语义不变 |

`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` 均通过；`slot::tests::retained_frame_survives_take_and_is_shared` 改为断言 `Arc::ptr_eq`（take 与 retained 共享同一分配）。

至此 §4.1 的 4 个缺陷全部修复并在基准中通过。§4.2 的次要观察（`plan_text` 重复扫描、`LayoutCatalog::builtin()` 缓存、音频重采样/声道转换复用缓冲、MCP `tools/list` schema 缓存）不影响实时预算，保留为后续可选优化。
