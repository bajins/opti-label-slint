# 授权与启动安全子系统实现规格（源自 E:\projects\opti-label 源码分析）

> **审核修订（2026-12-21，优先于下文）**
> - **私钥隔离（用户决策）**：沿用现有密钥对；`license-keypair/private-key.pem` **不进新仓库、不进构建目录、不进发布包**（.gitignore + 打包白名单）；issuer 独立二进制、不随主程序发布、仅离线签发机使用；issuer 缺 keypair 直接失败（**不自动生成新密钥对**）；签发前断言 public-key.pem 的 Base64 等于主程序编译期内嵌公钥；签发后自验签一次。
> - **指纹 OSHI 精确管线**：`system` = Win32_ComputerSystemProduct.IdentifyingNumber（空则回退 Win32_BIOS.SerialNumber）；`bios` 三字段空值被 OSHI 替换为字符串 `"unknown"`（不是 null）再拼接；`disk` 序列号先做 hexStringToString；`mac` 按 JDK NetworkInterface 顺序并过滤 hardwareAddress=null；`cpu` 的 ProcessorId 全 `'0'` 视为空。Rust 采集器逐项复刻并做 Java/Rust 同机差分测试（含空 BIOS、hex 序列号、多网卡 VM）。Golden 中 `UNKNOWN_FINGERPRINT` 的 bios 应为 sha256("unknown-bios")（测试夹具旧值勿照抄）。
> - **expiresAt 解析同 Jackson asLong**：数字字符串按数值解析、非数字文本回退 0（→ 1970 视为过期）；仅缺失/null → null。
> - **Base64 解码**：与 Java `Base64.getDecoder()` 一致，接受无 `=` 末段（`DecodePaddingMode::Indifferent`），拒绝内部空白。
> - **字符串语义**：trim 只去 `<= U+0020`（ASCII）；lowercase 使用 ROOT；详见 `05-javacompat.md`。
> - **时间格式**：`.dbpass` 与 `system_config` 的 `firstInstallDate/lastBootTime/first_install_date/last_boot_time` 为 Java `LocalDateTime.toString()` ISO 本地时间（秒可省略、小数 1–9 位），解析必须兼容；表时间列另用 `YYYY-MM-DD HH:MM:SS`。
> - **单实例端口来源**：环境变量 `OPTILABEL_SERVER_PORT`/CLI > `data/optilabel.yml` > 内置默认 8080；端口须在 1..65535；探测绑定 `0.0.0.0` 与 axum 一致。
> - **试用重置弱点（用户决策）**：保持原版行为（删库重配 saveDbConfig 写 now 可重置首装时间），记入 `docs/parity/`。
> - **运行期到期守卫**：独立低频（30–60s）重验 `isValid`/到期时间；到期执行 `invalidateCache` + 清会话 + 停监控 + 回激活页（补源仅靠标题栏倒计时的缺口）。
> - **开发者界面**：仅登录页 Ctrl+F1 或 3 秒内鼠标 `右右左右` 进入；密码 = `deriveKey().substring(0,8)`；显示 dbName/dbUser/dbPassword/filePassword/SQLite 路径；属混淆非安全边界。
> - **不消费字段**：`maxInstances`、`license_info` 表保留但校验器不读写。
> - **安全边界**：Rust 无 ProGuard；内嵌公钥/AES 片段为明文常量；签名只防伪造授权文件，不防本地 patch。
> - **回拨判断**：`getTrialRemainingDays/getTrialExpiry` 使用 sticky `clockRollbackDetected`；激活页首屏文案顺序按源实现（先文案后 `isTrialActive()`）。

> 本文件是实现参考规格，来自对源项目 Java 代码与测试的逐行分析。实现时以此为准。

## 1. 密钥派生

### 1.1 SecurityKey（`config/SecurityKey.java`）
- 4 个片段：`KeyPart1.P="4k7xQ2mV"`(8)、`KeyPart2.P="bR9nL3"`(6)、`KeyPart3.P="wT6yH1pA"`(8)、`KeyPart4.P="jZ8cF5"`(6)。
- 拼接顺序：`KeyPart2 + KeyPart4 + KeyPart1 + KeyPart3` → 明文串 `bR9nL3jZ8cF54k7xQ2mVwT6yH1pA`（28 ASCII 字节）。
- `sha256Hex`：SHA-256(UTF-8)，输出小写十六进制 64 字符。实测值：`02f248b68e42a9a1f386a386ed66b574e6864b255f3dd3f5640b3de0d4c7c1b7`。
- `deriveAesKeyBytes(n)`：校验 `0 < n <= 32`；取上述 hex 前 `n*2` 字符转字节 = **SHA-256 摘要的前 n 字节**（截断，不是独立 KDF）。
- AES-256 密钥 = 完整 32 字节摘要；旧版 AES-128 密钥 = 前 16 字节 `02f248b68e42a9a1f386a386ed66b574`。

### 1.2 LicensePublicKey（`config/LicensePublicKey.java`）
- 4 片按 **Part1→Part2→Part3→Part4 原序拼接**，每片 98 字符，共 392 字符；即 RSA-2048 公钥 X.509 SubjectPublicKeyInfo DER 的标准 Base64。与 `license-keypair/public-key.pem` 一致。
- 完整公钥 Base64（392 字符）：
```
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA7WF9d0zYaQQZRKt0Asq2zyxd7PxHRn12LPnrICv8B3eiO2d9Hc53A/Ff9gmd8iPAUkTcw/upzWN68IX7zYl98s6XDHDzi0Or4koQx6bzOeIDLaGcKor7aqpO4Qh1k6hzFGccUVI2sgfvFFvhddKKCpI6IA2/+Bh+opGfr04bYt+aVW3NJvSpfjVBS4uk/TZpfe+zniyTSARiEo6IFCGfug7RTTTfDOu1HZNw12+Ufc0LRNSudByocIfzYI59IEmIb1wSD4z5V3TApkE24tZXRg0ciIpqCfJ1Ch4Ycb35KaZucBEnsiG7aszdydlsH0CM1YxTLmEMY9o07cyM7pQt/wIDAQAB
```
- 验签：`KeyFactory("RSA")` + `X509EncodedKeySpec`。

## 2. license.lic 文件格式

路径：`./data/license.lic`；读取 `trim()`。

### 2.1 顶层编码
- 整文件 = **标准 Base64（带 `=` 填充，无换行）** 的 UTF-8 JSON：`{"encryptedData":"<base64>","signature":"<base64>"}`（键序固定）。
- 兼容：`decodeLicenseJson` 先 trim；空→`""`；若以 `{` 开头直接按明文 JSON；否则 Base64 解码 UTF-8；解码抛异常时返回原 trim 串。未 Base64 包装的明文 JSON 顶层 license 也可通过。旧格式顶层 `data` 字段不被接受。

### 2.2 encryptedData
- `AES/GCM/NoPadding`，密钥 32 字节（AES-256），IV 12 字节随机，tag 128 bit，无 AAD。
- 输出字节布局：`IV(12) || ciphertext || tag(16)`，整体标准 Base64。密文为 dataStr 的 UTF-8 字节。
- Rust：`aes-gcm` Aes256Gcm，12 字节 nonce，`ct||tag`，前缀 IV，Base64 standard+padding。

### 2.3 signature
- `SHA256withRSA` = **RSASSA-PKCS1-v1_5 + SHA-256**；签名对象是**解密后的明文 dataStr 的 UTF-8 原始字节**（非密文），输出 256 字节，标准 Base64（344 字符）。

### 2.4 data JSON 全字段（序列化顺序同下）
| 字段 | 类型 | 单位/时区 | 生成值 | 校验是否使用 |
|---|---|---|---|---|
| `machineFingerprint` | string | 无 | 调用方传入指纹串 | 是（指纹匹配） |
| `maxInstances` | int32 | 无 | 调用方传入（可 0/负数） | 否 |
| `expiresAt` | int64 | epoch **秒**，UTC，0 纳秒 | `expiresAt.toEpochSecond(ZoneOffset.UTC)` | 是（过期判定） |
| `issuedAt` | int64 | epoch **秒**，UTC | `LocalDateTime.now().toEpochSecond(ZoneOffset.UTC)` | 否 |
| `issuer` | string 或 null | 无 | `System.getProperty("app.name")`（未设置写 JSON null） | 否 |

- 时区细节：`LocalDateTime.now()` 是本地墙钟却被按 UTC 转 epoch 秒；`LocalDateTime.now().plusDays(expiryDays)` 同样处理。Rust 需照此实现以保持语义一致。
- JSON 为紧凑输出（无空格）；`expiresAt` 缺字段/非数值时解析返回 null。dataStr 原文（键序、空白）参与验签，必须原样保留解密结果再验签。

## 3. 校验流程（`license/LicenseValidator.java`）

配置：`TRIAL_DAYS` `${app.license.trial-days:30}`（默认 30，非 7）、`expiryWarningDays` `${app.license.expiry-warning-days:30}`、`expiryDangerDays` `${app.license.expiry-danger-days:7}`。Rust 从外部 `data/optilabel.yml` 的 `app.license` 分组读取并注入 `LicenseValidator`/标题栏倒计时；缺失或类型不符时保持 30/30/7（2026-12-28）。

### 3.1 `isValid()`
1. `cachedValid != null` 直接返回缓存（true/false 均缓存）。
2. 读文件；不存在/读取异常 → 返回 false 且不写缓存。
3. `cachedValid = validateLicenseContent(content)`（false 也缓存）。
4. 外层异常 → false（不缓存）。

### 3.2 `validateLicenseContent` 顺序严格
1. decode → JSON；取 `encryptedData`、`signature`（缺失→false）。
2. AES-GCM 解密 `encryptedData`；失败→false。
3. 验签 `verifySignature(dataStr, signatureStr)`：公钥→X509→RSA；`SHA256withRSA` 校验 `dataStr` UTF-8；Base64 解码 signature；异常→false。
4. 解析 `expiresAt`（epoch 秒→UTC LocalDateTime）；`expiresAt == null || now(UTC).isAfter(expiresAt)` → false。
5. `cachedLicenseExpiry = expiresAt`（在指纹校验之前写入；过期分支不写）。
6. 指纹：`MachineFingerprint.isMatch(current, licensed)`。
7. 异常→false。

### 3.3 其它方法
- `invalidateCache()`：`cachedValid=null; cachedLicenseExpiry=null`。
- `getLicenseExpiry()`：有缓存直接返回；否则读文件→decode→decrypt（**不验签/不查过期/不查指纹**）→解析 `expiresAt` 并缓存；失败 null。
- `getLicenseRemainingDays()`：expiry 为 null→0；`DAYS.between(now(UTC), expiry)`（向零截断）再 `max(0, n)`。
- `isLicenseExpiringSoon()`：`isValid() && remaining <= expiryWarningDays`。
- `getLicenseExpiryDangerDays()` 返回 dangerDays。
- `activateLicense(content)`：先 validate，false→返回 false 不写文件；否则建父目录，`Files.writeString` **原样写入**（UTF-8，不 trim、不加换行），`cachedValid=true`，返回 true。异常→false。

## 4. 硬件指纹（`license/MachineFingerprint.java`）

键：`cpu`、`baseboard`、`system`、`bios`、`mac`、`disk`；`MATCH_THRESHOLD = 2`。

### 4.1 六项采集（OSHI）
| 键 | 来源 | 归一化/未知占位 |
|---|---|---|
| `cpu` | Processor Identifier 的 ProcessorID | 非 null 则 `trim()`；**仅 null 或异常**→`unknown-cpu`（空串不转） |
| `baseboard` | ComputerSystem.Baseboard.SerialNumber | `isValid` 则 `trim()`，否则/异常→`unknown-baseboard` |
| `system` | ComputerSystem.SerialNumber | 同上→`unknown-system` |
| `bios` | Firmware 的 Description、Version、Manufacturer | `desc+"|"+version+"|"+manufacturer`（null→""，不 trim）；去掉所有 `|` 后 trim 为空→`unknown-bios`，否则 combined；异常→`unknown-bios` |
| `mac` | NetworkIFs 顺序遍历 | 跳过 `name.toLowerCase().startsWith("lo")`（name null 触发 NPE 被外层捕获→unknown）；取第一个 macaddr 非 null/非空/`!= "00:00:00:00:00:00"`；去 `:` 和 `-` 转大写；无→`unknown-mac` |
| `disk` | DiskStores 的 `get(0).getSerial()` | 非空且 `isValid` 则 `trim()`，否则/异常/空列表→`unknown-disk` |

`isValid(sn)`：null 或 trim 后空→false；`trim().toLowerCase()` ∈ `{unknown, none, default, n/a, not available, to be filled by o.e.m.}`→false；否则 true。

### 4.2 哈希、编码、匹配
- `collectHardwareIds`：按上表顺序，每项值 = `sha256(归一化原始串 UTF-8)` 小写 64 位 hex。
- `generate()`：JSON 紧凑 `{"cpu":"<hex>","baseboard":"...","system":"...","bios":"...","mac":"...","disk":"..."}` → UTF-8 标准 Base64。外层异常回退：`{"cpu": sha256("fallback-"+user.name)}` 再 Base64；再失败→Base64(`{}`)。
- `parse(fp)`：先标准 Base64 解码 UTF-8，失败则当 JSON 明文；解析为 `LinkedHashMap<String,String>`；失败→空 Map。
- `isMatch(fp1, fp2)`：双方 parse，任一为空→false；按固定六键顺序计数 `v1 != null && v1.equals(v2)`；`matchCount >= 2` → true。`unknown-*` 占位串同样被哈希并参与匹配。
- Golden：`sha256("unknown-cpu")=15ca803f3706a487d6cdcefb6b8a2dc4f7884c74233e8025759d88b5a9e71262`。

## 5. 试用期与时间回拨

- 首装时间双写：`.dbpass` 键 `firstInstallDate`；DB `system_config` 键 `first_install_date`。上次启动：`.dbpass` 键 `lastBootTime`；DB 键 `last_boot_time`。
- 时间格式：`LocalDateTime.toString()`（ISO 本地时间）；读取用 `LocalDateTime.parse`，失败视为 null。
- `getEarliestFirstInstall()`：两处取**较早者**；一边无取另一边；都无→null。
- `getLatestLastBoot()`：两处取**较晚者**。
- `isClockRollback()`：`now=LocalDateTime.now()`；若 `.dbpass` 的 `lastBootTime != null && now.isBefore(fileBoot)`→true；否则若 DB `last_boot_time != null && now.isBefore(dbBoot)`→true；否则 false（异常吞掉）。
- `isTrialActive()` 顺序：
  1. `now = LocalDateTime.now()`。
  2. 若 `isClockRollback()`：`clockRollbackDetected = true`，返回 false。
  3. `firstInstall = getEarliestFirstInstall()`。
  4. 若 null：`recordFirstInstall(now)` 并返回 **true**。
  5. `lastBoot = getLatestLastBoot()`；若 `lastBoot != null && now.isBefore(lastBoot)`：`clockRollbackDetected=true`，返回 false。
  6. `expiry = firstInstall.plusDays(TRIAL_DAYS)`；返回 `now.isBefore(expiry)`（相等即过期）。
  7. 异常→false。
  - 副作用：`clockRollbackDetected` 一旦 true 永不复位；`isTrialActive()` 首次调用即写首装时间。
- `recordFirstInstall(now)`：`saveFirstInstallTime(now)`（写 `firstInstallDate` 与 `lastBootTime` 均为 now）；尽力 `system_config.first_install_date = now.toString()`。
- `syncFirstInstallToDb()`：DB 无且文件有→写 DB=文件；两边都有→写 DB=较早者；文件无 DB 有→不动。
- `recordBootTime()`：`updateLastBootTime()`（`.dbpass` 的 `lastBootTime=now`）；尽力 `system_config.last_boot_time = now.toString()`。
- `getTrialRemainingDays()`：回拨→0；firstInstall null→TRIAL_DAYS；否则 `Duration.between(now, firstInstall+days).toDays()` 截断再 max(0)。
- `getTrialExpiry()`：回拨→null；`(firstInstall 或 now).plusDays(TRIAL_DAYS)`。
- 格式化：
  - `formatTrialRemaining(now, expiry)`：`!now.isBefore(expiry)`→`试用已过期`；`totalSeconds`；`d>0`→`试用剩余 {d}天 {h}时 {m}分 {s}秒`；否则 `h>0`→`试用剩余 {h}时 {m}分 {s}秒`；否则 `试用剩余 {m}分 {s}秒`。
  - `formatLicenseRemaining(now, expiry)`：过期→`授权已过期`；`d>0`→`授权剩余 {d}天 {h}时`；否则 `h>0`→`授权剩余 {h}时 {m}分 {s}秒`；否则 `授权剩余 {m}分 {s}秒`。
  - 标题栏倒计时每秒刷新；`!now.isBefore(expiry)` 触发一次 `onLicenseExpired`：恢复主窗、`invalidateCache()`、清会话、停文件夹监控、回激活页。授权倒计时剩余 `<= dangerDays` 切红色。

## 6. `.dbpass`（`util/DbInitChecker.java`）

- 路径 `./data/.dbpass`；数据目录 `./data`。原 DB 文件 `./data/optilabel.mv.db`（Rust 版改为 SQLite 文件，见设计文档）。`hasDbPasswordStored()` = 文件存在。
- JSON 字段顺序：`dbName`,`dbUser`,`dbPassword`,`filePassword`,`firstInstallDate`,`lastBootTime`。`saveDbConfig` 失败抛 `RuntimeException("保存数据库配置失败", e)`。
- `saveFirstInstallTime(installTime)`：文件存在则解密读原 JSON 合并，否则新建；写 `firstInstallDate` 与 `lastBootTime`=installTime；异常静默。
- `updateLastBootTime()`：文件不存在/解密为空→返回；否则合并 `lastBootTime=now` 重写；异常静默。
- `readFirstInstallTime()`/`readLastBootTime()` 缺失/异常→null。
- 加密 v2：`"v2:" + Base64(IV12 || ciphertext || tag16)`，AES-256-GCM，密钥 `deriveAesKey(32)`，随机 IV，标准 Base64。
- 旧版兼容（无 `v2:`）：`Base64(AES/ECB/PKCS5Padding)`，密钥 `deriveAesKeyBytes(16)`（AES-128）。读取时 `stored.trim()`；`v2:`→GCM，否则 ECB。任何读取异常/文件缺失/空→`readDbConfig()` 返回 `""`。透明迁移：下次写入即变 `v2:`。
- 读写触发：读——启动时 `initExisting()` 读 `dbName/dbUser/dbPassword/filePassword`；写——首次建库 `saveDbConfig`；首次试用 `saveFirstInstallTime`；进入登录页前 `syncFirstInstallToDb()+recordBootTime()`。

## 7. 单实例

- 调用点：应用 `init()` 中、Spring 启动前。锁文件 `./data/optilabel.lock`，兜底端口 8080。
- 端口来源优先级：系统属性 `server.port` > 外部 `./data/optilabel.yml` 的 `server.port`（YAML 数字或数字字符串；非法/缺失→-1）> 内置默认（8080）。
- `tryAcquire(lockFile, probePort)`：文件锁与端口探测**都执行**；任一 false→释放并返回 false。
- 文件锁：建父目录；`FileChannel.open(CREATE, WRITE)`；`tryLock()` 返回 null→false；`OverlappingFileLockException`→false；`IOException`（只读/不可写等）→**降级放行返回 true**（交给端口探测）；成功→持有到进程退出。
- 端口探测：`new ServerSocket(probePort)` 成功→true；任何 IOException→false。
- 失败提示：弹窗标题 `应用已在运行`，内容 `Opti-Label 已在运行，请从系统托盘打开或关闭后重试。`，关闭后退出进程。

## 8. LicenseGenerator（签发端）

- `generateLicense(fingerprint, maxInstances, expiresAt)`：字段顺序见 §2.4；`SHA256withRSA` 签明文 dataStr→Base64；AES-GCM 加密 dataStr；顶层 `{encryptedData,signature}`；整体标准 Base64 返回。失败抛 `RuntimeException("Failed to generate license", e)`。
- 密钥持久化：目录 = 系统属性 `app.license.keypair-dir`，默认相对 `license-keypair`。`private-key.pem` = **PKCS#8 DER 的纯 Base64**（无 PEM 头尾/换行，1624 字符）；`public-key.pem` = **X.509 SPKI DER 纯 Base64**（392 字符）。都存在则加载，否则生成 2048 位并保存。
- 部署公钥到源码（仅新建密钥对时）：切分 `base=len/4`，前 3 段 `[i*base,(i+1)*base)`，第 4 段到末尾含余数；替换 `LicensePublicKey.java` 的 4 个片段并自校验。Rust 版改为独立签发工具输出公钥文本，人工更新 Rust 常量。
- CLI：`args.length < 2` → 弹窗；否则 `fingerprint=args[0]`、`maxInstances=args[1]`、`expiryDays=args[2] 或 365`，`expiresAt=LocalDateTime.now().plusDays(expiryDays)`，写当前目录 `license.lic`，打印 `License file written to: <abs>`、`License content:`、license、空行、`Public Key:`、公钥。
- 弹窗：标题 `License 生成器`；指纹预填 `MachineFingerprint.generate()` 可编辑；`maxInstances`、`expiryDays` 默认 365；按钮 `生成授权`/`取消`/`复制`；校验正整数，错误文案 `请输入正整数`；成功写 `<outputDir>/license.lic`，展示 `License:\n<license>\n\nPublic Key:\n<pubKey>`，状态 `已生成并写入 <absPath>`；业务错误显示 `e.getMessage()`，运行时 `生成失败:<msg>`。

## 9. 其它与启动编排

- `license_info` 表存在但校验器不读写；`maxInstances` 未做运行时校验。
- `StartupFlow`：`!validator.isValid()`→许可激活页（不检查试用）；否则 `dbInitChecker.isDatabaseInitialized() && dbManager.initExisting()`→`syncFirstInstallToDb(); recordBootTime();`→登录页；否则数据库配置页。异常→弹错误 `启动失败` + 文案 `启动过程中发生异常，请重试或联系技术支持。\n<msg>`，回许可激活页。
- `LicenseActivationView`：只读指纹 TextArea（复制按钮 1.5s 变“已复制”）；状态文案三分支：回拨→`检测到系统时间异常，试用不可用，请激活许可证`；否则 `getLicenseExpiry()!=null`→`授权已到期，请导入新的授权文件以继续使用`；否则 `试用期已过期，请激活许可证`。仅当 `回拨 || !isTrialActive() || getLicenseExpiry()!=null` 显示该标签。
  - “导入授权文件”：FileChooser 过滤 `*.lic`，初始目录 `user.dir`，读文件→`activateLicense` 成功→继续启动（非试用路径）；失败→`授权文件无效或已过期`；读异常→`读取授权文件失败: <msg>`。
  - “进入试用”：禁用条件 `!isTrialActive()`；点击→继续启动（试用路径）。
