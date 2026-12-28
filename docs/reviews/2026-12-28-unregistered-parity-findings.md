# 未登记 parity 差异审计与处置（2026-12-28）

> 范围：`docs/reviews/2026-12-25-parity-audit.md` 之后新增的只读审计（UI 25 项、后端 13 项、依赖审计补充）。
> 处置：已修复项与未修复/保留项全部登记 `docs/parity/README.md` P-255～P-294；编号只追加。
> 本文只做追溯索引，详细原因、证据与签收状态见 parity 台账。

## 1. 已修复（待 P6 签收）

| parity | 内容 | 提交 |
|---|---|---|
| P-281 | 矩阵码模板 `charSet` 传递及 Java 字符集别名归一 | `fix(print): honor template charset for matrix barcodes` |
| P-282 | 数据库名兼容源并保留路径防穿越 | `fix(db): allow existing database names while blocking path traversal` |
| P-283 | 模板规则/关联供应商/供应商导入仅更新变化行审计列 | `fix(core): keep audit columns for unchanged child rows` |
| P-284 | `app.license.*` 授权策略读取（YAML 容错保留） | `fix(config): honor license policy keys from external config` |
| P-285 | 识别中心已渲染字段行不随字典增删/重排 | `fix(ocr): keep rendered field rows when field dictionary changes` |
| P-286 | JSON URL 严格校验（无 authority/反斜杠） | `fix(designer): reject malformed JSON URLs like source` |
| P-287 | CodeSoft COM 调用改为 METHOD\|PROPERTYGET 语义 | `fix(print): align codesoft invoke dispatch flags with source` |
| P-255 | 搜索弹窗空关键字不出结果、底部「关闭」 | `fix(ui): align startup and shell keyboard interactions` |
| P-258 | 数据库配置页输入框 Enter 提交 | 同上 |
| P-259 | 开发者页首输入框聚焦、空密码提示 | 同上 |
| P-260 | 关闭行为弹窗始终三项、托盘不可用回退 | 同上 |
| P-263 | 启动页过期试用不再显示倒计时 | 同上 |
| P-264 | 关联供应商下拉失焦精确回填 | `fix(ui): match supplier blur selection and center-anchored preview zoom` |
| P-265 | 图片预览以视口中心缩放 | 同上 |
| P-273 | 设计器属性面板保持展开分类 | `fix(designer): keep property group expansion across selection` |
| P-278 | 规则工作台确认警示区可滚动 | `fix(rulegen): make confirm warnings scrollable` |
| P-291 | 发现启动回滚清空注册表 | `fix(discovery): clear peer registry on start rollback` |
| P-294 | 标题栏窗口按钮键盘可达（P-86 部分收敛） | `fix(ui): align startup and shell keyboard interactions` |

## 2. 保留/未修复（待 P6 签收）

| parity | 内容 | 原因摘要 |
|---|---|---|
| P-256 | 导航树方向键与登录后聚焦 | Slint 导航列表焦点模型未建 |
| P-257 | JavaFX 默认按钮 Enter 语义 | Slint 无默认按钮机制，需 DialogHost 统一拦截 |
| P-261 | Ctrl+W 仅截当前页 | Slint 快照仅整窗，需内容区裁剪/离屏渲染 |
| P-262 | 用户 Popover Esc/键盘遍历 | 浮层焦点管理缺失 |
| P-266 | 可搜索下拉清空收起 | 控件交互差异 |
| P-267 | 导入中禁用按钮 | 页面未暴露 importing 状态 |
| P-268 | 查看→编辑必填校验 | Rust 保持更严格校验，待决策是否复刻源缺陷 |
| P-269 | 详情参考图缺失入口 | 呈现差异 |
| P-270 | 识别号点击复制 | 仅旁侧按钮 |
| P-271 | 数据库查询异步加载 | Rust 有意改进 |
| P-272 | 关闭行为未设置保存清键+提示 | 下拉占位不可选 |
| P-274 | 打印机查询表排序/选中/滚动 | 未接入表格组件能力 |
| P-275 | 文件弹窗只读引擎字段 Tab | 焦点策略差异 |
| P-276 | 缩放手柄方向光标 | Slint 光标缺失 |
| P-277 | 工作台控制字符/换行显示 | 等宽命中盒需联动改造 |
| P-279 | 二级弹窗焦点/Esc 归属 | Slint 二级层差异 |
| P-280 | 工作台替换规则草稿时序 | 代码路径应先失焦提交，待真机验证 |
| P-288 | 供应商物料额外校验 | Rust 更严格且与规格一致 |
| P-289 | 登录系统错误文案 | 需区分 Business/Internal |
| P-290 | 应用名称未全量透传 | 配置透传缺失 |
| P-284 | YAML 损坏回退默认 | 桌面端容错保留，源 Spring 启动失败 |
| P-292/P-293 | image 特性扩大、依赖收敛 | 构建体积/可复现性维护项 |

## 3. 第二轮 UI 收尾（2026-12-28 续）

已修复并更新 parity：P-256（导航键盘）、P-259（返回登录保留凭据）、P-261（截图裁剪）、P-262（Popover Esc/焦点）、P-266（空查询收起）、P-267（导入禁用）、P-269（详情参考图链接）、P-270（识别号点击复制）、P-272（未设置关闭行为清键）、P-275（文件弹窗 Tab）、P-276（缩放光标）、P-277（控制字符转义，换行拆行残差）、P-294（主题点击即应用、搜索/主题/诊断 Tab 圈闭）、P-94（参考图缺失 Error）、P-274（表头排序/行选中，滚动条视觉残差）。

第三轮 UI 残差收尾（2026-12-28 续）：P-257 经 JavaFX 26 `ButtonBehavior` 源码核实与 Rust 一致；P-273 属性面板滚动偏移已保持；P-274 自绘滚动条拖动补全；P-279 测试弹窗初始焦点已留工作台；P-280 替换规则显式 flush 已补；P-259 手势改为相邻点击间隔判定并保留凭据。

第四轮 UI 残差收尾（2026-12-28 续）：P-279 确认/格式模板弹窗 Esc 已改为工作台取消链，取消放弃后恢复原二级弹窗；P-255 搜索输入框 Enter 不再直接打开，结果列表获得焦点后 Enter 打开；P-294 启动页 Tab 焦点陷阱、Inter 全字重打包、主题弹窗界面缩放档位、`Theme.on-primary/scrim` 令牌替换组件硬编码均已落地。

第五轮 UI 残差收尾（2026-12-28 续）：P-277 已按 `\n` 拆行渲染，换行不占字符单元、空行保留行高，行内 y 命中与可变行高跨行拖选已对齐；P-259 已改为 Win32 子类化窗口级鼠标释放捕获（同键配对、真实释放时刻），登录页轮询消费并在离开登录页时清空序列。

第六轮 UI 残差收尾（2026-12-28 续）：P-86 的 `Theme.spacing-*` 间距令牌已补齐（13 档，Rust 按 UI 缩放折算注入），全部 `spacing`/`padding` 字面量已替换为令牌，UI 中无残留字面量。仍待 P6：P-258/268/271 保留差异。

## 4. 未闭环的总体验证缺口

- `pdfium.dll` 缺失导致 PDF 源打印成功路径仍按 SKIP（P-120）。
- P5 人工清单（BarTender/CodeSoft/WebView2/双机发现/工作台 GUI）仍无执行记录。
- P4/P5 登录后真实 GUI 点击流尚未自动化或人工签收。
- P-90 OCR/正则 Java 差分夹具仍未补。
