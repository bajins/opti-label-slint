import com.bajins.optilabel.print.common.printtpl.PrintPanel;
import com.bajins.optilabel.print.common.printtpl.PrintPanelGraphicsRenderer;
import com.bajins.optilabel.print.util.JsExpressionEvaluator;
import com.bajins.optilabel.print.util.barcode.BarcodeTextLayout;
import com.bajins.optilabel.print.util.pdf.PdfPrintContext;
import com.google.zxing.BarcodeFormat;
import com.google.zxing.EncodeHintType;
import com.google.zxing.MultiFormatWriter;
import com.google.zxing.common.BitMatrix;
import com.google.zxing.qrcode.decoder.ErrorCorrectionLevel;
import org.apache.fontbox.ttf.TrueTypeCollection;
import org.apache.fontbox.ttf.TrueTypeFont;
import org.apache.pdfbox.pdmodel.PDDocument;
import org.apache.pdfbox.pdmodel.font.PDType0Font;
import tools.jackson.databind.DeserializationFeature;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.json.JsonMapper;

import java.io.IOException;
import java.io.InputStream;
import java.lang.reflect.Field;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.EnumMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.stream.Stream;

/**
 * P3b 渲染域 Java Golden 生成器。
 * <p>
 * 读取 cases 目录中的输入用例，调用源 Java 项目编译出的真实实现（未混淆 target\classes +
 * 从 fat jar BOOT-INF/lib 解压的依赖），把结果按固定格式写入 outDir。所有输出字节均由源实现产生，
 * 不在生成器内手写期望输出；本类只负责准备确定性输入与序列化。
 * </p>
 * <p>
 * 组：{@code barcode_text}（条码码文字校验位与分段布局）、{@code js_expr}（JS 表达式替换）、
 * {@code font_metrics}（PDFBox 字体 hmtx 度量）、{@code barcode_matrix}（ZXing 编码矩阵诊断）、
 * {@code graphics_plan}（Graphics 坐标模式分页计划：经反射读取源渲染器的私有页计划）。
 * </p>
 * <p>参数：{@code <sourceRoot> <casesDir> <outDir>}。源项目只读，所有文件读写仅发生在 outDir
 * 与 casesDir 的读取上。</p>
 */
public final class RenderGoldenGen {

    /**
     * 统一 JSON 映射器：序列化与反序列化均使用它，未知字段忽略（对齐源项目 Jackson 配置习惯）。
     */
    private static final ObjectMapper MAPPER = JsonMapper.builder()
            .configure(DeserializationFeature.FAIL_ON_UNKNOWN_PROPERTIES, false)
            .build();

    /**
     * 字体度量使用的 Arial 字体路径（本机 Windows 系统字体，Golden 记录 SHA256）。
     */
    private static final Path ARIAL_PATH = Path.of("C:\\Windows\\Fonts\\arial.ttf");

    /**
     * 字体度量使用的宋体 TTC 路径（取 face 0，Golden 记录 SHA256）。
     */
    private static final Path SIMSUN_PATH = Path.of("C:\\Windows\\Fonts\\simsun.ttc");

    /**
     * 条码矩阵诊断允许的最大边长（控制 Golden 体积）。
     */
    private static final int MATRIX_MAX_SIZE = 200;

    /**
     * 生成结果计数（按组名），用于 stdout 摘要。
     */
    private static final Map<String, Integer> COUNTS = new LinkedHashMap<>();

    private RenderGoldenGen() {
    }

    /**
     * 入口。
     *
     * @param args 依次为源项目根目录、cases 目录、golden 输出目录
     * @throws Exception 目录缺失或生成失败时抛出
     */
    public static void main(String[] args) throws Exception {
        if (args.length < 3) {
            System.err.println("用法: RenderGoldenGen <sourceRoot> <casesDir> <outDir>");
            System.exit(2);
            return;
        }
        Path sourceRoot = Path.of(args[0]).toAbsolutePath().normalize();
        Path casesDir = Path.of(args[1]).toAbsolutePath().normalize();
        Path outDir = Path.of(args[2]).toAbsolutePath().normalize();
        if (!Files.isDirectory(sourceRoot.resolve("target").resolve("classes"))) {
            throw new IllegalStateException("源项目缺少 target\\classes: " + sourceRoot);
        }
        if (!Files.isDirectory(casesDir)) {
            throw new IllegalStateException("cases 目录不存在: " + casesDir);
        }
        // 输出目录覆盖前清空（脚本只传 %TEMP% 下的临时输出目录）
        deleteRecursively(outDir);
        Files.createDirectories(outDir);

        runGroup("barcode_text", () -> runBarcodeText(casesDir, outDir));
        runGroup("js_expr", () -> runJsExpr(casesDir, outDir));
        runGroup("font_metrics", () -> runFontMetrics(casesDir, outDir));
        runGroup("barcode_matrix", () -> runBarcodeMatrix(casesDir, outDir));
        runGroup("graphics_plan", () -> runGraphicsPlan(casesDir, outDir));

        StringBuilder summary = new StringBuilder("RenderGoldenGen 完成:");
        for (Map.Entry<String, Integer> entry : COUNTS.entrySet()) {
            summary.append(' ').append(entry.getKey()).append('=').append(entry.getValue());
        }
        System.out.println(summary);
    }

    /**
     * 运行一个用例组并记录计数。
     *
     * @param name    组名
     * @param handler 组执行逻辑
     * @throws Exception 组执行失败时抛出
     */
    private static void runGroup(String name, GroupHandler handler) throws Exception {
        handler.run();
        System.out.println("组完成: " + name + " 用例=" + COUNTS.getOrDefault(name, 0));
    }

    /**
     * 组执行函数式接口。
     */
    @FunctionalInterface
    private interface GroupHandler {
        /**
         * 执行组内全部用例。
         *
         * @throws Exception 执行失败时抛出
         */
        void run() throws Exception;
    }

    // ===== barcode_text 组 =====

    /**
     * 执行 barcode_text 组：调用源 {@link BarcodeTextLayout#completeCodeText} 与
     * {@link BarcodeTextLayout#layout}，输出补全文本与分段比例。
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写或校验位计算失败时抛出
     */
    private static void runBarcodeText(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("barcode_text"), ".json");
        for (Path file : files) {
            JsonNode node = MAPPER.readTree(Files.readString(file, StandardCharsets.UTF_8));
            String format = textOf(node, "format");
            String codeText = textOf(node, "codeText");
            int paddingType = node.has("paddingType") && !node.get("paddingType").isNull()
                    ? node.get("paddingType").asInt() : 1;
            String completed = BarcodeTextLayout.completeCodeText(codeText, format);
            List<BarcodeTextLayout.TextSegment> segments = BarcodeTextLayout.layout(codeText, format, paddingType);
            Map<String, Object> golden = new LinkedHashMap<>();
            golden.put("format", format);
            golden.put("codeText", codeText);
            golden.put("paddingType", paddingType);
            golden.put("text", completed);
            List<Map<String, Object>> encoded = new ArrayList<>();
            for (BarcodeTextLayout.TextSegment segment : segments) {
                Map<String, Object> item = new LinkedHashMap<>();
                item.put("text", segment.text());
                item.put("areaStartRatio", segment.areaStartRatio());
                item.put("areaWidthRatio", segment.areaWidthRatio());
                item.put("align", segment.align().name());
                encoded.add(item);
            }
            golden.put("segments", encoded);
            writeJson(outDir.resolve("barcode_text").resolve(stemOf(file) + ".json"), golden);
            increment("barcode_text");
        }
    }

    // ===== js_expr 组 =====

    /**
     * 执行 js_expr 组：调用源 {@link JsExpressionEvaluator#transformStr}，输出输入与替换结果。
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写失败时抛出
     */
    private static void runJsExpr(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("js_expr"), ".json");
        for (Path file : files) {
            JsonNode node = MAPPER.readTree(Files.readString(file, StandardCharsets.UTF_8));
            String input = textOf(node, "input");
            if (input == null) {
                input = "";
            }
            Map<String, Object> golden = new LinkedHashMap<>();
            golden.put("input", input);
            golden.put("output", JsExpressionEvaluator.transformStr(input));
            writeJson(outDir.resolve("js_expr").resolve(stemOf(file) + ".json"), golden);
            increment("js_expr");
        }
    }

    // ===== font_metrics 组 =====

    /**
     * 执行 font_metrics 组：用 PDFBox 加载系统字体，对固定语料输出字符串宽度（1000 em 单位）、
     * 逐字符码与宽度、字体名与字体文件 SHA256。
     * <p>字体加载失败时只记录原因与状态，不中断整次生成（由 Rust 侧按状态跳过）。</p>
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写或度量失败时抛出
     */
    private static void runFontMetrics(Path casesDir, Path outDir) throws Exception {
        Map<String, FontHandle> fonts = loadFonts();
        try {
            List<Path> files = listFiles(casesDir.resolve("font_metrics"), ".json");
            for (Path file : files) {
                JsonNode node = MAPPER.readTree(Files.readString(file, StandardCharsets.UTF_8));
                String fontKey = textOf(node, "font");
                String text = textOf(node, "text");
                if (text == null) {
                    text = "";
                }
                FontHandle handle = fonts.get(fontKey);
                if (handle == null) {
                    throw new IllegalArgumentException("未知字体键: " + fontKey);
                }
                Map<String, Object> golden = new LinkedHashMap<>();
                golden.put("fontKey", fontKey);
                golden.put("fontPath", handle.path.toString());
                golden.put("fontSha256", handle.sha256);
                golden.put("sizeBytes", handle.sizeBytes);
                golden.put("text", text);
                if (handle.font == null) {
                    golden.put("status", "unavailable");
                    golden.put("reason", handle.error == null ? "字体不可用" : handle.error);
                } else {
                    golden.put("status", "ok");
                    golden.put("fontName", handle.font.getName());
                    golden.put("stringWidth", handle.font.getStringWidth(text));
                    golden.put("charWidths", measureChars(handle.font, text));
                }
                writeJson(outDir.resolve("font_metrics").resolve(stemOf(file) + ".json"), golden);
                increment("font_metrics");
            }
        } finally {
            for (FontHandle handle : fonts.values()) {
                handle.close();
            }
        }
    }

    /**
     * 加载两个固定字体（一次性，组内复用）。
     *
     * @return 字体键（arial/simsun）到加载句柄的有序映射
     */
    private static Map<String, FontHandle> loadFonts() {
        Map<String, FontHandle> fonts = new LinkedHashMap<>();
        fonts.put("arial", loadSimpleFont("arial", ARIAL_PATH));
        fonts.put("simsun", loadCollectionFont("simsun", SIMSUN_PATH));
        return fonts;
    }

    /**
     * 加载单字体文件（TTF）。
     *
     * @param key  用例中的字体键
     * @param path 字体文件路径
     * @return 加载句柄；文件缺失或加载失败时 font 为 null 且 error 说明原因
     */
    private static FontHandle loadSimpleFont(String key, Path path) {
        FontHandle handle = new FontHandle(key, path);
        if (!readFontFileInfo(handle)) {
            return handle;
        }
        try {
            handle.document = new PDDocument();
            handle.font = PDType0Font.load(handle.document, path.toFile());
        } catch (Exception ex) {
            handle.error = "字体加载失败: " + messageOf(ex);
            handle.font = null;
        }
        return handle;
    }

    /**
     * 加载 TTC 字体集合并取 face 0。
     * <p>PDFBox 不支持 TTC 的整字体嵌入，使用子集模式加载；仅做度量，不保存文档。</p>
     *
     * @param key  用例中的字体键
     * @param path TTC 文件路径
     * @return 加载句柄；文件缺失或加载失败时 font 为 null 且 error 说明原因
     */
    private static FontHandle loadCollectionFont(String key, Path path) {
        FontHandle handle = new FontHandle(key, path);
        if (!readFontFileInfo(handle)) {
            return handle;
        }
        try {
            handle.collection = new TrueTypeCollection(path.toFile());
            final TrueTypeFont[] faces = new TrueTypeFont[1];
            handle.collection.processAllFonts(ttf -> {
                if (faces[0] == null) {
                    faces[0] = ttf;
                }
            });
            if (faces[0] == null) {
                throw new IOException("TTC 不含任何字体面");
            }
            handle.trueTypeFont = faces[0];
            handle.document = new PDDocument();
            handle.font = PDType0Font.load(handle.document, faces[0], true);
        } catch (Exception ex) {
            handle.error = "字体加载失败: " + messageOf(ex);
            handle.font = null;
        }
        return handle;
    }

    /**
     * 计算字体文件 SHA256 与大小并写入句柄。
     *
     * @param handle 字体句柄
     * @return 文件存在且读取成功返回 true；否则记录原因并返回 false
     */
    private static boolean readFontFileInfo(FontHandle handle) {
        if (!Files.isRegularFile(handle.path)) {
            handle.error = "字体文件不存在";
            return false;
        }
        try {
            handle.sizeBytes = Files.size(handle.path);
            handle.sha256 = sha256Of(handle.path);
            return true;
        } catch (IOException ex) {
            handle.error = "字体文件读取失败: " + messageOf(ex);
            return false;
        }
    }

    /**
     * 逐码点测量字符宽度：先编码为 PDF 字符码，再取该码的 1/1000 em 宽度。
     *
     * @param font 已加载的 Type0 字体
     * @param text 待测量文本
     * @return 每个码点的字符、字符码与宽度（保持文本顺序）
     * @throws IOException 编码或取宽失败时抛出
     */
    private static List<Map<String, Object>> measureChars(PDType0Font font, String text) throws IOException {
        List<Map<String, Object>> result = new ArrayList<>();
        int index = 0;
        while (index < text.length()) {
            int codePoint = text.codePointAt(index);
            String ch = new String(Character.toChars(codePoint));
            byte[] encoded = font.encode(ch);
            if (encoded.length != 2) {
                throw new IllegalStateException("字体编码非 2 字节: " + ch);
            }
            int code = ((encoded[0] & 0xFF) << 8) | (encoded[1] & 0xFF);
            Map<String, Object> item = new LinkedHashMap<>();
            item.put("text", ch);
            item.put("code", code);
            item.put("width", font.getWidth(code));
            result.add(item);
            index += Character.charCount(codePoint);
        }
        return result;
    }

    /**
     * 字体加载句柄：持有文档、字体与 TTC 集合，组结束后统一关闭。
     */
    private static final class FontHandle {

        /**
         * 用例中的字体键（arial/simsun）。
         */
        private final String key;

        /**
         * 字体文件路径。
         */
        private final Path path;

        /**
         * 字体文件 SHA256（读取失败时为 null）。
         */
        private String sha256;

        /**
         * 字体文件字节数（读取失败时为 null）。
         */
        private Long sizeBytes;

        /**
         * 字体加载失败原因（成功时为 null）。
         */
        private String error;

        /**
         * 度量用 PDF 文档（加载成功时非 null）。
         */
        private PDDocument document;

        /**
         * 已加载的 Type0 字体（加载成功时非 null）。
         */
        private PDType0Font font;

        /**
         * TTC 字体集合（仅 simsun）。
         */
        private TrueTypeCollection collection;

        /**
         * TTC 的 face 0（仅 simsun）。
         */
        private TrueTypeFont trueTypeFont;

        /**
         * 构造句柄。
         *
         * @param key  用例中的字体键
         * @param path 字体文件路径
         */
        private FontHandle(String key, Path path) {
            this.key = key;
            this.path = path;
        }

        /**
         * 关闭文档与 TTC 集合；TTC 集合关闭时同时关闭其包含的字体。
         */
        private void close() {
            closeQuietly(document);
            closeQuietly(collection);
        }

        /**
         * 静默关闭可关闭资源。
         *
         * @param closeable 待关闭资源，可为 null
         */
        private void closeQuietly(AutoCloseable closeable) {
            if (closeable == null) {
                return;
            }
            try {
                closeable.close();
            } catch (Exception ex) {
                System.err.println("关闭字体资源失败(" + key + "): " + messageOf(ex));
            }
        }
    }

    // ===== barcode_matrix 组 =====

    /**
     * 执行 barcode_matrix 组：调用 ZXing {@link MultiFormatWriter#encode} 输出 0/1 矩阵，
     * 仅作 Rust 侧编码对照诊断（不一致登记 parity，不阻塞）。
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写或编码失败时抛出
     */
    private static void runBarcodeMatrix(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("barcode_matrix"), ".json");
        for (Path file : files) {
            JsonNode node = MAPPER.readTree(Files.readString(file, StandardCharsets.UTF_8));
            String formatName = textOf(node, "format");
            String content = textOf(node, "content");
            if (formatName == null || content == null) {
                throw new IllegalArgumentException("barcode_matrix 用例缺少 format/content: " + file);
            }
            String ecc = textOf(node, "ecc");
            int width = node.has("width") ? node.get("width").asInt() : 100;
            int height = node.has("height") ? node.get("height").asInt() : 100;
            if (width < 1 || width > MATRIX_MAX_SIZE || height < 1 || height > MATRIX_MAX_SIZE) {
                throw new IllegalArgumentException("矩阵用例尺寸必须在 1.." + MATRIX_MAX_SIZE + ": " + file);
            }
            Map<EncodeHintType, Object> hints = new EnumMap<>(EncodeHintType.class);
            Map<String, Object> recordedHints = new LinkedHashMap<>();
            BarcodeFormat barcodeFormat = BarcodeFormat.valueOf(formatName);
            if (barcodeFormat == BarcodeFormat.QR_CODE) {
                if (ecc == null || ecc.isEmpty()) {
                    throw new IllegalArgumentException("QR_CODE 用例必须提供 ecc: " + file);
                }
                hints.put(EncodeHintType.ERROR_CORRECTION, ErrorCorrectionLevel.valueOf(ecc));
                // 与 Rust 侧 QR 编码 hints 对齐：UTF-8 字符集与 1 模块静区
                hints.put(EncodeHintType.CHARACTER_SET, "UTF-8");
                hints.put(EncodeHintType.MARGIN, 1);
                recordedHints.put("charset", "UTF-8");
                recordedHints.put("margin", 1);
            }
            BitMatrix matrix = new MultiFormatWriter().encode(content, barcodeFormat,
                    width, height, hints);
            Map<String, Object> golden = new LinkedHashMap<>();
            golden.put("format", formatName);
            golden.put("content", content);
            golden.put("ecc", ecc == null || ecc.isEmpty() ? null : ecc);
            golden.put("width", matrix.getWidth());
            golden.put("height", matrix.getHeight());
            golden.put("hints", recordedHints);
            List<String> bits = new ArrayList<>(matrix.getHeight());
            for (int y = 0; y < matrix.getHeight(); y++) {
                StringBuilder row = new StringBuilder(matrix.getWidth());
                for (int x = 0; x < matrix.getWidth(); x++) {
                    row.append(matrix.get(x, y) ? '1' : '0');
                }
                bits.add(row.toString());
            }
            golden.put("bits", bits);
            writeJson(outDir.resolve("barcode_matrix").resolve(stemOf(file) + ".json"), golden);
            increment("barcode_matrix");
        }
    }

    // ===== graphics_plan 组 =====

    /**
     * Graphics 分页计划输出的字段顺序：键为 Golden 字段名，值为源私有类 {@code LabelDraw} 的字段名。
     */
    private static final String[][] GRAPHICS_LABEL_FIELDS = {
            {"dataIndex", "labelIndex"},
            {"printLeftMm", "printLeftMm"},
            {"printTopMm", "printTopMm"},
            {"tableRowStart", "tableRowStart"},
            {"tableRowEnd", "tableRowEnd"},
            {"segPage", "segPage"},
            {"drawHeader", "drawTableHeader"},
            {"tableSortBase", "tableSortBase"},
            {"drawNonTable", "drawNonTableComponents"}
    };

    /**
     * 执行 graphics_plan 组：用源 {@link PrintPanelGraphicsRenderer} 构造期生成的私有页计划，
     * 反射读取每页的 {@code LabelDraw} 分段，输出分页结果（页数、标签索引、mm 偏移、行区间、
     * 段页码、表头策略与行序号基值）。
     * <p>
     * 本组不绘制、不依赖字体：只固化 {@code buildPlan} 的纯分页决策，供 Rust 侧
     * Graphics 分页逐值对拍。
     * </p>
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写、反序列化或反射失败时抛出
     */
    @SuppressWarnings("unchecked")
    private static void runGraphicsPlan(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("graphics_plan"), ".json");
        if (files.isEmpty()) {
            return;
        }
        Field pagesField = PrintPanelGraphicsRenderer.class.getDeclaredField("pages");
        pagesField.setAccessible(true);
        Class<?> labelDrawClass =
                Class.forName(PrintPanelGraphicsRenderer.class.getName() + "$LabelDraw");
        Map<String, Field> labelFields = new LinkedHashMap<>();
        for (String[] mapping : GRAPHICS_LABEL_FIELDS) {
            Field field = labelDrawClass.getDeclaredField(mapping[1]);
            field.setAccessible(true);
            labelFields.put(mapping[0], field);
        }
        for (Path file : files) {
            JsonNode node = MAPPER.readTree(Files.readString(file, StandardCharsets.UTF_8));
            PrintPanel panel = MAPPER.treeToValue(node.get("panel"), PrintPanel.class);
            if (panel == null) {
                throw new IllegalArgumentException("graphics_plan 用例缺少 panel: " + file);
            }
            List<Map<String, Object>> datas = new ArrayList<>();
            JsonNode datasNode = node.get("datas");
            if (datasNode != null && !datasNode.isNull()) {
                if (!datasNode.isArray()) {
                    throw new IllegalArgumentException("graphics_plan 用例 datas 不是数组: " + file);
                }
                for (JsonNode data : datasNode) {
                    if (!data.isObject()) {
                        throw new IllegalArgumentException("graphics_plan 用例 datas 元素不是对象: " + file);
                    }
                    datas.add(MAPPER.convertValue(data, Map.class));
                }
            }
            PrintPanelGraphicsRenderer renderer = new PrintPanelGraphicsRenderer(
                    panel, datas, PdfPrintContext.createDefault());
            List<List<Object>> pages = (List<List<Object>>) pagesField.get(renderer);
            List<List<Map<String, Object>>> encodedPages = new ArrayList<>();
            for (List<Object> page : pages) {
                List<Map<String, Object>> encodedLabels = new ArrayList<>();
                for (Object label : page) {
                    Map<String, Object> item = new LinkedHashMap<>();
                    for (Map.Entry<String, Field> entry : labelFields.entrySet()) {
                        item.put(entry.getKey(), entry.getValue().get(label));
                    }
                    encodedLabels.add(item);
                }
                encodedPages.add(encodedLabels);
            }
            Map<String, Object> golden = new LinkedHashMap<>();
            golden.put("totalPages", pages.size());
            golden.put("pages", encodedPages);
            writeJson(outDir.resolve("graphics_plan").resolve(stemOf(file) + ".json"), golden);
            increment("graphics_plan");
        }
    }

    // ===== 通用工具 =====

    /**
     * 计算文件 SHA256 小写十六进制。
     *
     * @param path 文件路径
     * @return 64 位小写十六进制摘要
     * @throws IOException 读取失败时抛出
     */
    private static String sha256Of(Path path) throws IOException {
        MessageDigest digest;
        try {
            digest = MessageDigest.getInstance("SHA-256");
        } catch (Exception ex) {
            throw new IllegalStateException("缺少 SHA-256 实现", ex);
        }
        try (InputStream in = Files.newInputStream(path)) {
            byte[] buffer = new byte[8192];
            int read;
            while ((read = in.read(buffer)) >= 0) {
                digest.update(buffer, 0, read);
            }
        }
        StringBuilder out = new StringBuilder(64);
        for (byte b : digest.digest()) {
            out.append(String.format("%02x", b));
        }
        return out.toString();
    }

    /**
     * 取异常的可读消息（消息为空时用类名）。
     *
     * @param ex 异常
     * @return 消息或类名
     */
    private static String messageOf(Throwable ex) {
        return ex.getMessage() == null ? ex.getClass().getName() : ex.getMessage();
    }

    /**
     * 列出目录下指定后缀的文件，按文件名排序。
     *
     * @param dir    目录
     * @param suffix 后缀（含点）
     * @return 排序后的文件列表
     * @throws IOException 目录读取失败时抛出
     */
    private static List<Path> listFiles(Path dir, String suffix) throws IOException {
        if (!Files.isDirectory(dir)) {
            return List.of();
        }
        List<Path> files = new ArrayList<>();
        try (Stream<Path> stream = Files.list(dir)) {
            stream.filter(Files::isRegularFile)
                    .filter(path -> path.getFileName().toString().endsWith(suffix))
                    .forEach(files::add);
        }
        files.sort(Comparator.comparing(path -> path.getFileName().toString()));
        return files;
    }

    /**
     * 取去掉最后一个扩展名的文件名。
     *
     * @param path 文件路径
     * @return 文件名主干
     */
    private static String stemOf(Path path) {
        String name = path.getFileName().toString();
        int dot = name.lastIndexOf('.');
        return dot > 0 ? name.substring(0, dot) : name;
    }

    /**
     * 读取对象节点的字符串字段，不存在或为 null 返回 null。
     *
     * @param node 对象节点
     * @param name 字段名
     * @return 字符串值或 null
     */
    private static String textOf(JsonNode node, String name) {
        if (node == null) {
            return null;
        }
        JsonNode value = node.get(name);
        if (value == null || value.isNull()) {
            return null;
        }
        return value.asString();
    }

    /**
     * 以 UTF-8 写入文本并自动建目录。
     *
     * @param target  目标文件
     * @param content 文本内容
     * @throws IOException 写入失败时抛出
     */
    private static void writeText(Path target, String content) throws IOException {
        Files.createDirectories(target.getParent());
        Files.writeString(target, content, StandardCharsets.UTF_8);
    }

    /**
     * 以紧凑 JSON + 换行写入 Map。
     *
     * @param target 目标文件
     * @param value  待序列化 Map
     * @throws IOException 写入失败时抛出
     */
    private static void writeJson(Path target, Map<String, Object> value) throws IOException {
        writeText(target, MAPPER.writeValueAsString(value) + "\n");
    }

    /**
     * 将组计数加一。
     *
     * @param group 组名
     */
    private static void increment(String group) {
        COUNTS.merge(group, 1, Integer::sum);
    }

    /**
     * 递归删除目录（仅用于临时输出目录覆盖前清空）。
     *
     * @param dir 目录
     * @throws IOException 删除失败时抛出
     */
    private static void deleteRecursively(Path dir) throws IOException {
        if (!Files.exists(dir)) {
            return;
        }
        try (Stream<Path> walk = Files.walk(dir)) {
            List<Path> paths = new ArrayList<>();
            walk.sorted(Comparator.reverseOrder()).forEach(paths::add);
            for (Path path : paths) {
                Files.deleteIfExists(path);
            }
        }
    }
}
