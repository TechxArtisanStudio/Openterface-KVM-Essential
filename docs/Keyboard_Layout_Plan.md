# Openterface_Rust 多语言键盘布局与粘贴适配方案计划

> 目标：像 Openterface_QT 一样支持多语言目标键盘布局（15 套布局、Shift/AltGr/死键、JIS 键），并同步**适配 Host Paste 粘贴功能**，使粘贴可输入变音字符与 AltGr 符号。
> 日期：2026-12-21　状态：方案定稿，待确认待决项后开始 Phase 0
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

**布局文件**（`config/keyboards/*.json`，15 个；`target/KeyboardLayouts.cpp`、`target/KeyboardManager.cpp`）：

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
- **许可证注意**：`Openterface_QT` 为 AGPL v3，本仓库为 MIT；布局 JSON 不默认直接复制，除非项目所有者确认可重新授权。本方案默认按公开键位定义整理/重建，同时保持 Qt JSON 格式导入兼容。

### 1.3 技术约束（egui/winit）

- `egui-winit 0.32` 中 `Event::Key.key` 来自 winit `logical_key`：`Key::Character(s)` 经 `egui::Key::from_name` 得到，仅覆盖 Latin 字符/移位符号；非 ASCII（`ä é ß`、西里尔、假名）与死键（`Key::Dead`）为 `None`，egui 用 `physical_key` 兜底。
- 实际字符文本通过 `Event::Text(String)` 单独发出（与 press 同帧、按序），是获取非 ASCII 逻辑字符的唯一 egui 通道。
- egui 不区分主键盘/小键盘、不暴露裸 winit 事件。
- 因此按键映射必须**逻辑/字符优先 + 物理位置兜底**，并用 Spike 实测死键/AltGr/非拉丁主机布局下的事件序列。

---

## 2. 范围与决策

### 2.1 范围内

1. 布局引擎：数据模型、Qt JSON 兼容解析、15 套内置布局、`<config>/keyboards/*.json` 用户自定义布局加载。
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
| K1 | 布局引擎放 `openterface-input` 新模块，资产嵌入二进制 | 新 `crates/input/src/layout.rs`（纯逻辑、无 egui 依赖）+ `crates/input/assets/keyboards/*.json`（`include_str!`）；应用层可加载 `<config>/keyboards/*.json` 覆盖/扩充内置。解析器始终兼容 Qt JSON 字段与命名。 |
| K2 | 按键映射两层：逻辑/字符优先，物理位置兜底 | 选中布局后，可用逻辑键/`Event::Text` 字符 → 按目标布局解析 `(usage, 目标修饰键)`；解析不到（死键中间态、非拉丁主机布局、IME、未映射键）回退现有 `PhysicalKey::hid_usage()`，保证不丢键、不回归现有 golden 测试。 |
| K3 | 目标修饰键由布局字符表推导，不盲传主机 Shift | 字符解析 Shift 来自 `need_shift_keys`，AltGr 来自 `need_altgr_keys`（注入 `RALT` 0x40）；主机 Ctrl/Alt/GUI 按住视为快捷键：走目标布局 `key_map` 且不自动加字符 Shift/AltGr，AZERTY 数字行等边角在 Spike/真机验证。 |
| K4 | 自动修饰键纳入 Router 状态机 | `InputRouter` 记录每个按下键携带的注入修饰键，释放时精确清除；6 键上限、重复键丢弃、`release_all`、失焦、切布局/鼠标模式都清空自动修饰键，防止粘键。 |
| K5 | 布局切换先全释放 | `set_layout` 先发送全释放包（沿用 `release_all` 语义）；粘贴进行中切换布局/修改串口设置会取消粘贴（沿用现有 `cancel_paste` 语义）。 |
| K6 | 粘贴计划器不依赖活动键盘状态 | `PasteJob` 保持「每步发送完整 14 字节报告」的无状态方式（与现状一致），不占用 `KeyboardState`；开始粘贴前确保主机已按住键先全释放，粘贴期间忽略主机键（沿用现有 `pasting` 门控），结束后下一帧重新同步修饰键。 |

---

## 3. 文件改动清单

### 3.1 新增

- `crates/input/src/layout.rs`：布局模型、Qt JSON 解析、键名规范化、内置目录、字符/键解析（`KeyStep`/`ResolvedStep`）、文本计划器（或放 `paste.rs`）。
- `crates/input/assets/keyboards/*.json`：15 套内置布局（命名与 Qt 文件 stem 一致便于对照）。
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
- `README.md`、`docs/Openterface_Rust_Plan.md`：更新能力与限制。

---

## 4. 分阶段计划

### Phase 0 — 预研 Spike

**目标**：消除 egui 输入事件、许可证与自定义布局行为的不确定性，产出结论再接线。

- [ ] **0A egui 键事件采集实验**：在 `--preview --log` 临时扩展或独立调试开关，记录原始 `egui::Event::{Key, Text}`（`key`、`physical_key`、`text`、modifiers、pressed/released）在主机布局 US / DE / FR / JP 及死键（德文 `´`+`e`、法文 `^`+`e`）、AltGr（德文 `@`/`{`、法文 `€`）、小键盘/IME 键下的实际序列。确认：非 ASCII 是否只出现在 `Text`、`Text` 与 press 顺序/配对、release 能否配对、死键首击是否无 `Text`、Windows 下 AltGr 修饰键表现。结论写入本文档第 7 节。
- [ ] **0B 许可证确认**：核对 Qt 布局 JSON 版权归属与再授权可行性；确定内置布局数据来源（复用并署名 vs 按公开键位表重建），保持 Qt JSON 导入兼容。
- [ ] **0C 事件配对策略定稿**：根据 0A 结论确定「press 事件 + 同帧紧随 `Text`」配对规则、死键中间态处理（延迟/兜底/限制）以及是否需要脱离 eframe 默认集成（默认不需要，评估成本）。

**验收标准**：三项结论写入本文档；明确字符/死键映射策略与事件来源；不改变生产行为。

---

### Phase 1 — 布局引擎与数据（`openterface-input`）

**目标**：完成多语言布局数据模型、解析与内置目录，全部可离线单测。

**代码改动**
- [ ] `layout.rs`：
  - `KeyboardLayout { id, name, right_to_left, key_map, char_mapping, unicode_map, need_shift_keys, need_altgr_keys }`
  - `KeyStep { key_name, shift, altgr }`、`ResolvedStep { usage, modifiers }`
  - 容错解析 Qt JSON：`Key_*` 前缀、大小写不敏感键名、`Shift+`/`AltGr+` 前缀、数组序列、`U+XXXX` 间接引用、`key_Dead_*`、`Key_Henkan`/`Key_Muhenkan`/`Key_Yen` 等 JIS 名；未知键名跳过并计数/告警。
  - `LayoutCatalog::builtin()` 嵌入 15 套布局；`parse_layout_json`、`load_layouts_from_dir`（应用层调用，同名覆盖内置）。
  - 查询 API：`usage_for_logical_key(key_name, host_modifiers)`、`steps_for_char(c)`、`resolve_steps()`。
- [ ] `crates/input/assets/keyboards/` 放入 15 套布局数据（按 0B 结论复用或重建），与 Qt 文件名/布局 id 一致。

**测试**
- [ ] 15 套内置布局全部解析成功、关键字段非空、无未解析死键/字符（或记录允许的告警清单）。
- [ ] 典型映射断言：德文 `Key_Y→0x1D / Key_Z→0x1C / @→0x14+AltGr / ä→Key_Adiaeresis`；法文 `Key_A→0x14 / Key_Q→0x04 / 1→Key_Ampersand`；UK `@→Key_Apostrophe`；日文 `Key_Yen→0x89 / Henkan 0x8A / Muhenkan 0x8B`；德文 `€` 经 `unicode_map 0x08 + AltGr`。
- [ ] US 布局 `char_mapping`/`unicode_map` 解析结果与 Core `hid_code_from_char` 对全部可打印 ASCII 逐字符一致。
- [ ] 容错用例：小写 `key_Dead_Acute`、未知键名、非法 JSON、`char_mapping` 值 `U+00C7` 间接引用、数组序列。
- [ ] 自定义目录加载：新增、同名覆盖、坏文件跳过且不影响其他布局。

**验收标准**：`cargo test -p openterface-input` 全绿；Linux CI 上同样通过；US 行为与现有 golden 包不变。

---

### Phase 2 — 按键路由布局映射（`openterface-input` + `preview_input` 传递）

**目标**：按键按目标布局映射并正确注入/释放 Shift/AltGr，切换布局不粘键。

**代码改动**
- [ ] `router.rs`：
  - 新增布局状态与布局感知入口（保留原 `handle_key` 物理路径兼容现有测试）：接受物理键 + 可选逻辑键名/字符，按目标布局解析 usage 与目标修饰键；拿不到逻辑信息回退物理表。
  - 自动修饰键（Shift/AltGr=RAlt 0x40）按按下 key 追踪并随释放精确清除；与主机修饰键合并；6 键上限与自动重复策略不变。
  - 快捷键规则：主机 Ctrl/Alt/GUI 按住时不自动加字符 Shift/AltGr，使用目标布局 `key_map`。
  - `set_layout` 先 `release_all`；`release_all`/失焦清理注入修饰键。
- [ ] `preview_input.rs`：按 Phase 0C 结论把 `Event::Text` 与 `Event::Key` 配对，将逻辑键名/字符、修饰快照传入 `InputRouter`；持有 `KeyboardLayout`（默认 `qwerty_us`）；提供 `set_keyboard_layout(id)` 触发全释放并取消进行中的粘贴。

**测试**
- [ ] 单元（`router.rs`）：逻辑键→HID usage golden（US/DE/FR/UK/JP）；自动 Shift/AltGr 按下注入与释放清除；组合键（Ctrl+C、Ctrl+Shift+Z）不误加字符修饰；逻辑缺失回退物理位置；布局切换发送全释放并清空按下状态；6 键上限/重复键保持；`release_all` 清自动修饰。
- [ ] 单元（`preview_input.rs`）：`Event::Key`+`Event::Text` 配对产生预期逻辑键/字符；布局切换写出全释放包；热键（F9/Esc/F10）仍被消费不转发。
- [ ] 集成（`tests/layout_golden.rs`）：按布局的按键 CH9329 包逐字节 golden。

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
- [ ] `crates/input/src/layout.rs`（或 `paste.rs`）：字符→步骤解析与 `TextPlan` 构建；`KeyStep` 修饰推导。
- [ ] `crates/input/src/paste.rs`：`PasteJob` 改为步骤队列状态机，新增 `with_layout`，保留 `new` 兼容包装；`PasteProgress` 保持语义（可加步数统计）。
- [ ] `crates/app/src/preview_input.rs`：`start_paste` 使用当前布局构造 `PasteJob`；`pump_paste` 与日志字段适配步骤数；粘贴浮层/日志显示布局 id 与跳过统计。

**测试**
- [ ] 单元（`paste.rs`/`layout.rs`）：
  - 德文 `"äöüß€@"` 生成正确 usage+AltGr/Shift 步骤与 press/hold/release/gap 时序；法文 `"éèçà€"`（含 `U+` 间接引用与 `unicode_map` 回退）；西语/带死键序列字符按步骤连续发送并逐字符完成。
  - 进度：`total_chars`/`typed_chars`/`skipped_chars`/`ratio`/`finished` 在各阶段正确；混合 ASCII + 变音 + CJK 时跳过计数准确；`CJK` 仍计入 `skipped_chars`。
  - 时序边界：hold 前不发送、gap 前不发送下一步、空串/仅不支持字符立即 `finished` 且无包。
  - 保留现有 US 用例全部通过（`new` 包装）。
- [ ] 集成（`tests/layout_golden.rs` + fixture）：DE/FR/ES 粘贴文本的完整 CH9329 包序列逐字节 golden；`app` mock 串口端到端（启动粘贴→pump→包序与进度→完成）。
- [ ] 交互：粘贴中切换布局/串口设置/失焦取消并发送全释放；粘贴期间主机按键被忽略；粘贴结束恢复主机修饰同步。

**验收标准**：US 粘贴行为与既有 golden 不变；DE/FR/ES 等变音、AltGr、死键序列粘贴包逐字节正确；取消/断开/失焦不残留按键；`cargo test -p openterface-input` 与 app 相关测试全绿。

---

### Phase 4 — 布局 UI、设置、CLI 与真机验收

**目标**：用户可在 `--preview` 选择目标布局并立即生效、选择持久化、诊断可观测，完成真机键盘 + 粘贴矩阵。

**代码改动**
- [ ] `preview_settings.rs`：新增 `keyboard_layout: Option<String>`（合法 id 校验，非法回默认；旧文件缺字段兼容）。
- [ ] `preview.rs`：工具栏或独立 popover 增加键盘布局选择器（显示布局名）；切换立即刷新并提示当前布局；状态提示/串口 popover 显示当前布局；粘贴浮层显示布局感知的跳过统计。
- [ ] 自定义布局：启动扫描 `<config>/keyboards/*.json` 合并到目录（用户同名覆盖内置）；解析失败只告警不崩溃。
- [ ] `main.rs`：`--keyboard-layout <id>`（仅 `--preview` 有效，非法/缺值退出码 2 并列出可用 id）；`HELP`、README 更新。
- [ ] 诊断：`summary()`/`log_fields()` 追加 `keyboard_layout=<id>`。

**测试**
- [ ] 设置单测：新字段往返、旧 JSON 兼容、非法布局 id sanitize。
- [ ] app 单测：布局切换事件路由 + 串口写出全释放；粘贴经 mock 串口写出布局感知字节；CLI 优先级（CLI > 设置 > 默认）。
- [ ] CLI 测试（`tests/cli.rs`）：`--help` 含新参数；非法/缺值/与非 `--preview` 组合退出码 2。
- [ ] 真机矩阵（用户执行）：
  - 主机布局 US/DE/FR/JP × 目标布局 US/DE/FR/UK/JP：字母/数字/移位符号/AltGr 符号/死键组合/快捷键（Ctrl+C/V/Z、Alt+Tab）/功能键/小键盘/失焦释放/切换布局不粘键。
  - Host Paste：ASCII、变音字符（`äöüßéèçà`）、带 AltGr 符号（`@€{}[]`）、多行文本、含 CJK 跳过统计、粘贴中取消与切布局。
  - JIS 键（`¥`、Henkan/Muhenkan）按可用性验证并记录。

**验收标准**：布局切换即点即生效且不粘键；粘贴在目标布局下输出正确字符；`--log` 可观测 `keyboard_layout`；`cargo test --workspace`、fmt、clippy 全绿；真机矩阵记录在进展小节。

---

## 5. 测试矩阵（累计）

| 层级 | 对象 | 关键用例 | 执行环境 |
|---|---|---|---|
| 单元 | `layout.rs` | 15 布局解析、键名容错、DE/FR/UK/JP 映射、US 与 Core 一致性、坏 JSON、自定义目录 | 所有平台（含 Linux CI） |
| 单元 | `router.rs` | 逻辑键 golden、自动 Shift/AltGr、快捷键、物理兜底、布局切换全释放、6 键上限、重复键 | 所有平台 |
| 单元 | `paste.rs` | DE/FR/ES 字符与死键序列时序、进度统计、CJK 跳过、空串、旧 US 用例 | 所有平台 |
| 集成 | `layout_golden.rs` | 逐字节 CH9329 包 golden（按键 + 粘贴） | 所有平台 |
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
| Qt AGPL 资产进入 MIT 仓库 | 许可证不合规 | Phase 0B 确认；默认重建/兼容导入，不直接复制 |
| 多步序列步数导致日志/浮层统计歧义 | 进度显示错位 | `PasteProgress` 保持按字符语义；步数仅作附加调试字段 |

---

## 7. 进展与调研结论

### 调研结论（Phase 0 回填）

- 0A egui 事件：_待填写_
- 0B 许可证/资产来源：_待填写_
- 0C 事件配对/死键策略：_待填写_

### 进展记录

- 2026-12-21：方案从合并版拆分为独立计划，并把 Host Paste 适配细化为独立 Phase 3。

---

## 8. 待确认事项

1. **DT1 许可**：Qt 仓库的布局 JSON 是否可重新授权进 MIT 仓库，还是按公开键位数据重建布局表并仅保留 Qt JSON 导入兼容（默认后者）？
2. **DT2 自定义布局**：本阶段是否只需「配置目录放置 JSON 自动加载」，图形化布局编辑器/导入对话框延后？
3. **DT3 死键实时输入**：若 Phase 0A 证明 egui 无法可靠配对死键首击，是否接受「死键字符走物理兜底（要求主机/目标布局一致）或仅保证粘贴中的死键序列」这一限制？
