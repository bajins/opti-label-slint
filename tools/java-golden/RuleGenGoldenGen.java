import com.bajins.optilabel.util.regex.FoldedRange;
import com.bajins.optilabel.util.regex.IgnoredRangeReverter;
import com.bajins.optilabel.util.regex.QrTemplateComposer;
import com.bajins.optilabel.util.regex.RegexComposer;
import com.bajins.optilabel.util.regex.ValueTier;
import com.bajins.optilabel.util.regex.WorkbenchModel;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * P5 规则合成/回显 Java Golden 生成器。
 * <p>
 * 用源 Java 项目未混淆的 {@code target\classes} 直接调用 {@link RegexComposer}、
 * {@link QrTemplateComposer}、{@link IgnoredRangeReverter} 与 {@link WorkbenchModel}
 * 的公开入口，把输入用例与源实现产出的期望值分别写为 {@code cases.json} 与
 * {@code golden.json}。期望值不在生成器内手写，全部由源实现计算，保证 Rust 端口
 * 逐字对齐源算法。输出目录必须位于系统临时目录，由生成脚本再复制到仓库夹具目录。
 * </p>
 */
public final class RuleGenGoldenGen {

    private RuleGenGoldenGen() {
    }

    /**
     * 入口。
     *
     * @param args 依次为输出目录（必须位于系统临时目录内）
     * @throws IOException 写文件失败时抛出
     */
    public static void main(String[] args) throws IOException {
        if (args.length < 1) {
            System.err.println("用法: RuleGenGoldenGen <outDir>");
            System.exit(2);
            return;
        }
        Path outDir = Path.of(args[0]).toAbsolutePath().normalize();
        ensureSafeOutputDir(outDir);
        Files.createDirectories(outDir);

        List<String> cases = new ArrayList<>();
        List<String> golden = new ArrayList<>();
        addRegexCases(cases, golden);
        addQrCases(cases, golden);
        addRevertCases(cases, golden);
        addCountCases(cases, golden);
        addExtractCases(cases, golden);
        addModelCases(cases, golden);

        Files.writeString(outDir.resolve("cases.json"), arrayText(cases), StandardCharsets.UTF_8);
        Files.writeString(outDir.resolve("golden.json"), arrayText(golden), StandardCharsets.UTF_8);
        System.out.println("RuleGenGoldenGen 完成: cases=" + cases.size());
    }

    // ===== 行轨正则合成用例 =====

    /**
     * 行轨 {@link RegexComposer} 合成用例（源测试断言覆盖的输入 + 边界组合）。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     */
    private static void addRegexCases(List<String> cases, List<String> golden) {
        // 补充平面变体选择符 VS17-256（U+E0100 等）：源按 UTF-16 码元转义，代理码元不命中
        // 不可见清单，原样输出；BMP 变体选择符 VS1-16 仍输出 \x{FE0F}。
        String supplementaryVariation = new String(Character.toChars(0xE0100));
        regexCase(cases, golden, "regex-supplementary-variation-selector",
                "PN" + supplementaryVariation + ": X1",
                List.of(m(6, 8, "n1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-bmp-variation-selector", "PN️: X1",
                List.of(m(5, 7, "n1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-colon-basic", "PN: ZXMP6A17GQTA",
                List.of(m(4, 16, "pn1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-numeric-tier", "LOT: 20260826",
                List.of(m(5, 13, "lot1", ValueTier.NUMERIC)), List.of());
        regexCase(cases, golden, "regex-multi-segments", "数量:12 单位:PCS",
                List.of(m(3, 5, "qty1", ValueTier.UNRESTRICTED),
                        m(9, 12, "unit1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-nested-contained", "PN: ZXMP6A17GQTA",
                List.of(m(4, 16, "pn1", ValueTier.UNRESTRICTED),
                        m(5, 8, "pn2", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-user-nested", "XMP6A17GQTA",
                List.of(m(0, 9, "lotno1", ValueTier.UNRESTRICTED),
                        m(3, 9, "lotno2", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-partial-word", "PN: ZXMP6A17GQTA",
                List.of(m(4, 7, "pn1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-adjacent", "123456",
                List.of(m(0, 3, "a1", ValueTier.UNRESTRICTED),
                        m(3, 6, "b1", ValueTier.NUMERIC)), List.of());
        regexCase(cases, golden, "regex-metachar", "A.B/C: X1",
                List.of(m(7, 9, "code1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-control-fs", "PN\u001C: ZXMP6A17GQTA",
                List.of(m(5, 17, "pn1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-zero-width-space", "PN\u200B: X1",
                List.of(m(5, 7, "n1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-tab", "PN\t: X1",
                List.of(m(5, 7, "n1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-hyphen-no-marks", "Lot-No:",
                List.of(), List.of());
        regexCase(cases, golden, "regex-fullwidth-colon", "PN：X1",
                List.of(m(3, 5, "pn1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-fullwidth-space", "PN　X1",
                List.of(m(3, 5, "pn1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-fullwidth-hyphen", "Lot－No:1",
                List.of(m(7, 8, "n1", ValueTier.NUMERIC)), List.of());
        regexCase(cases, golden, "regex-partial-overlap", "PN: ZXMP6A17GQTA",
                List.of(m(4, 10, "a1", ValueTier.UNRESTRICTED),
                        m(8, 16, "b1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-lookahead-in-main", "X-12345678-YZ",
                List.of(m(2, 10, "a1", ValueTier.NUMERIC),
                        m(6, 13, "b1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-mixed-lookahead", "0123456789",
                List.of(m(0, 2, "c1", ValueTier.UNRESTRICTED),
                        m(1, 8, "b1", ValueTier.UNRESTRICTED),
                        m(6, 9, "a1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-overlap-lookahead-sibling", "PN: ZXMP6A17GQTA",
                List.of(m(4, 10, "a1", ValueTier.UNRESTRICTED),
                        m(8, 16, "b1", ValueTier.UNRESTRICTED),
                        m(12, 15, "b2", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-chain-overlap", "0123456789ABC",
                List.of(m(0, 6, "c1", ValueTier.UNRESTRICTED),
                        m(2, 9, "b1", ValueTier.UNRESTRICTED),
                        m(4, 12, "b2", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-whitespace-span", "PN: AB CD EF",
                List.of(m(4, 9, "pn1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-no-overcapture", "NOTE: Q613593.D1-R002",
                List.of(m(6, 14, "lotno1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-fullwidth-tail", "PN: AB　CD",
                List.of(m(4, 6, "pn1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-full-line-blank", "QUANTITY: 1000",
                List.of(m(0, 14, "skucode1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-partial-row-blank", "LOT: ABC DEF",
                List.of(m(5, 12, "lotno1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-emoji", "PN: \uD83D\uDE00AB",
                List.of(m(4, 6, "emoji1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-chinese", "批号：A１B",
                List.of(m(3, 6, "v1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-special-escape", "A\\B$C'D\"E",
                List.of(), List.of());
        regexCase(cases, golden, "regex-no-marks", "A.B+C*D?E",
                List.of(), List.of());
        regexCase(cases, golden, "regex-tier-alnum", "X: A1B2C3",
                List.of(m(3, 9, "alnum1", ValueTier.ALPHANUMERIC)), List.of());
        regexCase(cases, golden, "regex-whole-line-no-blank", "ABC",
                List.of(m(0, 3, "all1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-fullwidth-space-whole-line", "AB　CD",
                List.of(m(0, 5, "all1", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-same-range-copy", "ABCDEF",
                List.of(m(0, 6, "outer", ValueTier.UNRESTRICTED),
                        m(0, 6, "inner", ValueTier.UNRESTRICTED)), List.of());
        regexCase(cases, golden, "regex-empty-text", "",
                List.of(), List.of());

        regexCase(cases, golden, "regex-fold-basic", "PN: ZXMP6A17GQTA",
                List.of(m(4, 10, "a1", ValueTier.UNRESTRICTED)),
                List.of(new FoldedRange(10, 16)));
        regexCase(cases, golden, "regex-fold-multiple", "AAA111BBB222CCC",
                List.of(m(3, 6, "n1", ValueTier.NUMERIC),
                        m(9, 12, "n2", ValueTier.NUMERIC)),
                List.of(new FoldedRange(0, 3), new FoldedRange(12, 15)));
        regexCase(cases, golden, "regex-fold-structure", "LOT: 20260826 X=ABC",
                List.of(m(16, 19, "lot1", ValueTier.UNRESTRICTED)),
                List.of(new FoldedRange(5, 13)));
        regexCase(cases, golden, "regex-fold-overlap-defensive", "PN: ZXMP6A17GQTA",
                List.of(m(4, 10, "a1", ValueTier.UNRESTRICTED)),
                List.of(new FoldedRange(6, 12)));
        regexCase(cases, golden, "regex-fold-leading", "Z12345:END",
                List.of(), List.of(new FoldedRange(0, 5)));
        regexCase(cases, golden, "regex-fold-trailing", "SN:A123456",
                List.of(m(0, 2, "sn1", ValueTier.UNRESTRICTED)),
                List.of(new FoldedRange(3, 10)));
        regexCase(cases, golden, "regex-fold-between", "LOT:20260826:END",
                List.of(m(0, 3, "lot1", ValueTier.UNRESTRICTED)),
                List.of(new FoldedRange(4, 12)));
        regexCase(cases, golden, "regex-fold-multiple-bare", "A12B34C",
                List.of(), List.of(new FoldedRange(1, 3), new FoldedRange(4, 6)));
        regexCase(cases, golden, "regex-fold-whole-line", "ABC",
                List.of(), List.of(new FoldedRange(0, 3)));
        regexCase(cases, golden, "regex-fold-adjacent-nonblank", "ABC111",
                List.of(m(0, 3, "a1", ValueTier.UNRESTRICTED)),
                List.of(new FoldedRange(3, 6)));
    }

    // ===== 码轨模板合成用例 =====

    /** 同构双码样例（结构相同、值不同，覆盖字面消歧与折叠歧义）。 */
    private static final String QR1 =
            "*PMJD32C-13*1P*2PMJD32C-13*T2532-R812392.D2*Q721*TQ721*1BR812392.D2-R001";
    private static final String QR2 =
            "*PZXMP6A17GQTA*1P*2PZXMP6A17GQTA*T2424-Q613593.D1*Q1000*TQ1000*1BQ613593.D1-R002";

    /**
     * 码轨 {@link QrTemplateComposer} 合成用例（字面/档位/嵌套/重叠/折叠/控制字符）。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     */
    private static void addQrCases(List<String> cases, List<String> golden) {
        String supplementaryVariation = new String(Character.toChars(0xE0100));
        qrCase(cases, golden, "qr-supplementary-variation-selector",
                "A" + supplementaryVariation + "B123",
                List.of(q(4, 7, "123", "g1", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-bmp-variation-selector", "A️B123",
                List.of(q(3, 6, "123", "g1", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-pure-literal-unmarked", QR1,
                rangesOf(QR1, "MJD32C-13", "2532", "721", "R812392.D2-R001"), List.of());
        qrCase(cases, golden, "qr-named-fragment", "*A123*B456",
                List.of(q(1, 5, "A123", "lotno1", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-nested-contained",
                "1,CC570B680002,AWVS00505040220M00,JBT9",
                List.of(q(15, 27, "AWVS00505040", "lotno1", ValueTier.UNRESTRICTED),
                        q(16, 24, "WVS00505", "lotno2", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-user-nested", "XMP6A17GQTA",
                List.of(q(0, 9, "XMP6A17GQ", "lotno1", ValueTier.UNRESTRICTED),
                        q(3, 9, "6A17GQ", "lotno2", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-multi-level", "XMP6A17GQTA",
                List.of(q(0, 9, "XMP6A17GQ", "g1", ValueTier.UNRESTRICTED),
                        q(2, 7, "P6A17", "g2", ValueTier.UNRESTRICTED),
                        q(3, 5, "6A", "g3", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-nested-and-disjoint",
                "1,CC570B680002,AWVS00505040220M00,JBT9",
                List.of(q(15, 27, "AWVS00505040", "lotno1", ValueTier.UNRESTRICTED),
                        q(16, 24, "WVS00505", "lotno2", ValueTier.UNRESTRICTED),
                        q(34, 38, "JBT9", "sn1", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-tier-unrestricted", "*A123*B456",
                List.of(q(1, 5, "A123", "seg1", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-tier-numeric", "*A123*B456",
                List.of(q(1, 5, "A123", "seg1", ValueTier.NUMERIC)), List.of());
        qrCase(cases, golden, "qr-tier-alphanumeric", "*A123*B456",
                List.of(q(1, 5, "A123", "seg1", ValueTier.ALPHANUMERIC)), List.of());
        qrCase(cases, golden, "qr-tier-nested-childless", "XMP6A17GQTA",
                List.of(q(0, 9, "XMP6A17GQ", "lotno1", ValueTier.NUMERIC),
                        q(3, 9, "6A17GQ", "lotno2", ValueTier.NUMERIC)), List.of());
        qrCase(cases, golden, "qr-fold-ignored", "*A123B456C789*",
                List.of(q(1, 5, "A123", "seg1", ValueTier.UNRESTRICTED)),
                List.of(new FoldedRange(5, 13)));
        qrCase(cases, golden, "qr-fold-only", "*ABC*",
                List.of(), List.of(new FoldedRange(1, 4)));
        qrCase(cases, golden, "qr-fold-overlap-defensive", "*A123B456C789*",
                List.of(q(1, 5, "A123", "seg1", ValueTier.UNRESTRICTED)),
                List.of(new FoldedRange(3, 9)));
        qrCase(cases, golden, "qr-partial-overlap", "*A123B456C789*",
                List.of(q(1, 11, "A123B456C7", "a1", ValueTier.UNRESTRICTED),
                        q(6, 13, "456C789", "b1", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-same-range-copy", "*ABCDEF*",
                List.of(q(1, 7, "ABCDEF", "outer", ValueTier.UNRESTRICTED),
                        q(1, 7, "ABCDEF", "inner", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-r4-bound",
                "*T2424-Q613593.D1*Q721*TQ721*1BQ613593.D1-R002",
                rangesOf("*T2424-Q613593.D1*Q721*TQ721*1BQ613593.D1-R002",
                        "2424", "721", "Q613593.D1-R002"), List.of());
        qrCase(cases, golden, "qr-unbounded-separator", "*A123*B456",
                rangesOf("*A123*B456", "A123"), List.of());
        qrCase(cases, golden, "qr-spans-star",
                "\u001C*PZXMP6A17GQTA*1P*2PZXMP6A17GQTA*T2424-Q613593.D1"
                        + "*Q1000*TQ1000*1BQ613593.D1-R002",
                List.of(q(3, 18, "ZXMP6A17GQTA*1P", "skucode1", ValueTier.UNRESTRICTED)),
                List.of());
        qrCase(cases, golden, "qr-control-escape", "\u001C*A9B",
                List.of(q(3, 4, "9", "g1", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-zero-width-escape", "A\u200BB123",
                List.of(q(3, 6, "123", "g1", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-emoji", "*\uD83D\uDE00A*",
                List.of(q(1, 3, "\uD83D\uDE00", "g1", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-chinese", "批号A１B:123",
                List.of(q(2, 5, "A１B", "g1", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-metachars-literal", "A.B+C[1]*Q",
                List.of(), List.of());
        qrCase(cases, golden, "qr-full-range", "*A123*B456*",
                List.of(q(0, 11, "*A123*B456*", "all1", ValueTier.UNRESTRICTED)), List.of());
        qrCase(cases, golden, "qr-empty-content", "", List.of(), List.of());
        qrCase(cases, golden, "qr-no-ranges", "*A123*B456", List.of(), List.of());
    }

    // ===== 回显反解用例 =====

    /**
     * {@link IgnoredRangeReverter} 反解用例（白名单形态、组体防误伤、往返）。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     */
    private static void addRevertCases(List<String> cases, List<String> golden) {
        revertCase(cases, golden, "revert-unified-between-anchors",
                composeLine("LOT:20260826:END",
                        List.of(m(0, 3, "lot1", ValueTier.UNRESTRICTED)),
                        List.of(new FoldedRange(4, 12))),
                "LOT:20260826:END");
        revertCase(cases, golden, "revert-trailing",
                composeLine("SN:A123456",
                        List.of(m(0, 2, "sn1", ValueTier.UNRESTRICTED)),
                        List.of(new FoldedRange(3, 10))),
                "SN:A123456");
        revertCase(cases, golden, "revert-leading",
                composeLine("Z12345:END", List.of(), List.of(new FoldedRange(0, 5))),
                "Z12345:END");
        revertCase(cases, golden, "revert-multiple",
                composeLine("A12B34C", List.of(),
                        List.of(new FoldedRange(1, 3), new FoldedRange(4, 6))),
                "A12B34C");
        revertCase(cases, golden, "revert-qr-fold",
                "\\*A(?<seg1>[^\\*]*)\\*B(?:.*?)\\*C", "*A123*B456*C");
        revertCase(cases, golden, "revert-historical-lazy", "PN[:：][\\s　]*.*?", "PN: ABC123");
        revertCase(cases, golden, "revert-required-fold", "A(?:.+?)B", "AXB");
        revertCase(cases, golden, "revert-bare-lazy-optional", "PN:.*?X", "PN:ABX");
        revertCase(cases, golden, "revert-bare-lazy-required", "PN:.+?X", "PN:ABX");
        revertCase(cases, golden, "revert-bare-greedy-optional", "PN:.*X", "PN:ABX");
        revertCase(cases, golden, "revert-bare-greedy-required", "PN:.+X", "PN:ABX");
        revertCase(cases, golden, "revert-inside-group-body", "(?<g>.*)X.*?", "ABXCD");
        revertCase(cases, golden, "revert-group-only-no-top", "\\*A(?<pn1>.*)\\*B", "*A123*B");
        revertCase(cases, golden, "revert-char-class", "[.*?]+", "a.b");
        revertCase(cases, golden, "revert-escaped-dot", "A\\.*?B", "A.B");
        revertCase(cases, golden, "revert-no-wildcard", "PN[:：]\\S+", "PN:ABC");
        revertCase(cases, golden, "revert-empty-regex", "", "ABC");
        revertCase(cases, golden, "revert-compile-conflict", "(?<dyn0>1).*?", "x1");
        revertCase(cases, golden, "revert-not-matching", "PN:.*?", "SN:ABC");
        revertCase(cases, golden, "revert-empty-capture", "(?:.*?)X", "X");
        revertCase(cases, golden, "revert-greedy-approx",
                "\\*A(?<seg1>[^\\*]{1,3})(?:.*?)(?<seg2>[^\\*]{1,3})\\*B", "*A12345456*B");
        revertCase(cases, golden, "revert-emoji-offsets", "(?:.*?)X", "\uD83D\uDE00X");
        revertCase(cases, golden, "revert-chinese-between",
                composeLine("批号:A12B34", List.of(), List.of(new FoldedRange(3, 5))),
                "批号:A12B34");
    }

    // ===== 全码回测/提取用例 =====

    /**
     * {@link QrTemplateComposer#countQrHits} 回测用例（歧义、非法、未命中）。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     */
    private static void addCountCases(List<String> cases, List<String> golden) {
        countCase(cases, golden, "count-literal-unique", "ZXMP6A17GQTA", List.of(QR1, QR2));
        String ambiguous = QrTemplateComposer.composeTemplateRanges(QR1,
                rangesOf(QR1, "MJD32C-13", "2532", "721", "R812392.D2-R001"),
                List.of(new FoldedRange(17, 26), new FoldedRange(32, 43),
                        new FoldedRange(51, 54))).regex();
        countCase(cases, golden, "count-fold-ambiguous", ambiguous, List.of(QR1, QR2));
        countCase(cases, golden, "count-blank-regex", "", List.of(QR1));
        countCase(cases, golden, "count-invalid-unclosed", "(unclosed", List.of(QR1));
        countCase(cases, golden, "count-invalid-class", "[invalid", List.of(QR1, QR2));
        countCase(cases, golden, "count-no-hit", "NOPE-\\d+", List.of(QR1, QR2));
    }

    /**
     * {@link QrTemplateComposer#extractGroups} 提取用例（多组、无组、非法、未命中）。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     */
    private static void addExtractCases(List<String> cases, List<String> golden) {
        String composed = QrTemplateComposer.composeTemplateRanges(QR1,
                rangesOf(QR1, "MJD32C-13", "2532", "721", "R812392.D2-R001")).regex();
        extractCase(cases, golden, "extract-four-fragments", composed, QR1);
        extractCase(cases, golden, "extract-whole-match", "ZXMP6A17GQTA", QR2);
        extractCase(cases, golden, "extract-invalid", "(unclosed", QR1);
        extractCase(cases, golden, "extract-no-match", "NOPE", QR1);
        extractCase(cases, golden, "extract-blank-regex", "", QR1);
    }

    // ===== 工作台模型主规则用例 =====

    /**
     * {@link WorkbenchModel} 主规则/行规则合成用例（严格/锚点/手改锁/码轨回测）。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     */
    private static void addModelCases(List<String> cases, List<String> golden) {
        modelCase(cases, golden, "model-strict-basic", new ModelSpec()
                .lines("PN: ZXMP6A17GQTA", "LOT:20260826")
                .lineSegment(0, 4, 16)
                .lineSegment(1, 4, 12));
        modelCase(cases, golden, "model-unmarked-ignored-mixed", new ModelSpec()
                .lines("AAA", "IGNORED-LINE", "BBB")
                .lineSegment(0, 0, 3)
                .lineSegment(2, 0, 3)
                .lineIgnored(1, 0, 12));
        modelCase(cases, golden, "model-anchor-mode", new ModelSpec()
                .lines("PN: A1", "MIDDLE", "LOT: B2")
                .lineSegment(0, 4, 6)
                .lineSegment(2, 5, 7)
                .lineIgnored(1, 0, 6)
                .anchorMode(true));
        modelCase(cases, golden, "model-anchor-no-segments", new ModelSpec()
                .lines("IGNORED-A", "IGNORED-B")
                .lineIgnored(0, 0, 9)
                .lineIgnored(1, 0, 9)
                .anchorMode(true));
        modelCase(cases, golden, "model-line-manual-and-master-manual", new ModelSpec()
                .lines("PN: A1", "LOT: B2")
                .lineSegment(0, 4, 6)
                .lineSegment(1, 5, 7)
                .lineManual(0, "PN[:：]\\s*(?<x1>.+)")
                .ocrManual("MANUAL-OCR"));
        modelCase(cases, golden, "model-line-manual-only", new ModelSpec()
                .lines("PN: A1", "LOT: B2")
                .lineSegment(0, 4, 6)
                .lineSegment(1, 5, 7)
                .lineManual(0, "PN[:：]\\s*(?<x1>.+)"));
        modelCase(cases, golden, "model-qr-basic", new ModelSpec()
                .lines("PN: X1")
                .qrContents("*A123*B456")
                .qrSegment(1, 5)
                .qrSegment(6, 10));
        modelCase(cases, golden, "model-qr-fold-ambiguity", new ModelSpec()
                .lines("PN: X1")
                .qrContents(QR1, QR2)
                .qrSegmentAt(QR1, "MJD32C-13")
                .qrSegmentAt(QR1, "2532")
                .qrSegmentAt(QR1, "721")
                .qrSegmentAt(QR1, "R812392.D2-R001")
                .qrIgnored(17, 26)
                .qrIgnored(32, 43)
                .qrIgnored(51, 54));
        modelCase(cases, golden, "model-qr-manual", new ModelSpec()
                .lines("PN: X1")
                .qrContents("*A123*B456")
                .qrSegment(1, 5)
                .qrManual("\\*A(?<q1>[^\\*]*)\\*B456"));
        modelCase(cases, golden, "model-qr-ignore-only", new ModelSpec()
                .lines("PN: X1")
                .qrContents("*A123*B456")
                .qrIgnored(6, 9));
        modelCase(cases, golden, "model-empty", new ModelSpec()
                .lines("", "A")
                .qrContents("ABC"));
        modelCase(cases, golden, "model-emoji-chinese", new ModelSpec()
                .lines("批号：\uD83D\uDE00AB", "PN: X1")
                .lineSegment(0, 3, 7)
                .lineSegment(1, 4, 6));
        modelCase(cases, golden, "model-full-line-and-fold", new ModelSpec()
                .lines("QUANTITY: 1000", "OTHER: VALUE")
                .lineSegment(0, 0, 14)
                .lineIgnored(1, 0, 12));
    }

    // ===== 单用例写出 =====

    /**
     * 行轨合成单用例。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     * @param id     用例标识
     * @param text   行展示文本
     * @param marks  标记段
     * @param folds  忽略通配区间
     */
    private static void regexCase(List<String> cases, List<String> golden, String id, String text,
                                  List<RegexComposer.RangeMark> marks, List<FoldedRange> folds) {
        RegexComposer.ComposedRegex composed = RegexComposer.composeNamedRanges(text, marks, folds);
        cases.add("{\"id\":" + quote(id) + ",\"kind\":\"regex\",\"line\":" + quote(text)
                + ",\"marks\":" + marksJson(marks) + ",\"folds\":" + foldsJson(folds) + "}");
        golden.add("{\"id\":" + quote(id) + ",\"kind\":\"regex\",\"regex\":"
                + quote(composed.regex()) + ",\"group_count\":" + composed.groupCount() + "}");
    }

    /**
     * 码轨合成单用例。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     * @param id     用例标识
     * @param content 码内容
     * @param ranges 标记区间
     * @param folds  忽略通配区间
     */
    private static void qrCase(List<String> cases, List<String> golden, String id, String content,
                               List<QrTemplateComposer.MarkedRange> ranges,
                               List<FoldedRange> folds) {
        QrTemplateComposer.QrComposition composed =
                QrTemplateComposer.composeTemplateRanges(content, ranges, folds);
        cases.add("{\"id\":" + quote(id) + ",\"kind\":\"qr\",\"content\":" + quote(content)
                + ",\"ranges\":" + qrRangesJson(ranges) + ",\"folds\":" + foldsJson(folds) + "}");
        golden.add("{\"id\":" + quote(id) + ",\"kind\":\"qr\",\"regex\":"
                + quote(composed.regex()) + ",\"fragments\":" + fragmentsJson(composed) + "}");
    }

    /**
     * 回显反解单用例。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     * @param id     用例标识
     * @param regex  待反解正则
     * @param text   源文本
     */
    private static void revertCase(List<String> cases, List<String> golden, String id,
                                   String regex, String text) {
        List<FoldedRange> ranges = IgnoredRangeReverter.revert(regex, text);
        cases.add("{\"id\":" + quote(id) + ",\"kind\":\"revert\",\"regex\":" + quote(regex)
                + ",\"text\":" + quote(text) + "}");
        golden.add("{\"id\":" + quote(id) + ",\"kind\":\"revert\",\"ranges\":"
                + rangesJson(ranges) + "}");
    }

    /**
     * 全码回测单用例。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     * @param id     用例标识
     * @param regex  主表码规则
     * @param contents 全部码内容
     */
    private static void countCase(List<String> cases, List<String> golden, String id,
                                  String regex, List<String> contents) {
        int hits = QrTemplateComposer.countQrHits(regex, contents);
        cases.add("{\"id\":" + quote(id) + ",\"kind\":\"count\",\"regex\":" + quote(regex)
                + ",\"contents\":" + stringsJson(contents) + "}");
        golden.add("{\"id\":" + quote(id) + ",\"kind\":\"count\",\"hits\":" + hits + "}");
    }

    /**
     * 捕获组提取单用例。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     * @param id     用例标识
     * @param regex  主表码规则
     * @param content 码内容
     */
    private static void extractCase(List<String> cases, List<String> golden, String id,
                                    String regex, String content) {
        List<String> groups = QrTemplateComposer.extractGroups(regex, content);
        cases.add("{\"id\":" + quote(id) + ",\"kind\":\"extract\",\"regex\":" + quote(regex)
                + ",\"content\":" + quote(content) + "}");
        golden.add("{\"id\":" + quote(id) + ",\"kind\":\"extract\",\"groups\":"
                + stringsJson(groups) + "}");
    }

    /**
     * 工作台模型主规则单用例。
     *
     * @param cases  输入用例 JSON 收集器
     * @param golden 期望值 JSON 收集器
     * @param id     用例标识
     * @param spec   模型操作规格
     */
    private static void modelCase(List<String> cases, List<String> golden, String id,
                                  ModelSpec spec) {
        WorkbenchModel model = new WorkbenchModel();
        model.loadLines(spec.lines, String.join("\n", spec.lines));
        for (int[] segment : spec.lineSegments) {
            model.addSegmentRange(segment[0], segment[1], segment[2]);
        }
        for (int[] range : spec.lineIgnored) {
            model.registerIgnoredRange(range[0], range[1], range[2]);
        }
        model.loadQrContents(spec.qrContents);
        for (int[] segment : spec.qrSegments) {
            model.addQrSegment(segment[0], segment[1]);
        }
        for (int[] range : spec.qrIgnored) {
            model.registerQrIgnoredRange(range[0], range[1]);
        }
        for (Map.Entry<Integer, String> entry : spec.lineManual.entrySet()) {
            model.manualEditLineRule(entry.getKey(), entry.getValue());
        }
        model.setOcrAnchorMode(spec.anchorMode);
        model.manualEditOcrRule(spec.ocrManual);
        model.manualEditQrRule(spec.qrManual);

        cases.add("{\"id\":" + quote(id) + ",\"kind\":\"model\",\"lines\":"
                + stringsJson(spec.lines)
                + ",\"line_segments\":" + triplesJson(spec.lineSegments)
                + ",\"line_ignored\":" + triplesJson(spec.lineIgnored)
                + ",\"line_manual_rules\":" + lineManualJson(spec.lineManual)
                + ",\"anchor_mode\":" + spec.anchorMode
                + ",\"ocr_manual_rule\":" + nullableQuote(spec.ocrManual)
                + ",\"qr_contents\":" + stringsJson(spec.qrContents)
                + ",\"qr_segments\":" + pairsJson(spec.qrSegments)
                + ",\"qr_ignored\":" + pairsJson(spec.qrIgnored)
                + ",\"qr_manual_rule\":" + nullableQuote(spec.qrManual) + "}");

        StringBuilder out = new StringBuilder();
        out.append("{\"id\":").append(quote(id)).append(",\"kind\":\"model\"");
        out.append(",\"line_rules\":[");
        for (int i = 0; i < model.lineCount(); i++) {
            if (i > 0) {
                out.append(',');
            }
            RegexComposer.ComposedRegex composed = model.composeLine(i);
            out.append("{\"line\":").append(i)
                    .append(",\"regex\":").append(quote(composed.regex()))
                    .append(",\"group_count\":").append(composed.groupCount()).append('}');
        }
        out.append("],\"auto_line_rules\":[");
        for (int i = 0; i < model.lineCount(); i++) {
            if (i > 0) {
                out.append(',');
            }
            RegexComposer.ComposedRegex composed = model.autoLineRule(i);
            out.append("{\"line\":").append(i)
                    .append(",\"regex\":").append(quote(composed.regex()))
                    .append(",\"group_count\":").append(composed.groupCount()).append('}');
        }
        out.append("],\"ocr_master_rule\":").append(quote(model.composeOcrMasterRule()));
        out.append(",\"auto_ocr_master_rule\":").append(quote(model.autoOcrMasterRule()));
        out.append(",\"qr_master_rule\":").append(quote(model.composeQrMasterRule()));
        out.append(",\"auto_qr_master_rule\":").append(quote(model.autoQrMasterRule()));
        out.append(",\"qr_hit_count\":").append(model.qrMasterRuleHitCount());
        out.append('}');
        golden.add(out.toString());
    }

    /**
     * 模型操作规格（链式构造，字段均为生成器内部输入）。
     */
    private static final class ModelSpec {
        private List<String> lines = List.of();
        private final List<int[]> lineSegments = new ArrayList<>();
        private final List<int[]> lineIgnored = new ArrayList<>();
        private final List<int[]> qrSegments = new ArrayList<>();
        private final List<int[]> qrIgnored = new ArrayList<>();
        private final Map<Integer, String> lineManual = new LinkedHashMap<>();
        private boolean anchorMode;
        private String ocrManual;
        private List<String> qrContents = List.of();
        private String qrManual;

        private ModelSpec lines(String... values) {
            this.lines = List.of(values);
            return this;
        }

        private ModelSpec lineSegment(int line, int start, int end) {
            this.lineSegments.add(new int[]{line, start, end});
            return this;
        }

        private ModelSpec lineIgnored(int line, int start, int end) {
            this.lineIgnored.add(new int[]{line, start, end});
            return this;
        }

        private ModelSpec qrContents(String... values) {
            this.qrContents = List.of(values);
            return this;
        }

        private ModelSpec qrSegment(int start, int end) {
            this.qrSegments.add(new int[]{start, end});
            return this;
        }

        private ModelSpec qrSegmentAt(String content, String fragment) {
            int index = content.indexOf(fragment);
            this.qrSegments.add(new int[]{index, index + fragment.length()});
            return this;
        }

        private ModelSpec qrIgnored(int start, int end) {
            this.qrIgnored.add(new int[]{start, end});
            return this;
        }

        private ModelSpec lineManual(int line, String rule) {
            this.lineManual.put(line, rule);
            return this;
        }

        private ModelSpec anchorMode(boolean value) {
            this.anchorMode = value;
            return this;
        }

        private ModelSpec ocrManual(String rule) {
            this.ocrManual = rule;
            return this;
        }

        private ModelSpec qrManual(String rule) {
            this.qrManual = rule;
            return this;
        }
    }

    // ===== 构造辅助 =====

    /**
     * 行轨标记段构造。
     *
     * @param start 开始偏移（含）
     * @param end   结束偏移（不含）
     * @param name  命名捕获组名
     * @param tier  字符类型档位
     * @return 标记段
     */
    private static RegexComposer.RangeMark m(int start, int end, String name, ValueTier tier) {
        return new RegexComposer.RangeMark(start, end, name, tier);
    }

    /**
     * 码轨标记区间构造（命名组）。
     *
     * @param start 开始偏移（含）
     * @param end   结束偏移（不含）
     * @param text  段文本
     * @param name  命名捕获组名；null 输出数字捕获组
     * @param tier  字符类型档位
     * @return 标记区间
     */
    private static QrTemplateComposer.MarkedRange q(int start, int end, String text, String name,
                                                    ValueTier tier) {
        return new QrTemplateComposer.MarkedRange(start, end, text, name, tier);
    }

    /**
     * 码轨标记区间构造（数字捕获组，组名与档位为 null）。
     *
     * @param start 开始偏移（含）
     * @param end   结束偏移（不含）
     * @param text  段文本
     * @return 标记区间
     */
    private static QrTemplateComposer.MarkedRange q(int start, int end, String text) {
        return new QrTemplateComposer.MarkedRange(start, end, text);
    }

    /**
     * 以片段出现顺序构造码轨标记区间（游标式定位，避免手写偏移漂移）。
     *
     * @param content   码内容
     * @param fragments 片段文本列表（按出现顺序，均为 content 子串）
     * @return 标记区间列表（数字捕获组）
     */
    private static List<QrTemplateComposer.MarkedRange> rangesOf(String content,
                                                                 String... fragments) {
        List<QrTemplateComposer.MarkedRange> ranges = new ArrayList<>();
        int cursor = 0;
        for (String fragment : fragments) {
            int index = content.indexOf(fragment, cursor);
            ranges.add(q(index, index + fragment.length(), fragment));
            cursor = index + fragment.length();
        }
        return ranges;
    }

    /**
     * 合成单行正则（回显用例的输入来源）。
     *
     * @param text  行展示文本
     * @param marks 标记段
     * @param folds 忽略区间
     * @return 合成正则
     */
    private static String composeLine(String text, List<RegexComposer.RangeMark> marks,
                                      List<FoldedRange> folds) {
        return RegexComposer.composeNamedRanges(text, marks, folds).regex();
    }

    // ===== JSON 写出辅助 =====

    /**
     * JSON 字符串转义（UTF-8 原样输出非 ASCII；控制字符转四位十六进制转义）。
     *
     * @param value 原始字符串；null 输出 JSON null
     * @return JSON 字符串字面量
     */
    private static String quote(String value) {
        if (value == null) {
            return "null";
        }
        StringBuilder sb = new StringBuilder(value.length() + 2).append('"');
        for (int i = 0; i < value.length(); i++) {
            char c = value.charAt(i);
            switch (c) {
                case '"' -> sb.append("\\\"");
                case '\\' -> sb.append("\\\\");
                case '\n' -> sb.append("\\n");
                case '\r' -> sb.append("\\r");
                case '\t' -> sb.append("\\t");
                default -> {
                    if (c < 0x20 || c == 0x7F) {
                        sb.append(String.format("\\u%04x", (int) c));
                    } else {
                        sb.append(c);
                    }
                }
            }
        }
        return sb.append('"').toString();
    }

    /**
     * 可空字符串 JSON 输出。
     *
     * @param value 原始字符串或 null
     * @return JSON 字面量或 null
     */
    private static String nullableQuote(String value) {
        return value == null ? "null" : quote(value);
    }

    /**
     * 字符串数组 JSON。
     *
     * @param values 字符串列表
     * @return JSON 数组
     */
    private static String stringsJson(List<String> values) {
        StringBuilder sb = new StringBuilder("[");
        for (int i = 0; i < values.size(); i++) {
            if (i > 0) {
                sb.append(',');
            }
            sb.append(quote(values.get(i)));
        }
        return sb.append(']').toString();
    }

    /**
     * 标记段数组 JSON：`[start,end,name,tier]`。
     *
     * @param marks 标记段列表
     * @return JSON 数组
     */
    private static String marksJson(List<RegexComposer.RangeMark> marks) {
        StringBuilder sb = new StringBuilder("[");
        for (int i = 0; i < marks.size(); i++) {
            if (i > 0) {
                sb.append(',');
            }
            RegexComposer.RangeMark mark = marks.get(i);
            sb.append('[').append(mark.start()).append(',').append(mark.end()).append(',')
                    .append(quote(mark.groupName())).append(',')
                    .append(quote(mark.tier().name())).append(']');
        }
        return sb.append(']').toString();
    }

    /**
     * 码轨标记区间数组 JSON：`[start,end,text,name,tier]`。
     *
     * @param ranges 标记区间列表
     * @return JSON 数组
     */
    private static String qrRangesJson(List<QrTemplateComposer.MarkedRange> ranges) {
        StringBuilder sb = new StringBuilder("[");
        for (int i = 0; i < ranges.size(); i++) {
            if (i > 0) {
                sb.append(',');
            }
            QrTemplateComposer.MarkedRange range = ranges.get(i);
            sb.append('[').append(range.start()).append(',').append(range.end()).append(',')
                    .append(quote(range.text())).append(',')
                    .append(nullableQuote(range.groupName())).append(',')
                    .append(range.tier() == null ? "null" : quote(range.tier().name()))
                    .append(']');
        }
        return sb.append(']').toString();
    }

    /**
     * 忽略区间数组 JSON：`[start,end]`。
     *
     * @param folds 忽略区间列表
     * @return JSON 数组
     */
    private static String foldsJson(List<FoldedRange> folds) {
        StringBuilder sb = new StringBuilder("[");
        for (int i = 0; i < folds.size(); i++) {
            if (i > 0) {
                sb.append(',');
            }
            sb.append('[').append(folds.get(i).start()).append(',')
                    .append(folds.get(i).end()).append(']');
        }
        return sb.append(']').toString();
    }

    /**
     * 反解区间数组 JSON：`[start,end]`。
     *
     * @param ranges 忽略区间列表
     * @return JSON 数组
     */
    private static String rangesJson(List<FoldedRange> ranges) {
        return foldsJson(ranges);
    }

    /**
     * 码片段数组 JSON：`[text,group_no,start,end]`。
     *
     * @param composition 码模板合成结果
     * @return JSON 数组
     */
    private static String fragmentsJson(QrTemplateComposer.QrComposition composition) {
        StringBuilder sb = new StringBuilder("[");
        List<QrTemplateComposer.QrFragment> fragments = composition.fragments();
        for (int i = 0; i < fragments.size(); i++) {
            if (i > 0) {
                sb.append(',');
            }
            QrTemplateComposer.QrFragment fragment = fragments.get(i);
            sb.append('[').append(quote(fragment.text())).append(',')
                    .append(fragment.groupNo()).append(',')
                    .append(fragment.start()).append(',').append(fragment.end()).append(']');
        }
        return sb.append(']').toString();
    }

    /**
     * 三元组数组 JSON：`[a,b,c]`（行段/行忽略区间）。
     *
     * @param values 三元组列表
     * @return JSON 数组
     */
    private static String triplesJson(List<int[]> values) {
        StringBuilder sb = new StringBuilder("[");
        for (int i = 0; i < values.size(); i++) {
            if (i > 0) {
                sb.append(',');
            }
            int[] value = values.get(i);
            sb.append('[').append(value[0]).append(',').append(value[1]).append(',')
                    .append(value[2]).append(']');
        }
        return sb.append(']').toString();
    }

    /**
     * 二元组数组 JSON：`[a,b]`（码段/码忽略区间）。
     *
     * @param values 二元组列表
     * @return JSON 数组
     */
    private static String pairsJson(List<int[]> values) {
        StringBuilder sb = new StringBuilder("[");
        for (int i = 0; i < values.size(); i++) {
            if (i > 0) {
                sb.append(',');
            }
            int[] value = values.get(i);
            sb.append('[').append(value[0]).append(',').append(value[1]).append(']');
        }
        return sb.append(']').toString();
    }

    /**
     * 行手改锁数组 JSON：`[line,"regex"]`。
     *
     * @param rules 行索引到手改正则的映射
     * @return JSON 数组
     */
    private static String lineManualJson(Map<Integer, String> rules) {
        StringBuilder sb = new StringBuilder("[");
        boolean first = true;
        for (Map.Entry<Integer, String> entry : rules.entrySet()) {
            if (!first) {
                sb.append(',');
            }
            first = false;
            sb.append('[').append(entry.getKey()).append(',').append(quote(entry.getValue()))
                    .append(']');
        }
        return sb.append(']').toString();
    }

    /**
     * JSON 数组文本（每个对象一行，末尾换行）。
     *
     * @param items 序列化后的 JSON 对象字符串
     * @return 完整文件文本
     */
    private static String arrayText(List<String> items) {
        StringBuilder sb = new StringBuilder("[\n");
        for (int i = 0; i < items.size(); i++) {
            sb.append(items.get(i));
            sb.append(i + 1 < items.size() ? ",\n" : "\n");
        }
        return sb.append("]\n").toString();
    }

    /**
     * 校验输出目录安全：必须位于系统临时目录，且不能是仓库夹具目录。
     *
     * @param outDir 已规范化的输出目录
     */
    private static void ensureSafeOutputDir(Path outDir) {
        Path tempRoot = Path.of(System.getProperty("java.io.tmpdir")).toAbsolutePath().normalize();
        if (!outDir.startsWith(tempRoot) || outDir.equals(tempRoot)) {
            throw new IllegalArgumentException(
                    "输出目录必须位于系统临时目录的子目录内: " + outDir + "（临时根: " + tempRoot + "）");
        }
        Path repoFixtures = Path.of("crates", "ol-ocr", "tests", "fixtures", "rulegen")
                .toAbsolutePath().normalize();
        if (outDir.startsWith(repoFixtures)) {
            throw new IllegalArgumentException(
                    "拒绝写入仓库夹具目录，请使用 %TEMP% 子目录: " + outDir);
        }
    }
}
