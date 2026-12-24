import com.bajins.optilabel.print.common.PrintAttribute;
import com.bajins.optilabel.print.common.PrintRequest;
import com.bajins.optilabel.print.common.printtpl.DecodeXMLDoc;
import com.bajins.optilabel.print.common.printtpl.JsonTemplateDecoder;
import com.bajins.optilabel.print.common.printtpl.ModelParameter;
import com.bajins.optilabel.print.common.printtpl.PanelDataSource;
import com.bajins.optilabel.print.common.printtpl.PanelDataset;
import com.bajins.optilabel.print.common.printtpl.PanelField;
import com.bajins.optilabel.print.common.printtpl.PanelQueryParam;
import com.bajins.optilabel.print.common.printtpl.PrintModel;
import com.bajins.optilabel.print.common.printtpl.PrintModelUtil;
import com.bajins.optilabel.print.common.printtpl.PrintPanel;
import com.bajins.optilabel.print.common.printtpl.YamlTemplateDecoder;
import com.bajins.optilabel.print.common.printtpl.instruction.EplInstructionGenerator;
import com.bajins.optilabel.print.common.printtpl.instruction.EscPosInstructionGenerator;
import com.bajins.optilabel.print.common.printtpl.instruction.InstructionGenerator;
import com.bajins.optilabel.print.common.printtpl.instruction.TsplInstructionGenerator;
import com.bajins.optilabel.print.common.printtpl.instruction.ZplInstructionGenerator;
import com.bajins.optilabel.print.service.InstructionPrintUtil;
import com.bajins.optilabel.print.util.AutoPrintUtil;
import com.bajins.optilabel.print.util.BigDecimalUtil;
import com.bajins.optilabel.print.util.pdf.PdfPrintContext;
import com.bajins.optilabel.view.page.printer.designer.DesignerSaveValidator;
import com.bajins.optilabel.view.page.printer.designer.DesignerSaveValidator.ValidationError;
import org.apache.pdfbox.printing.Orientation;
import org.yaml.snakeyaml.Yaml;
import tools.jackson.core.type.TypeReference;
import tools.jackson.databind.DeserializationFeature;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.json.JsonMapper;

import javax.print.DocFlavor;
import javax.print.DocPrintJob;
import javax.print.PrintService;
import javax.print.ServiceUIFactory;
import javax.print.attribute.Attribute;
import javax.print.attribute.AttributeSet;
import javax.print.attribute.PrintServiceAttribute;
import javax.print.attribute.PrintServiceAttributeSet;
import javax.print.attribute.standard.PrinterName;
import javax.print.event.PrintServiceAttributeListener;
import java.io.IOException;
import java.math.BigDecimal;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.LocalDateTime;
import java.time.ZoneId;
import java.util.ArrayList;
import java.util.Base64;
import java.util.Collections;
import java.util.Comparator;
import java.util.Date;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.TimeZone;
import java.util.stream.Stream;

/**
 * P3a 打印指令域 Java Golden 生成器。
 * <p>
 * 读取 cases 目录中的输入用例，调用源 Java 项目编译出的真实实现（未混淆 target\classes + 从 fat jar
 * BOOT-INF/lib 解压的依赖），把结果按固定格式写入 outDir。所有输出字节均由源实现产生，
 * 不在生成器内手写期望输出；本类只负责准备确定性输入、固定日期变量与序列化。
 * </p>
 * <p>参数：{@code <sourceRoot> <casesDir> <outDir>}。源项目只读，所有文件读写仅发生在 outDir
 * 与 casesDir 下的派生解码用例（derived JSON/YAML）。</p>
 */
public final class PrintGoldenGen {

    /**
     * 统一 JSON 映射器：序列化与反序列化均使用它，未知字段忽略（对齐 JsonTemplateDecoder）。
     */
    private static final ObjectMapper MAPPER = JsonMapper.builder()
            .configure(DeserializationFeature.FAIL_ON_UNKNOWN_PROPERTIES, false)
            .build();

    /**
     * 六个日期内置变量的固定值；每个 instruction/dispatch 用例都强制补齐，用例显式提供的值优先。
     */
    private static final String[][] FIXED_DATE_VARS = {
            {"Date", "2026-01-02"},
            {"Time", "03:04:05"},
            {"Datetime", "2026-01-02 03:04:05"},
            {"Year", "2026"},
            {"Month", "01"},
            {"Day", "02"}
    };

    /**
     * 分发打印测试使用的逻辑/物理打印机名。
     */
    private static final String TEST_PRINTER = "测试打印机";

    /**
     * 生成结果计数（按组名），用于 stdout 摘要。
     */
    private static final Map<String, Integer> COUNTS = new LinkedHashMap<>();

    private PrintGoldenGen() {
    }

    /**
     * 入口。
     *
     * @param args 依次为源项目根目录、cases 目录、golden 输出目录
     * @throws Exception 目录缺失或生成失败时抛出
     */
    public static void main(String[] args) throws Exception {
        if (args.length < 3) {
            System.err.println("用法: PrintGoldenGen <sourceRoot> <casesDir> <outDir>");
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

        prepareDerivedDecodeCases(casesDir);
        runGroup("math", () -> runMath(casesDir, outDir));
        runGroup("model", () -> runModel(casesDir, outDir));
        runGroup("decode-xml", () -> runDecodeXml(casesDir, outDir));
        runGroup("decode-json", () -> runDecodeJson(casesDir, outDir));
        runGroup("decode-yaml", () -> runDecodeYaml(casesDir, outDir));
        runGroup("binding", () -> runBinding(casesDir, outDir));
        runGroup("instruction", () -> runInstruction(casesDir, outDir));
        runGroup("dispatch", () -> runDispatch(casesDir, outDir));
        runGroup("validate", () -> runValidate(casesDir, outDir));

        StringBuilder summary = new StringBuilder("PrintGoldenGen 完成:");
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

    // ===== 派生解码用例 =====

    /**
     * 从 cases/decode/xml/*.xml 派生 JSON/YAML 用例：
     * Java 解码 XML 得到 PrintPanel，Jackson 序列化写入 cases/decode/json/&lt;同名&gt;.json，
     * 再由 SnakeYAML dump 写入 cases/decode/yaml/&lt;同名&gt;.yaml。派生文件在每次运行时重写为相同内容。
     *
     * @param casesDir cases 根目录
     * @throws Exception 读写失败时抛出
     */
    private static void prepareDerivedDecodeCases(Path casesDir) throws Exception {
        List<Path> xmlFiles = listFiles(casesDir.resolve("decode").resolve("xml"), ".xml");
        Path jsonDir = casesDir.resolve("decode").resolve("json");
        Path yamlDir = casesDir.resolve("decode").resolve("yaml");
        Files.createDirectories(jsonDir);
        Files.createDirectories(yamlDir);
        for (Path xml : xmlFiles) {
            PrintPanel panel = DecodeXMLDoc.decodeXMLDoc(Files.readAllBytes(xml));
            if (panel == null) {
                continue;
            }
            String stem = stemOf(xml);
            String json = MAPPER.writeValueAsString(panel) + "\n";
            Files.writeString(jsonDir.resolve(stem + ".json"), json, StandardCharsets.UTF_8);
            Map<String, Object> map = MAPPER.readValue(json,
                    new TypeReference<LinkedHashMap<String, Object>>() {
                    });
            String yaml = new Yaml().dump(map);
            Files.writeString(yamlDir.resolve(stem + ".yaml"), yaml, StandardCharsets.UTF_8);
        }
    }

    // ===== math 组 =====

    /**
     * 执行 math 组：BigDecimalUtil.add/sub/mul/div/round、Float/Double.toString 与 Math.round。
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写或解析失败时抛出
     */
    private static void runMath(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("math"), ".json");
        for (Path file : files) {
            JsonNode node = MAPPER.readTree(Files.readString(file, StandardCharsets.UTF_8));
            String op = textOf(node, "op");
            List<String> args = new ArrayList<>();
            JsonNode argsNode = node.get("args");
            if (argsNode != null && argsNode.isArray()) {
                for (JsonNode arg : argsNode) {
                    args.add(arg.asString());
                }
            }
            Map<String, Object> result = new LinkedHashMap<>();
            try {
                result.put("result", evaluateMath(op, args));
            } catch (IllegalArgumentException ex) {
                // 仅把 BigDecimalUtil.div 的除零业务错误记入 Golden；参数解析失败、未知 op 等
                // 属于用例或 harness 错误，必须向上抛出使整次生成失败，不能伪装成期望输出
                if (!"除数不能为0".equals(ex.getMessage())) {
                    throw ex;
                }
                result.put("error", ex.getMessage());
            }
            writeJson(outDir.resolve("math").resolve(stemOf(file) + ".json"), result);
            increment("math");
        }
    }

    /**
     * 按 op 调用源数值实现。
     *
     * @param op   操作名
     * @param args 字符串参数列表
     * @return 结果的字符串表示
     */
    private static String evaluateMath(String op, List<String> args) {
        switch (op) {
            case "add":
                return Float.toString(BigDecimalUtil.add(argFloat(args, 0), argFloat(args, 1)));
            case "sub":
                return Float.toString(BigDecimalUtil.sub(argFloat(args, 0), argFloat(args, 1)));
            case "mul":
                return Float.toString(BigDecimalUtil.mul(argFloat(args, 0), argFloat(args, 1)));
            case "div":
                if (args.size() >= 3) {
                    return Float.toString(BigDecimalUtil.div(argFloat(args, 0), argFloat(args, 1),
                            Integer.parseInt(args.get(2))));
                }
                return Float.toString(BigDecimalUtil.div(argFloat(args, 0), argFloat(args, 1)));
            case "round":
                return Float.toString(BigDecimalUtil.round(argFloat(args, 0), Integer.parseInt(args.get(1))));
            case "floatToString":
                return Float.toString(Float.parseFloat(args.get(0)));
            case "doubleToString":
                return Double.toString(Double.parseDouble(args.get(0)));
            case "mathRound":
                return Integer.toString(Math.round(Float.parseFloat(args.get(0))));
            default:
                throw new IllegalArgumentException("未知 op: " + op);
        }
    }

    /**
     * 读取指定下标的浮点字符串参数。
     *
     * @param args 参数列表
     * @param index 下标
     * @return 解析后的 float
     */
    private static float argFloat(List<String> args, int index) {
        return Float.parseFloat(args.get(index));
    }

    // ===== model 组 =====

    /**
     * 执行 model 组：按用例的 sample 字段构造对象并 Jackson 序列化。
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写或未知 sample 时抛出
     */
    private static void runModel(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("model"), ".json");
        for (Path file : files) {
            JsonNode node = MAPPER.readTree(Files.readString(file, StandardCharsets.UTF_8));
            Object sample = buildModelSample(textOf(node, "sample"));
            writeText(outDir.resolve("model").resolve(stemOf(file) + ".json"),
                    MAPPER.writeValueAsString(sample) + "\n");
            increment("model");
        }
    }

    /**
     * 构造模型样例对象。
     *
     * @param sample 样例名
     * @return 待序列化对象
     */
    private static Object buildModelSample(String sample) {
        switch (sample) {
            case "default_print_panel":
                return new PrintPanel();
            case "default_print_model":
                return new PrintModel();
            case "default_model_parameter":
                return new ModelParameter();
            case "default_print_attribute":
                return new PrintAttribute();
            case "default_panel_data_source":
                return new PanelDataSource();
            case "default_panel_dataset":
                return new PanelDataset();
            case "default_panel_field":
                return new PanelField();
            case "default_panel_query_param":
                return new PanelQueryParam();
            case "full_print_model":
                return buildFullPrintModel();
            case "full_print_panel":
                return buildFullPrintPanel();
            default:
                throw new IllegalArgumentException("未知 model sample: " + sample);
        }
    }

    /**
     * 构造字段全部填充的 PrintModel。
     *
     * @return 全字段模型
     */
    private static PrintModel buildFullPrintModel() {
        PrintModel model = new PrintModel();
        model.setClassify("varText");
        model.setTitle("变量文本");
        model.setInTable(true);
        model.setCodeText("$P{name}");
        model.setZIndex(3);
        model.setCodeFormat("QR_CODE");
        model.setCodeWidth(120);
        model.setCodeHeight(80);
        model.setQrErrorLevel("H");
        model.setRotate(90);
        model.setCodeTextSize(9);
        model.setQrCodeTextFont("宋体");
        model.setBorderWidth(2);
        model.setBorderLineSolid(true);
        model.setBorderColor("#112233");
        model.setWidth(70);
        model.setHeight(25);
        model.setTop(15);
        model.setLeft(12);
        model.setBackground("#FFFFFF");
        model.setBorder(true);
        model.setFontEdit(true);
        model.setFontBold(true);
        model.setFontItalic(true);
        model.setFontUnderline(true);
        model.setFontColor("#000000");
        model.setFontFamily("微软雅黑");
        model.setFontSize(9.5f);
        model.setFontAlign("center");
        model.setFontVAlign("bottom");
        model.setLineHeight(1.25f);
        model.setLetterSpacing(0.5f);
        model.setPreValue("上一值");
        model.setNeedPrint("Y");
        model.setIsFix(1);
        model.setTableTextFirstShow(2);
        model.setBarCodeFontPaddingType(4);
        Map<String, String> extProps = new LinkedHashMap<>();
        extProps.put("group", "G1");
        extProps.put("summary", "合计");
        model.setExtProps(extProps);
        return model;
    }

    /**
     * 构造字段全部填充的 PrintPanel（含全字段模型、参数、数据源与查询参数）。
     *
     * @return 全字段面板
     */
    private static PrintPanel buildFullPrintPanel() {
        PrintPanel panel = new PrintPanel();
        panel.setBgColor("#F5F5F5");
        panel.setBgImage("bg/demo.png");
        panel.setGridShow(1);
        panel.setGridSize(4);
        panel.setPaperWidth(100.5f);
        panel.setPaperHeight(60.25f);
        panel.setPaperScale(2);
        panel.setCharSet("UTF-8");
        panel.setDatasourceId("ds-1");
        panel.setDatasourceName("演示数据源");
        panel.setTableId("tb-1");
        PrintAttribute attr = new PrintAttribute();
        attr.setPrintCopyNum(2);
        attr.setPrintPaperWidth(100.5f);
        attr.setPrintPaperHeight(60.25f);
        attr.setPrintLeftMargin(2);
        attr.setPrintRightMargin(3);
        attr.setPrintTopMargin(4);
        attr.setPrintBottomMargin(5);
        attr.setPrintPaperColNum(2);
        attr.setPrintPaperRowNum(3);
        attr.setPrintPaperColMargin(1);
        attr.setPrintPaperRowMargin(2);
        attr.setPrintOrientation("landscape");
        panel.setPrintAttribute(attr);
        panel.setModelList(new ArrayList<>(Collections.singletonList(buildFullPrintModel())));

        ModelParameter param = new ModelParameter();
        param.setId("vn_no");
        param.setText("序号");
        param.setIcon("sys_number");
        param.setParentId("vn_");
        param.setValue("100");
        param.setPreValue("99");
        param.setFx(new ArrayList<>(List.of("bold", "color")));
        param.setLayer(new ArrayList<>(List.of("L1", "L2")));
        param.setAutoAdd("Y");
        param.setAddNumber(2);
        param.setAutoReset("M");
        param.setResetValue(5);
        param.setResetDate(30);
        param.setTimeFormat("yyyy-MM-dd HH:mm:ss");
        panel.setModelParameterList(new ArrayList<>(Collections.singletonList(param)));

        PanelField field = new PanelField();
        field.setId("f1");
        field.setName("名称");
        field.setType("text");
        field.setFormat("yyyy-MM-dd");
        field.setFormula("$P{a}+$P{b}");
        PanelDataset dataset = new PanelDataset();
        dataset.setId("set-1");
        dataset.setName("明细");
        dataset.setDataSourceId("ds-1");
        dataset.setQuery("select * from demo where id = :id");
        dataset.setFields(new ArrayList<>(Collections.singletonList(field)));
        dataset.setCalcFields(new ArrayList<>(Collections.singletonList(field)));
        PanelDataSource dataSource = new PanelDataSource();
        dataSource.setId("ds-1");
        dataSource.setName("演示数据源");
        dataSource.setType(PanelDataSource.TYPE_DATABASE);
        dataSource.setJdbcUrl("jdbc:sqlite:demo.db");
        dataSource.setUsername("demo");
        dataSource.setPassword("obf:abc");
        dataSource.setExcelPath("data/demo.xlsx");
        dataSource.setJsonUrl("https://example.invalid/data.json");
        dataSource.setDatasets(new ArrayList<>(Collections.singletonList(dataset)));
        panel.setDatasourceList(new ArrayList<>(Collections.singletonList(dataSource)));

        PanelQueryParam queryParam = new PanelQueryParam();
        queryParam.setId("id");
        queryParam.setName("编号");
        queryParam.setType(PanelQueryParam.TYPE_NUMBER);
        queryParam.setDefaultValue("1");
        panel.setQueryParamList(new ArrayList<>(Collections.singletonList(queryParam)));
        panel.setTableHeadFix(1);
        panel.setFirstPageTableHeadHidden(1);
        panel.setTableNotPrintHeight(12);
        return panel;
    }

    // ===== decode 组 =====

    /**
     * 执行 XML 解码组。
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写失败时抛出
     */
    private static void runDecodeXml(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("decode").resolve("xml"), ".xml");
        for (Path file : files) {
            PrintPanel panel = DecodeXMLDoc.decodeXMLDoc(Files.readAllBytes(file));
            writeDecodedPanel(outDir.resolve("decode").resolve("xml").resolve(stemOf(file) + ".json"), panel);
            increment("decode-xml");
        }
    }

    /**
     * 执行 JSON 解码组。
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写失败时抛出
     */
    private static void runDecodeJson(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("decode").resolve("json"), ".json");
        for (Path file : files) {
            PrintPanel panel = JsonTemplateDecoder.decode(Files.readAllBytes(file));
            writeDecodedPanel(outDir.resolve("decode").resolve("json").resolve(stemOf(file) + ".json"), panel);
            increment("decode-json");
        }
    }

    /**
     * 执行 YAML 解码组。
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写失败时抛出
     */
    private static void runDecodeYaml(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("decode").resolve("yaml"), ".yaml");
        for (Path file : files) {
            PrintPanel panel = YamlTemplateDecoder.getInstance().decode(Files.readAllBytes(file));
            writeDecodedPanel(outDir.resolve("decode").resolve("yaml").resolve(stemOf(file) + ".json"), panel);
            increment("decode-yaml");
        }
    }

    /**
     * 写入解码结果：成功为面板 JSON，失败为字面量 null。
     *
     * @param target 目标文件
     * @param panel  解码结果，可为 null
     * @throws IOException 写入失败时抛出
     */
    private static void writeDecodedPanel(Path target, PrintPanel panel) throws IOException {
        String content = panel == null ? "null\n" : MAPPER.writeValueAsString(panel) + "\n";
        writeText(target, content);
    }

    // ===== binding 组 =====

    /**
     * 执行 binding 组：调用 {@link AutoPrintUtil#replaceDatasourceParameterByData}（$P{}）与
     * {@link AutoPrintUtil#replaceTableParameterByData}（$P{} 后 $T{}），把结果文本写入
     * golden/binding/&lt;name&gt;.json 的 {@code {"text": ...}}。
     * <p>
     * 用例字段：mode（datasource|table）、text、datas、typedDatas、params（id/timeFormat）、
     * currentPage、totalPage、tableSort、sysParams、tableData。首行数据合并 typedDatas 后作为
     * dataMap；table 模式额外构造 codeText=text 的 PrintModel 并传入 tableData。
     * 每个用例都强制补齐六个日期内置变量（用例显式值优先），经 pushSysParams 落地、finally 清除。
     * </p>
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写或未知 mode 时抛出
     */
    private static void runBinding(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("binding"), ".json");
        for (Path file : files) {
            JsonNode node = MAPPER.readTree(Files.readString(file, StandardCharsets.UTF_8));
            String mode = textOf(node, "mode");
            if (mode == null || mode.isEmpty()) {
                mode = "datasource";
            }
            String text = textOf(node, "text");
            if (text == null) {
                text = "";
            }
            List<Map<String, Object>> datas = readDatas(node.get("datas"));
            applyTypedDatas(node.get("typedDatas"), datas);
            Map<String, Object> dataMap = datas.isEmpty() ? null : datas.get(0);
            List<ModelParameter> params = readBindingParams(node.get("params"));
            int currentPage = node.has("currentPage") ? node.get("currentPage").asInt() : 1;
            int totalPage = node.has("totalPage") ? node.get("totalPage").asInt() : 1;
            int tableSort = node.has("tableSort") ? node.get("tableSort").asInt() : 1;
            Map<String, String> sysParams = readSysParams(node.get("sysParams"));
            String result;
            PrintModelUtil.pushSysParams(sysParams);
            try {
                switch (mode) {
                    case "datasource":
                        result = AutoPrintUtil.replaceDatasourceParameterByData(text, dataMap,
                                currentPage, totalPage, tableSort, params);
                        break;
                    case "table":
                        PrintModel model = new PrintModel();
                        model.setCodeText(text);
                        Map<String, Object> tableData = readObject(node.get("tableData"));
                        result = AutoPrintUtil.replaceTableParameterByData(model, tableData, dataMap,
                                currentPage, totalPage, tableSort, params);
                        break;
                    default:
                        throw new IllegalArgumentException("未知 binding mode: " + mode);
                }
            } finally {
                PrintModelUtil.clearSysParams();
            }
            Map<String, Object> golden = new LinkedHashMap<>();
            golden.put("text", result);
            writeJson(outDir.resolve("binding").resolve(stemOf(file) + ".json"), golden);
            increment("binding");
        }
    }

    /**
     * 读取 binding 用例的参数配置列表（仅 id 与 timeFormat 参与值格式化）。
     *
     * @param node params 节点，可为 null
     * @return 参数配置列表（始终可修改）
     */
    private static List<ModelParameter> readBindingParams(JsonNode node) {
        List<ModelParameter> params = new ArrayList<>();
        if (node == null || node.isNull() || !node.isArray()) {
            return params;
        }
        for (JsonNode item : node) {
            ModelParameter param = new ModelParameter();
            param.setId(textOf(item, "id"));
            param.setTimeFormat(textOf(item, "timeFormat"));
            params.add(param);
        }
        return params;
    }

    /**
     * 读取 JSON 对象为保持键序的 Map；节点缺失或为 null 时返回 null。
     *
     * @param node 对象节点
     * @return LinkedHashMap 或 null
     */
    private static Map<String, Object> readObject(JsonNode node) {
        if (node == null || node.isNull()) {
            return null;
        }
        return MAPPER.convertValue(node, new TypeReference<LinkedHashMap<String, Object>>() {
        });
    }

    // ===== instruction 组 =====

    /**
     * 执行 instruction 组：按语言目录读取用例，生成器输出字节写入 golden/instruction/&lt;lang&gt;/&lt;name&gt;.txt。
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写或解析失败时抛出
     */
    private static void runInstruction(Path casesDir, Path outDir) throws Exception {
        for (String lang : new String[]{"zpl", "tspl", "epl", "escpos"}) {
            List<Path> files = listFiles(casesDir.resolve("instruction").resolve(lang), ".json");
            for (Path file : files) {
                JsonNode node = MAPPER.readTree(Files.readString(file, StandardCharsets.UTF_8));
                PrintPanel panel = MAPPER.treeToValue(node.get("panel"), PrintPanel.class);
                List<Map<String, Object>> datas = readDatas(node.get("datas"));
                applyTypedDatas(node.get("typedDatas"), datas);
                PdfPrintContext ctx = readContext(node.get("ctx"));
                Map<String, String> sysParams = readSysParams(node.get("sysParams"));
                String output;
                PrintModelUtil.pushSysParams(sysParams);
                try {
                    output = createGenerator(lang).generate(panel, datas, ctx);
                } finally {
                    PrintModelUtil.clearSysParams();
                }
                Path target = outDir.resolve("instruction").resolve(lang).resolve(stemOf(file) + ".txt");
                Files.createDirectories(target.getParent());
                Files.write(target, output.getBytes(StandardCharsets.UTF_8));
                increment("instruction");
            }
        }
    }

    /**
     * 创建指定语言生成器。
     *
     * @param lang 语言标识 zpl/tspl/epl/escpos
     * @return 生成器实例
     */
    private static InstructionGenerator createGenerator(String lang) {
        switch (lang) {
            case "zpl":
                return new ZplInstructionGenerator();
            case "tspl":
                return new TsplInstructionGenerator();
            case "epl":
                return new EplInstructionGenerator();
            case "escpos":
                return new EscPosInstructionGenerator();
            default:
                throw new IllegalArgumentException("未知指令语言: " + lang);
        }
    }

    /**
     * 读取 datas 数组为可变的行 Map 列表。
     *
     * @param node datas 节点，可为 null
     * @return 行列表（始终可修改）
     */
    private static List<Map<String, Object>> readDatas(JsonNode node) {
        if (node == null || node.isNull()) {
            return new ArrayList<>();
        }
        List<Map<String, Object>> parsed = MAPPER.convertValue(node,
                new TypeReference<ArrayList<Map<String, Object>>>() {
                });
        return new ArrayList<>(parsed);
    }

    /**
     * 将 typedDatas 的运行时类型值合并入首行数据（表达 JSON 无法表达的 Date/BigDecimal/Long/TimeZone 等）。
     *
     * @param typedNode typedDatas 节点，可为 null
     * @param datas     数据行列表（会被修改）
     */
    private static void applyTypedDatas(JsonNode typedNode, List<Map<String, Object>> datas) {
        if (typedNode == null || typedNode.isNull() || !typedNode.isArray() || typedNode.isEmpty()) {
            return;
        }
        Map<String, Object> firstRow = datas.isEmpty() ? new LinkedHashMap<>() : datas.get(0);
        if (datas.isEmpty()) {
            datas.add(firstRow);
        }
        for (JsonNode item : typedNode) {
            String key = textOf(item, "key");
            String type = textOf(item, "type");
            String value = textOf(item, "value");
            firstRow.put(key, typedValue(type, value));
        }
    }

    /**
     * 按类型构造运行时值。
     *
     * @param type  类型名
     * @param value 字符串值
     * @return 运行时对象
     */
    private static Object typedValue(String type, String value) {
        switch (type) {
            case "Date":
                return Date.from(LocalDateTime.parse(value.replace(' ', 'T'))
                        .atZone(ZoneId.systemDefault()).toInstant());
            case "BigDecimal":
                return new BigDecimal(value);
            case "Long":
                return Long.valueOf(value);
            case "Integer":
                return Integer.valueOf(value);
            case "Double":
                return Double.valueOf(value);
            case "Boolean":
                return Boolean.valueOf(value);
            case "TimeZone":
                return TimeZone.getTimeZone(value);
            case "String":
                return value;
            case "Null":
                return null;
            default:
                throw new IllegalArgumentException("未知 typedDatas 类型: " + type);
        }
    }

    /**
     * 读取打印渲染上下文。
     *
     * @param node ctx 节点，可为 null
     * @return PdfPrintContext
     */
    private static PdfPrintContext readContext(JsonNode node) {
        if (node == null || node.isNull()) {
            return PdfPrintContext.createDefault();
        }
        float dpi = node.has("dpi") ? (float) node.get("dpi").asDouble() : 0f;
        int copies = node.has("copies") ? node.get("copies").asInt() : 1;
        Orientation orientation = Orientation.PORTRAIT;
        String orientationText = textOf(node, "orientation");
        if ("landscape".equalsIgnoreCase(orientationText)) {
            orientation = Orientation.LANDSCAPE;
        }
        boolean textToOutlines = node.has("textToOutlines") && node.get("textToOutlines").asBoolean();
        boolean embedSubset = node.has("embedSubset") && node.get("embedSubset").asBoolean();
        return new PdfPrintContext(dpi, orientation, copies, textToOutlines, embedSubset);
    }

    /**
     * 读取 sysParams 并强制补齐六个日期变量；用例显式值优先。
     *
     * @param node sysParams 节点，可为 null
     * @return 有序参数 Map
     */
    private static Map<String, String> readSysParams(JsonNode node) {
        Map<String, String> params = new LinkedHashMap<>();
        if (node != null && node.isObject()) {
            for (Map.Entry<String, JsonNode> entry : node.properties()) {
                params.put(entry.getKey(), entry.getValue().asString());
            }
        }
        for (String[] pair : FIXED_DATE_VARS) {
            params.putIfAbsent(pair[0], pair[1]);
        }
        return params;
    }

    // ===== dispatch 组 =====

    /**
     * 执行 dispatch 组：用 InstructionPrintUtil 子类捕获 doPrint 各帧 UTF-8 字节。
     * 支持模板占位符用例与生成器输出用例（generator 对象）。
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写或解析失败时抛出
     */
    private static void runDispatch(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("dispatch"), ".json");
        for (Path file : files) {
            JsonNode node = MAPPER.readTree(Files.readString(file, StandardCharsets.UTF_8));
            String toolName = textOf(node, "toolName");
            if (toolName == null || toolName.isEmpty()) {
                toolName = "ZPL";
            }
            String template;
            JsonNode generatorNode = node.get("generator");
            if (generatorNode != null && generatorNode.isObject()) {
                String lang = textOf(generatorNode, "lang");
                PrintPanel panel = MAPPER.treeToValue(generatorNode.get("panel"), PrintPanel.class);
                List<Map<String, Object>> genDatas = readDatas(generatorNode.get("datas"));
                PdfPrintContext ctx = readContext(generatorNode.get("ctx"));
                applyTypedDatas(generatorNode.get("typedDatas"), genDatas);
                PrintModelUtil.pushSysParams(readSysParams(null));
                try {
                    template = createGenerator(lang).generate(panel, genDatas, ctx);
                } finally {
                    PrintModelUtil.clearSysParams();
                }
            } else {
                template = textOf(node, "template");
                if (template == null) {
                    template = "";
                }
            }
            List<Map<String, Object>> printDatas = readDatas(node.get("printDatas"));
            if (node.has("datas")) {
                printDatas = readDatas(node.get("datas"));
            }
            applyTypedDatas(node.get("typedDatas"), printDatas);
            Map<String, String> sysParams = readSysParams(node.get("sysParams"));
            String printerName = textOf(node, "printerName");
            if (printerName == null || printerName.isEmpty()) {
                printerName = TEST_PRINTER;
            }

            CapturingUtil util = new CapturingUtil(printerName);
            PrintRequest request = new PrintRequest();
            request.setPrintServiceName(printerName);
            request.setTempDataByte(template.getBytes(StandardCharsets.UTF_8));
            request.setPrintDatas(printDatas);
            PrintModelUtil.pushSysParams(sysParams);
            try {
                util.run(request, toolName);
            } finally {
                PrintModelUtil.clearSysParams();
            }
            Map<String, Object> result = new LinkedHashMap<>();
            List<String> frames = new ArrayList<>();
            for (byte[] bytes : util.captured) {
                frames.add(Base64.getEncoder().encodeToString(bytes));
            }
            result.put("frames", frames);
            writeJson(outDir.resolve("dispatch").resolve(stemOf(file) + ".json"), result);
            increment("dispatch");
        }
    }

    /**
     * 捕获发送字节的 InstructionPrintUtil 子类：只覆盖打印机映射/服务查找/发送三个钩子。
     */
    private static final class CapturingUtil extends InstructionPrintUtil {
        /**
         * 指定的打印机名（逻辑名与物理名相同）。
         */
        private final String printerName;
        /**
         * 捕获的每次 sendToPrinter 字节。
         */
        private final List<byte[]> captured = new ArrayList<>();

        /**
         * 构造捕获工具。
         *
         * @param printerName 打印机逻辑/物理名
         */
        private CapturingUtil(String printerName) {
            this.printerName = printerName;
        }

        /**
         * 以空数据转换器调用父类 protected doPrint，捕获发送帧。
         *
         * @param request  打印请求
         * @param toolName 工具名称
         * @throws Exception 打印过程异常
         */
        private void run(PrintRequest request, String toolName) throws Exception {
            doPrint(request, toolName, null);
        }

        @Override
        protected Map<String, String> getPrinterNameMap() {
            return Collections.singletonMap(printerName, printerName);
        }

        @Override
        protected PrintService[] lookupPrintServices() {
            return new PrintService[]{new FakePrintService(printerName)};
        }

        @Override
        protected void sendToPrinter(PrintService service, byte[] bytes) {
            captured.add(bytes.clone());
        }
    }

    /**
     * 伪打印服务：仅实现指令工具实际调用的 getName 与 getAttribute(PrinterName)，其余方法返回空值。
     */
    private static final class FakePrintService implements PrintService {
        /**
         * 打印机名称。
         */
        private final String name;

        /**
         * 构造伪打印服务。
         *
         * @param name 打印机名称
         */
        private FakePrintService(String name) {
            this.name = name;
        }

        @Override
        public String getName() {
            return name;
        }

        @Override
        public <T extends PrintServiceAttribute> T getAttribute(Class<T> category) {
            if (category == PrinterName.class) {
                return category.cast(new PrinterName(name, null));
            }
            return null;
        }

        @Override
        public DocPrintJob createPrintJob() {
            return null;
        }

        @Override
        public boolean isDocFlavorSupported(DocFlavor flavor) {
            return false;
        }

        @Override
        public DocFlavor[] getSupportedDocFlavors() {
            return new DocFlavor[0];
        }

        @Override
        public boolean isAttributeCategorySupported(Class<? extends Attribute> category) {
            return false;
        }

        @Override
        public Class<?>[] getSupportedAttributeCategories() {
            return new Class<?>[0];
        }

        @Override
        public Object getDefaultAttributeValue(Class<? extends Attribute> category) {
            return null;
        }

        @Override
        public Object getSupportedAttributeValues(Class<? extends Attribute> category, DocFlavor flavor,
                                                  AttributeSet attributes) {
            return null;
        }

        @Override
        public boolean isAttributeValueSupported(Attribute attribute, DocFlavor flavor, AttributeSet attributes) {
            return false;
        }

        @Override
        public AttributeSet getUnsupportedAttributes(DocFlavor flavor, AttributeSet attributes) {
            return null;
        }

        @Override
        public PrintServiceAttributeSet getAttributes() {
            return null;
        }

        @Override
        public void addPrintServiceAttributeListener(PrintServiceAttributeListener listener) {
            // 伪打印服务无属性变化事件
        }

        @Override
        public void removePrintServiceAttributeListener(PrintServiceAttributeListener listener) {
            // 伪打印服务无属性变化事件
        }

        @Override
        public ServiceUIFactory getServiceUIFactory() {
            return null;
        }
    }

    // ===== validate 组 =====

    /**
     * 执行 validate 组：调用 DesignerSaveValidator.validate 并序列化错误列表。
     *
     * @param casesDir cases 根目录
     * @param outDir   golden 输出根目录
     * @throws Exception 读写或解析失败时抛出
     */
    private static void runValidate(Path casesDir, Path outDir) throws Exception {
        List<Path> files = listFiles(casesDir.resolve("validate"), ".json");
        for (Path file : files) {
            JsonNode node = MAPPER.readTree(Files.readString(file, StandardCharsets.UTF_8));
            PrintModel paper = null;
            JsonNode paperNode = node.get("paper");
            if (paperNode != null && !paperNode.isNull()) {
                paper = MAPPER.treeToValue(paperNode, PrintModel.class);
            }
            List<PrintModel> models = new ArrayList<>();
            JsonNode modelsNode = node.get("models");
            if (modelsNode != null && modelsNode.isArray()) {
                List<PrintModel> parsed = MAPPER.convertValue(modelsNode,
                        new TypeReference<ArrayList<PrintModel>>() {
                        });
                if (parsed != null) {
                    models.addAll(parsed);
                }
            }
            float paperW = node.has("paperW") ? (float) node.get("paperW").asDouble() : 0f;
            float paperH = node.has("paperH") ? (float) node.get("paperH").asDouble() : 0f;
            // 校验规则当前不读取 panel，但按接口约定传入非 null 实例（用例无 panel 字段）
            List<ValidationError> errors = DesignerSaveValidator.validate(new PrintPanel(), paper, models,
                    paperW, paperH);
            List<Map<String, Object>> encoded = new ArrayList<>();
            for (ValidationError error : errors) {
                Map<String, Object> item = new LinkedHashMap<>();
                Object modelRef;
                if (error.model() == null) {
                    modelRef = null;
                } else if (paper != null && error.model() == paper) {
                    modelRef = "paper";
                } else {
                    int index = -1;
                    for (int i = 0; i < models.size(); i++) {
                        if (models.get(i) == error.model()) {
                            index = i;
                            break;
                        }
                    }
                    modelRef = index >= 0 ? Integer.valueOf(index) : null;
                }
                item.put("model", modelRef);
                item.put("message", error.message());
                encoded.add(item);
            }
            Map<String, Object> result = new LinkedHashMap<>();
            result.put("errors", encoded);
            writeJson(outDir.resolve("validate").resolve(stemOf(file) + ".json"), result);
            increment("validate");
        }
    }

    // ===== 通用工具 =====

    /**
     * 列出目录下指定后缀的文件，按文件名排序。
     *
     * @param dir      目录
     * @param suffix   后缀（含点）
     * @return 排序后的文件列表
     * @throws IOException 目录不存在或读取失败时抛出
     */
    private static List<Path> listFiles(Path dir, String suffix) throws IOException {
        if (!Files.isDirectory(dir)) {
            return Collections.emptyList();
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
