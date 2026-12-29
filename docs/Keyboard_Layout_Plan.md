# Openterface KVM Essential 多语言键盘布局与粘贴适配方案计划

> 目标：像 Openterface_QT 一样支持多语言目标键盘布局（14 套布局、Shift/AltGr/死键、JIS 键），并同步**适配 Host Paste 粘贴功能**，使粘贴可输入变音字符与 AltGr 符号。
> 日期：2026-12-21　状态：Phase 1–4 代码与自动化测试已完成（提交 `12c72ce`/`c6046c4`/`e0d94bb`/`e086f01`）；真机矩阵待用户执行
> 相关计划：[界面多语言（UI i18n）计划](./UI_MultiLanguage_Plan.md)（独立实施，可并行）

---

## 1. 现状与参考实现

### 1.1 Rust 侧现状

- 物理键表仅内置 US 布局：[crates/input/src/physical.rs](../crates/input/src/physical.rs)（`PhysicalKey::hid_usage()` 固定 US 位置 usage，顶部注释已将非 US 布局列为扩展点）。
- 按键路由：[crates/input/src/router.rs](../crates/input/src/router.rs) `InputRouter::handle_key(PhysicalKey, pressed, repeat)` 只吃物理位置；修饰键由 `KeyboardState` 维护，另有 `sync_modifiers(ModifierSnapshot)` 同步 egui 逻辑修饰键。
- 窗口输入：[crates/app/src/preview_input.rs](../crates/app/src/preview_input.rs) 只处理 `egui::Event::Key`（`key` + `physical_key`），没有使用 `Event::Text`；其余按键/修饰/热键/鼠标路由、粘贴泵 `pump_paste` 均在此层。
- **粘贴现状**：[crates/input/src/paste.rs](../crates/input/src/paste.rs) `PasteJob` 使用 `hid_code_from_char`（US ASCII 表），仅支持 ASCII 可打印字符 + `\r\n`/`\n`→Enter、`\t`→Tab，**任何非 ASCII（`ä ö ü ß € é ç à ¥`）直接计入 `skipped_chars` 跳过**；应用层 [crates/app/src/preview_input.rs](../crates/app/src/preview_input.rs) `start_paste`/`pump_paste` 驱动，`preview.rs` 粘贴浮层显示进度与跳过数。
- 设置 [crates/app/src/preview_settings.rs](../crates/app/src/preview_settings.rs) 仅存 `ch9329_baudrate`。

### 1.2 Openterface_QT 参考模型（`../Openterface_QT`）

**布局文件**（`config/keyboards/*.json`，14 个（上游实际文件数，本仓库内置 14 套）；`target/KeyboardLayouts.cpp`、`target/KeyboardManager.cpp`）：

- 文件名即布局 id：`qwerty_us`、`qwerty_uk`、`azerty_fr`、`azerty_be`、`azerty_ch_fr`、`qwertz_de`、`qwertz_ch`、`qwerty_dk`、`qwerty_se`、`qwerty_no`、`qwerty_fi`、`qwerty_es`、`qwerty_it`、`japanese`。
- 字段：
  - `name`、`right_to_left`
  - `key_map`：主机**逻辑键名**（Qt `Key_*`，含移位符号 `Key_Exclam`/`Key_At`、非 ASCII 键 `Key_Adiaeresis`、死键 `Key_Dead_Acute`、JIS `Key_Yen`/`Key_Henkan`/`Key_Muhenkan`）→ 目标 HID usage（`"0x1C"`）
  - `char_mapping`：字符（含 `ä ü ß € é ç à ¥`）→ 键名、`Shift+Key_A`、`AltGr+Key_E`、`U+XXXX`（间接引用 `unicode_map`）、或亡键序列数组
  - `unicode_map`：`U+XXXX` → HID usage（如德文 `€`→`0x08` 配 AltGr；`µ`→`0x10`）
  - `need_shift_keys` / `need_altgr_keys`：需要 Shift / AltGr 的字符集合（德文 `@ € ~ | { } [ ] \` 需要 AltGr）
- 语义：**选中的布局 = 目标机（target）键盘布局**；主机按键/字符按目标布局换算成在目标系统上打出同一字符的 HID usage。示例：德文 `Key_Z→0x1C`、`Key_Y→0x1D`；法文 AZERTY `Key_A→0x14`、`Key_Q→0x04`；德文 `@`→`Key_Q(0x14)`+AltGr；日文 `Key_Yen→0x89`。
- JSON 存在命名不一致（如 `qwertz_de` 中 `key_Dead_Acute` 小写 k、`char_mapping` 值混用 `Key_Adiaeresis` 与 `U+00C7` 间接引用），解析器须容错并告警。
- Qt 粘贴实现：`KeyboardManager::pasteTextToTarget` / `handlePasteChar` 依据 `charMapping`、`charSequences`（死键多步）、`unicodeMap`、`needShiftKeys`、`needAltGrKeys` 逐字符发送。
- Qt 另有 `ui/advance/keyboardmapeditor.cpp`（自定义布局编辑器/导入导出），本阶段不迁移。
- **许可证注意**：`Openterface_QT` 与本仓库现均为 AGPL-3.0，许可已一致；此前按 MIT/AGPL 不同而约定的「布局 JSON 不直接复制」不再受许可限制，本项目仍默认按公开键位定义整理/重建并保持 Qt JSON 格式导入兼容。

### 1.3 技术约束（egui/winit）

- `egui-winit 0.32` 中 `Event::Key.key` 来自 winit `logical_key`：`Key::Character(s)` 经 `egui::Key::from_name` 得到，仅覆盖 Latin 字符/移位符号；非 ASCII（`ä é ß`、西里尔、假名）与死键（`Key::Dead`）为 `None`，egui 用 `physical_key` 兜底。
- 实际字符文本通过 `Event::Text(String)` 单独发出（与 press 同帧、按序），是获取非 ASCII 逻辑字符的唯一 egui 通道。
- egui 不区分主键盘/小键盘、不暴露裸 winit 事件。
- 因此按键映射必须**逻辑/字符优先 + 物理位置兜底**，并用 Spike 实测死键/AltGr/非拉丁主机布局下的事件序列。

---

## 2. 范围与决策

### 2.1 范围内

1. 布局引擎：数据模型、Qt JSON 兼容解析、14 套内置布局、`<config>/keyboards/*.json` 用户自定义布局加载。
2. 按键路由按布局映射：逻辑键/字符 → HID usage，自动注入目标布局要求的 Shift / AltGr(RAlt)，快捷键规则，物理兜底，切换布局先全释放。
3. **Host Paste 粘贴功能适配**：布局驱动的文本计划器，支持 `char_mapping`（含 `Shift+`/`AltGr+` 前缀）、`unicode_map`、死键多步序列、变音字符与 AltGr 符号；保持进度统计、跳过计数、取消与串口重连语义。
4. 键盘布局选择 UI、设置持久化、CLI `--keyboard-layout`、诊断日志字段。
5. 真机键盘矩阵验收（多主机布局 × 多目标布局 + 粘贴）。

### 2.2 非目标

- 主机 IME 组合输入转发（中文/日文/韩文输入法组合过程不转发，目标机用自身 IME）；Host Paste 仍无法输入无键位映射的 CJK 字符，继续计入 `skipped_chars`。
- 图形化布局编辑器/导入对话框（本阶段仅配置目录 JSON 自动加载）。
- 界面多语言（独立计划：[UI_MultiLanguage_Plan.md](./UI_MultiLanguage_Plan.md)）。
- CLI 诊断/日志格式改为本地化；日志保持英文稳定字段。

### 2.3 关键设计决策

| 编号 | 决策 | 说明 |
|---|---|---|
| K1 | 布局引擎放 `openterface-kvm-essential-input` 新模块，资产嵌入二进制 | 新 `crates/input/src/layout.rs`（纯逻辑、无 egui 依赖）+ `crates/input/assets/keyboards/*.json`（`include_str!`）；应用层可加载 `<config>/keyboards/*.json` 覆盖/扩充内置。解析器始终兼容 Qt JSON 字段与命名。 |
| K2 | 按键映射两层：逻辑/字符优先，物理位置兜底 | 选中布局后，可用逻辑键/`Event::Text` 字符 → 按目标布局解析 `(usage, 目标修饰键)`；解析不到（死键中间态、非拉丁主机布局、IME、未映射键）回退现有 `PhysicalKey::hid_usage()`，保证不丢键、不回归现有 golden 测试。 |
| K3 | 目标修饰键由布局字符表推导，不盲传主机 Shift | 字符解析 Shift 来自 `need_shift_keys`，AltGr 来自 `need_altgr_keys`（注入 `RALT` 0x40）；主机 Ctrl/Alt/GUI 按住视为快捷键：走目标布局 `key_map` 且不自动加字符 Shift/AltGr，AZERTY 数字行等边角在 Spike/真机验证。 |
| K4 | 自动修饰键纳入 Router 状态机 | `InputRouter` 记录每个按下键携带的注入修饰键，释放时精确清除；6 键上限、重复键丢弃、`release_all`、失焦、切布局/鼠标模式都清空自动修饰键，防止粘键。 |
| K5 | 布局切换先全释放 | `set_layout` 先发送全释放包（沿用 `release_all` 语义）；粘贴进行中切换布局/修改串口设置会取消粘贴（沿用现有 `cancel_paste` 语义）。 |
| K6 | 粘贴计划器不依赖活动键盘状态 | `PasteJob` 保持「每步发送完整 14 字节报告」的无状态方式（与现状一致），不占用 `KeyboardState`；开始粘贴前确保主机已按住键先全释放，粘贴期间忽略主机键（沿用现有 `pasting` 门控），结束后下一帧重新同步修饰键。 |

---

## 3. 文件改动清单

### 3.1 新增

- `crates/input/src/layout.rs`：布局模型、Qt JSON 解析、键名规范化、内置目录、字符/键解析（`KeyStep`/`ResolvedStep`）、文本计划器（或放 `paste.rs`）。
- `crates/input/assets/keyboards/*.json`：14 套内置布局（命名与 Qt 文件 stem 一致便于对照）。
- `crates/input/tests/layout_golden.rs` + `crates/input/tests/fixtures/layout_golden.json`：按布局的按键与粘贴逐字节 golden。

### 3.2 修改

- `crates/input/Cargo.toml`：新增 `serde`、`serde_json`（workspace 已有）。
- `crates/input/src/lib.rs`：导出 `layout` 模块与类型。
- `crates/input/src/router.rs`：布局感知按键入口、自动修饰键状态、`set_layout`/切换释放。
- `crates/input/src/paste.rs`：`PasteJob` 接受布局/文本计划；保留 US 快捷构造兼容现有测试。
- `crates/app/src/preview_input.rs`：捕获 `Event::Text` 与 `Event::Key` 配对，传递逻辑键名/字符与当前布局；布局切换触发全释放并取消粘贴；粘贴按布局构造 `PasteJob`；`summary()`/`log_fields()` 追加 `keyboard_layout=<id>`。
- `crates/app/src/preview_settings.rs`：新增 `keyboard_layout: Option<String>`、sanitize、旧文件兼容。
- `crates/app/src/preview.rs`：布局选择器 UI、当前布局显示、粘贴浮层跳过提示按布局统计。
- `crates/app/src/main.rs`：`--keyboard-layout <id>`（仅 `--preview` 有效，非法退出码 2 并列出可用 id）、`HELP` 更新。
- `crates/app/tests/cli.rs`：新参数帮助与用法错误用例。
- `README.md`、`docs/Openterface-KVM-Essential_Plan.md`：更新能力与限制。

---

## 4. 分阶段计划

### Phase 0 — 预研 Spike

**目标**：消除 egui 输入事件、许可证与自定义布局行为的不确定性，产出结论再接线。

- [ ] **0A egui 键事件采集实验**：在 `--preview --log` 临时扩展或独立调试开关，记录原始 `egui::Event::{Key, Text}`（`key`、`physical_key`、`text`、modifiers、pressed/released）在主机布局 US / DE / FR / JP 及死键（德文 `´`+`e`、法文 `^`+`e`）、AltGr（德文 `@`/`{`、法文 `€`）、小键盘/IME 键下的实际序列。确认：非 ASCII 是否只出现在 `Text`、`Text` 与 press 顺序/配对、release 能否配对、死键首击是否无 `Text`、Windows 下 AltGr 修饰键表现。结论写入本文档第 7 节。
- [x] **0B 许可证确认**：核对 Qt 布局 JSON 版权归属与再授权可行性；确定内置布局数据来源（复用并署名 vs 按公开键位表重建），保持 Qt JSON 导入兼容。
- [x] **0C 事件配对策略定稿**：根据 0A 结论确定「press 事件 + 同帧紧随 `Text`」配对规则、死键中间态处理（延迟/兜底/限制）以及是否需要脱离 eframe 默认集成（默认不需要，评估成本）。

**验收标准**：三项结论写入本文档；明确字符/死键映射策略与事件来源；不改变生产行为。

---

### Phase 1 — 布局引擎与数据（`openterface-kvm-essential-input`）

**目标**：完成多语言布局数据模型、解析与内置目录，全部可离线单测。

**代码改动**
- [x] `layout.rs`：
  - `KeyboardLayout { id, name, right_to_left, key_map, char_mapping, unicode_map, need_shift_keys, need_altgr_keys }`
  - `KeyStep { key_name, shift, altgr }`、`ResolvedStep { usage, modifiers }`
  - 容错解析 Qt JSON：`Key_*` 前缀、大小写不敏感键名、`Shift+`/`AltGr+` 前缀、数组序列、`U+XXXX` 间接引用、`key_Dead_*`、`Key_Henkan`/`Key_Muhenkan`/`Key_Yen` 等 JIS 名；未知键名跳过并计数/告警。
  - `LayoutCatalog::builtin()` 嵌入 14 套布局；`parse_layout_json`、`load_layouts_from_dir`（应用层调用，同名覆盖内置）。
  - 查询 API：`usage_for_logical_key(key_name, host_modifiers)`、`steps_for_char(c)`、`resolve_steps()`。
- [x] `crates/input/assets/keyboards/` 放入 14 套布局数据（按 0B 结论复用或重建），与 Qt 文件名/布局 id 一致。

**测试**
- [x] 14 套内置布局全部解析成功、关键字段非空、无未解析死键/字符（或记录允许的告警清单）。
- [x] 典型映射断言：德文 `Key_Y→0x1D / Key_Z→0x1C / @→0x14+AltGr / ä→Key_Adiaeresis`；法文 `Key_A→0x14 / Key_Q→0x04 / 1→Key_Ampersand`；UK `@→Key_Apostrophe`；日文 `Key_Yen→0x89 / Henkan 0x8A / Muhenkan 0x8B`；德文 `€` 经 `unicode_map 0x08 + AltGr`。
- [x] US 布局 `char_mapping`/`unicode_map` 解析结果与 Core `hid_code_from_char` 对全部可打印 ASCII 逐字符一致。
- [x] 容错用例：小写 `key_Dead_Acute`、未知键名、非法 JSON、`char_mapping` 值 `U+00C7` 间接引用、数组序列。
- [x] 自定义目录加载：新增、同名覆盖、坏文件跳过且不影响其他布局。

**验收标准**：`cargo test -p openterface-kvm-essential-input` 全绿；Linux CI 上同样通过；US 行为与现有 golden 包不变。

---

### Phase 2 — 按键路由布局映射（`openterface-kvm-essential-input` + `preview_input` 传递）

**目标**：按键按目标布局映射并正确注入/释放 Shift/AltGr，切换布局不粘键。

**代码改动**
- [x] `router.rs`：
  - 新增布局状态与布局感知入口（保留原 `handle_key` 物理路径兼容现有测试）：接受物理键 + 可选逻辑键名/字符，按目标布局解析 usage 与目标修饰键；拿不到逻辑信息回退物理表。
  - 自动修饰键（Shift/AltGr=RAlt 0x40）按按下 key 追踪并随释放精确清除；与主机修饰键合并；6 键上限与自动重复策略不变。
  - 快捷键规则：主机 Ctrl/Alt/GUI 按住时不自动加字符 Shift/AltGr，使用目标布局 `key_map`。
  - `set_layout` 先 `release_all`；`release_all`/失焦清理注入修饰键。
- [x] `preview_input.rs`：按 Phase 0C 结论把 `Event::Text` 与 `Event::Key` 配对，将逻辑键名/字符、修饰快照传入 `InputRouter`；持有 `KeyboardLayout`（默认 `qwerty_us`）；提供 `set_keyboard_layout(id)` 触发全释放并取消进行中的粘贴。

**测试**
- [x] 单元（`router.rs`）：逻辑键→HID usage golden（US/DE/FR/UK/JP）；自动 Shift/AltGr 按下注入与释放清除；组合键（Ctrl+C、Ctrl+Shift+Z）不误加字符修饰；逻辑缺失回退物理位置；布局切换发送全释放并清空按下状态；6 键上限/重复键保持；`release_all` 清自动修饰。
- [x] 单元（`preview_input.rs`）：`Event::Key`+`Event::Text` 配对产生预期逻辑键/字符；布局切换写出全释放包；热键（F9/Esc/F10）仍被消费不转发。
- [x] 集成（`tests/layout_golden.rs`）：按布局的按键 CH9329 包逐字节 golden。

**验收标准**：现有 US 物理路由与 golden 全部保持；布局映射单元/集成测试全绿；切换布局/失焦无粘键。

---

### Phase 3 — 粘贴功能（Host Paste）适配

**目标**：Host Paste 使用当前目标布局输入变音字符、AltGr 符号与死键序列，保持字节级可控时序、进度统计与取消语义。

**设计**

- `PasteJob` 新增按布局构造（如 `PasteJob::with_layout(text, &layout, flags, now)`；原 `new` 保持 US 行为作为兼容包装）。
- 文本 → 字符项队列（`VecDeque<PasteItem>`，每项对应一个输入字符的完整步骤序列）：
  1. `\r\n` / `\r` / `\n` → Enter（usage `0x28`，无修饰）；`\t` → Tab（usage `0x2B`，无修饰）。
  2. 普通字符 `c` → `layout.steps_for_char(c)`：
     - `char_mapping[c]` 为字符串：解析 `Shift+` / `AltGr+` 前缀 + 键名或 `U+XXXX`（经 `unicode_map` 解析 usage）。
     - `char_mapping[c]` 为数组：多步死键序列（如 `[Key_Dead_Acute, Key_E]` 或带 `Shift+` 步）。
     - 无 `char_mapping` 时回退 `unicode_map[c]`（如法文 `ç`/`ù` 等未在 char_mapping 的情况）。
     - 修饰键推导：Shift 当字符在 `need_shift_keys` 或步骤带 `Shift+`；AltGr（`RALT` 0x40）当字符在 `need_altgr_keys` 或步骤带 `AltGr+`。二者可同时存在。
     - 键名解析：兼容 `Key_*` 与大小写差异，查 `key_map` 得 usage；`U+XXXX` 查 `unicode_map`；仍无法解析则整字符计入 `skipped_chars`。
- 发送时序（沿用现有 `PASTE_KEY_HOLD = 30ms`、`PASTE_KEY_GAP = 30ms`）：
  - 单步字符：press 报告（`modifiers + [usage]`）→ hold → 全释放报告（`modifiers=0, keys=[]`）→ gap → 下一字符。
  - 多步死键序列：每一步按「press → hold → 全释放 → gap」发送，然后进入下一步；最后一步释放完成后该字符算 `typed_chars += 1`。
  - 每字符一个 `PastePhase` 状态机（`Press`/`Release` + 步骤索引），延续 `poll(now)` 驱动，不阻塞渲染/视频。
- 进度与统计（`PasteProgress` 语义保持，按字符计）：`total_chars` = 可映射字符数（含多步序列字符）；`typed_chars` 在字符最后一步释放后递增；`skipped_chars` = 无法映射的字符数（CJK 等）；`finished` 在最后一步释放后置位；`ratio()` 不变。新增可选 `steps_sent`/`total_steps` 供日志与浮层调试（`pump_paste` 每步一包，注释同步更新）。
- 与现有流程的交互（全部保留/补充测试）：
  - `start_paste`：先取消旧任务；若主机有按住键由 `release_input`/既有路径确保全释放，粘贴期间 `pasting` 门控忽略主机键与修饰同步（沿用现有逻辑）。
  - `cancel_paste`：发送全释放报告并清空队列（继续保留）。
  - 布局切换 / 串口波特率切换 / 串口断开 / 失焦：调用 `cancel_paste`（其中布局/串口设置已有取消逻辑，失焦已有取消逻辑，补齐断言）。
  - `pump_paste` 每步产生的 `InputPacket::Keyboard` 逐字节写入串口；粘贴结束后下一帧恢复主机修饰同步。
  - 粘贴浮层的 `skipped` 提示按当前布局统计显示（文案由 UI i18n 计划负责外置）。
- 边界：大小写字母与 Shift 符号（`need_shift_keys`）、AltGr 符号（德文 `@{}[]\~|€`，法文 `€#{[|`@]}` 等）、死键序列（如西语 `á` 的 `Key_Dead_Acute`+`Key_A`）、`unicode_map` 回退（法文 `ç/ù`、德文 `µ/€/°`）、JIS `¥`；不支持的 CJK 继续跳过；空串/全不支持立即完成。

**代码改动**
- [x] `crates/input/src/layout.rs`（或 `paste.rs`）：字符→步骤解析与 `TextPlan` 构建；`KeyStep` 修饰推导。
- [x] `crates/input/src/paste.rs`：`PasteJob` 改为步骤队列状态机，新增 `with_layout`，保留 `new` 兼容包装；`PasteProgress` 保持语义（可加步数统计）。
- [x] `crates/app/src/preview_input.rs`：`start_paste` 使用当前布局构造 `PasteJob`；`pump_paste` 与日志字段适配步骤数；粘贴浮层/日志显示布局 id 与跳过统计。

**测试**
- [x] 单元（`paste.rs`/`layout.rs`）：
  - 德文 `"äöüß€@"` 生成正确 usage+AltGr/Shift 步骤与 press/hold/release/gap 时序；法文 `"éèçà€"`（含 `U+` 间接引用与 `unicode_map` 回退）；西语/带死键序列字符按步骤连续发送并逐字符完成。
  - 进度：`total_chars`/`typed_chars`/`skipped_chars`/`ratio`/`finished` 在各阶段正确；混合 ASCII + 变音 + CJK 时跳过计数准确；`CJK` 仍计入 `skipped_chars`。
  - 时序边界：hold 前不发送、gap 前不发送下一步、空串/仅不支持字符立即 `finished` 且无包。
  - 保留现有 US 用例全部通过（`new` 包装）。
- [x] 集成（`tests/layout_golden.rs` + fixture）：DE/FR/ES 粘贴文本的完整 CH9329 包序列逐字节 golden；`app` mock 串口端到端（启动粘贴→pump→包序与进度→完成）。
- [x] 交互：粘贴中切换布局/串口设置/失焦取消并发送全释放；粘贴期间主机按键被忽略；粘贴结束恢复主机修饰同步。

**验收标准**：US 粘贴行为与既有 golden 不变；DE/FR/ES 等变音、AltGr、死键序列粘贴包逐字节正确；取消/断开/失焦不残留按键；`cargo test -p openterface-kvm-essential-input` 与 app 相关测试全绿。

---

### Phase 4 — 布局 UI、设置、CLI 与真机验收

**目标**：用户可在 `--preview` 选择目标布局并立即生效、选择持久化、诊断可观测，完成真机键盘 + 粘贴矩阵。

**代码改动**
- [x] `preview_settings.rs`：新增 `keyboard_layout: Option<String>`（合法 id 校验，非法回默认；旧文件缺字段兼容）。
- [x] `preview.rs`：工具栏或独立 popover 增加键盘布局选择器（显示布局名）；切换立即刷新并提示当前布局；状态提示/串口 popover 显示当前布局；粘贴浮层显示布局感知的跳过统计。
- [x] 自定义布局：启动扫描 `<config>/keyboards/*.json` 合并到目录（用户同名覆盖内置）；解析失败只告警不崩溃。
- [x] `main.rs`：`--keyboard-layout <id>`（仅 `--preview` 有效，非法/缺值退出码 2 并列出可用 id）；`HELP`、README 更新。
- [x] 诊断：`summary()`/`log_fields()` 追加 `keyboard_layout=<id>`。

**测试**
- [x] 设置单测：新字段往返、旧 JSON 兼容、非法布局 id sanitize。
- [x] app 单测：布局切换事件路由 + 串口写出全释放；粘贴经 mock 串口写出布局感知字节；CLI 优先级（CLI > 设置 > 默认）。
- [x] CLI 测试（`tests/cli.rs`）：`--help` 含新参数；非法/缺值/与非 `--preview` 组合退出码 2。
- [ ] 真机矩阵（用户执行）：
  - 主机布局 US/DE/FR/JP × 目标布局 US/DE/FR/UK/JP：字母/数字/移位符号/AltGr 符号/死键组合/快捷键（Ctrl+C/V/Z、Alt+Tab）/功能键/小键盘/失焦释放/切换布局不粘键。
  - Host Paste：ASCII、变音字符（`äöüßéèçà`）、带 AltGr 符号（`@€{}[]`）、多行文本、含 CJK 跳过统计、粘贴中取消与切布局。
  - JIS 键（`¥`、Henkan/Muhenkan）按可用性验证并记录。

**验收标准**：布局切换即点即生效且不粘键；粘贴在目标布局下输出正确字符；`--log` 可观测 `keyboard_layout`；`cargo test --workspace`、fmt、clippy 全绿；真机矩阵记录在进展小节。

---

## 5. 测试矩阵（累计）

| 层级 | 对象 | 关键用例 | 执行环境 |
|---|---|---|---|
| 单元 | `layout.rs` | 14 布局解析、键名容错、DE/FR/UK/JP 映射、US 与 Core 一致性、坏 JSON、自定义目录 | 所有平台（含 Linux CI） |
| 单元 | `router.rs` | 逻辑键 golden、自动 Shift/AltGr、快捷键、物理兜底、布局切换全释放、6 键上限、重复键 | 所有平台 |
| 单元 | `paste.rs` | DE/FR/ES 字符与死键序列时序、进度统计、CJK 跳过、空串、旧 US 用例 | 所有平台 |
| 集成 | `layout_golden.rs` | 逐字节 CH9329 包 golden（按键 + 粘贴） | 所有平台 |
| 集成 | `layout_matrix.rs` + `tests/fixtures/layout_key_matrix.txt` | XKB 对照的 713 项单步字符矩阵（14 布局 × 数字/ASCII 符号/欧元/语言字符 → usage + Shift/AltGr）、全布局可打印 ASCII 覆盖与表自洽、QWERTY/QWERTZ/AZERTY 字母行与数字行、22 条死键序列 | 所有平台 |
| 单元 | `preview_settings.rs` | `keyboard_layout` 往返、旧文件兼容、非法值 sanitize | 所有平台 |
| 集成 | `tests/cli.rs` | `--keyboard-layout` 帮助、非法/缺值/组合退出码 2 | macOS/Windows |
| 单元 | `preview_input.rs` | `Event::Text` 配对、布局切换写出、粘贴 mock 串口逐字节 | macOS/Windows |
| 手动 | 真机 | 多主机×多目标布局打字、死键/AltGr、粘贴字符集、取消/失焦/切布局、不粘键 | Windows/macOS + 真机 target |

---

## 6. 风险与缓解

| 风险 | 影响 | 缓解 |
|---|---|---|
| egui 丢失逻辑字符/死键/AltGr 信息 | 非 US 主机布局或死键无法按字符映射 | Phase 0A 实测；`Event::Text` 配对 + 物理兜底；记录不支持场景；必要时再评估脱离 egui 默认集成的成本 |
| 自动注入修饰键清不掉 | 目标机粘住 Shift/AltGr | 自动修饰键按 key 追踪；`release_all`/失焦/切布局/切模式全清；专门单测与 golden |
| 快捷键在非 US 目标布局下错位（AZERTY 数字行等） | Ctrl+数字等组合异常 | 快捷键走 `key_map` 且不加字符 Shift/AltGr；Spike/真机验证后固化测试 |
| 粘贴死键序列中途取消/断开 | 目标机残留修饰或半成品序列 | 取消/断开/失焦统一发全释放报告清空步骤队列；集成测试覆盖 |
| 粘贴步骤修改破坏现有 US 时序/进度 | 现有 app 测试失败 | 保留 `PasteJob::new` US 包装与既有 `PASTE_KEY_HOLD/GAP`；进度按字符计；回归全部原有用例 |
| Qt JSON 命名不一致/字段缺失 | 解析失败或映射缺失 | 容错解析 + 跳过计数 + 内置布局全量断言 + 用户布局告警 |
| Qt AGPL 资产进入本仓库 | 曾因许可证不同存在合规风险 | 仓库已改为 AGPL-3.0，与 Qt 一致，风险消除；既有重建/兼容导入方案保持不变 |
| 多步序列步数导致日志/浮层统计歧义 | 进度显示错位 | `PasteProgress` 保持按字符语义；步数仅作附加调试字段 |

---

## 7. 进展与调研结论

### 调研结论（Phase 0 回填）

- 0A egui 事件：**未单独执行真机原始事件采集实验**（未加入临时采集开关；真机主机布局 US/DE/FR/JP 与 Windows AltGr 的原始事件日志并入 Phase 4 真机矩阵待用户验证）。实现与单测依据 egui-winit 0.32 事件模型：press 为 `Event::Key`（含 `key`/`physical_key`/`modifiers`/`repeat`），可打印字符的同帧 `Event::Text` 紧随 press 发出，非 ASCII（`@`/`ä`/`ß` 等）只从 `Text` 取字符；release 仅 `Event::Key`（无 `Text`），按物理键配对清除；未配对的 `Text`（IME 提交/多字符）忽略不转发。
- 0B 许可证/资产来源：采用默认方案——不复制 `Openterface_QT`（AGPL v3）的 JSON，按公开键位表**重建** 14 套内置布局（`crates/input/assets/keyboards/*.json`，保持 Qt JSON 字段/命名兼容，解析器容错 `Key_*`/`key_*`、`Shift+`/`AltGr+`、`U+XXXX`、死键步骤数组与 JIS 键名）；用户仍可通过 `<config>/keyboards/*.json` 导入/同名覆盖。上游 Qt 仓库实际为 14 个布局文件（方案初稿写 15），本仓库内置同样 14 套。
- 0C 事件配对/死键策略：press 事件与紧邻同帧 `Event::Text` 配对（单字符且非 repeat），逻辑键名/字符优先传给 `InputRouter` 按目标布局解析；解析不到（死键首击、非拉丁主机布局、IME 等）回退 `PhysicalKey::hid_usage()` 物理表；死键实时输入不保证（需主机/目标布局一致时靠物理兜底），**死键多步序列仅在 Host Paste 中按布局步骤完整保证**。不增加文本延迟缓冲，不脱离 eframe 默认集成。

### 进展记录

- 2026-12-21：方案从合并版拆分为独立计划，并把 Host Paste 适配细化为独立 Phase 3。
- 2026-12-21 Phase 1（`12c72ce`）：`openterface-kvm-essential-input` 新增 `layout.rs`（Qt JSON 容错解析、`LayoutCatalog::builtin()` 嵌入 14 套布局、`parse_layout_json`/`load_from_dir` 同名覆盖与坏文件告警、`usage_for_logical_key`/`steps_for_char`/`ResolvedStep`），59 项 input 单测覆盖 14 布局解析、DE/FR/UK/JP 映射、US 与 Core ASCII 逐字符一致、容错与自定义目录；US 既有 golden 不变。
- 2026-12-21 Phase 2（`c6046c4`）：`router.rs` 布局感知路由（逻辑键/字符优先 + 物理兜底）、按物理键追踪自动 Shift/AltGr（6 键上限、释放精确清除、`release_all`/失焦/切布局清空）、快捷键不误加字符修饰、`set_layout` 先全释放；`preview_input.rs` 配对 `Event::Key` + `Event::Text`、`HostInput::set_keyboard_layout` 取消粘贴并写全释放包、热键仍消费；`tests/layout_golden.rs` 逐字节 CH9329 包 golden。
- 2026-12-21 Phase 3（`e0d94bb`）：`PasteJob` 改为步骤队列状态机，新增 `PasteJob::with_layout`（保留 `new` US 兼容包装），支持 `char_mapping` 字符串/数组/`U+XXXX`/`unicode_map` 回退、死键多步序列、Shift/AltGr 推导、`\r\n`/`\n`→Enter、`\t`→Tab、无法映射计入 `skipped_chars`；`PasteProgress` 增加 `total_steps`/`steps_sent`；`preview_input.rs` 按当前布局构造粘贴、粘贴中切布局/串口/失焦取消并全释放、`pasting` 门控忽略主机键与修饰同步；DE/FR/ES 粘贴包序列 golden 与 mock 串口端到端测试。
- 2026-12-21 UI i18n 并行基础（`fcebf2b`）：en/zh locale 与工具栏语言选择器；Phase 4 布局选择器新增文案同步纳入 en/zh。
- 2026-12-21 Phase 4（`e086f01`）：`preview_settings.rs` 增加 `keyboard_layout` 持久化/合法性校验/旧文件兼容与 `<config>/keyboards` 校验（7 单测）；`preview_input.rs` 新增 `load_custom_layouts`（同名覆盖、坏文件告警不失败）及自定义布局路由单测；`main.rs` 新增 `--keyboard-layout <id>`（仅 `--preview`，缺值/非法/非 preview 组合退出码 2 并列出可用 id）；`preview.rs` 启动加载用户布局目录并记录日志、按 CLI > 设置 > 默认解析布局、工具栏键盘图标 popover 选择器（与 audio/serial/language 互斥、点击外部/Esc 关闭、即时切换并持久化、切换发送全释放并取消粘贴、提示与日志）、串口 popover/诊断栏/粘贴浮层显示当前布局、粘贴开始/完成日志含步数与布局、`resolve_keyboard_layout` 单测；CLI 测试覆盖 `--help` 与用法错误。
- 2026-12-21 验证：`cargo test --workspace` **419 passed / 0 failed**（app 99（89 单测 + 10 CLI）、audio 33、core 27、input 81、kvm 88、platform 40、video 51）；`cargo fmt --all -- --check` 与 `cargo clippy --workspace --all-targets -- -D warnings` 全绿。真机键盘/粘贴矩阵（主机布局 × 目标布局、AltGr/死键、JIS、失焦/切布局、粘贴取消）需在已授权 `.app` 与真机 target 上由用户执行，结果回填本节。
- 2026-12-22 多语言布局逐键审计：以本机 XKB 定义（`us/basic`、`gb/basic`、`de/basic`、`fr/basic`、`be/basic`、`ch/basic`、`ch/fr`、`dk/basic`、`se/basic`、`no/basic`、`fi/kotoistus`、`es/basic`、`it/basic`、`jp/106` + `pc(pc105)`，按 xkbcomp 的 include/augment/override/replace 语义合并）为参考，对 14 套内置 JSON 的**每个逻辑键 usage、每个单步字符的 (usage, Shift/AltGr) 单元、全部可打印 ASCII 覆盖与全部死键多步序列**逐项对照并修复，随后以 `layout_matrix.rs` + `layout_key_matrix.txt`（713 行期望矩阵）固化回归。修复要点：非 US 布局 `BKSL` 统一为 `0x32`（原来 DE/FR/BE 等误用 `0x31`）；`LSGT` 为 `0x64`（UK `¦`/SE `|`/FI `|` 等）；DE `#`/`'`、FR `*`/`µ`、CH `$`/`£`/`[`/`{`、CH-FR `É`/`Ö`/`à`/`ä`/`é`/`ö`/`è`/`ü`、ES `ç/Ç`/`}`、IT `{`/`§`/`ù`/`\``/`~`、SE/NO/FI `\`/`|`/`´`/`` ` ``/`–`、DK/NO/FI/ES/SE `€`（`AD03=0x08+AltGr` 或 `AE05=0x22+AltGr` 视布局）等键位修正；`char_mapping` 同时补齐 XKB 第 3/4 层（AltGr/AltGr+Shift）字符集并重建 `need_shift_keys`/`need_altgr_keys`，存在直接字符单元时优先直接单元（不再落到 dead cell）。已知差异：`japanese` 的 `¥` 保留 Windows/OADG109A 的 `Key_Yen=0x89`（XKB `jp/106` 的 `AE13=[backslash,bar]` 不含 `¥`）；`fi/kotoistus` 以 XKB 参考为准（`\`=AltGr+`-`、`|`=AltGr+`<` 键 `0x64`、`€`=`AD03 0x08+AltGr`）。死键基字符（如 DE `^`/`´`/`¨`、FR `¨` 等仅存在于 dead cell 的间隔符）仍按既有约定单步映射到对应死键键位（Host Paste 多步序列仅用于显式组合字符）；真机逐键矩阵待远端 `192.168.100.101` 恢复可达后同步验证并回填。
- 2026-12-23 真机端到端验证（KVM-GO `345f:2132@03200000` CH32V208 115200 → 远端 Fedora 42 `bot@192.168.100.101`）：新增 debug-only 示例 `crates/app/examples/hw_keyboard_layout.rs`（+ `hw_keyboard_layout_capture.py`），对 14 套内置布局经真实 HID 报告注入完整字符集，远端 GNOME Wayland 用 `gsettings` 切 XKB 布局、GTK3 窗口 + `Gtk.IMContextSimple` 捕获提交文本并比对。首轮仅 `qwerty_us`、`japanese`（需 `jp(OADG109A)` 106/109 键差异）通过，其余 12 套均被独立死键字符暴露真实缺陷：`char_mapping` 把间隔重音符映射到目标布局的 `dead_*` 键，按键悬停等待组合，导致该字符无提交并与后续字符错位。
- 2026-12-23 死键提交修复 + 真机 14/14 通过：重建 12 套布局资产的独立死键映射——（1）Compose 死键+Space 可提交同字符的（`` ` `` `^` `~` `¯` `¸` `ˇ` `˘` `˙` `˛` `˝` 及 `dead_perispomeni`）改为两步序列 `["<mods>+Key_X", "Key_Space"]`；（2）`¨`/`´` 改为重复同一死键（Compose `dead_diaeresis dead_diaeresis`→`¨`、`dead_acute dead_acute`→`´`，而 dead+Space 会得到 `"`/`'`）；（3）`˚`/`ˀ`/`ˁ` 的 `dead_abovering/hook/horn` 无任何键盘/Compose 字面序列，删除其虚假映射并如实报 unsupported（`qwerty_es` 另修正 `ˇ`/`˚`/`˝` 与物理键错配）。所有受影响字符移出 `need_shift_keys`/`need_altgr_keys`，修饰前缀下沉到步骤字符串；同步更新 `layout_matrix.rs` 断言并新增死键提交具体用例。`crates/input` 测试全绿；布局完整性测试更新为 14 布局 / 2273 字符 / 2412 步 / 4824 包；真机命令 `TARGET_PASS=<password> ./target/debug/examples/hw_keyboard_layout --host user@target-host` 全部 **14/14 PASS**（约 6–14s/布局）。远端 GNOME `input-sources` 已恢复原值，临时 `Xvnc`/`/tmp/kvm_layout_test` 已清理，`~/kvm_layout_test/capture.py` 保留供复测。

---

## 8. 待确认事项（决策记录）

1. **DT1 许可（已决）**：按公开键位表重建 14 套内置布局，不复制 Qt AGPL 资产；保留 Qt JSON 格式导入与同名覆盖兼容。
2. **DT2 自定义布局（已决）**：本阶段仅支持配置目录 `<config>/keyboards/*.json` 自动加载；图形化布局编辑器/导入对话框延后。
3. **DT3 死键实时输入（已决）**：接受限制——实时按键死键/非拉丁主机布局走物理兜底（要求主机/目标布局一致），死键多步序列仅保证 Host Paste。
