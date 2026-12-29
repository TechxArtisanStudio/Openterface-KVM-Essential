# Openterface KVM Essential 界面多语言（UI i18n）方案计划

> 目标：像 Openterface_QT 一样支持界面多语言——运行时切换语言、跟随系统语言、选择持久化，覆盖 `--preview` 全部用户可见文案，并提供中日韩/西里尔等字体回退。
> 日期：2026-12-21　状态：Phase 0–2 完成；Phase 3 的 11 种语言目录、长文案精简、自动化测试与文档完成（13 语言全覆盖）；Windows/macOS 手动截图走查待人工
> 相关计划：[多语言键盘布局与粘贴适配计划](./Keyboard_Layout_Plan.md)（独立实施，可并行）

---

## 1. 现状与参考实现

### 1.1 Rust 侧现状

- UI 文案全部硬编码英文：集中在 [crates/app/src/preview.rs](../crates/app/src/preview.rs)（约 216 个字符串字面量：工具栏、状态栏、popover、提示、错误横幅、粘贴浮层），以及 [crates/app/src/preview_theme.rs](../crates/app/src/preview_theme.rs)、[crates/app/src/preview_input.rs](../crates/app/src/preview_input.rs)、[crates/app/src/preview_session.rs](../crates/app/src/preview_session.rs) 的错误/摘要字符串。
- 状态枚举的 `label()`（`PipelineStatus`、`SessionState`、`ErrorClass`、`Generation`、`UsbMode`、`LoopbackStatus` 等）直接显示英文，日志/CLI/JSON 也复用同一 `label()`。
- 仓库无任何 i18n 基础设施；设置 [crates/app/src/preview_settings.rs](../crates/app/src/preview_settings.rs) 仅有 `ch9329_baudrate`。
- 字体：eframe 仅启用 `default_fonts`（Ubuntu-Light / emoji），**不含中日韩字形**，中文/日文/韩文 UI 会显示豆腐块。
- CLI：[crates/app/src/main.rs](../crates/app/src/main.rs) 的 `HELP`、`--preview` 参数解析与 [crates/app/tests/cli.rs](../crates/app/tests/cli.rs)。

### 1.2 Openterface_QT 参考模型

- `../Openterface_QT/config/languages/openterface_*.ts/.qm`：13 种语言 —— `en/fr/de/da/ja/se/zh/es/it/ko/pt/ro/ru`。
- 语言菜单用本族语显示名（English、Français、Deutsch、中文、日本語…），见 `ui/coordinator/menucoordinator.cpp`。
- 运行时 `QTranslator` 热切换、`emit languageChanged()` 立即刷新界面，选择持久化到 `GlobalSetting`（`ui/languagemanager.cpp`）。
- 工作流：`lupdate` 抽取 → 译者编辑 `.ts` → `lrelease` 编译 → qrc 打包（`docs/multi_language.md`）。
- **许可证注意**：`Openterface_QT` 与本仓库现均为 AGPL-3.0，许可已一致；此前按 MIT/AGPL 不同而约定的「`.ts` 译文仅作术语参考、不直接复制」不再受许可限制，如需可直接复用 Qt `.ts` 译文并保留其署名。

### 1.3 技术约束

- egui 是立即模式 UI，没有内置翻译框架；但运行时切换语言只需更换当前目录并在下一帧 `t()` 取值，天然即时生效。
- epaint 不做复杂文字整形（阿拉伯/希伯来连写、印度语系），Qt 语言列表也不含这些界面语言；`ru` 等西里尔与 `zh/ja/ko` CJK 为点阵字形渲染可行。
- Windows/macOS 系统字体可覆盖全部目标语言，无需把字体打进二进制（TTC 加载可行性在 Spike 验证）。

---

## 2. 范围与决策

### 2.1 范围内

1. 应用内 i18n 模块：嵌入式语言目录、运行时切换、逐键回退英文、占位符替换、系统语言探测。
2. 全部 `--preview` 用户可见文案外置：静态标签/按钮/工具提示/popover/错误横幅/粘贴浮层/状态与错误类别的本地化显示。
3. 多语言字体回退（CJK/西里尔）与长文案布局适配。
4. 语言选择 UI、设置持久化、CLI `--language`、诊断日志记录当前语言。

### 2.2 非目标

- CLI 诊断输出、`--json`、`--log` 字段、`--help` 保持英文稳定接口（仅新增字段与参数说明）。
- 底层错误原文（系统/后端返回的英文错误详情）不翻译，仅翻译外层模板/前缀。
- 复杂文字整形/RTL 界面；安装器多语言；移动端。
- 图形化翻译编辑工具（译者直接编辑 `locales/*.json`，配一致性测试与 README 说明）。

### 2.3 关键设计决策

| 编号 | 决策 | 说明 |
|---|---|---|
| I1 | 应用内轻量 i18n 模块，不加翻译框架依赖 | 新 `crates/app/src/i18n.rs` + `crates/app/locales/<lang>.json`（`include_str!` 嵌入），API `t(key)` / `tf(key, &[("name", value)])`；复用已有 `serde_json`。 |
| I2 | 英文为 key 基线，逐键回退 | `en.json` 为全部 key 的唯一来源；其他语言缺键或空值回退英文，避免局部翻译出现空白。 |
| I3 | 语言代码对齐 Qt，规范化 BCP-47 | 支持 13 种：`en, zh, ja, ko, de, fr, es, it, pt, ru, da, sv, ro`；Qt 的 `se` 接受为 `sv` 别名并在内部归一化。 |
| I4 | 状态枚举 `label()` 保持英文 | 在应用层新增本地化映射函数（如 `session_state_text(i18n, state)`），不改各 crate 的 `.label()`，保证日志/测试/JSON 稳定。 |
| I5 | 字体从系统加载回退 | 新 `crates/app/src/preview_fonts.rs` 在 `FontDefinitions` 比例字族末尾追加平台候选（Windows：`msyh.ttc`、`YuGothM.ttc`、`malgun.ttf`；macOS：`PingFang.ttc`、`Hiragino Sans GB.ttc`、`AppleSDGothicNeo.ttc`），缺失跳过并写诊断日志；不打包字体进二进制。 |
| I6 | 设置与 CLI 优先级 | `PreviewSettings` 新增 `ui_language: Option<String>`（旧设置文件兼容）；优先级：CLI `--language` > 设置文件 > 系统语言 > `en`；非法值 sanitize 回默认并告警。`--language auto` 表示跟随系统并持久化为自动。 |
| I7 | key 命名分层 | `toolbar.*`、`popup.audio.*`、`popup.serial.*`、`popup.language.*`、`status.*`、`state.session.*`、`error.*`、`paste.*`、`layout.*` 等，便于检索与扫描校验。 |

---

## 3. 文件改动清单

### 3.1 新增

- `crates/app/src/i18n.rs`：`Language` 列表与显示名、嵌入目录加载、`Catalog`/`t`/`tf`、回退、系统语言探测、key 扫描与一致性测试。
- `crates/app/locales/en.json`、`zh.json`（Phase 1）；后续按阶段补齐其余 11 个 JSON。
- `crates/app/src/preview_fonts.rs`：平台字体回退加载与诊断。

### 3.2 修改

- `crates/app/src/preview_settings.rs`：新增 `ui_language`、sanitize、测试。
- `crates/app/src/preview.rs`：`PreviewApp` 持有 `i18n`；全部静态/动态 UI 文案替换为 `t`/`tf`；新增语言选择 UI；`summary()`/`log_fields()` 追加 `ui_language=<code>`。
- `crates/app/src/preview_theme.rs`、`preview_input.rs`、`preview_session.rs`、`clipboard.rs`：用户可见文案外置（错误前缀/摘要保留底层英文详情）。
- `crates/app/src/main.rs`：`--language <auto|code>` 解析/校验/帮助与模块注册。
- `crates/app/tests/cli.rs`：新参数帮助与用法错误用例。
- `README.md`：语言列表、贡献翻译说明、限制；`docs/Openterface-KVM-Essential_Plan.md` 进度备注。

---

## 4. 分阶段计划

### Phase 0 — 预研 Spike

**目标**：消除字体加载与系统语言探测两个不确定性。

- [x] **0A 字体渲染 Spike**：在 egui 中加载系统字体回退，在 Windows 与 macOS 截图验证中文/日文/韩文/俄文/德文/法文渲染与工具栏不溢出；确认 `PingFang.ttc` / `msyh.ttc` / `YuGothM.ttc` / `malgun.ttf` 路径与 egui 加载 TTC 是否可行（不可行则改用 TTF 候选或内置 Noto Sans SC 子集方案并评估体积）。
- [x] **0B 系统语言探测选型**：验证小依赖 `sys-locale`（推荐）或现有 `windows` crate + macOS 环境变量/原生的取值方式；覆盖 Windows GUI 启动、macOS Finder 启动、环境变量覆盖（`LANG`/`LC_ALL`）与 `en-US`→`en`、`zh-CN`/`zh-Hans`→`zh`、`sv-SE`→`sv` 归一化规则。
- [x] **0C 文案清点**：列出 `preview.rs` 及周边所有用户可见字符串、动态格式串与状态枚举显示点，确定 key 清单（同时识别哪些属于诊断/日志保持英文）。

**验收标准**：字体方案与依赖选择确定并写入本文档「调研结论」；双平台渲染截图归档；key 清单初稿完成。

---

### Phase 1 — i18n 基础设施、字体与 en/zh 全量迁移

**目标**：建立 i18n 机制与字体回退，完成全部 `--preview` 静态文案外置，先用英文 + 简体中文验证链路与长文案布局。

**代码改动**
- [x] `i18n.rs`：13 种 `Language { code, native_name }`；`se`→`sv` 别名；嵌入加载 `locales/<code>.json`；`t(key)`、`tf(key, args)`（`{name}` 占位符）；缺键回退 `en`；系统语言探测与归一化。
- [x] `preview_fonts.rs`：按 Phase 0A 结论接入 `PreviewApp::new`，失败/缺失降级默认字体并写日志。
- [x] `preview_settings.rs`：新增 `ui_language: Option<String>`；非法代码/未知值 sanitize；旧文件兼容。
- [x] `main.rs`：`--language <auto|code>`（仅 `--preview` 有效；非法/缺值退出码 2 并列出支持代码）；`HELP` 更新。
- [x] `preview.rs`：工具栏、串口/音频 popover、状态栏标签、按钮、工具提示、粘贴浮层等**静态文案**全部改 `self.t(...)`/`tf(...)`；新增语言选择 UI（本族语显示名，切换即时重绘并保存设置）；`summary()`/`log_fields()` 追加 `ui_language=`。
- [x] `locales/en.json`（key 基线）与 `locales/zh.json`（完整覆盖）。

**测试**
- [x] 单元：加载、缺键回退、占位符替换、`se`→`sv`、未知语言回退、系统语言字符串归一化。
- [x] 目录一致性：所有 locale key ⊆ `en.json`；非英文可缺（回退），Phase 1 时 `zh.json` 必须完整（Phase 3 起全部 13 种语言均完整）；无空值；占位符集合与英文一致。
- [x] 源码扫描：读取 `crates/app/src/*.rs` 中 `t("...")`/`tf("...")` 字面量，断言全部存在于 `en.json`（防止漏 key / 拼写错误）。
- [x] 设置单测：`ui_language` 往返、旧 JSON 兼容、非法值 sanitize。
- [x] CLI 测试：`--help` 包含 `--language`；非法/缺值/与非 `--preview` 组合退出码 2。
- [ ] 手动：Windows/macOS 下 en/zh 全界面走查（工具栏、各 popover、错误横幅、粘贴浮层），无豆腐块、无截断，切换即时生效且重启保持。（macOS 字体字形覆盖已由单测验证；双平台真实窗口走查待人工完成）

**验收标准**：`--preview` 不再存在硬编码用户可见英文（日志/诊断除外）；en/zh 显示完整；`cargo test --workspace`、fmt、clippy 全绿。

---

### Phase 2 — 动态文案与状态标签本地化

**目标**：随状态变化的文案与跨 crate 枚举 `label()` 纳入本地化，日志/CLI 输出不变。

**代码改动**
- [x] `preview.rs`：格式化文案改 `tf`（连接状态、`error_banner_lines`、HDMI/分辨率/帧率/视频/音频/输入统计提示、粘贴进度与跳过提示、USB Host/Target 切换提示、popover 标题与提示、重试/错误分类提示）。
- [x] 枚举显示映射：应用层新增 `session_state_text`、`error_class_text`、`pipeline_status_text`、`generation_text`、`usb_mode_text`、`loopback_status_text` 等函数，key 如 `state.session.ready`、`state.error.transient`；各 crate `.label()` 保持英文。
- [x] `clipboard.rs`/`preview_input.rs`/`preview_session.rs`：面向用户的错误前缀/摘要改 key 模板，底层英文错误原文作为 `{detail}` 保留。（实现为 `preview.rs::localize_error` / `pointer_policy_text` 映射已知英文错误串到模板，不改底层 crate 的错误原文与既有日志/测试断言）
- [x] 确认 `--log` 行字段与 `--json` 输出保持英文与既有字段顺序（新字段追加末尾；仅 `start` 行末尾追加 `ui_language=`，语言切换时追加 `ui language changed preference=... code=...`）。

**测试**
- [x] 枚举穷举 key 覆盖：每个状态/错误类取值在 `en.json` 有 key、`zh.json` 有译文（`every_state_enum_key_is_translated` 覆盖 SessionState/ErrorClass/PipelineStatus/LoopbackStatus/Generation）。
- [x] 渲染单测：用测试 `Catalog` 断言错误横幅/粘贴进度/状态标签/错误模板的本地化输出与占位符替换结果（`localized_status_labels_map_to_current_catalog`、`localize_error_translates_outer_template_and_preserves_detail`、`paste_templates_interpolate_in_both_languages` 等）。
- [x] 回归：现有 `preview.rs`/`preview_input.rs`/`tests/cli.rs` 对日志字段与错误前缀的断言不因翻译改动失败。

**验收标准**：切换语言后状态栏/错误横幅/提示/粘贴浮层全部随语言变化；日志/JSON 无变化。

---

### Phase 3 — 补齐其余 11 种语言与总验收

**目标**：交付与 Qt 对齐的 13 种语言，完成长文案适配、双平台走查与文档。

**代码改动**
- [x] 补齐 `de/fr/es/it/pt/ru/ja/ko/da/sv/ro` 目录（自行重译，未复制 Qt `.ts`）；每个目录 184 个 key 与 `en.json` 完全对应，含键盘布局与串口重置等新增 key，`raw_catalog()` 已用 `include_str!` 接入全部 13 种语言。
- [x] 长文案适配：工具栏按钮与标签采用精简译法（如俄语 `toolbar.serial` 用 `COM`、`toolbar.retry` 用 `Повторить`）；popup 固定宽度内按钮占满可用宽度、说明文字由 `label` 自动换行、长解释放在 hover tooltip；语言/布局 popup 名称使用本族语短名并由滚动区承载列表。真实窗口渲染与截断仍待双平台截图走查确认。
- [x] `README.md` 增加完整 13 种语言列表与新增语言步骤；`docs/Openterface-KVM-Essential_Plan.md` 更新多语言 UI 状态与限制。

**测试与验收**
- [x] 全部语言目录一致性与源码 key 扫描通过（`all_embedded_catalogs_are_valid_subsets_with_matching_placeholders`、`every_catalog_is_complete_and_available` 断言 13 种语言 key 全覆盖且非空、`Language::available()` 返回全部 13 种；`source_translation_keys_exist_in_english_catalog`）。
- [x] `cargo test --workspace`、`cargo fmt --check`、`cargo clippy` 全绿。
- [ ] 手动截图矩阵：13 种语言 × Windows/macOS 关键界面（工具栏、音频/串口/语言/布局 popover、错误横幅、粘贴浮层）。
- [ ] 完成标准：13 语言无重启切换并持久化；跟随系统语言生效；旧设置文件兼容；英文日志/CLI/JSON 无回归。（自动化测试已覆盖目录加载/回退/优先级/持久化/CLI 与日志回归；实际窗口内切换与重启保持仍待手动走查确认）

---

## 5. 测试矩阵（累计）

| 层级 | 对象 | 关键用例 | 执行环境 |
|---|---|---|---|
| 单元 | `i18n.rs` | 加载、回退、占位符、别名、系统探测、一致性、源码 key 扫描 | 所有平台 |
| 单元 | `preview_settings.rs` | `ui_language` 往返、旧文件兼容、非法值 sanitize | 所有平台 |
| 集成 | `tests/cli.rs` | `--language` 帮助、非法/缺值/组合退出码 2 | macOS/Windows |
| 单元 | `preview.rs` 辅助 | 枚举状态穷举 key、错误横幅/粘贴进度本地化渲染 | macOS/Windows |
| 集成 | `preview/screenshot.rs`（无窗口） | 真实渲染 `--preview` 界面为 PNG：13 语言 × 6 场景（主界面/音频/串口/语言/布局/粘贴）+ 5 语言（en/zh/ja/de/ru）× 7 状态（无设备/重连中/已断开/多设备下拉/USB Target/全屏工具栏/指针捕获），共 113 张；自动检查状态机与关键断言 | 所有平台（无需窗口/GL/硬件） |
| 手动 | UI 走查 | 真实窗口双平台走查：字体渲染、运行时切换持久化、错误横幅/禁用态/焦点/DPI | Windows/macOS |

---

## 6. 风险与缓解

| 风险 | 影响 | 缓解 |
|---|---|---|
| 系统字体路径/格式差异（TTC、缺字体） | CJK 显示豆腐块 | Phase 0A 双平台验证；候选列表逐个尝试；失败日志；必要时内置 Noto Sans SC 子集（评估体积） |
| 译文漂移/漏 key/占位符不一致 | 缺文案或格式错乱 | 源码 key 扫描 + key/占位符一致性测试作为 CI 门禁 |
| 长译文撑破工具栏/popover | 截断、重叠 | 译文精简、tooltip 承载长文本、Phase 3 截图走查 |
| Qt `.ts` 许可证（曾 AGPL vs MIT） | 合规风险 | 仓库已改为 AGPL-3.0，与 Qt 一致，风险消除；已按参考重译的部分保持不变 |
| 误翻日志/CLI/状态 `label()` | 破坏测试与机器可读接口 | `label()` 与日志保持英文，仅应用层增加本地化映射并加回归断言 |
| 复杂文字（阿拉伯/印地语） | epaint 不整形 | 明确列为非目标；语言清单对齐 Qt（不含这些语言） |

---

## 7. 进展与调研结论

### 调研结论（Phase 0 回填）

- 0A 字体渲染：egui/epaint 0.32.3 的 `FontData.index` 支持 `.ttc` 字体集合面索引；`preview_fonts.rs` 在 `PreviewApp::new` 中读取系统候选字体并追加到 `Proportional` 与 `Monospace` 字族末尾（`ctx.set_fonts`），不打包字体进二进制，缺失/失败仅记录日志。macOS 实测 `PingFang.ttc` 不存在时跳过，`Hiragino Sans GB.ttc`、`STHeiti Medium.ttc`、`AppleSDGothicNeo.ttc`、`Arial Unicode.ttf` 加载成功；单测 `has_glyphs` 覆盖 zh/ja/ko/ru/de/fr 样本（比例与等宽字族）。Windows 候选（`msyh.ttc`、`YuGothM.ttc`、`YuGothR.ttc`、`malgun.ttf`、`segoeui.ttf`、`arial.ttf`，经 `WINDIR\Fonts` 解析）已接入，真机渲染截图待走查。
- 0B 系统语言探测：采用 `sys-locale = "0.3.2"`（macOS `CFLocaleCopyPreferredLanguages`、Windows `GetUserPreferredUILanguages`、Unix 环境变量）；`i18n::system_language` 先按 `LC_ALL > LC_MESSAGES > LANG > LANGUAGE`（`LANGUAGE` 按 `:` 分割）解析环境变量，忽略 `C/POSIX/C.*`，再回退 `sys_locale::get_locales()`；`detect_system_language(env, system_locales)` 注入式可测。归一化测试覆盖大小写、`_`/`.`/`@`、`zh-Hans-CN`、`zh_CN.UTF-8`、`sv-SE`、`se`→`sv`。
- 0C 文案清单：`crates/app/locales/en.json` 与各语言目录现有 184 个 key（初版 173 个；后续键盘布局与串口重置新增 `toolbar.keyboard_layout_tip`、`popup.layout.title`、`popup.serial.layout`、`diagnostics.layout`、`paste.layout`、`layout.switched`、`popup.serial.reset`/`reset_tip`、`banner.serial_reset`、`serial.reset_done`、`error.serial_reset_ch9329_only` 共 11 个，13 种语言均已同步补齐），覆盖 `toolbar.*`、`status.*`、`state.session.*`、`state.error.*`、`state.pipeline.*`、`state.loopback.*`、`state.generation.*`、`popup.audio.*`、`popup.serial.*`、`popup.language.*`、`diagnostics.*`、`empty.*`、`banner.*`、`error.*`、`paste.*`、`overlay.*`、`input.policy.*`。日志、CLI/JSON、`--help` 与错误底层原文保持英文，不纳入 key；`CH9329`/`HDMI`/`Openterface`/机型名等品牌技术标识不翻译。

### 进展记录

- 2026-12-21：方案从合并版拆分为独立计划（界面多语言）。
- 2026-12-21：完成 Phase 0 调研与 Phase 1（en/zh）+ Phase 2 动态文案本地化。
  - 新增 `crates/app/src/i18n.rs`（`Language` 13 种、`LanguagePreference`、`normalize_locale`、`system_language`/`detect_system_language`、`resolve_language`、`Catalog::t/tf`、`interpolate`、`Language::available()` 按目录完整度动态列出菜单语言、key/占位符一致性测试与源码 key 扫描测试）。
  - 新增 `crates/app/locales/en.json`、`zh.json`（完整覆盖，含占位符）；新增 `crates/app/src/preview_fonts.rs` 系统字体回退与诊断日志。
  - `preview_settings.rs` 新增 `ui_language` 字段、sanitize 与兼容测试；`main.rs` 新增 `--language <auto|code>` 解析/校验/帮助（仅 `--preview` 有效，非法/缺值退出码 2 并列出支持代码）；`tests/cli.rs` 增加对应用例。
  - `preview.rs`：工具栏/音频与串口 popover/诊断栏/空状态/错误横幅/粘贴浮层/指针捕获提示全部本地化；工具栏新增语言按钮与语言 popup（跟随系统 + 本族语显示名列表，切换即时重绘并保存）；`session_state_text`/`error_class_text`/`pipeline_status_text`/`loopback_status_text`/`generation_text`/`localize_error`/`pointer_policy_text` 处理动态文案；`preview_theme.rs` 新增 `IconKind::Language` 地球图标。日志 `start` 行追加 `ui_language=<code>`，切换写 `ui language changed preference=... code=...`，字体报告写 `fonts loaded=[...] missing=[...] failed=[...]`。
  - 测试：`cargo test -p openterface-kvm-essential-app` 84 项单测（含多语言相关 29 项）+ 9 项 CLI 测试全通过，`cargo test --workspace` 全绿；`cargo clippy -p openterface-kvm-essential-app --all-targets` 本次改动无警告；本次改动文件 `rustfmt` 干净。
  - 待办：其余 11 种语言目录、Windows/macOS 手动界面走查与长文案适配（Phase 3）。
- 2026-12-21：完成 Phase 3 的目录补齐与自动化部分。
  - 新增 `crates/app/locales/ja.json`、`ko.json`、`de.json`、`fr.json`、`es.json`、`it.json`、`pt.json`、`ru.json`、`da.json`、`sv.json`、`ro.json`（各 184 个 key，完整覆盖 `en.json`，值非空且占位符集合一致；自行翻译，未复制 Qt `.ts`）。
  - `i18n.rs::raw_catalog()` 为全部 13 种语言增加 `include_str!` 分支；`Language::available()` 现返回全部 13 种语言，语言菜单与 `--language` 自动可选全部语言。
  - 测试：`chinese_catalog_is_complete` 扩展为 `every_catalog_is_complete_and_available`（13 种语言逐 key 完整、非空，`available() == Language::ALL`）；占位符一致性测试与源码 key 扫描继续通过。
  - `README.md` 更新完整 13 种语言列表；`docs/Openterface-KVM-Essential_Plan.md` 更新多语言 UI 状态。
  - 验证：`cargo test --workspace` 全绿（app 94 单测 + 10 CLI 测试）、`cargo fmt --check`、`cargo clippy -p openterface-kvm-essential-app --all-targets` 全绿。
  - 待人工：Windows/macOS 下 13 种语言真实窗口截图走查（字体无豆腐块、长文案无截断、运行时切换与重启持久化）。
- 2026-12-21：新增无窗口界面截图集成测试（Phase 3 自动化走查）。
  - 新增 `crates/app/src/preview/screenshot.rs`：构造真实 `PreviewApp` 与 `SessionOrchestrator`，用系统字体回退（`preview_fonts::install`）执行真实 egui 布局/绘制，再以软件光栅器复刻 `egui_glow` 预乘 sRGB 混合输出 PNG；全程不创建窗口/GL 上下文，不触碰串口、摄像头、音频（`cfg(test)` 后端钩子，poller 分离，测试期不写用户设置）。运行：`cargo test -p openterface-kvm-essential-app --bin openterface render_preview_ui_screenshots`（13 语言 × 6 场景 78 张）与 `render_preview_ui_state_screenshots`（en/zh/ja/de/ru × 7 状态 35 张），输出到 `<workspace>/target/ui-screenshots/{lang}_{scene}.png`（`target/` 已忽略，不入库）。
  - 状态测试经真实状态机驱动：`Discovering` 空状态、`Ready → Reconnecting(attempts 1/5) → Disconnected`（`max_reconnect_attempts` 耗尽 + Retry CTA）、多设备下拉、USB Target 切换、全屏覆盖工具栏、指针捕获胶囊；并把 `time += 1.0s` 跳过 egui `Area` 淡入（`Area` 首帧不产出几何，需先布局一帧再推进时间）后光栅化。
  - 走查发现并修复：
    1. 多设备下拉 + 长译文（ru/ja/de 等）时工具栏右侧信息溢出并覆盖左侧按钮：原可选信息块使用初始 `right_space` 阈值判断，未扣除已放置的右侧核心项和累计宽度；改为按 `ui.available_width()` 实时预算，新增 `preview_theme::two_line_info_width`/`two_line_info_button_width` 精确测量，空间不足时依次折叠/隐藏 HDMI 分辨率、串口信息或鼠标状态，并为紧凑显示器图标预留空间，保证任何语言都不重叠。
    2. 诊断底栏 `meta()` 在 es/it/pt/sv/da/ro 等长译文下按字符竖排溢出：改为单一 `Label` + 混合字体 `LayoutJob`（faint 比例字体标签 + 等宽着色值），整体换行；去掉 diagnostics 行内重复 `separator`。
    3. 无设备空状态的非英文界面仍显示 `NoDevice.png` 内置英文文案：位图仅在 `En` 使用，其他语言走本地化 `empty.*` 覆盖层。
  - 目视走查结论：13 语言主界面与 5 种 popup/paste 面板均无豆腐块、无截断/溢出；新增 35 张状态截图（含空状态/重连/断开横幅、设备下拉、USB Target、全屏工具栏、指针捕获胶囊）底栏/工具栏/横幅均在界内。仍在真实窗口待人工走查：双平台字体与 DPI、音频不可用禁用态、错误横幅（`serial_baud_error`/`paste_error`/`device_select_error`）、`notice` 胶囊、全屏工具栏自动隐藏等。

---

## 8. 待确认事项

1. **DT1 译文许可**：Qt `.ts` 译文是否可复用进本仓库？—— 仓库已改为 AGPL-3.0，与 `Openterface_QT` 一致，许可上已无障碍；此前落地的译文按参考重译保持不变。
2. **DT2 语言范围**：是否按「先 en + zh，再补 11 种」推进；是否需要区分繁体中文（Qt 仅 `zh`）？—— Phase 1 先落地 `en` + `zh`（简体）；其余 11 种留待 Phase 3，暂不区分繁体。
3. **DT3 依赖**：系统语言探测是否接受小依赖 `sys-locale`，还是仅用现有 `windows` crate + macOS 原生/环境变量实现？—— 已采纳 `sys-locale = "0.3.2"` 加入 `crates/app/Cargo.toml`，并保留环境变量优先覆盖。
