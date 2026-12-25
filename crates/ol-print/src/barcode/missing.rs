//! 源项目依赖库有、rxing 缺失的条码码制自实现。
//!
//! 覆盖 Code11、MSI/Plessey、Standard 2 of 5、POSTNET、Royal Mail CBC、
//! USPS Intelligent Mail、UCC/EAN-128（含 GS1-128 单应用标识）、Code39/93 Extended
//! 的 ASCII 映射与 BOOKLAND 包装。编码表、校验位与位串以上游库反编译源码
//! （JBarcode 0.2.8、Barcode4J 2.4.0、Barbecue 1.5-beta1）及 Java 实测向量固化，
//! 不依赖运行期外部程序。
//!
//! 位串语义：`true` 为黑条、`false` 为空白模块；四态码与 POSTNET 的条高单独建模，
//! 由渲染层按目标高度换算。输入非法（空内容、非数字、超长）返回 [`AppError`]，
//! 与源库抛异常中止一致，不 panic。

use ol_core::error::AppError;
use rxing::oned::OneDimensionalCodeWriter;
use tracing::debug;

use super::encode::{FourState, FourStateBars, PostnetBar};

/// Code11 起止符（每条 7 模块）。
const CODE11_GUARD: [u8; 7] = [1, 0, 1, 1, 0, 0, 1];
/// Code11 字符间隔（1 模块空白）。
const CODE11_SEPARATOR: [u8; 1] = [0];
/// Code11 字符编码表：0-9 与 `-`，索引即字符值。
const CODE11_CHARS: [&[u8]; 11] = [
    &[1, 0, 1, 0, 1, 1],
    &[1, 1, 0, 1, 0, 1, 1],
    &[1, 0, 0, 1, 0, 1, 1],
    &[1, 1, 0, 0, 1, 0, 1],
    &[1, 0, 1, 1, 0, 1, 1],
    &[1, 1, 0, 1, 1, 0, 1],
    &[1, 0, 0, 1, 1, 0, 1],
    &[1, 0, 1, 0, 0, 1, 1],
    &[1, 1, 0, 1, 0, 0, 1],
    &[1, 1, 0, 1, 0, 1],
    &[1, 0, 1, 1, 0, 1],
];

/// MSI/Plessey 起止符。
const MSI_START: [u8; 3] = [1, 1, 0];
/// MSI/Plessey 终止符。
const MSI_STOP: [u8; 4] = [1, 0, 0, 1];
/// MSI/Plessey 数字编码（每字符 12 模块）。
const MSI_CHARS: [&[u8]; 10] = [
    &[1, 0, 0, 1, 0, 0, 1, 0, 0, 1, 0, 0],
    &[1, 0, 0, 1, 0, 0, 1, 0, 0, 1, 1, 0],
    &[1, 0, 0, 1, 0, 0, 1, 1, 0, 1, 0, 0],
    &[1, 0, 0, 1, 0, 0, 1, 1, 0, 1, 1, 0],
    &[1, 0, 0, 1, 1, 0, 1, 0, 0, 1, 0, 0],
    &[1, 0, 0, 1, 1, 0, 1, 0, 0, 1, 1, 0],
    &[1, 0, 0, 1, 1, 0, 1, 1, 0, 1, 0, 0],
    &[1, 0, 0, 1, 1, 0, 1, 1, 0, 1, 1, 0],
    &[1, 1, 0, 1, 0, 0, 1, 0, 0, 1, 0, 0],
    &[1, 1, 0, 1, 0, 0, 1, 0, 0, 1, 1, 0],
];

/// Standard 2 of 5 起始符窄/宽模式（1=宽、0=窄；源 BarSet 原值）。
const STF_START: [u8; 6] = [1, 0, 1, 0, 0, 0];
/// Standard 2 of 5 终止符窄/宽模式（1=宽、0=窄；源 BarSet 原值）。
const STF_STOP: [u8; 5] = [1, 0, 0, 0, 1];
/// Standard 2 of 5 数字窄/宽模式：5 个宽度位按「条(宽 1/2) + 空(1)」展开为 10 模块。
const STF_WIDTHS: [[u8; 5]; 10] = [
    [0, 0, 1, 1, 0],
    [1, 0, 0, 0, 1],
    [0, 1, 0, 0, 1],
    [1, 1, 0, 0, 0],
    [0, 0, 1, 0, 1],
    [1, 0, 1, 0, 0],
    [0, 1, 1, 0, 0],
    [0, 0, 0, 1, 1],
    [1, 0, 0, 1, 0],
    [0, 1, 0, 1, 0],
];

/// POSTNET 数字编码：`1` 为高条、`0` 为矮条。
const POSTNET_CHARS: [&[u8]; 10] = [
    &[1, 1, 0, 0, 0],
    &[0, 0, 0, 1, 1],
    &[0, 0, 1, 0, 1],
    &[0, 0, 1, 1, 0],
    &[0, 1, 0, 0, 1],
    &[0, 1, 0, 1, 0],
    &[0, 1, 1, 0, 0],
    &[1, 0, 0, 0, 1],
    &[1, 0, 0, 1, 0],
    &[1, 0, 1, 0, 0],
];

/// Royal Mail CBC 字符表：4 个 4 态码字，0=跟踪条、1=上延、2=下延、3=全高。
const ROYAL_MAIL_CHARS: [(char, &str); 40] = [
    ('(', "1"),
    ('[', "1"),
    (')', "3"),
    (']', "3"),
    ('0', "0033"),
    ('1', "0213"),
    ('2', "0231"),
    ('3', "2013"),
    ('4', "2031"),
    ('5', "2211"),
    ('6', "0123"),
    ('7', "0303"),
    ('8', "0321"),
    ('9', "2103"),
    ('A', "2121"),
    ('B', "2301"),
    ('C', "0132"),
    ('D', "0312"),
    ('E', "0330"),
    ('F', "2112"),
    ('G', "2130"),
    ('H', "2310"),
    ('I', "1023"),
    ('J', "1203"),
    ('K', "1221"),
    ('L', "3003"),
    ('M', "3021"),
    ('N', "3201"),
    ('O', "1032"),
    ('P', "1212"),
    ('Q', "1230"),
    ('R', "3012"),
    ('S', "3030"),
    ('T', "3210"),
    ('U', "1122"),
    ('V', "1302"),
    ('W', "1320"),
    ('X', "3102"),
    ('Y', "3120"),
    ('Z', "3300"),
];

/// USPS Intelligent Mail 条形到码字映射表（Barcode4J CSV 常量）。
const USPS_BAR_TABLE: &str = "\
1;H;2;E;3
2;B;10;A;0
3;J;12;C;8
4;F;5;G;11
5;I;9;D;1
6;A;1;F;12
7;C;5;B;8
8;E;4;J;11
9;G;3;I;10
10;D;9;H;6
11;F;11;B;4
12;I;5;C;12
13;J;10;A;2
14;H;1;G;7
15;D;6;E;9
16;A;3;I;6
17;G;4;C;7
18;B;1;J;9
19;H;10;F;2
20;E;0;D;8
21;G;2;A;4
22;I;11;B;0
23;J;8;D;12
24;C;6;H;7
25;F;1;E;10
26;B;12;G;9
27;H;3;I;0
28;F;8;J;7
29;E;6;C;10
30;D;4;A;5
31;I;4;F;7
32;H;11;B;9
33;G;0;J;6
34;A;6;E;8
35;C;1;D;2
36;F;9;I;12
37;E;11;G;1
38;J;5;H;4
39;D;3;B;2
40;A;7;C;0
41;B;3;E;1
42;G;10;D;5
43;I;7;J;4
44;C;11;F;6
45;A;8;H;12
46;E;2;I;1
47;F;10;D;0
48;J;3;A;9
49;G;5;C;4
50;H;8;B;7
51;F;0;E;5
52;C;3;A;10
53;G;12;J;2
54;D;11;B;6
55;I;8;H;9
56;F;4;A;11
57;B;5;C;2
58;J;1;E;12
59;I;3;G;6
60;H;0;D;7
61;E;7;H;5
62;A;12;B;11
63;C;9;J;0
64;G;8;F;3
65;D;10;I;2
";

/// Code39 Extended 字符映射：按 ASCII 索引；空格保留为空格字符（源表原样）。
const CODE39_EXT: [&str; 128] = [
    "%U", "$A", "$B", "$C", "$D", "$E", "$F", "$G", "$H", "$I", "$J", "$K", "$L", "$M", "$N", "$O",
    "$P", "$Q", "$R", "$S", "$T", "$U", "$V", "$W", "$X", "$Y", "$Z", "%A", "%B", "%C", "%D", "%E",
    " ", "/A", "/B", "/C", "/D", "/E", "/F", "/G", "/H", "/I", "/J", "/K", "/L", "-", ".", "/O",
    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "/Z", "%F", "%G", "%H", "%I", "%J", "%V",
    "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S",
    "T", "U", "V", "W", "X", "Y", "Z", "%K", "%L", "%M", "%N", "%O", "%W", "+A", "+B", "+C", "+D",
    "+E", "+F", "+G", "+H", "+I", "+J", "+K", "+L", "+M", "+N", "+O", "+P", "+Q", "+R", "+S", "+T",
    "+U", "+V", "+W", "+X", "+Y", "+Z", "%P", "%Q", "%R", "%S", "%T",
];

/// Code93 Extended 字符映射：按 ASCII 索引；`\u{00B9}`/`\u{00B2}`/`\u{00B3}`/`\u{00A3}`
/// 为 JBarcode 的四类移位符（与被移位字符组合构成扩展码），逐字符对齐源表。
const CODE93_EXT: [&str; 128] = [
    "\u{00B2}U",
    "\u{00B9}A",
    "\u{00B9}B",
    "\u{00B9}C",
    "\u{00B9}D",
    "\u{00B9}E",
    "\u{00B9}F",
    "\u{00B9}G",
    "\u{00B9}H",
    "\u{00B9}I",
    "\u{00B9}J",
    "\u{00B9}K",
    "\u{00B9}L",
    "\u{00B9}M",
    "\u{00B9}N",
    "\u{00B9}O",
    "\u{00B9}P",
    "\u{00B9}Q",
    "\u{00B9}R",
    "\u{00B9}S",
    "\u{00B9}T",
    "\u{00B9}U",
    "\u{00B9}V",
    "\u{00B9}W",
    "\u{00B9}X",
    "\u{00B9}Y",
    "\u{00B9}Z",
    "\u{00B2}A",
    "\u{00B2}B",
    "\u{00B2}C",
    "\u{00B2}D",
    "\u{00B2}E",
    " ",
    "\u{00B3}A",
    "\u{00B3}B",
    "\u{00B3}C",
    "\u{00B3}D",
    "\u{00B3}E",
    "\u{00B3}F",
    "\u{00B3}G",
    "\u{00B3}H",
    "\u{00B3}I",
    "\u{00B3}J",
    "\u{00B3}K",
    "\u{00B3}L",
    "-",
    ".",
    "\u{00B3}O",
    "0",
    "1",
    "2",
    "3",
    "4",
    "5",
    "6",
    "7",
    "8",
    "9",
    "\u{00B3}Z",
    "\u{00B2}F",
    "\u{00B2}G",
    "\u{00B2}H",
    "\u{00B2}I",
    "\u{00B2}J",
    "\u{00B2}V",
    "A",
    "B",
    "C",
    "D",
    "E",
    "F",
    "G",
    "H",
    "I",
    "J",
    "K",
    "L",
    "M",
    "N",
    "O",
    "P",
    "Q",
    "R",
    "S",
    "T",
    "U",
    "V",
    "W",
    "X",
    "Y",
    "Z",
    "\u{00B2}K",
    "\u{00B2}L",
    "\u{00B2}M",
    "\u{00B2}N",
    "\u{00B2}O",
    "\u{00B2}W",
    "\u{00A3}A",
    "\u{00A3}B",
    "\u{00A3}C",
    "\u{00A3}D",
    "\u{00A3}E",
    "\u{00A3}F",
    "\u{00A3}G",
    "\u{00A3}H",
    "\u{00A3}I",
    "\u{00A3}J",
    "\u{00A3}K",
    "\u{00A3}L",
    "\u{00A3}M",
    "\u{00A3}N",
    "\u{00A3}O",
    "\u{00A3}P",
    "\u{00A3}Q",
    "\u{00A3}R",
    "\u{00A3}S",
    "\u{00A3}T",
    "\u{00A3}U",
    "\u{00A3}V",
    "\u{00A3}W",
    "\u{00A3}X",
    "\u{00A3}Y",
    "\u{00A3}Z",
    "\u{00B2}P",
    "\u{00B2}Q",
    "\u{00B2}R",
    "\u{00B2}S",
    "\u{00B2}T",
];

/// Code39 字符窄/宽模式：43 个 9 元素（1=宽 2 模块、0=窄 1 模块），
/// 按元素序号奇偶交替条/空（源 `WideRatioCodedPainter`，wideToNarrow 默认 2）。
const CODE39_WIDTHS: [&[u8]; 43] = [
    &[0, 0, 0, 1, 1, 0, 1, 0, 0],
    &[1, 0, 0, 1, 0, 0, 0, 0, 1],
    &[0, 0, 1, 1, 0, 0, 0, 0, 1],
    &[1, 0, 1, 1, 0, 0, 0, 0, 0],
    &[0, 0, 0, 1, 1, 0, 0, 0, 1],
    &[1, 0, 0, 1, 1, 0, 0, 0, 0],
    &[0, 0, 1, 1, 1, 0, 0, 0, 0],
    &[0, 0, 0, 1, 0, 0, 1, 0, 1],
    &[1, 0, 0, 1, 0, 0, 1, 0, 0],
    &[0, 0, 1, 1, 0, 0, 1, 0, 0],
    &[1, 0, 0, 0, 0, 1, 0, 0, 1],
    &[0, 0, 1, 0, 0, 1, 0, 0, 1],
    &[1, 0, 1, 0, 0, 1, 0, 0, 0],
    &[0, 0, 0, 0, 1, 1, 0, 0, 1],
    &[1, 0, 0, 0, 1, 1, 0, 0, 0],
    &[0, 0, 1, 0, 1, 1, 0, 0, 0],
    &[0, 0, 0, 0, 0, 1, 1, 0, 1],
    &[1, 0, 0, 0, 0, 1, 1, 0, 0],
    &[0, 0, 1, 0, 0, 1, 1, 0, 0],
    &[0, 0, 0, 0, 1, 1, 1, 0, 0],
    &[1, 0, 0, 0, 0, 0, 0, 1, 1],
    &[0, 0, 1, 0, 0, 0, 0, 1, 1],
    &[1, 0, 1, 0, 0, 0, 0, 1, 0],
    &[0, 0, 0, 0, 1, 0, 0, 1, 1],
    &[1, 0, 0, 0, 1, 0, 0, 1, 0],
    &[0, 0, 1, 0, 1, 0, 0, 1, 0],
    &[0, 0, 0, 0, 0, 0, 1, 1, 1],
    &[1, 0, 0, 0, 0, 0, 1, 1, 0],
    &[0, 0, 1, 0, 0, 0, 1, 1, 0],
    &[0, 0, 0, 0, 1, 0, 1, 1, 0],
    &[1, 1, 0, 0, 0, 0, 0, 0, 1],
    &[0, 1, 1, 0, 0, 0, 0, 0, 1],
    &[1, 1, 1, 0, 0, 0, 0, 0, 0],
    &[0, 1, 0, 0, 1, 0, 0, 0, 1],
    &[1, 1, 0, 0, 1, 0, 0, 0, 0],
    &[0, 1, 1, 0, 1, 0, 0, 0, 0],
    &[0, 1, 0, 0, 0, 0, 1, 0, 1],
    &[1, 1, 0, 0, 0, 0, 1, 0, 0],
    &[0, 1, 1, 0, 0, 0, 1, 0, 0],
    &[0, 1, 0, 1, 0, 1, 0, 0, 0],
    &[0, 1, 0, 1, 0, 0, 0, 1, 0],
    &[0, 1, 0, 0, 0, 1, 0, 1, 0],
    &[0, 0, 0, 1, 0, 1, 0, 1, 0],
];

/// Code39 起止符 `*` 的窄/宽模式。
const CODE39_GUARD: [u8; 9] = [0, 1, 0, 0, 1, 0, 1, 0, 0];
/// Code93 字符编码：47 个 9 模块模式（数字、字母、符号与 4 类移位符）。
const CODE93_WIDTHS: [&[u8]; 47] = [
    &[1, 0, 0, 0, 1, 0, 1, 0, 0],
    &[1, 0, 1, 0, 0, 1, 0, 0, 0],
    &[1, 0, 1, 0, 0, 0, 1, 0, 0],
    &[1, 0, 1, 0, 0, 0, 0, 1, 0],
    &[1, 0, 0, 1, 0, 1, 0, 0, 0],
    &[1, 0, 0, 1, 0, 0, 1, 0, 0],
    &[1, 0, 0, 1, 0, 0, 0, 1, 0],
    &[1, 0, 1, 0, 1, 0, 0, 0, 0],
    &[1, 0, 0, 0, 1, 0, 0, 1, 0],
    &[1, 0, 0, 0, 0, 1, 0, 1, 0],
    &[1, 1, 0, 1, 0, 1, 0, 0, 0],
    &[1, 1, 0, 1, 0, 0, 1, 0, 0],
    &[1, 1, 0, 1, 0, 0, 0, 1, 0],
    &[1, 1, 0, 0, 1, 0, 1, 0, 0],
    &[1, 1, 0, 0, 1, 0, 0, 1, 0],
    &[1, 1, 0, 0, 0, 1, 0, 1, 0],
    &[1, 0, 1, 1, 0, 1, 0, 0, 0],
    &[1, 0, 1, 1, 0, 0, 1, 0, 0],
    &[1, 0, 1, 1, 0, 0, 0, 1, 0],
    &[1, 0, 0, 1, 1, 0, 1, 0, 0],
    &[1, 0, 0, 0, 1, 1, 0, 1, 0],
    &[1, 0, 1, 0, 1, 1, 0, 0, 0],
    &[1, 0, 1, 0, 0, 1, 1, 0, 0],
    &[1, 0, 1, 0, 0, 0, 1, 1, 0],
    &[1, 0, 0, 1, 0, 1, 1, 0, 0],
    &[1, 0, 0, 1, 0, 0, 1, 1, 0],
    &[1, 1, 0, 1, 1, 0, 1, 0, 0],
    &[1, 1, 0, 1, 1, 0, 0, 1, 0],
    &[1, 1, 0, 1, 0, 1, 1, 0, 0],
    &[1, 1, 0, 1, 0, 0, 1, 1, 0],
    &[1, 1, 0, 0, 1, 0, 1, 1, 0],
    &[1, 1, 0, 0, 1, 1, 0, 1, 0],
    &[1, 0, 1, 1, 0, 1, 1, 0, 0],
    &[1, 0, 1, 1, 0, 0, 1, 1, 0],
    &[1, 0, 0, 1, 1, 0, 1, 1, 0],
    &[1, 0, 0, 1, 1, 1, 0, 1, 0],
    &[1, 0, 0, 1, 0, 1, 1, 1, 0],
    &[1, 1, 1, 0, 1, 0, 1, 0, 0],
    &[1, 1, 1, 0, 1, 0, 0, 1, 0],
    &[1, 1, 1, 0, 0, 1, 0, 1, 0],
    &[1, 0, 1, 1, 0, 1, 1, 1, 0],
    &[1, 0, 1, 1, 1, 0, 1, 1, 0],
    &[1, 1, 0, 1, 0, 1, 1, 1, 0],
    &[1, 0, 0, 1, 0, 0, 1, 1, 0],
    &[1, 1, 1, 0, 1, 1, 0, 1, 0],
    &[1, 1, 1, 0, 1, 0, 1, 1, 0],
    &[1, 0, 0, 1, 1, 0, 0, 1, 0],
];

/// Code93 起止符 `*`。
const CODE93_GUARD: [u8; 9] = [1, 0, 1, 0, 1, 1, 1, 1, 0];

/// Royal Mail CBC 四态比例：Barcode4J 默认 module/gap 0.53/0.53 mm、
/// track 1.25 mm、ascender 1.8 mm、全高 4.85 mm。
const ROYAL_MAIL_MODULE_RATIO: f32 = 0.5;
/// Royal Mail CBC 跟踪条高度占全高比例（1.25 / 4.85）。
const ROYAL_MAIL_TRACK_RATIO: f32 = 1.25 / 4.85;
/// Royal Mail CBC 上/下延段高度占全高比例（1.8 / 4.85）。
const ROYAL_MAIL_ASCENDER_RATIO: f32 = 1.8 / 4.85;

/// USPS Intelligent Mail 四态比例：Barcode4J 默认 module/gap 0.020/0.025 in、
/// track 0.050 in、ascender 0.050 in、全高 0.150 in。
const USPS_MODULE_RATIO: f32 = 0.020 / 0.045;
/// USPS IM 跟踪条高度占全高比例（0.050 / 0.150）。
const USPS_TRACK_RATIO: f32 = 1.0 / 3.0;
/// USPS IM 上/下延段高度占全高比例（0.050 / 0.150）。
const USPS_ASCENDER_RATIO: f32 = 1.0 / 3.0;

/// 追加一段位串。
///
/// 形参 `target`：输出位串；`bits`：待追加的模块序列。
fn push_bits(target: &mut Vec<bool>, bits: &[u8]) {
    target.extend(bits.iter().map(|bit| *bit == 1));
}

/// 按源 `WideRatioCodedPainter` 展开窄/宽元素：奇数序号为空白、偶数序号为条，
/// 宽元素占 2 模块、窄元素占 1 模块。
///
/// 形参 `target`：输出模块串；`widths`：窄/宽模式（1=宽、0=窄）。
fn push_wide_ratio(target: &mut Vec<bool>, widths: &[u8]) {
    for (index, width) in widths.iter().enumerate() {
        let modules = if *width == 1 { 2 } else { 1 };
        target.extend(std::iter::repeat_n(index % 2 == 0, modules));
    }
}

/// 展开 Standard 2 of 5 的单个数字：5 个宽度位各生成「条(宽 1/2) + 空(1)」。
///
/// 形参 `target`：输出模块串；`widths`：5 位窄/宽模式（1=宽、0=窄）。
fn push_standard_digit(target: &mut Vec<bool>, widths: &[u8]) {
    for width in widths {
        let modules = if *width == 1 { 2 } else { 1 };
        target.extend(std::iter::repeat_n(true, modules));
        target.push(false);
    }
}

/// 将 ASCII 字符转为 0-9 数字；非数字返回错误。
///
/// 形参 `c`：待转换字符；`context`：错误消息中的码制名。
fn ascii_digit(c: char, context: &str) -> Result<u32, AppError> {
    if c.is_ascii_digit() {
        Ok(u32::from(c as u8 - b'0'))
    } else {
        Err(AppError::internal(format!(
            "{context} 仅支持 ASCII 数字，实际字符: {c:?}"
        )))
    }
}

/// Code11 字符索引：0-9 为 0-9，`-` 为 10。
///
/// 形参 `c`：待编码字符。
fn code11_index(c: char) -> Result<usize, AppError> {
    match c {
        '0'..='9' => Ok(usize::from(c as u8 - b'0')),
        '-' => Ok(10),
        _ => Err(AppError::internal(format!(
            "CODE_11 仅支持数字与连字符，实际字符: {c:?}"
        ))),
    }
}

/// 计算 Code11 的 C 与 K 校验字符串。
///
/// C 从右起按 1..10 加权取模 11；当数据长度加 C 的十进制位数不小于 10 时，
/// 在数据加 C 上从右起按 1..9 加权取模 9 追加 K。校验值 10 按两位十进制字符串
/// `\"10\"` 编码（源 JBarcode 行为）。
///
/// 形参 `text`：待编码文本。
pub(crate) fn code11_checks(text: &str) -> Result<String, AppError> {
    if text.is_empty() {
        return Err(AppError::internal("CODE_11 内容为空"));
    }
    let mut sum = 0u32;
    for (position, c) in text.chars().rev().enumerate() {
        let weight = (position % 10 + 1) as u32;
        sum += code11_index(c)? as u32 * weight;
    }
    let c_check = (sum % 11).to_string();
    if text.chars().count() + c_check.len() < 10 {
        return Ok(c_check);
    }
    let mut with_c = String::with_capacity(text.len() + c_check.len());
    with_c.push_str(text);
    with_c.push_str(&c_check);
    let mut sum = 0u32;
    for (position, c) in with_c.chars().rev().enumerate() {
        let weight = (position % 9 + 1) as u32;
        sum += code11_index(c)? as u32 * weight;
    }
    let k_check = (sum % 9).to_string();
    Ok(format!("{c_check}{k_check}"))
}

/// 编码 Code11（含 C/K 校验）。
///
/// 形参 `text`：数字与连字符组成的文本。
pub(crate) fn code11(text: &str) -> Result<Vec<bool>, AppError> {
    let checks = code11_checks(text)?;
    let mut bits = Vec::new();
    push_bits(&mut bits, &CODE11_GUARD);
    push_bits(&mut bits, &CODE11_SEPARATOR);
    for c in text.chars().chain(checks.chars()) {
        push_bits(&mut bits, CODE11_CHARS[code11_index(c)?]);
        push_bits(&mut bits, &CODE11_SEPARATOR);
    }
    push_bits(&mut bits, &CODE11_GUARD);
    debug!(modules = bits.len(), "Code11 编码完成");
    Ok(bits)
}

/// 计算 MSI/Plessey 校验位（源 JBarcode mod 10 变体）。
///
/// 从右起奇数位组成数字 A、偶数位按原顺序组成前缀，再拼接 `2*A` 后逐位求和，
/// 校验位为 `10 - sum % 10`。A 超过 i32 范围时与源 `Integer.parseInt` 一致返回错误。
///
/// 形参 `text`：数字文本。
pub(crate) fn msi_check_digit(text: &str) -> Result<u8, AppError> {
    if text.is_empty() {
        return Err(AppError::internal("MSI/Plessey 内容为空"));
    }
    for c in text.chars() {
        ascii_digit(c, "MSI/Plessey")?;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut doubled = String::new();
    let mut prefix = String::new();
    let mut index = chars.len() as isize - 1;
    while index >= 0 {
        doubled.insert(0, chars[index as usize]);
        if index > 0 {
            prefix.push(chars[index as usize - 1]);
        }
        index -= 2;
    }
    let base: i32 = doubled.parse().map_err(|error| {
        AppError::internal(format!("MSI/Plessey 校验位数值超出 int 范围: {error}"))
    })?;
    // 源为 Java int 乘法，溢出时按 32 位回绕。
    let value = base.wrapping_mul(2).to_string();
    let mut total: i32 = 0;
    for c in prefix.chars().chain(value.chars()) {
        total += c as i32 - '0' as i32;
    }
    let remainder = total.rem_euclid(10);
    Ok((10 - remainder).rem_euclid(10) as u8)
}

/// 编码 MSI/Plessey（含源 mod 10 校验位）。
///
/// 形参 `text`：数字文本。
pub(crate) fn msi_plessey(text: &str) -> Result<Vec<bool>, AppError> {
    let check = msi_check_digit(text)?;
    let mut bits = Vec::new();
    push_bits(&mut bits, &MSI_START);
    for c in text
        .chars()
        .chain(std::iter::once(char::from(b'0' + check)))
    {
        let digit = ascii_digit(c, "MSI/Plessey")? as usize;
        push_bits(&mut bits, MSI_CHARS[digit]);
    }
    push_bits(&mut bits, &MSI_STOP);
    debug!(modules = bits.len(), "MSI/Plessey 编码完成");
    Ok(bits)
}

/// 计算 Standard 2 of 5 校验位（从左起偶数位×3、奇数位×1，mod 10）。
///
/// 形参 `text`：数字文本。
pub(crate) fn standard_2of5_check_digit(text: &str) -> Result<u8, AppError> {
    let mut sum = 0u32;
    for (index, c) in text.chars().enumerate() {
        let digit = ascii_digit(c, "Standard 2 of 5")?;
        if index % 2 == 0 {
            sum += digit * 3;
        } else {
            sum += digit;
        }
    }
    let remainder = sum % 10;
    Ok(if remainder == 0 {
        0
    } else {
        (10 - remainder) as u8
    })
}

/// 编码 Standard 2 of 5（含校验位）。
///
/// 形参 `text`：数字文本。
pub(crate) fn standard_2of5(text: &str) -> Result<Vec<bool>, AppError> {
    if text.is_empty() {
        return Err(AppError::internal("Standard 2 of 5 内容为空"));
    }
    let check = standard_2of5_check_digit(text)?;
    let mut bits = Vec::new();
    push_wide_ratio(&mut bits, &STF_START);
    for c in text
        .chars()
        .chain(std::iter::once(char::from(b'0' + check)))
    {
        let digit = ascii_digit(c, "Standard 2 of 5")? as usize;
        push_standard_digit(&mut bits, &STF_WIDTHS[digit]);
    }
    push_wide_ratio(&mut bits, &STF_STOP);
    debug!(modules = bits.len(), "Standard 2 of 5 编码完成");
    Ok(bits)
}

/// 计算 POSTNET 校验文本（`10 - sum % 10`，源 `String.valueOf` 口径）。
///
/// 形参 `text`：数字文本。
///
/// 各位数字和能被 10 整除时返回 `"10"`（两位数字，源会编码两个校验字符）。
pub(crate) fn postnet_check_text(text: &str) -> Result<String, AppError> {
    let mut sum = 0u32;
    for c in text.chars() {
        sum += ascii_digit(c, "POSTNET")?;
    }
    Ok((10 - sum % 10).to_string())
}

/// 编码 POSTNET（起止高条 + 每个数字 5 条 + 校验位）。
///
/// 形参 `text`：数字文本；源不限制 5/9/11 位长度，任意非空数字串均编码。
pub(crate) fn postnet(text: &str) -> Result<Vec<PostnetBar>, AppError> {
    if text.is_empty() {
        return Err(AppError::internal("POSTNET 内容为空"));
    }
    let check = postnet_check_text(text)?;
    let data = format!("{text}{check}");
    let mut bars = Vec::with_capacity((data.len() + 2) * 5 + 2);
    bars.push(PostnetBar::Full);
    for c in data.chars() {
        let digit = ascii_digit(c, "POSTNET")? as usize;
        for bit in POSTNET_CHARS[digit] {
            bars.push(if *bit == 1 {
                PostnetBar::Full
            } else {
                PostnetBar::Short
            });
        }
    }
    bars.push(PostnetBar::Full);
    debug!(bars = bars.len(), "POSTNET 编码完成");
    Ok(bars)
}

/// 将 ASCII 文本按映射表展开为扩展码制内容。
///
/// 形参 `text`：原始文本；`table`：128 项映射表；`context`：错误消息中的码制名。
fn extend_text(text: &str, table: &[&str; 128], context: &str) -> Result<String, AppError> {
    let mut converted = String::with_capacity(text.len());
    for c in text.chars() {
        let index = c as usize;
        if index >= table.len() {
            return Err(AppError::internal(format!(
                "{context} 仅支持 ASCII 字符，实际字符: {c:?}"
            )));
        }
        converted.push_str(table[index]);
    }
    Ok(converted)
}

/// Code39 字符索引（JBarcode `getCharIndex`）。
///
/// 形参 `c`：Code39 基本字符。
fn code39_index(c: char) -> Result<usize, AppError> {
    match c {
        '0'..='9' => Ok(usize::from(c as u8 - b'0')),
        'A'..='Z' => Ok(10 + usize::from(c as u8 - b'A')),
        '-' => Ok(36),
        '.' => Ok(37),
        ' ' => Ok(38),
        '$' => Ok(39),
        '/' => Ok(40),
        '+' => Ok(41),
        '%' => Ok(42),
        _ => Err(AppError::internal(format!(
            "CODE_39 Extended 映射后含不支持字符: {c:?}"
        ))),
    }
}

/// 编码 Code39 Extended（ASCII 映射后按源宽窄比例展开，无校验位）。
///
/// 源 `createCode39Extended` 关闭校验位（`setCheckDigit(false)`），使用
/// `WideRatioCodedPainter`：每个 9 元素模式按序号交替条/空，宽 2 模块、窄 1 模块，
/// 字符之间与起止符前各一个窄空白。
///
/// 形参 `text`：ASCII 文本。
pub(crate) fn code39_extended(text: &str) -> Result<Vec<bool>, AppError> {
    let converted = extend_text(text, &CODE39_EXT, "CODE_39 Extended")?;
    if converted.is_empty() {
        return Err(AppError::internal("CODE_39 Extended 内容为空"));
    }
    let mut bits = Vec::new();
    push_wide_ratio(&mut bits, &CODE39_GUARD);
    bits.push(false);
    for c in converted.chars() {
        push_wide_ratio(&mut bits, CODE39_WIDTHS[code39_index(c)?]);
        bits.push(false);
    }
    push_wide_ratio(&mut bits, &CODE39_GUARD);
    debug!(modules = bits.len(), "Code39 Extended 编码完成");
    Ok(bits)
}

/// Code93 字符索引（JBarcode `getCharIndex`，含 4 类移位符）。
///
/// 形参 `c`：Code93 基本字符或 JBarcode 移位符。
fn code93_index(c: char) -> Result<usize, AppError> {
    match c {
        '0'..='9' => Ok(usize::from(c as u8 - b'0')),
        'A'..='Z' => Ok(10 + usize::from(c as u8 - b'A')),
        '-' => Ok(36),
        '.' => Ok(37),
        ' ' => Ok(38),
        '$' => Ok(39),
        '/' => Ok(40),
        '+' => Ok(41),
        '%' => Ok(42),
        '\u{00B9}' => Ok(43),
        '\u{00B3}' => Ok(44),
        '\u{00A3}' => Ok(45),
        '\u{00B2}' => Ok(46),
        _ => Err(AppError::internal(format!(
            "CODE_93 Extended 映射后含不支持字符: {c:?}"
        ))),
    }
}

/// 编码 Code93（含 C/K 两个 mod 47 校验符）。
///
/// 形参 `text`：已转换为 Code93 基本字符与移位符的文本。
fn code93_with_checksums(text: &str) -> Result<Vec<bool>, AppError> {
    if text.is_empty() {
        return Err(AppError::internal("CODE_93 Extended 内容为空"));
    }
    let indices: Vec<usize> = text.chars().map(code93_index).collect::<Result<_, _>>()?;
    let mut sum = 0usize;
    for (position, index) in indices.iter().rev().enumerate() {
        let weight = (position % 20) + 1;
        sum += index * weight;
    }
    let c_check = sum % 47;
    let mut with_c = indices.clone();
    with_c.push(c_check);
    let mut sum = 0usize;
    for (position, index) in with_c.iter().rev().enumerate() {
        let weight = (position % 15) + 1;
        sum += index * weight;
    }
    let k_check = sum % 47;
    let mut bits = Vec::new();
    push_bits(&mut bits, &CODE93_GUARD);
    for index in indices.into_iter().chain([c_check, k_check]) {
        push_bits(&mut bits, CODE93_WIDTHS[index]);
    }
    push_bits(&mut bits, &CODE93_GUARD);
    push_bits(&mut bits, &[1]);
    debug!(modules = bits.len(), "Code93 Extended 编码完成");
    Ok(bits)
}

/// 编码 Code93 Extended（ASCII 映射后按 Code93 含 C/K 校验）。
///
/// 形参 `text`：ASCII 文本。
pub(crate) fn code93_extended(text: &str) -> Result<Vec<bool>, AppError> {
    let converted = extend_text(text, &CODE93_EXT, "CODE_93 Extended")?;
    code93_with_checksums(&converted)
}

/// 查 Royal Mail CBC 字符的 4 态码字。
///
/// 形参 `c`：字符（数字、大写字母或起止括号）。
fn royal_mail_codeword(c: char) -> Result<&'static str, AppError> {
    ROYAL_MAIL_CHARS
        .iter()
        .find(|(key, _)| *key == c)
        .map(|(_, codeword)| *codeword)
        .ok_or_else(|| AppError::internal(format!("Royal Mail CBC 不支持字符: {c:?}")))
}

/// 把 4 态码字数字串转为状态序列。
///
/// 形参 `codewords`：逐字符 4 态码字（每个 4 位）。
fn royal_mail_states(codewords: &str) -> Result<Vec<FourState>, AppError> {
    codewords
        .chars()
        .map(|c| match c {
            '0' => Ok(FourState::Track),
            '1' => Ok(FourState::Ascender),
            '2' => Ok(FourState::Descender),
            '3' => Ok(FourState::Full),
            other => Err(AppError::internal(format!(
                "Royal Mail CBC 码字非法: {other:?}"
            ))),
        })
        .collect()
}

/// 去掉 Royal Mail CBC 的起止括号。
///
/// 形参 `text`：原始文本。
fn royal_mail_remove_start_stop(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '(' | '[' | ')' | ']'))
        .collect()
}

/// 计算 Royal Mail CBC 校验字符。
///
/// 形参 `text`：不含起止括号的数据文本。
pub(crate) fn royal_mail_check(text: &str) -> Result<char, AppError> {
    let mut upper_sum = 0i32;
    let mut lower_sum = 0i32;
    for c in text.chars() {
        let codeword = royal_mail_codeword(c)?;
        for (index, digit) in codeword.chars().enumerate() {
            let value = digit.to_digit(10).unwrap_or_default() as i32;
            let multiplier = [4, 2, 1, 0][index];
            upper_sum += ((value & 1) * multiplier) % 6;
            lower_sum += (((value & 2) >> 1) * multiplier) % 6;
        }
    }
    let mut row = upper_sum % 6;
    if row == 0 {
        row = 5;
    } else {
        row -= 1;
    }
    let mut column = lower_sum % 6;
    if column == 0 {
        column = 5;
    } else {
        column -= 1;
    }
    let index = row * 6 + column;
    Ok(if index < 10 {
        char::from(b'0' + index as u8)
    } else {
        char::from(b'A' + (index - 10) as u8)
    })
}

/// 编码 Royal Mail CBC（含校验字符与起止括号）。
///
/// 形参 `text`：数字/大写字母文本，可带括号起止符。
pub(crate) fn royal_mail(text: &str) -> Result<FourStateBars, AppError> {
    if text.is_empty() {
        return Err(AppError::internal("Royal Mail Customer Barcode 内容为空"));
    }
    let data = royal_mail_remove_start_stop(text);
    let check = royal_mail_check(&data)?;
    let normalized = format!("({data}{check})");
    let mut states = Vec::with_capacity(normalized.len() * 4);
    for c in normalized.chars() {
        states.extend(royal_mail_states(royal_mail_codeword(c)?)?);
    }
    debug!(bars = states.len(), "Royal Mail CBC 编码完成");
    Ok(FourStateBars {
        states,
        module_ratio: ROYAL_MAIL_MODULE_RATIO,
        track_ratio: ROYAL_MAIL_TRACK_RATIO,
        ascender_ratio: ROYAL_MAIL_ASCENDER_RATIO,
    })
}

/// 生成 n 取 k 的 13 位查找表（Barcode4J `initializeNof13Table`）。
///
/// 形参 `table`：输出表；`n`：置位数。
fn initialize_nof13_table(table: &mut [u16], n: u32) {
    let mut lower = 0usize;
    let mut upper = table.len() - 1;
    for count in 0u32..8192 {
        let bit_count = count.count_ones();
        if bit_count != n {
            continue;
        }
        // 16 位反转后右移 3 位，等价于 13 位反转。
        let reverse = (count.reverse_bits() >> 19) & 0x1FFF;
        if reverse < count {
            continue;
        }
        if count == reverse {
            table[upper] = count as u16;
            upper = upper.saturating_sub(1);
        } else {
            table[lower] = count as u16;
            lower += 1;
            table[lower] = reverse as u16;
            lower += 1;
        }
    }
}

/// USPS Intelligent Mail 条形映射项。
struct UspsBarMapping {
    /// 下延字符索引（A 起 0）。
    desc_char: usize,
    /// 下延位掩码。
    desc_bit: u16,
    /// 上延字符索引（A 起 0）。
    asc_char: usize,
    /// 上延位掩码。
    asc_bit: u16,
}

/// 解析 USPS IM 条形映射表常量。
fn usps_bar_table() -> Result<Vec<UspsBarMapping>, AppError> {
    let mut rows = Vec::with_capacity(65);
    for line in USPS_BAR_TABLE.lines() {
        let mut fields = line.split(';');
        let number: usize = fields
            .next()
            .ok_or_else(|| AppError::internal("USPS IM 条形映射缺少行号"))?
            .parse()
            .map_err(|error| AppError::internal(format!("USPS IM 条形映射行号非法: {error}")))?;
        if number != rows.len() + 1 {
            return Err(AppError::internal("USPS IM 条形映射行号不连续"));
        }
        let desc_char = usps_char_index(fields.next())?;
        let desc_bit = usps_bit_index(fields.next())?;
        let asc_char = usps_char_index(fields.next())?;
        let asc_bit = usps_bit_index(fields.next())?;
        rows.push(UspsBarMapping {
            desc_char,
            desc_bit,
            asc_char,
            asc_bit,
        });
    }
    if rows.len() != 65 {
        return Err(AppError::internal("USPS IM 条形映射应为 65 行"));
    }
    Ok(rows)
}

/// 解析映射表中的字符列（A-J）。
///
/// 形参 `field`：CSV 字段。
fn usps_char_index(field: Option<&str>) -> Result<usize, AppError> {
    let text = field.ok_or_else(|| AppError::internal("USPS IM 条形映射缺字段"))?;
    let c = text
        .chars()
        .next()
        .ok_or_else(|| AppError::internal("USPS IM 条形映射字符为空"))?;
    let index = c as usize;
    if (b'A' as usize..=b'J' as usize).contains(&index) {
        Ok(index - b'A' as usize)
    } else {
        Err(AppError::internal(format!(
            "USPS IM 条形映射字符非法: {c:?}"
        )))
    }
}

/// 解析映射表中的位索引列（0-12）。
///
/// 形参 `field`：CSV 字段。
fn usps_bit_index(field: Option<&str>) -> Result<u16, AppError> {
    let text = field.ok_or_else(|| AppError::internal("USPS IM 条形映射缺字段"))?;
    let index: u16 = text
        .parse()
        .map_err(|error| AppError::internal(format!("USPS IM 条形映射位非法: {error}")))?;
    if index < 13 {
        Ok(1 << index)
    } else {
        Err(AppError::internal("USPS IM 条形映射位超出 0-12"))
    }
}

/// 计算 USPS IM 的帧校验序列（11 位 CRC，生成多项式 0x0F35）。
///
/// 形参 `binary`：13 字节大端位流。
fn usps_calc_fcs(binary: &[u8; 13]) -> u16 {
    let mut fcs: u16 = 0x07FF;
    for (byte_index, byte) in binary.iter().enumerate() {
        let (start_bit, mut data) = if byte_index == 0 {
            (2usize, u16::from(*byte) << 5)
        } else {
            (0usize, u16::from(*byte) << 3)
        };
        for _ in start_bit..8 {
            if ((fcs ^ data) & 0x0400) != 0 {
                fcs = (fcs << 1) ^ 0x0F35;
            } else {
                fcs <<= 1;
            }
            fcs &= 0x07FF;
            data <<= 1;
        }
    }
    fcs
}

/// 将 31 位以内数字消息转换为 104 位以内的整数。
///
/// 形参 `text`：规范化后的 20-31 位数字文本。
fn usps_convert_to_binary(text: &str) -> Result<u128, AppError> {
    let length = text.len();
    if !(20..=31).contains(&length) {
        return Err(AppError::internal(format!(
            "USPS Intelligent Mail 内容长度应为 20-31 位数字，实际 {length}"
        )));
    }
    if !text.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::internal(
            "USPS Intelligent Mail 仅支持 ASCII 数字",
        ));
    }
    let routing = &text[20..];
    let routing_value: u128 = match routing.len() {
        0 => 0,
        5 => {
            routing
                .parse::<u128>()
                .map_err(|error| AppError::internal(format!("USPS IM 路由码非法: {error}")))?
                + 1
        }
        9 => {
            routing
                .parse::<u128>()
                .map_err(|error| AppError::internal(format!("USPS IM 路由码非法: {error}")))?
                + 100_000
                + 1
        }
        11 => {
            routing
                .parse::<u128>()
                .map_err(|error| AppError::internal(format!("USPS IM 路由码非法: {error}")))?
                + 1_000_000_000
                + 100_000
                + 1
        }
        other => {
            return Err(AppError::internal(format!(
                "USPS Intelligent Mail 路由码长度应为 0/5/9/11，实际 {other}"
            )));
        }
    };
    let tracking = &text[..20];
    let mut binary = routing_value;
    let mut digits = tracking.chars();
    let first = digits
        .next()
        .ok_or_else(|| AppError::internal("USPS IM 跟踪码为空"))?;
    binary = binary * 10 + first.to_digit(10).unwrap_or_default() as u128;
    let second = digits
        .next()
        .ok_or_else(|| AppError::internal("USPS IM 跟踪码为空"))?;
    binary = binary * 5 + second.to_digit(10).unwrap_or_default() as u128;
    for c in digits {
        binary = binary * 10 + c.to_digit(10).unwrap_or_default() as u128;
    }
    Ok(binary)
}

/// 将整数转为 13 字节大端位流。
///
/// 形参 `binary`：104 位以内的整数。
fn usps_to_13_bytes(binary: u128) -> [u8; 13] {
    let bytes = binary.to_be_bytes();
    let mut result = [0u8; 13];
    result.copy_from_slice(&bytes[3..]);
    result
}

/// 计算 10 个码字（除以 1365/636 的混合进制）。
///
/// 形参 `binary`：104 位以内的整数。
fn usps_convert_to_codewords(mut binary: u128) -> [u32; 10] {
    let mut codewords = [0u32; 10];
    codewords[9] = (binary % 636) as u32;
    binary /= 636;
    for index in (1..=8).rev() {
        codewords[index] = (binary % 1365) as u32;
        binary /= 1365;
    }
    codewords[0] = binary as u32;
    codewords
}

/// 按 FCS 修改码字（J 码字翻倍、A 码字加 659）。
///
/// 形参 `codewords`：原始 10 码字；`fcs`：帧校验序列。
fn usps_modify_codewords(mut codewords: [u32; 10], fcs: u16) -> [u32; 10] {
    codewords[9] *= 2;
    if (fcs & 0x0400) != 0 {
        codewords[0] += 659;
    }
    codewords
}

/// 把码字转为 10 个 13 位字符（5-of-13 或 2-of-13）。
///
/// 形参 `codewords`：修改后的码字；`fcs`：帧校验序列。
fn usps_convert_to_characters(codewords: [u32; 10], fcs: u16) -> Result<[u16; 10], AppError> {
    let mut five_of_13 = [0u16; 1287];
    initialize_nof13_table(&mut five_of_13, 5);
    let mut two_of_13 = [0u16; 78];
    initialize_nof13_table(&mut two_of_13, 2);
    let mut characters = [0u16; 10];
    for (index, codeword) in codewords.iter().enumerate() {
        let value = if (*codeword as usize) < five_of_13.len() {
            five_of_13[*codeword as usize]
        } else {
            *two_of_13
                .get(*codeword as usize - five_of_13.len())
                .ok_or_else(|| AppError::internal("USPS IM 码字超出查表范围"))?
        };
        characters[index] = if (fcs & (1 << index)) != 0 {
            !value & 0x1FFF
        } else {
            value
        };
    }
    Ok(characters)
}

/// 把 10 个字符按条形映射转为 65 个 4 态条。
///
/// 形参 `characters`：10 个 13 位字符。
fn usps_convert_to_bars(characters: &[u16; 10]) -> Result<Vec<FourState>, AppError> {
    let table = usps_bar_table()?;
    let mut states = Vec::with_capacity(65);
    for mapping in table {
        let mut value = 0u8;
        if (characters[mapping.asc_char] & mapping.asc_bit) != 0 {
            value |= 1;
        }
        if (characters[mapping.desc_char] & mapping.desc_bit) != 0 {
            value |= 2;
        }
        states.push(match value {
            0 => FourState::Track,
            1 => FourState::Ascender,
            2 => FourState::Descender,
            _ => FourState::Full,
        });
    }
    Ok(states)
}

/// 编码 USPS Intelligent Mail（65 条 4 态码）。
///
/// 形参 `text`：20-31 位数字，可含连字符（连字符与非数字字符被忽略，源同）。
pub(crate) fn usps_intelligent_mail(text: &str) -> Result<FourStateBars, AppError> {
    let normalized: String = text.chars().filter(char::is_ascii_digit).collect();
    if normalized.is_empty() {
        return Err(AppError::internal("USPS Intelligent Mail 内容为空"));
    }
    let binary = usps_convert_to_binary(&normalized)?;
    let fcs = usps_calc_fcs(&usps_to_13_bytes(binary));
    let codewords = usps_modify_codewords(usps_convert_to_codewords(binary), fcs);
    let characters = usps_convert_to_characters(codewords, fcs)?;
    let states = usps_convert_to_bars(&characters)?;
    debug!(bars = states.len(), "USPS Intelligent Mail 编码完成");
    Ok(FourStateBars {
        states,
        module_ratio: USPS_MODULE_RATIO,
        track_ratio: USPS_TRACK_RATIO,
        ascender_ratio: USPS_ASCENDER_RATIO,
    })
}

/// 计算 UCC/EAN-128 的 mod 10 校验位（Barbecue 累加器口径）。
///
/// 起始码 105 加数据按两位一组（C 模式码值）乘位置累加后取模 10；
/// 奇数长度时末位不参与（源 CharBuffer 半满丢弃）。
///
/// 形参 `data`：纯数字数据。
fn ucc_mod10_check_digit(data: &str) -> Result<u8, AppError> {
    let mut sum: u32 = 105;
    let digits: Vec<u32> = data
        .chars()
        .map(|c| ascii_digit(c, "UCC/EAN-128"))
        .collect::<Result<_, _>>()?;
    for (position, pair) in (1u32..).zip(digits.as_chunks::<2>().0) {
        let code = pair[0] * 10 + pair[1];
        sum = sum.wrapping_add(code.wrapping_mul(position));
    }
    Ok((sum % 10) as u8)
}

/// 拆出 UCC-128 文本的 AI 与数据。
///
/// 形参 `text`：以 `(` 开头时按 `(AI)DATA` 拆分，否则按 EAN-128 语义使用 AI `01`。
fn split_ucc_text(text: &str) -> Result<(String, String), AppError> {
    if let Some(rest) = text.strip_prefix('(') {
        let close = rest
            .find(')')
            .ok_or_else(|| AppError::internal("UCC_128 应用标识缺少右括号"))?;
        let ai = &rest[..close];
        let data = &rest[close + 1..];
        if ai.is_empty() {
            return Err(AppError::internal("UCC_128 应用标识为空"));
        }
        Ok((ai.to_owned(), data.to_owned()))
    } else {
        Ok(("01".to_owned(), text.to_owned()))
    }
}

/// 编码 UCC/EAN-128 或 GS1-128（FNC1 + AI + 数据 + mod 10 校验）。
///
/// 形参 `gs1`：true 表示 GS1_128（固定 AI `01`，忽略括号语义）；
/// 形参 `text`：内容文本。
pub(crate) fn ucc_ean128(gs1: bool, text: &str) -> Result<Vec<bool>, AppError> {
    if text.is_empty() {
        return Err(AppError::internal("UCC/EAN-128 内容为空"));
    }
    let (ai, data) = if gs1 {
        ("01".to_owned(), text.to_owned())
    } else {
        split_ucc_text(text)?
    };
    let check = ucc_mod10_check_digit(&data)?;
    let mut digits = format!("{ai}{data}{check}");
    // 源 Barbecue Code128C 逐对编码，奇数位时丢弃末尾半对（校验位可能被丢弃），
    // 与 Java 实测 UCC `(402)12345` 的位串一致。
    if digits.chars().count() % 2 == 1 {
        digits.pop();
    }
    let contents = format!("\u{00f1}{digits}");
    let hints = rxing::EncodeHints {
        ForceCodeSet: Some("C".to_owned()),
        ..rxing::EncodeHints::default()
    };
    let writer = rxing::oned::Code128Writer;
    let bits = writer
        .encode_oned_with_hints(&contents, &hints)
        .map_err(|error| AppError::internal(format!("UCC/EAN-128 编码失败: {error}")))?;
    Ok(bits)
}

/// 编码 BOOKLAND（ISBN-10 去连字符后前 9 位加 `978` 前缀，按 EAN-13 校验）。
///
/// 形参 `text`：ISBN-10 文本，可含连字符。
pub(crate) fn bookland(text: &str) -> Result<Vec<bool>, AppError> {
    let isbn: String = text.chars().filter(|c| *c != '-').collect();
    let length = isbn.chars().count();
    if length != 10 {
        return Err(AppError::internal(format!(
            "BOOKLAND 需要 10 位 ISBN，实际 {length}"
        )));
    }
    // 源 Bookland 只取前 9 位并忽略 ISBN-10 校验位（可为 X/Z 等非数字）。
    let first_nine: String = isbn.chars().take(9).collect();
    for c in first_nine.chars() {
        ascii_digit(c, "BOOKLAND")?;
    }
    let ean = format!("978{first_nine}");
    let code = barcoders::sym::ean13::EAN13::new(&ean)
        .map_err(|error| AppError::internal(format!("BOOKLAND 编码失败: {error}")))?;
    Ok(code.encode().into_iter().map(|bit| bit == 1).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 把位串折叠为 0/1 字符串，便于与 Java 实测向量比对。
    fn bits_string(bits: &[bool]) -> String {
        bits.iter()
            .map(|bit| if *bit { '1' } else { '0' })
            .collect()
    }

    /// 把 POSTNET 条高折叠为 0/1 字符串（1 为高条）。
    fn postnet_string(bars: &[PostnetBar]) -> String {
        bars.iter()
            .map(|bar| match bar {
                PostnetBar::Full => '1',
                PostnetBar::Short => '0',
            })
            .collect()
    }

    /// 把四态状态折叠为 0-3 数字串。
    fn four_state_string(states: &[FourState]) -> String {
        states
            .iter()
            .map(|state| match state {
                FourState::Track => '0',
                FourState::Ascender => '1',
                FourState::Descender => '2',
                FourState::Full => '3',
            })
            .collect()
    }

    #[test]
    fn should_compute_code11_checks_like_jbarcode() {
        assert_eq!(code11_checks("123").expect("校验"), "10");
        assert_eq!(code11_checks("1234567890").expect("校验"), "14");
        assert_eq!(code11_checks("0123456789").expect("校验"), "03");
        assert_eq!(code11_checks("123-45").expect("校验"), "5");
    }

    #[test]
    fn should_encode_code11_with_java_vectors() {
        // 向量来自 %TEMP% 探针直接调用 JBarcode Code11Encoder.encode(text + computeCheckSum)。
        assert_eq!(
            bits_string(&code11("123").expect("编码")),
            "101100101101011010010110110010101101011010101101011001"
        );
        assert_eq!(
            bits_string(&code11("1234567890").expect("编码")),
            "1011001011010110100101101100101010110110110110101001101010100110110100101101010101011011010110101101101011001"
        );
        assert_eq!(
            bits_string(&code11("123-45").expect("编码")),
            "1011001011010110100101101100101010110101011011011011010110110101011001"
        );
    }

    #[test]
    fn should_reject_code11_non_digits() {
        assert!(code11("12A").is_err());
        assert!(code11("").is_err());
    }

    #[test]
    fn should_compute_msi_checks_with_java_vectors() {
        assert_eq!(msi_check_digit("1234").expect("校验"), 4);
        assert_eq!(msi_check_digit("1234567890").expect("校验"), 3);
        assert_eq!(msi_check_digit("0").expect("校验"), 0);
        // 源 Integer.parseInt 对 20 位奇数位组成的数字溢出并抛异常。
        assert!(msi_check_digit("12345678901234567890").is_err());
    }

    #[test]
    fn should_encode_msi_with_java_vectors() {
        assert_eq!(
            bits_string(&msi_plessey("1234").expect("编码")),
            "1101001001001101001001101001001001101101001101001001001101001001001"
        );
        assert_eq!(
            bits_string(&msi_plessey("1234567890").expect("编码")),
            "1101001001001101001001101001001001101101001101001001001101001101001101101001001101101101101001001001101001001101001001001001001001101101001"
        );
        assert_eq!(
            bits_string(&msi_plessey("0").expect("编码")),
            "1101001001001001001001001001001"
        );
        assert!(msi_plessey("12A4").is_err());
    }

    #[test]
    fn should_compute_standard_2of5_checks_like_jbarcode() {
        assert_eq!(standard_2of5_check_digit("123").expect("校验"), 6);
        assert_eq!(standard_2of5_check_digit("12345").expect("校验"), 7);
        assert_eq!(standard_2of5_check_digit("0").expect("校验"), 0);
        assert_eq!(standard_2of5_check_digit("9876543210").expect("校验"), 5);
    }

    #[test]
    fn should_encode_standard_2of5_with_java_vectors() {
        // 向量来自 %TEMP% 探针直接调用 JBarcodeFactory.createStandard2of5()
        // （WideRatioCodedPainter：宽 2/窄 1，条/空交替，含校验位）。
        assert_eq!(
            bits_string(&standard_2of5("123").expect("编码")),
            "110110101101010101101011010101101101101010101011011010101101011"
        );
        assert_eq!(
            bits_string(&standard_2of5("12345").expect("编码")),
            "110110101101010101101011010101101101101010101010110101101101011010101010101101101101011"
        );
        assert_eq!(
            bits_string(&standard_2of5("0").expect("编码")),
            "110110101010110110101010110110101101011"
        );
        assert_eq!(
            bits_string(&standard_2of5("9876543210").expect("编码")),
            "110110101011010110101101010110101010101101101011011010101101011010101010110101101101101010101011010101101101010101101010110110101101011010101101011"
        );
    }

    #[test]
    fn should_compute_postnet_checks_like_jbarcode() {
        assert_eq!(postnet_check_text("12345").expect("校验"), "5");
        assert_eq!(postnet_check_text("123456789").expect("校验"), "5");
        assert_eq!(postnet_check_text("12345678901").expect("校验"), "4");
        // 源 `String.valueOf(10 - sum%10)`：整除时返回两位字符串 "10"。
        assert_eq!(postnet_check_text("12340").expect("校验"), "10");
        assert_eq!(postnet_check_text("00000").expect("校验"), "10");
    }

    #[test]
    fn should_encode_postnet_with_java_vectors() {
        assert_eq!(
            postnet_string(&postnet("12345").expect("编码")),
            "10001100101001100100101010010101"
        );
        assert_eq!(
            postnet_string(&postnet("123456789").expect("编码")),
            "1000110010100110010010101001100100011001010100010101"
        );
        assert_eq!(
            postnet_string(&postnet("12345678901").expect("编码")),
            "10001100101001100100101010011001000110010101001100000011010011"
        );
        // 校验位 "10" 编码为两个数字位（源 12340 的校验和 10）。
        let full = postnet("12340").expect("编码");
        assert_eq!(full.len(), 2 + 7 * 5);
        assert_eq!(
            postnet_string(&full),
            "1000110010100110010011100000011110001"
        );
        // 全零数据同样得到 "10" 校验位。
        assert_eq!(
            postnet_string(&postnet("00000").expect("编码")),
            "1110001100011000110001100000011110001"
        );
    }

    #[test]
    fn should_encode_code39_extended_with_java_vectors() {
        // 向量来自 %TEMP% 探针直接调用 JBarcodeFactory.createCode39Extended()
        // （WideRatioCodedPainter：宽 2/窄 1，条/空交替，校验位关闭）。
        assert_eq!(
            bits_string(&code39_extended("A+B").expect("编码")),
            "10010110110101101010010110100100101001011010101001101011010010110100101101101"
        );
        assert_eq!(
            bits_string(&code39_extended("Hello").expect("编码")),
            "1001011011010110101001101010010100100101101011001010100101001001010110101001101001010010010101101010011010010100100101101011010010100101101101"
        );
        assert_eq!(
            bits_string(&code39_extended("CODE39").expect("编码")),
            "1001011011010110110100101011010110100101010110010110110101100101011011001010101011001011010100101101101"
        );
        assert_eq!(
            bits_string(&code39_extended("12345").expect("编码")),
            "100101101101011010010101101011001010110110110010101010100110101101101001101010100101101101"
        );
        assert!(code39_extended("标签").is_err());
        assert!(code39_extended("").is_err());
    }

    #[test]
    fn should_encode_code93_extended_with_java_vectors() {
        assert_eq!(
            bits_string(&code93_extended("Hello, World!").expect("编码")),
            "1010111101011001001110101101100100101110101101010110001110101101010110001110101101001011001110110101010110001110100101011011001110101101001011001110101101101100101110101101010110001110101101100101001110110101101010001000110101011010001010111101"
        );
        assert_eq!(
            bits_string(&code93_extended("abcXYZ0123").expect("编码")),
            "1010111101110101101101010001110101101101001001110101101101000101011001101001101101001110101000101001010010001010001001010000101001101101100010101010111101"
        );
        assert_eq!(
            bits_string(&code93_extended("A+B").expect("编码")),
            "1010111101101010001110110101000110101101001001001110101100100101010111101"
        );
    }

    #[test]
    fn should_compute_royal_mail_checks_and_states() {
        // 源 normalizeMessage：去起止括号、追加校验字符并加回括号。
        let rm = royal_mail("HELLO").expect("编码");
        assert_eq!(four_state_string(&rm.states), "12310033030033003103222113");
        let rm = royal_mail("123456789").expect("编码");
        assert_eq!(
            four_state_string(&rm.states),
            "102130231201320312211012303030321210322113"
        );
        // 已带括号与不带括号结果一致（源 removeStartStop）。
        let bracketed = royal_mail("(HELLO)").expect("编码");
        assert_eq!(
            four_state_string(&bracketed.states),
            "12310033030033003103222113"
        );
    }

    #[test]
    fn should_encode_usps_intelligent_mail_with_java_vectors() {
        let usps = usps_intelligent_mail("01234567094987654321-01234567891").expect("编码");
        assert_eq!(
            four_state_string(&usps.states),
            "11203323021201121103202211122020021312122203332200012311123021121"
        );
        let usps = usps_intelligent_mail("01234567094987654321").expect("编码");
        assert_eq!(
            four_state_string(&usps.states),
            "10031002001201100202010021322312323033333010311110233021123032020"
        );
        // 长度不足 20 位时源抛异常。
        assert!(usps_intelligent_mail("1234567890").is_err());
        assert!(usps_intelligent_mail("").is_err());
    }

    #[test]
    fn should_encode_ucc_ean128_with_java_vectors() {
        let expected = "11010011100111101011101100110110011001001000110001000101111011011010111100010110110011001101100110010011011100100100110001100011101011";
        assert_eq!(
            bits_string(&ucc_ean128(false, "0941919600001").expect("编码")),
            expected
        );
        assert_eq!(
            bits_string(&ucc_ean128(false, "(01)0941919600001").expect("编码")),
            expected
        );
        assert_eq!(
            bits_string(&ucc_ean128(true, "0941919600001").expect("编码")),
            expected
        );
        // 源 Barbecue 对奇数位数据丢弃末尾半对：`(402)12345` 与 `(402)1234`
        // 的条码位串完全相同（数据 40212345），Java 实测固化。
        let odd = bits_string(&ucc_ean128(false, "(402)12345").expect("编码"));
        let even = bits_string(&ucc_ean128(false, "(402)1234").expect("编码"));
        assert_eq!(odd, even);
        assert_eq!(
            odd,
            "110100111001111010111011000101000110111001001110110111010111011000110100011101100011101011"
        );
        // 源 UCC 空数据：校验和 105%10=5，FNC1+01+5（奇数位丢弃 5）→ FNC1+01。
        assert_eq!(
            bits_string(&ucc_ean128(false, "(01)").expect("编码")),
            "110100111001111010111011001101100100100110001100011101011"
        );
        assert_eq!(
            bits_string(&ucc_ean128(false, "(402)").expect("编码")),
            "11010011100111101011101100010100011100101100110111011101100011101011"
        );
        assert!(ucc_ean128(false, "(01").is_err());
        assert!(ucc_ean128(false, "12A4").is_err());
    }

    #[test]
    fn should_encode_bookland_with_java_vectors() {
        assert_eq!(
            bits_string(&bookland("968-26-1240-3").expect("编码")),
            "10101110110001001001011101011110001001001001101010101000011001101101100101110011100101011100101"
        );
        assert_eq!(
            bits_string(&bookland("0306406152").expect("编码")),
            "10101110110001001010011101111010100111010111101010101110011100101010000110011010011101000100101"
        );
        // 源只取前 9 位数字并忽略 ISBN-10 第 10 位（可为 X/Z 等）。
        let x = bits_string(&bookland("030640615X").expect("X 校验位"));
        let z = bits_string(&bookland("030640615Z").expect("Z 校验位"));
        let digits = bits_string(&bookland("0306406152").expect("数字校验位"));
        assert_eq!(x, digits);
        assert_eq!(z, digits);
        assert!(bookland("968-26-1240").is_err());
        assert!(bookland("abcdefghij").is_err());
    }
}
