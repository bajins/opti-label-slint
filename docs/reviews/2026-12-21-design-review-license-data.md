# 设计审核报告 — 授权/启动安全/数据模型（子 Agent 独立审核）

> 只读审核。结论：修改后批准。

## 已核对通过
AES 密钥串 SHA-256=02f248…、公钥 4×98=392/SPKI DER 294B 与 S01 完全一致、GCM 布局 IV12||ct||tag16、签名对象为明文 dataStr 的 UTF-8、expiresAt=epoch 秒 UTC 且 now(UTC).isAfter、cachedValid true/false 均缓存而文件缺失不缓存、activateLicense 原样写盘、Trial 30 天/首启写 firstInstall/粘性回拨、unknown-cpu Golden=15ca…、.dbpass v2+旧 ECB、单实例文件锁+端口双通道及 IO 降级、BaseEntity 6 列、OcrLabelSupMtrl 唯一确为 (sup_id,sup_mtrl_code)、ocr_log.ocr_no 无唯一、LicenseInfo 唯一机器指纹、Role/LicenseStatus/LogStatus/OcrEngineType 名称。

## Blocker

- **B1 签发私钥已在 Git 中被跟踪，设计与规格没有托管/隔离/轮换约束。** `E:\projects\opti-label\license-keypair\private-key.pem` 出现在 `git ls-files`，`git check-ignore` 返回 NOT IGNORED；DES 只写"读取 license-keypair/"，打包计划未定义白名单。影响：任何拿到源仓库的人都能签发任意 .lic；若照规格把 keypair 复制进新仓库或混入发布包，授权体系失效。**修正**：写死"keypair 不进新库/构建目录/发布包"（.gitignore、workspace default-members 排除 issuer、打包仅 ol-app.exe+data 模板+assets）；私钥只存离线签发机/CI secret；issuer 校验公钥等于主程序内嵌公钥；评估该 key 是否外流，外流则轮换并重签存量（需用户接受旧 .lic 失效）。

## Major

- **M1 AppContext 构造即建 r2d2 池，早于许可证/数据库判定**，与源项目懒加载相反（`DatabaseConfig.java:13-28` 懒加载，`DatabaseManager.java:8-18,63-82`）。首次/无 .dbpass 时池构建失败，走不到许可激活/数据库配置页。**修正**：AppContext 持 DbProvider/OnceCell，仅在 .dbpass 解密且 DB 文件确认后初始化；许可/DB 配置路径禁止触库；加空 data 目录启动集成测试。
- **M2 运行期到期强制锁定未进设计**：原实现的锁定挂在标题栏倒计时（`HeaderBarConfigurator.java:275-281,394-421` 登录时仅 `isLicenseExpiringSoon()` 才创建倒计时；`OptiLabelApp.java:663-667,693-702` invalidateCache/清会话/停监控/回激活页）。长期驻留时可能永不重验。**修正**：独立低频守卫（30–60s 重验 isValid/expiresAt，执行同一锁定动作）+ 跨过期点用例；若严格对齐原版则该缺口写入 `docs/parity` 经用户签收。
- **M3 OSHI Windows 指纹映射不完整，S01 的"bios null→''"与真实 OSHI 不符。** 证据：`WindowsComputerSystem.java:83-112`（系统序列号=Win32_ComputerSystemProduct.IdentifyingNumber，空则回退 Win32_BIOS.SerialNumber）；`WindowsFirmware.java:66-82` 与 `ParseUtil.java:1943-1945`（空值被替换为字符串 `"unknown"`，不是 null）；`WindowsHWDiskStoreFFM.java:108-113` 与 `ParseUtil.java:502-523`（磁盘 SerialNumber 先做 hexStringToString）；`AbstractNetworkIF.java:144-196`（JDK NetworkInterface 顺序、过滤 hardwareAddress=null）；`WindowsCentralProcessor.java:197-203`（ProcessorId 全 '0' 视为空）。**修正**：把精确管线写进 S01 §4/DES 7.1，Rust 采集器逐项复刻并做 Java/Rust 同机差分测试（含空 BIOS、hex 序列号、多网卡 VM）。
- **M4 试用可被"删数据库→重跑数据库配置"重置。** `DbInitChecker.java:221-239`（saveDbConfig 把 now 写入 firstInstallDate/lastBootTime）、`DatabaseSetupView.java:212-228`。**修正**：在 S01 明确记录该覆盖为已知弱点，或改为保留已存在的较早 firstInstallDate（改源行为需用户确认）；加"删库后试用不重置"用例。
- **M5 数据库就绪判定与 SQLCipher 规格缺失**：只判"文件存在 + .dbpass 可解密"，未真正打开/校验 DB；未定义 foreign_keys、错钥/损坏分支、cipher 参数。SQLite 默认 foreign_keys=OFF。**修正**：启动实际 `PRAGMA key`+`SELECT count(*) FROM sqlite_master`（或 integrity_check）；按缺失/错钥/损坏三态分流并提供重置入口；每连接 `PRAGMA foreign_keys=ON`；固定 SQLCipher 版本与 cipher 参数、口令用参数绑定；安全章节声明本地密钥可提取的边界。
- **M6 数据库初始化非原子**：先写 .dbpass，再建迁移/管理员，失败后可能"有库无管理员"（`DatabaseSetupView.java:212-228,240-243`）。**修正**：建库+迁移+建管理员+校验启用 ADMIN 数全部成功后最后原子写 .dbpass；失败回滚半成品；启动发现无启用 ADMIN 时强制回初始化/修复入口；加故障注入测试。
- **M7 dbName 与数据库文件路径自相矛盾**：DES 6.1 固定 `data/optilabel.db` vs DES 7.1 `dbName` 映射；源 `DatabaseConfig.java:90-92` 用 `{dbName}` 而 `DbInitChecker.java:55,95-97` 检查固定 `optilabel.mv.db`。**修正**：定义单一规则（冷启动无 .dbpass→配置页；有则按净化后的 dbName 映射 `data/{dbName}.db`；dbName 白名单 `[A-Za-z0-9_-]` 防穿越），差异记入 parity。
- **M8 "时间统一存 TEXT(YYYY-MM-DD HH:MM:SS)"与 .dbpass/system_config 的 LocalDateTime.toString() 冲突**：`firstInstallDate/lastBootTime/first_install_date/last_boot_time` 实际是 ISO 本地时间（秒可省略、可带 1–9 位小数，如 `2026-12-21T10:15`）。**修正**：区分表时间列与授权时间键两类格式；后者必须兼容 Java LocalDateTime ISO，加 Golden 向量（无秒、3/6/9 位小数）。
- **M9 开发者界面的认证与暴露面未进 S01/设计**：`DeveloperView.java:31-33,121-124`（密码=deriveKey().substring(0,8)）；`LoginView.java:36-39,190-199`（Ctrl+F1/右右左右，仅登录页）。**修正**：入口手势、密码派生、显示字段（dbName/dbUser/dbPassword/filePassword/SQLite 路径）、仅登录页挂载写进 S01 §9 与 DES 6.1；明确"混淆非安全边界"。
- **M10 签发器缺钥时自动生成新密钥对，且不校验新公钥是否等于主程序内嵌公钥**（`LicenseGenerator.java:187-201,253-261`）。**修正**：issuer 改为显式 init/generate；generate 缺 keypair 直接失败；签发前断言 public-key.pem 与主程序编译期公钥一致；生成后自验签一次。
- **M11 SQLite 外键/级联语义未定义**：`OcrLabelTpl.java:105-121`（rules/sups cascade=ALL+orphanRemoval 靠 JPA）、`OcrLabelTplSup.java:26-44`（仅 FK）。**修正**：DDL 明确 tpl→rules/sups ON DELETE CASCADE，sup→子表 RESTRICT 或服务层清理；逐连接开 foreign_keys；为删除模板/供应商/字段引用补集成测试。

## Minor

- m1 S01 "expiresAt 非数值→null"不准确：Jackson asLong 对数字字符串解析、非数字文本回退 0（1970→过期），只有缺失/null 才 NPE→null（`LicenseValidator.java:630-637`）。Rust 需复刻强制转换并补用例。
- m2 Java Base64.getDecoder() 接受无 '=' 末段；Rust base64::STANDARD 要求规范填充。应 `DecodePaddingMode::Indifferent`、仍拒绝内部空白，补无填充 .lic/指纹用例。
- m3 Java trim 只去 <=U+0020，Rust trim 会去 NBSP/全角空格；Java toLowerCase 受默认 Locale 影响。实现 ASCII trim + ASCII/ROOT lowercase，补用例。
- m4 单实例端口来源漏了内置 application.yml 层（系统属性 > data/optilabel.yml > 内置 application.yml > 8080）；Java ServerSocket(-1) 抛 IllegalArgumentException；Rust 校验 1..65535 且探测绑定与 axum 一致（0.0.0.0）。
- m5 getTrialRemainingDays/getTrialExpiry 只检查 sticky 的 clockRollbackDetected；LicenseActivationView 先算文案后调 isTrialActive 才置标志，首屏可能显示"试用期已过期"而非"检测到系统时间异常"。
- m6 SQLite INTEGER PRIMARY KEY 复用已删除最大 rowid，与 JPA IDENTITY + @OrderBy("id ASC") 顺序语义不同；用 AUTOINCREMENT。
- m7 MachineFingerprintTest 的 UNKNOWN_FINGERPRINT_B64 中 bios=sha256("||") 与已修复代码不一致；移植 Golden 按 sha256("unknown-bios") 重生成。
- m8 DES 7.1 未声明 maxInstances/license_info 为不消费字段。
- m9 Rust 无 ProGuard；安全章节明确"签名只防伪造授权文件，不防本地 patch"。
