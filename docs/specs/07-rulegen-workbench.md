# 从图生成规则工作台规格（rulegen）

> 来源：设计审核 UI B3 / OCR M6 修订。源实现参考：`view/page/ocr/rulegen/RuleGenWorkbenchDialog.java` 及同包对话框、`util/regex/`（WorkbenchModel、QrTemplateComposer、RegexComposer、IgnoredRangeReverter、ValueTier、ConfirmCollector、FoldedRange、SegmentComposeSupport）。算法逐字段以源文件与 Java 测试为准；本规格定义 Rust 侧组件划分、状态机、交互与测试策略。

## 1. 模块划分

- **运行时共享（`ol-core::qrtext`，P2 起）**：
  - `sanitize_qr_content(&str) -> String`（QrTemplateComposer.sanitizeQrContent 的不可见字符剥离语义，见 04 §4）
  - `escape_control_for_display(&str) -> String` / `unescape_control_from_display(&str) -> String`（`\x{XX}` 显示层转义；识别中心二维码框与日志详情使用）
  - 这部分是 OCR 管线（SANITIZE 模式）与 UI 的运行时依赖，不得延后到工作台阶段。
- **工作台算法（`ol-ocr::rulegen`，P5）**：
  - `WorkbenchModel`：行轨（OCR 文本行）与码轨（二维码内容，含手工输入/编辑/删除多码）两区；段模型（文本段：字段绑定/值档位/提取引用/替换规则/忽略通配；码段：动态区间/忽略区间/折叠区间）；字段序号与组名全局重排；行合成（RegexComposer）与主表码合成（QrTemplateComposer.composeTemplateRanges）；手改锁优先、回落规则；回显（reproduceSegment / reproduceIgnoredRange / IgnoredRangeReverter）互斥。
  - `ConfirmCollector`：确认计划（新规则列表 + 双主规则回填/清除意图），冲突/覆盖统计。
  - `ValueTier`：码段字符档位（数字/字母/混合等，由源枚举对齐）。
- **UI（`ol-app`，P5）**：全幅 90% 弹窗「从图生成 · 规则配置」，左侧图片/行与二维码标记画布，右侧文本轨/码轨 Tab，底部操作栏。**文本行坐标与命中测试由 Rust 模型提供（行框/字符偏移），Slint 只绘制高亮/色块覆盖层并回传像素坐标**。

## 2. 弹窗打开与输入

- 入参：模板编码（以详情页编码输入框为准，空回退实体）、图片路径（暂存文件优先）、存量基准（详情页内存中的规则列表 + 双主规则，空集/空串为有效基准）、净化策略下拉当前值（即时写回 workingTemplate 内存）、`viewOnly = (详情页模式==VIEW)`。
- 打开即后台 OCR（复用引擎与净化策略），对识别结果建 `WorkbenchModel`；识别期间显示加载态；识别失败展示错误并允许重试；参考图按钮可叠层预览（ImagePreviewDialog）。
- 静态识别缓存：同一图片+净化策略复用上次 OCR 结果（缓存键 = 路径 + 文件大小 + mtime + 策略）。

## 3. 工作台交互（对齐源）

- 文本轨：拖选连续文本（行内/跨行）；“锚点模式”标注字段值；同段复制；清除标记；忽略未标；追加/删除字段绑定；值档位与提取引用选择；替换规则编辑；主规则手改输入 + 「恢复」按钮（回到自动合成）；忽略通配区间标记。
- 码轨：手动输入/编辑/删除多个二维码内容（`QrContentInputDialog`）；拖选动态区间；忽略区间；折叠/嵌套段（FoldedRange）；双击色块取消；同段复制；字符档位显示。
- 段色块叠加在文本/二维码内容上；色块点击选中，双击取消；`SegmentSelectText` 控件语义（文本范围不可编辑，仅选择与高亮）。
- 二级弹窗：`RuleGenTestDialog`（用当前合成规则对 OCR 文本/二维码做回测，显示命中与提取结果）、`EscapeTemplateDialog`（替换规则模板选择/插入 `@date:` 指令）、`ConfirmResultDialog`（可编辑计划：双主规则 + 四列规则行 + 异常警示，不显示统计条数，确认后回填）、`QrContentInputDialog`。
- 底部操作栏：从左到右 `测试`、`确认`、`取消`；`恢复` 位于各主规则输入行尾，`添加` 位于码内容区右上（无码卡且非识别中显示）；`viewOnly` 时仅 `测试` + `关闭`，其余全部禁用或隐藏。
- 关闭/ESC/取消：有未保存改动时确认放弃；无改动直接关闭。
- 二进制/源码中每个按钮的准确启用条件与文案以 `RuleGenWorkbenchDialog.java` 为准（实现前逐函数核对）。

## 4. 确认与回填（applyPlan）

- 确认时 `ConfirmCollector` 汇总 `ConfirmPlan`（新规则列表 + `ocrMatchRule`/`qrcodeMatchRule` 回填或清除意图）；确认弹窗展示可编辑计划（不显示统计条数）。
- 回填详情页内存：
  - 按 `targetField` 字段级覆盖：`ocrExpression` 非空覆盖；`qrcodeExpression` 非空覆盖；`escapeExpression` 非空覆盖；
  - 新字段新增规则；未生成的字段保留；备注保留；
  - 回填双主规则（`ocrMatchRule`/`qrcodeMatchRule`），重算引用校验并逐条 warning；
  - 置 dirty = true；toast `已生成/覆盖 N 条规则并回填主规则,尚未保存,请点击「保存」生效`；滚动、选中并闪烁首个变更行；
  - **不落库**，须用户在详情页点「保存」才持久化。
- 净化策略下拉的变化即时写回 `workingTemplate`。

## 5. 合成/回显算法（以源为准，已由 Golden 覆盖）

- `QrTemplateComposer.composeTemplateRanges(qrContent, ranges, foldedRanges)`：未划选字符逐字符字面转义；动态标记区间折叠非捕获惰性 `(?:.*?)`；嵌套段命名组/前瞻（`(?=(?<name>...))` 由 PCRE2 兼容层支持，见 05）；部分重叠且互不包含的段降级为前瞻命名组（零宽保留全部交叠段，起点较早者为主流捕获组）——源 Java 实测与 Golden 均如此，「部分重叠跳过」系旧描述已订正；控制字符 `\x{XX}` 转义；全码回测 `countQrHits` 命中 >1 歧义警示。
- `RegexComposer`：行轨文本正则合成（字面转义 + 动态捕获组）。
- `IgnoredRangeReverter`：回显反解（正则白名单通配 → 匹配动态区间）。
- `ValueTier` / `SegmentComposeSupport` / `FoldedRange`：档位与段合成辅助。

## 6. 测试策略

- 纯算法单测 + Golden（Java 生成语料提交为 fixtures）：compose/reproduce 往返、字面转义、折叠嵌套、忽略区间、手改锁、字段重排、ConfirmPlan 合并、control-escape 往返。合成/回显 Golden 位于 `crates/ol-ocr/tests/fixtures/rulegen`（`scripts/gen-p5-goldens.ps1` 生成与 `-Verify`，用例见 `tools/java-golden/RuleGenGoldenGen.java`）。
- **不移植 JavaFX probe 测试**；UI 交互以 Rust 模型单测 + 手动/Slint 冒烟覆盖。
- 运行时 `sanitize_qr_content`/escape/unescape 的 Golden 纳入 OCR 管线测试（P2）。

## 7. P5 实现与测试索引（2026-12-27）

- **算法层 `ol-ocr::rulegen`**：`model`（`WorkbenchModel`/`LineTrack`/`QrTrack`/`TextLine`/快照）、`segment`（`SegmentEntry`/`FoldedRange`/UTF-16 区间运算）、`tier`（`ValueTier`）、`confirm`（`ConfirmCollector`/`ConfirmPlan`/`RuleBase`/`apply_to`/`master_rule_plan_from_edit`）、`compose_support`（区间分类/折叠/归并）、`regex_compose`（行轨）、`qr_compose`（码轨/`count_qr_hits`/`extract_groups`/净化）、`revert`（忽略通配反解）、`master`（`compose_line`/`compose_ocr_master_rule`/`compose_qr_master_rule`/`qr_master_rule_hit_count`）。回显注册在模型层：`reproduce_segment`/`reproduce_ignored_range`；源码中不存在 `reproduceDynamicRange`，等价链路为 `revert_ignored_ranges` + `reproduce_ignored_range`（P-250）。
- **应用层 `ol-app::pages::rulegen`**：`RuleGenOpenInput`/`open_input_from_draft`（编码输入框优先、暂存图优先、净化策略取草稿当前值、viewOnly=VIEW）；`OcrPipeline::recognize_for_workbench` 识别与进程级 LRU 8 静态缓存（键=路径+文件大小+mtime+策略，双轨成功才写、关闭后迟到结果仍写）；`reproduce_existing`（双主规则手改锁、严格/锚点按行反解命名组、`$n`/`$组名` 原形态回显、忽略通配反解）与 `resync_line_marks`/`resync_qr_marks`（手改后反解重建、数字组/未命中/非法/锚点片段警示）；拖选/忽略/折叠/复制/双击取消、字段/档位/替换规则、二维码增改删与多码切换；测试弹窗（300ms 防抖/失焦回测、✓ 命中）、格式转换模板、确认结果弹窗（最大 1040px、随父宽自适应；源固定 960px，见 P-252；双主规则 + 四列规则行 + 异常警示，**不显示新增/覆盖/冲突统计条数**，footer「返回 / 确认」）、二维码内容输入（显示转义预填→还原→净化→空白拒绝）。回填 `apply_plan_to_draft` 基于 `ConfirmPlan::apply_to`：字段级非空覆盖、新字段新增、未生成字段与备注保留、双主规则回填/清除、引用失配逐条告警、dirty=true、toast 与首个变更行滚动/双脉冲（0/400/650/1050ms），**不落库**。
- **UI**：`ui/dialogs/rulegen_workbench_dialog.slint`（全幅 90%、参考图画布叠层、文本轨/码轨、二级消息层）与 `rulegen_test_dialog.slint`/`rulegen_escape_template_dialog.slint`/`rulegen_confirm_dialog.slint`/`rulegen_qr_content_dialog.slint`；入口在 `pages/label_tpl.rs`（VIEW 只读打开、防重入），P-17 占位已删除。footer 编辑态「测试 / 确认 / 取消」、查看态「测试 / 关闭」；初始焦点编辑「确认」、查看「测试」；二级弹窗关闭经 `focus-seq` 归还工作台焦点（P-253/P-254）。
- **确认弹窗主规则语义（源实测）**：`initialMasterRule(plan, existing)` 在计划新值为 `null`（清除意图）时回落存量值；清除由用户把输入框清空后确认，`buildMasterPlan`（Rust `master_rule_plan_from_edit`）生成 `(旧值, None)`；输入等于打开时工作台值原样透传（即使与存量相同），否则与存量相同不回填。空白规则单元格折叠为保留存量（`PlannedRule::merge_editable` + `apply_to`）。
- **测试**：`crates/ol-ocr/tests/rulegen_golden.rs` 逐条重放 **121** 例 Java Golden（`scripts/gen-p5-goldens.ps1 -Verify` 输出 `VERIFY PASS`，源项目只读）；`crates/ol-ocr/tests/rulegen_acceptance.rs` 覆盖 OCR 块标记→双主规则→全新模型回显往返、二维码嵌套/部分重叠/折叠反解往返、ConfirmCollector→ConfirmPlan→apply_to 端到端；`ol-ocr` 模块内联测试与 `ol-app::pages::rulegen` 38 项控制器测试覆盖打开/缓存/回显/回填/焦点；GUI 交互步骤见 `docs/p5-manual-verification-checklist.md`。
- **2026-12-28 补充**：确认结果弹窗警示区改为可滚动（最高 120px，P-278）；文本/码内容条按 `\n` 拆行渲染（换行符不占字符单元、空行保留行高），不可见格式字符显示为 `\x{XX}`、按转义文本字符数计算等宽命中宽度，行内 y 命中与可变行高跨行拖选已对齐（P-277）；替换规则在底部测试/确认与段「模板」动作前显式 flush 草稿（P-280）；测试二级弹窗初始焦点留在工作台；确认/格式模板弹窗 Esc 走工作台取消链，未保存时先弹放弃确认，取消放弃后恢复原二级弹窗（P-279）。
