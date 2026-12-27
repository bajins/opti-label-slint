# P5 规则合成/回显 Java Golden 夹具

本目录保存 P5 Task 7（规则合成与回显算法）的 **Java 实测夹具**：全部由源 Java 项目
`E:\projects\opti-label` 未混淆的 `target\classes` 直接调用 `RegexComposer`、
`QrTemplateComposer`、`IgnoredRangeReverter` 与 `WorkbenchModel` 公开入口计算产生，
不在仓库内手写期望输出。源项目只读：生成脚本不写入源项目任何文件，并在运行前后
断言 `git status` 完全一致。

## 目录结构

| 路径 | 内容 |
| --- | --- |
| `cases.json` | 输入用例（行轨/码轨文本、标记区间、忽略区间、回显正则、模型操作序列），每行一个紧凑 JSON 对象 |
| `golden.json` | 与 `cases.json` 同 `id` 的源实现期望值（合成正则、捕获组数、片段、反解区间、命中数、主规则） |
| `MANIFEST.sha256` | 上述两个 JSON 的 SHA256（小写十六进制），行格式 `<sha256>  <相对路径>`，按路径排序、LF 换行 |

仓库根 `.gitattributes` 将 `crates/ol-ocr/tests/fixtures/rulegen/**` 标记为 `-text`，
防止 Git 换行转换破坏字节基线。两个 JSON 均为逐行紧凑对象数组 + 末尾 LF。

## 用例类别（`kind`）

| kind | 输入字段 | 期望字段 | 说明 |
| --- | --- | --- | --- |
| `regex` | `line`、`marks`（`[start,end,name,tier]`）、`folds`（`[start,end]`） | `regex`、`group_count` | 行轨 `RegexComposer.composeNamedRanges(line, marks, folds)` |
| `qr` | `content`、`ranges`（`[start,end,text,name,tier]`，name/tier 可 null）、`folds` | `regex`、`fragments`（`[text,group_no,start,end]`） | 码轨 `QrTemplateComposer.composeTemplateRanges(content, ranges, folds)` |
| `revert` | `regex`、`text` | `ranges`（`[start,end]`） | `IgnoredRangeReverter.revert(regex, text)`（UTF-16 偏移） |
| `count` | `regex`、`contents` | `hits`（`-1` = 正则非法） | `QrTemplateComposer.countQrHits` |
| `extract` | `regex`、`content` | `groups` | `QrTemplateComposer.extractGroups` |
| `model` | `lines`、`line_segments`、`line_ignored`、`line_manual_rules`、`anchor_mode`、`ocr_manual_rule`、`qr_contents`、`qr_segments`、`qr_ignored`、`qr_manual_rule` | `line_rules`、`auto_line_rules`、`ocr_master_rule`、`auto_ocr_master_rule`、`qr_master_rule`、`auto_qr_master_rule`、`qr_hit_count` | 以固定顺序重放模型操作后读取 `composeLine`/`autoLineRule`/`composeOcrMasterRule`/`autoOcrMasterRule`/`composeQrMasterRule`/`autoQrMasterRule`/`qrMasterRuleHitCount` |

- 所有文本偏移均为 **UTF-16 码元**（对齐 Java `String.length/substring` 与模型偏移口径）。
- `tier` 取值 `UNRESTRICTED`/`NUMERIC`/`ALPHANUMERIC`；`qr` 区间 `name`/`tier` 为 null 时
  源实现输出数字捕获组/不限档位，Rust 端口以 `None`/`Unrestricted` 对应。
- `model` 中未提供的可选字段按 null/空列表/`false` 处理。

## 来源与版本

- 生成日期：2026-12-27。
- 源项目构建产物为 2026-12-19 的同一次 `mvn` 构建：脚本只读 `target\classes`
  （未混淆应用类）与 fat jar 内的依赖（`BOOT-INF/lib`，137 个 jar），不读取
  `BOOT-INF/classes`（部分已混淆，不可用）。

| 产物 | 路径（源项目内） | SHA256 |
| --- | --- | --- |
| fat jar | `target\opti-label-1.0.0-shaded.jar`（220,500,004 B） | `aef88bef77b9699b1f84b5be62acc3d9621cf02f29420cb738eaa98149225bcf` |
| `util/regex` 类目录（文件清单按名称排序后逐文件哈希再接续哈希） | `target\classes\com\bajins\optilabel\util\regex` | `bb8cd8e1ba80eb4ab2fc362bec275201567a630acab3b1d9a01949bb6aeecd61` |

- JDK：`javac 25.0.5.1` / `java 25.0.5.1`（LTS）。
- 生成器：`tools/java-golden/RuleGenGoldenGen.java`（默认包，UTF-8，中文注释）。
- 生成脚本：`scripts/gen-p5-goldens.ps1`（Windows PowerShell 5.1 兼容）。

## 生成与校验

```powershell
# 生成（写入本目录，保留 README/MANIFEST，重建 MANIFEST.sha256）
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/gen-p5-goldens.ps1

# 只校验（不改写仓库文件）：两次运行输出一致 + 与仓库 cases/golden/MANIFEST 一致
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/gen-p5-goldens.ps1 -Verify
```

脚本从 fat jar 解压依赖到 `%TEMP%\ol-p5-golden-<pid>`，编译并运行生成器两次，
比较两次输出树哈希；生成模式下先清理旧夹具（保留 `README.md`/`MANIFEST.sha256`），
再复制结果并写入按路径排序的 MANIFEST；最后断言源项目 `git status` 前后一致。

## 与 Rust 端口的关系

`crates/ol-ocr/tests/rulegen_golden.rs` 按 `id` 合并 `cases.json`/`golden.json` 并逐项
重放：`regex`/`qr`/`revert` 直接调用 `ol_ocr::rulegen` 的合成/反解函数；`model` 用例按
相同顺序操作 `WorkbenchModel` 后读取同一组入口。任何与 Java 输出的差异都视为端口
缺陷（除非已登记差异清单并说明原因）。
