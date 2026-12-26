import com.bajins.optilabel.controller.ConnectTestResult;
import com.bajins.optilabel.print.common.PrintRequest;
import com.bajins.optilabel.print.common.printtpl.ContentCodec;
import com.bajins.optilabel.print.service.optilabel.task.PrintTaskResult;
import com.bajins.optilabel.print.service.optilabel.task.PrintTaskStatus;
import org.springframework.boot.SpringBootVersion;
import org.springframework.boot.jackson.autoconfigure.JacksonAutoConfiguration;
import org.springframework.context.annotation.AnnotationConfigApplicationContext;
import tools.jackson.core.type.TypeReference;
import tools.jackson.databind.ObjectMapper;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Date;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.TimeZone;

/**
 * P3c 线协议 Java Golden 生成器。
 * <p>
 * 用源 Java 项目的编译产物（未混淆 target\classes）与 Spring Boot 自动配置出的
 * {@code tools.jackson.databind.ObjectMapper} 序列化 {@link ConnectTestResult}、
 * {@link PrintTaskResult} 与 {@link PrintRequest} 样例，并调用 {@link ContentCodec#decodeText(Object)}
 * 固化内容解码结果。所有输出字节均由源实现产生，不在生成器内手写期望 JSON。
 * </p>
 * <p>
 * Spring Boot 自动配置的 ObjectMapper 通过只注册 {@link JacksonAutoConfiguration} 的最小
 * {@link AnnotationConfigApplicationContext} 获取，与源应用注入的 ObjectMapper 使用同一套默认
 * 特性（关闭 {@code WRITE_DATES_AS_TIMESTAMPS}、忽略未知属性、保留 null 字段、UTC 时区）。
 * </p>
 * <p>参数：{@code <outDir>}。输出目录必须位于 {@code %TEMP%}（脚本传入临时子目录）；
 * 生成器会先清空该目录，因此拒绝指向仓库 fixtures（含 README/MANIFEST 的目录）或
 * 临时目录之外的位置，防止误删仓库文件。</p>
 */
public final class PrintWireGoldenGen {

    /**
     * 固定时间戳（毫秒）：2026-01-02T03:04:05Z，保证 ConnectTestResult 与任务时间可复现。
     */
    private static final long FIXED_EPOCH_MILLIS = 1767323045000L;

    /**
     * 固定任务完成时间戳（毫秒）：2026-01-02T03:04:06Z。
     */
    private static final long FIXED_FINISH_MILLIS = 1767323046000L;

    private PrintWireGoldenGen() {
    }

    /**
     * 入口。
     *
     * @param args 依次为输出目录
     * @throws Exception 目录缺失、Spring 上下文启动或写文件失败时抛出
     */
    public static void main(String[] args) throws Exception {
        if (args.length < 1) {
            System.err.println("用法: PrintWireGoldenGen <outDir>");
            System.exit(2);
            return;
        }
        Path outDir = Path.of(args[0]).toAbsolutePath().normalize();
        ensureSafeOutputDir(outDir);
        deleteRecursively(outDir);
        Files.createDirectories(outDir);

        // 仅注册 Jackson 自动配置，取源应用同款的 Spring Boot ObjectMapper 单例
        try (AnnotationConfigApplicationContext context = new AnnotationConfigApplicationContext()) {
            context.register(JacksonAutoConfiguration.class);
            context.refresh();
            ObjectMapper mapper = context.getBean(ObjectMapper.class);
            System.out.println("mapper=" + mapper.getClass().getName());
            System.out.println("jackson=" + mapper.version());
            System.out.println("springBoot=" + SpringBootVersion.getVersion());

            writeConnectTest(mapper, outDir);
            writePrintTaskResults(mapper, outDir);
            writePrintRequests(mapper, outDir);
            writeContentCodec(mapper, outDir);
        }
        System.out.println("PrintWireGoldenGen 完成");
    }

    /**
     * 写出 ConnectTestResult 样例（固定 Date，格式由 Spring Boot Jackson 实测决定）。
     *
     * @param mapper 源 Spring Boot 自动配置的 ObjectMapper
     * @param outDir 输出目录
     * @throws Exception 序列化或写文件失败时抛出
     */
    private static void writeConnectTest(ObjectMapper mapper, Path outDir) throws Exception {
        ConnectTestResult result = new ConnectTestResult();
        result.setMsg("connect succeed");
        result.setState("y");
        result.setCurrentTime(new Date(FIXED_EPOCH_MILLIS));
        writeJson(mapper, outDir.resolve("connect_test.json"), result);
    }

    /**
     * 写出 PrintTaskResult 三种状态样例：成功完成、待处理（null 结果消息）、任务不存在。
     *
     * @param mapper 源 Spring Boot 自动配置的 ObjectMapper
     * @param outDir 输出目录
     * @throws Exception 序列化或写文件失败时抛出
     */
    private static void writePrintTaskResults(ObjectMapper mapper, Path outDir) throws Exception {
        PrintTaskResult success = new PrintTaskResult();
        success.setTaskId("0123456789abcdef0123456789abcdef");
        success.setStatus(PrintTaskStatus.SUCCESS);
        success.setResultMsg("打印成功");
        success.setCreateTime(FIXED_EPOCH_MILLIS);
        success.setFinishTime(FIXED_FINISH_MILLIS);
        writeJson(mapper, outDir.resolve("print_task_result.json"), success);

        PrintTaskResult pending = new PrintTaskResult();
        pending.setTaskId("fedcba9876543210fedcba9876543210");
        pending.setStatus(PrintTaskStatus.PENDING);
        pending.setResultMsg(null);
        pending.setCreateTime(FIXED_EPOCH_MILLIS);
        pending.setFinishTime(0L);
        writeJson(mapper, outDir.resolve("print_task_result_pending.json"), pending);

        // 对齐 PrintController.queryTaskStatus 任务不存在分支：new PrintTaskResult() + FAIL + 任务不存在
        PrintTaskResult missing = new PrintTaskResult();
        missing.setStatus(PrintTaskStatus.FAIL);
        missing.setResultMsg("任务不存在");
        writeJson(mapper, outDir.resolve("print_task_result_missing.json"), missing);
    }

    /**
     * 写出 PrintRequest 样例：全字段、空请求与含未知字段的请求（证明 @JsonIgnore 与忽略未知字段）。
     *
     * @param mapper 源 Spring Boot 自动配置的 ObjectMapper
     * @param outDir 输出目录
     * @throws Exception 序列化或写文件失败时抛出
     */
    private static void writePrintRequests(ObjectMapper mapper, Path outDir) throws Exception {
        PrintRequest full = new PrintRequest();
        full.setPrtToolType(1);
        full.setPrintServiceName("测试打印机");
        full.setLabelTempData("label-temp-data-测试".getBytes(StandardCharsets.UTF_8));
        // 派生字段（@JsonIgnore）写入非空值，验证序列化结果不包含 tempDataByte
        full.setTempDataByte("derived-should-not-serialize".getBytes(StandardCharsets.UTF_8));
        full.setTempPath("C:/temp/demo.btw");
        List<Map<String, Object>> printDatas = new ArrayList<>();
        Map<String, Object> row1 = new LinkedHashMap<>();
        row1.put("orderNo", "SO-001");
        row1.put("商品名", "标签纸");
        row1.put("qty", 2);
        row1.put("amount", 12.5);
        row1.put("flag", true);
        row1.put("note", null);
        Map<String, Object> row2 = new LinkedHashMap<>();
        row2.put("orderNo", "SO-002");
        printDatas.add(row1);
        printDatas.add(row2);
        full.setPrintDatas(printDatas);
        full.setPrintMode("async");
        full.setCallbackUrl("http://127.0.0.1:9000/callback");
        full.setPrintRenderMode("vector_draw");
        full.setContentToPdf(true);
        full.setTemplateFormat("yaml");
        full.setTextToOutlines(false);
        full.setEmbedSubset(true);
        full.setHtmlData("<html>测试</html>");
        full.setJsonData("{\"charSet\":\"UTF-8\"}");
        full.setXmlData("<?xml version=\"1.0\"?><label/>");
        full.setPdfData("%PDF-1.4 测试".getBytes(StandardCharsets.UTF_8));
        full.setTextData("hello 世界");
        full.setImageData("iVBORw0KGgo=");
        full.setSvgData("<svg xmlns=\"http://www.w3.org/2000/svg\"/>");
        full.setFilePath("C:/data/order.pdf");
        full.setOcrNo("OCR-20260102-0001");
        // 派生字段（@JsonIgnore）写入时区，验证序列化结果不包含 requestTimeZone
        full.setRequestTimeZone(TimeZone.getTimeZone("GMT+08:00"));
        writeJson(mapper, outDir.resolve("print_request_full.json"), full);

        // 空请求：验证 Jackson 默认输出全部 21 个线协议字段且 null 字段不省略
        writeJson(mapper, outDir.resolve("print_request_minimal.json"), new PrintRequest());

        // 未知字段：Jackson 默认 FAIL_ON_UNKNOWN_PROPERTIES=false，反序列化后重新序列化
        String unknownInput = "{\"prtToolType\":4,\"unknownField\":{\"a\":1},\"printServiceName\":\"ZPL 打印机\"}";
        PrintRequest parsed = mapper.readValue(unknownInput, PrintRequest.class);
        writeJson(mapper, outDir.resolve("print_request_unknown.json"), parsed);
    }

    /**
     * 调用源 ContentCodec.decodeText 固化各类 JSON 值形态的解码结果。
     * <p>
     * 输入 JSON 先经 Jackson 反序列化为普通 Java 对象（String/Integer/Long/Double/Boolean/
     * ArrayList/LinkedHashMap/null），与源 REST 接口 {@code Object} 字段的运行时类型一致。
     * </p>
     *
     * @param mapper 源 Spring Boot 自动配置的 ObjectMapper
     * @param outDir 输出目录
     * @throws Exception 解析、解码或写文件失败时抛出
     */
    private static void writeContentCodec(ObjectMapper mapper, Path outDir) throws Exception {
        String input = "{"
                + "\"plain\":\"hello 世界\","
                + "\"base64\":\"aGVsbG8g5LiW55WM\","
                + "\"padded_base64\":\"aGk=\","
                + "\"no_pad_base64\":\"YWJj\","
                + "\"short\":\"ab\","
                + "\"non_multiple_of_4\":\"abcde\","
                + "\"invalid_padding\":\"A===\","
                + "\"with_space\":\"YW Jj\","
                + "\"trailing_bits\":\"AB==\","
                + "\"invalid_utf8\":\"1234\","
                + "\"array_numbers\":[72,105],"
                + "\"array_mixed\":[72,\"a\",null,true],"
                + "\"object\":{\"b\":2,\"a\":\"x\"},"
                + "\"number\":72,"
                + "\"double\":1.5,"
                + "\"bool\":true,"
                + "\"null\":null"
                + "}";
        LinkedHashMap<String, Object> values = mapper.readValue(input,
                new TypeReference<LinkedHashMap<String, Object>>() {
                });
        LinkedHashMap<String, Object> decoded = new LinkedHashMap<>();
        for (Map.Entry<String, Object> entry : values.entrySet()) {
            decoded.put(entry.getKey(), ContentCodec.decodeText(entry.getValue()));
        }
        writeJson(mapper, outDir.resolve("content_codec.json"), decoded);
    }

    /**
     * 以紧凑 JSON + 末尾换行写入 UTF-8 文件。
     *
     * @param mapper 源 Spring Boot 自动配置的 ObjectMapper
     * @param target 目标文件
     * @param value  待序列化对象
     * @throws Exception 序列化或写文件失败时抛出
     */
    private static void writeJson(ObjectMapper mapper, Path target, Object value) throws Exception {
        Files.writeString(target, mapper.writeValueAsString(value) + "\n", StandardCharsets.UTF_8);
    }

    /**
     * 校验输出目录安全：必须在系统临时目录内，且不能是仓库 wire fixtures（或含其
     * README/MANIFEST 的已生成目录），避免 {@link #deleteRecursively(Path)} 误删仓库文件。
     *
     * @param outDir 已规范化的输出目录
     * @throws Exception 目录越界或疑似仓库 fixtures 时抛出
     */
    private static void ensureSafeOutputDir(Path outDir) throws Exception {
        Path tempRoot = Path.of(System.getProperty("java.io.tmpdir")).toAbsolutePath().normalize();
        if (!outDir.startsWith(tempRoot) || outDir.equals(tempRoot)) {
            throw new IllegalArgumentException(
                    "输出目录必须位于系统临时目录的子目录内: " + outDir + "（临时根: " + tempRoot + "）");
        }
        // 仓库 wire fixtures 的规范相对路径；禁止指向该目录或其子目录。
        Path repoFixtures = Path.of("crates", "ol-print", "tests", "fixtures")
                .toAbsolutePath().normalize();
        if (outDir.startsWith(repoFixtures)) {
            throw new IllegalArgumentException(
                    "拒绝清空仓库 fixtures 目录，请使用 %TEMP% 子目录: " + outDir);
        }
        if (Files.exists(outDir.resolve("README.md"))
                || Files.exists(outDir.resolve("MANIFEST.sha256"))) {
            throw new IllegalArgumentException(
                    "输出目录疑似仓库 fixtures（含 README.md/MANIFEST.sha256），拒绝清空: " + outDir);
        }
    }

    /**
     * 递归删除目录（仅由 {@link #ensureSafeOutputDir(Path)} 校验通过后调用）。
     *
     * @param dir 待删除目录
     * @throws Exception 删除失败时抛出
     */
    private static void deleteRecursively(Path dir) throws Exception {
        if (!Files.exists(dir)) {
            return;
        }
        try (var walk = Files.walk(dir)) {
            List<Path> paths = walk.sorted((a, b) -> b.compareTo(a)).toList();
            for (Path path : paths) {
                Files.deleteIfExists(path);
            }
        }
    }
}
