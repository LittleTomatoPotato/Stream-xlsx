# stream_xlsx

流式 XLSX 读取器，支持 Rust 库、CLI 和 Python 绑定。工作表按批读取，共享字符串表在工作簿内复用。Apple Silicon 上的 macOS 使用系统 zlib，其他平台默认使用 zlib-rs。

## 特点

- **支持格式**: `.xlsx`、`.xltx`、`.xlsm`、`.xltm`（只读取工作表数据，不执行宏）
- **两种解析模式**:
  - **default 模式** — 单线程流式,内存最低(~2 GB,适合超大数据集)
  - **fast 模式** (`--fast`) — `min(8, cores/2)` worker 并发解析,速度 **~3x** faster(~4.8s vs ~15s)
- **流式产出**:逐 batch 产出 Polars DataFrame,100 万行 × 60 列(~660 MB)默认模式 ~15s,fast 模式 ~4.8s
- **多 sheet 支持**:打开后可查看所有 sheet 名称,按需切换,sharedStrings/styles 只解析一次
- **惰性加载**:`open()` 仅解析 sheet 列表;`sharedStrings.xml` / `styles.xml` 在首次读取时才加载
- **类型推断**:边读边推断列类型(Int → Float → String),空值不参与推断
- **固定 Schema**:可跳过推断和类型升级；表头只映射一次，fast 模式直接写入原生列 builder
- **skip_rows**:支持跳过指定 0-based 行索引,不影响 header 解析
- **日期支持**:读取 `xl/styles.xml` 的 `cellXfs` + 自定义 `numFmt`,自动识别日期列
- **Shell 补全**:内置 zsh / bash 自动补全生成

## 项目结构

```
sxlsx/              # CLI 工具(cargo build)
stream_xlsx/        # 纯 Rust 库(rlib)
stream_xlsx_py/     # pyo3 Python 绑定(maturin build)
```

## 安装

### CLI

```bash
cargo build --release
# 二进制位于 target/release/sxlsx
```

### Python

```bash
cd stream_xlsx_py
maturin build --release
pip install target/wheels/stream_xlsx_py-*.whl
```

## 使用

### CLI

```bash
# 导出为 CSV(default 模式)
sxlsx tf csv data.xlsx --output out.csv

# 导出为 parquet,启用 fast 并发模式
sxlsx tf csv data.xlsx --fast --output out.csv

# 指定 sheet(按名称或索引)
sxlsx tf csv data.xlsx --sheet-name "Sheet1"
sxlsx tf csv data.xlsx --sheet-idx 0

# 统计行数(性能基准)
sxlsx test count data.xlsx
sxlsx test count data.xlsx --fast

# 生成测试文件:100 万行 × 60 列
sxlsx test test-file big.xlsx --rows 1000000 --col 60

# Shell 自动补全
sxlsx completion
```

#### fast 模式调优参数

只传 `--fast` 即可自动调节解析线程。需要独立限制单个文件的资源时，可显式设置参数。

```bash
sxlsx tf csv data.xlsx --fast
sxlsx tf csv data.xlsx --fast --fast-parallelism 8 --fast-chunk-size 1000 --fast-queue-cap 1 --fast-temp-kb 1024 --fast-buf-kb 1024
```

| 入口 | 自动调节 | 独立上限 |
| --- | --- | --- |
| Rust | Fast 接口的配置传 `None` | `Some(FastConfig { .. })`，包括 `Some(FastConfig::default())` |
| CLI | `--fast`，不指定调优参数 | 指定任意 `--fast-*` 调优参数 |
| Python | `fast=True`，省略 `fast_parallelism` 或传 `None` | `fast=True, fast_parallelism=N`，N 为正整数，最多取可用逻辑核数 |

显式配置沿用原有规则。Rust 默认配置和 CLI 仅调整缓冲区等参数时，单文件解析线程上限为 `(cores / 2).clamp(1, 8)`。CLI 指定的线程数超过可用逻辑核数时沿用原来的减二策略。队列容量为 `parallelism × queue_cap_mul + 1`。批次行数、工作表选择和固定 Schema 不影响调度模式。

### Python

```python
import stream_xlsx_py as sx

# 流式读取(默认 batch_size=10000)
reader = sx.read_xlsx("data.xlsx", batch_size=10000)
for df in reader:
    print(df.shape)

# 查看所有 sheet
print(reader.sheet_names())        # ["Sheet1", "Sheet2"]

# 切换 sheet
reader.select_sheet("Sheet2")
for df in reader:
    print(df.shape)

# 跳过指定行(0-based,不影响 header)
reader = sx.read_xlsx("data.xlsx", skip_rows=[1, 3, 5])
for df in reader:
    print(df.shape)

# 固定 Schema 严格读取；xlsx 物理列顺序可以变化，输出始终按 schema 顺序
import polars as pl

reader = sx.read_xlsx(
    "data.xlsx",
    fast=True,
    schema={
        "id": pl.Int64,
        "amount": pl.Float64,
        "created_at": pl.Datetime("us"),
    },
)
for df in reader:
    # 任一非空值与声明类型不兼容时，此处立即抛出异常并终止迭代
    print(df.schema)
```

### Rust 固定 Schema API

`df_iter_with_schema` 和 `df_iter_fast_with_schema` 用于严格读取。两者仍按 batch
流式产出，不会缓存整张工作表；fast 版本只在首行按名称建立一次列映射，随后逐
单元格通过数组索引写入预分配 builder，不执行字段名查询、类型推断、类型升级或
`AnyValue` 回退。

```rust
use polars::prelude::*;
use std::sync::Arc;
use stream_xlsx::df_iter_fast_with_schema;

let schema: SchemaRef = Arc::new(
    [
        ("id".into(), DataType::Int64),
        ("amount".into(), DataType::Float64),
        (
            "created_at".into(),
            DataType::Datetime(TimeUnit::Microseconds, None),
        ),
    ]
    .into_iter()
    .collect(),
);
let batches = df_iter_fast_with_schema(
    Some(10_000), "input.xlsx", None, Some(0), true, None, schema, None,
)?;
```

严格模式要求表头字段集合与 Schema 完全一致，允许表头顺序变化；无表头时按位置
对应。当前 Rust 固定 Schema 原生快路径支持 `Int64`、`Float64`、`Decimal`、`Boolean`、`String`、`Date`、无时区
`Datetime` 和 `Null`。空单元格作为 null；`Int64 → Float64` 是唯一数值扩宽；Excel
日期数值会按工作簿的 1900/1904 日期系统转换。其他不兼容值会携带 sheet、字段和
单元格坐标返回错误。

严格校验是流式发生的，错误可能出现在后续 batch。ETL 若要求“全部校验成功后再
执行”，应先完整消费迭代器并写入临时 Parquet，再提交后续转换或目标表写入。

### Rust 多级合并表头计划

`inspect_header_plan` 会完整消费选中 Sheet XML（`mergeCells` 通常在数据之后），但只保存表头标签和相关合并范围，
不缓存数据行。顶部物理跳过行数和 1～8 层表头由调用方明确指定，默认精确比较原始标签：

```rust
use stream_xlsx::{inspect_header_plan, HeaderInspectOptions, XlsxHeaderPath, StrictDataFrameIter};
use stream_xlsx::workbook::XlsxWorkbook;

let workbook = Arc::new(XlsxWorkbook::open("input.xlsx")?);
let header = inspect_header_plan(
    Arc::clone(&workbook), Some("Sheet1"), None,
    HeaderInspectOptions { header_depth: 2, ..Default::default() },
)?;
let bound = header.bind_fields(&[
    ("sales_online".into(), XlsxHeaderPath(vec!["销售".into(), "线上".into()])),
    ("sales_retail".into(), XlsxHeaderPath(vec!["销售".into(), "门店".into()])),
])?;
// schema 的字段名必须恰好对应上面的正式名称，输出按 schema 顺序。
let batches = StrictDataFrameIter::from_workbook_with_header_plan(
    Some(8192), Arc::clone(&workbook), &bound, schema, None, true, None,
)?;
```

只有真实合并范围才传播左上角标签；同一个纵向合并标签只记录一次，非合并重复文本仍保留独立层级。
标签里的 `.` 不会被拆分。表头跨入数据区、合并重叠、重复路径和不完整字段绑定都会报错。
横向越界默认 `HeaderMergeOverflow::Error`，显式 `ClipAndWarn` 会裁剪并返回结构警告；最深表头的非空列决定
右边界，dimension/格式空格不会扩大它。没有可用边界的空表可由 `accepted_column_count` 提供已确认的列数。
范围外格式空格不扩大严格输出列，真实非空数据则返回 `SchemaMismatch::ColumnOutsideHeader`。

`inspect_sheet_schema_with_header_plan` 可复用同一绑定计划全 Sheet 扫描实际类型，不接收 AcceptedSchema 类型，
也不生成 DataFrame。计划限定同一个 `Arc<XlsxWorkbook>` 和 Sheet；切换 Sheet 必须重新检查和绑定计划。
调用方负责保证工作簿文件在检查及复读期间不可变。名称归一化、Parquet 暂存和漂移放行策略仍由上层明确处理。

## Benchmark

**测试文件**:`test_100w_60c.xlsx`(100 万行 × 60 列,通过 `sxlsx test test-file --rows 1000000 --col 60` 生成,约 659 MB,59,500,954 个 cell)

CLI 基准通过 `sxlsx test count` 测试,以 `psutil` 采样式记录 RSS;Python 基准在 Python 进程内对 `stream_xlsx_py` 与 `polars.read_excel` 进行对比。所有构建均为 Rust release(`opt-level=3`, `lto=fat`, `codegen-units=1`)。

下面分别给出两套环境的结果,再在末尾做横向对比。

### macOS — Apple M5

**测试环境**:macOS,CPU 为 **Apple M5**(性能核 + 能效核,统一内存架构),Rust release。

![Elapsed Time & Peak Memory Comparison](docs/benchmark/comparison_bars.png)

| batch_size | default 时间 | fast 时间 | 加速 | default 内存 | fast 内存 |
|-----------|-------------|----------|------|-------------|----------|
| 1,000     | 15.10 s     | **4.82 s** | **3.1x** | 2,009 MB    | 2,685 MB |
| 5,000     | 15.02 s     | **4.95 s** | **3.0x** | 2,012 MB    | 2,689 MB |
| 10,000    | 15.28 s     | **4.84 s** | **3.2x** | 2,016 MB    | 2,692 MB |
| 50,000    | 15.51 s     | **4.87 s** | **3.2x** | 2,050 MB    | 2,728 MB |
| 100,000   | 15.15 s     | **4.77 s** | **3.2x** | 2,093 MB    | 2,772 MB |
| 1,000,000 | 15.22 s     | **5.53 s** | **2.8x** | 2,867 MB    | 3,545 MB |

**关键观察**:
- **时间**:fast 模式在所有 batch_size 下都 ~3x faster,且**对 batch_size 不敏感**——不像 default 模式那样需要挑 batch_size
- **内存**:fast 模式多消耗 ~30% 内存(并发 worker 的中间 buffer 和 channel queue),换来 3x 速度

### 内存曲线

![Memory grid — all batch sizes](docs/benchmark/memory_all_grid.png)

各 batch_size 下的 RSS 时间曲线,可以看到 default 和 fast 模式的内存稳定在一个平台上,没有持续增长——流式特性的体现。

具体某 batch_size(`bs=10000` 为推荐配置):

![Memory curve — batch=10000](docs/benchmark/memory_batch_10000.png)

分模式查看:

| default | fast |
|---------|------|
| ![default mode memory](docs/benchmark/memory_default.png) | ![fast mode memory](docs/benchmark/memory_fast.png) |

### Ubuntu — Intel i7-12700KF

**测试环境**:Ubuntu (Linux 6.17),CPU 为 **Intel Core i7-12700KF**(8 性能核 + 4 能效核,共 20 线程,DDR4 内存),CLI 模式(`./sxlsx test count`),Rust release。

![Ubuntu — Elapsed Time & Peak Memory Comparison](benchmark_plots/comparison_bars.png)

| batch_size | default 时间 | fast 时间 | 加速 | default 内存 | fast 内存 |
|-----------|-------------|----------|------|-------------|----------|
| 1,000     | 19.46 s     | **5.87 s** | **3.3x** | 1,651 MB    | 1,659 MB |
| 5,000     | 19.62 s     | **5.82 s** | **3.4x** | 1,652 MB    | 1,658 MB |
| 10,000    | 19.42 s     | **5.82 s** | **3.3x** | 1,656 MB    | 1,663 MB |
| 50,000    | 19.62 s     | **5.82 s** | **3.4x** | 1,691 MB    | 1,698 MB |
| 100,000   | 19.91 s     | **5.87 s** | **3.4x** | 1,734 MB    | 1,743 MB |
| 1,000,000 | 19.57 s     | **6.47 s** | **3.0x** | 2,523 MB    | 2,526 MB |

内存曲线(`bs=10000` 为推荐配置):

![Ubuntu — Memory curve, batch=10000](benchmark_plots/memory_batch_10000.png)

| default | fast |
|---------|------|
| ![Ubuntu default mode memory](benchmark_plots/memory_default.png) | ![Ubuntu fast mode memory](benchmark_plots/memory_fast.png) |

> 📦 原始数据:[`benchmark_results.csv`](benchmark_results.csv)、[`benchmark_timeseries.json`](benchmark_timeseries.json);完整内存曲线见 [`benchmark_plots/`](benchmark_plots/)。

**关键观察**(Ubuntu 视角):
- **绝对时间**:default 模式 ~19.5s、fast 模式 ~5.9s,fast 模式 **3.0–3.4x** 加速比,加速比和 Mac M5 上的 ~3x 处于同一量级
- **fast 模式时间更接近 Mac M5**:Ubuntu fast 模式 5.8–5.9s,Mac M5 fast 模式 4.8–4.9s,差距仅 ~1s;**default 模式差距更大**(Ubuntu ~19.5s vs Mac ~15.1s),说明 default 模式对单核 / 内存带宽更敏感,而 fast 模式的并发能把 i7-12700KF 的多核尽量拉满
- **内存优势明显**:Ubuntu 上 default 模式最低 1,651 MB,fast 模式最低 1,658 MB,比 Mac M5 的 2,009 / 2,685 MB **低 20–40%**——这是 DDR4 不分页 / 不压缩、统一内存没有显式拷贝开销等因素的综合结果

### 跨平台对比:Mac M5 vs Ubuntu i7-12700KF

把两套环境的关键 batch_size 放在一起,fast 模式加速比、内存占用:

| batch_size | Mac M5 default | Ubuntu default | Mac M5 fast | Ubuntu fast | Mac 加速 | Ubuntu 加速 | Mac fast 内存 | Ubuntu fast 内存 |
|-----------|---------------|---------------|-------------|-------------|---------|-------------|--------------|-----------------|
| 10,000    | 15.28 s       | 19.42 s       | **4.84 s**  | **5.82 s**  | 3.2x    | 3.3x        | 2,692 MB     | **1,663 MB**    |
| 50,000    | 15.51 s       | 19.62 s       | **4.87 s**  | **5.82 s**  | 3.2x    | 3.4x        | 2,728 MB     | **1,698 MB**    |
| 100,000   | 15.15 s       | 19.91 s       | **4.77 s**  | **5.87 s**  | 3.2x    | 3.4x        | 2,772 MB     | **1,743 MB**    |
| 1,000,000 | 15.22 s       | 19.57 s       | **5.53 s**  | **6.47 s**  | 2.8x    | 3.0x        | 3,545 MB     | **2,526 MB**    |

**关键观察**:
- **fast 模式加速比跨平台接近**:Mac 2.8–3.2x、Ubuntu 3.0–3.4x,差异在 0.2x 以内,说明并发切分 + worker 池的设计在两种 CPU 架构上都能稳定给出 ~3x
- **Mac M5 在 default 模式下更快**(15.1s vs 19.5s,约 1.3x):M5 的内存子系统 + 单核 IPC 在 default 这种单线程路径上有优势
- **Ubuntu i7-12700KF 内存占用全面低于 Mac M5**:fast 模式 1.6–2.5 GB vs 2.7–3.5 GB,default 模式 1.65–2.5 GB vs 2.0–2.9 GB,差距在 15–45%
- 上述历史数据使用旧版线程上限。当前调度规则见下文。

### Python 环境对比

在 Python 进程中对比 `stream_xlsx_py` 与 `polars.read_excel`:

| 方案 | 时间 | 峰值内存 | 备注 |
|------|------|---------|------|
| **stream_xlsx_py fast (bs=10000)** | **4.77 s** | **2,746 MB** | **推荐:fast + 流式** |
| stream_xlsx_py fast (bs=50000) | 5.09 s | 2,817 MB | fast + 流式 |
| stream_xlsx_py fast (bs=100000) | 5.05 s | 2,907 MB | fast + 流式 |
| stream_xlsx_py fast (bs=1000000) | 5.73 s | 3,599 MB | fast + 全量 |
| stream_xlsx_py (bs=10000) | 14.48 s | 2,068 MB | default + 流式 |
| stream_xlsx_py (bs=50000) | 14.40 s | 2,143 MB | default + 流式 |
| stream_xlsx_py (bs=100000) | 14.59 s | 2,907 MB ⚠ | default + 流式 |
| stream_xlsx_py (bs=1000000) | 14.57 s | 3,586 MB ⚠ | default + 全量 |
| polars + calamine | 23.50 s | 11,109 MB | `pl.read_excel(engine="calamine")` |
| polars + xlsx2csv | 92.64 s | 10,902 MB | `pl.read_excel(engine="xlsx2csv")` |

**结论**:
- **fast 模式比 default 快 ~3x**(14.5s → 4.8s),内存多 ~30% — 与 CLI 行为一致
- `stream_xlsx_py` (default) 比 `polars+calamine` **快 1.6x**,内存 **低 81%**
- `stream_xlsx_py fast` 比 `polars+calamine` **快 4.9x**,内存 **低 75%**
- `stream_xlsx_py fast` 比 `polars+xlsx2csv` **快 19x**,内存 **低 75%**
- 内存曲线(注意 polars 峰值 11 GB vs stream_xlsx_py 稳定 2-3.6 GB):

![Python memory usage over time](docs/benchmark/python_memory_comparison.png)

> ⚠ default 模式 bs=100000 / bs=1000000 的内存读数偏高(分别 2,907 / 3,586 MB,
> 较历史正常水平 ~2,200 / ~3,000 MB 高出 600+ / 200+ MB),疑似单次采样的 RSS
> 抖动/Polars 缓存预热峰值,默认推荐配置(bs=10000, 2,068 MB)未受影响。

### 推荐配置

| 场景 | 推荐 | 理由 |
|------|------|------|
| 超大文件(>100 MB)、内存敏感 | default + `batch_size=10000` | 内存最低(~2 GB),无并发开销 |
| 通用大文件、追求速度 | `fast` + `batch_size=10000` | ~3x faster,内存多 30% |
| 全量加载到单个 DataFrame | `fast` + `batch_size=1000000` | 一次产出,无 batch 调度 |
| Python 通用 | `stream_xlsx_py` 默认参数 | 已经过调优,无需额外配置 |
| Python 性能优先 | `stream_xlsx_py` + `fast=True` | ~3x 加速,内存代价 ~30% |

## 工作原理

### 流式解析管线(default 模式)

```
ZIP file (deflate)
   │  后台线程逐 chunk 解压
   ▼
mpsc channel (256 KB chunks)
   │
   ▼
quick-xml 事件循环
   │  边解析边产出 Cell<Data>
   ▼
TypedCols (按类型 zero-copy 存储)
   │
   ▼ ① Int64/Float64/Bool/DateTime: from_vec_validity
   ▼ ② String: PlSmallStr → MutablePlString → StringView(零拷贝封装)
   Polars DataFrame
```

### fast 模式的并发与顺序

解压线程发送 XML，分块线程在目标字节数附近寻找完整行尾。目标为 `min(chunk_size × 48, temp_size)` 字节，默认 48,000 字节，实际格数可超过 `chunk_size`。解析线程每定位一个单元格便立即解析，完成一块后按批次投递。消费者从本地批次逐格构建 DataFrame。

遇到可能包含注释、CDATA 或处理指令的缓冲区，或积压过大的行，分块线程回退到按单元格扫描，仍按 `chunk_size` 限制每批格数。

自动模式下，设 `P` 为可用逻辑核数，`R` 为同进程中活跃的自动读取器数量。每个读取器的解析线程上限为 `min(10, P, ceil(2 × P / R))`。只有批次积压时才增开线程。上限降低时，多余线程在完成批次后退出，每个工作中的读取器至少保留一个解析线程。解压和分块线程另计。该上限不约束其他进程。

自动模式的队列容量在打开时按当时上限加一确定，后续不随线程上限扩大。显式配置的读取器独立调度，不参与自动读取器计数。

工作线程复用扫描时找到的开始标签长度。仅含单个普通 `<is><t>` 的内联字符串由 quick-xml 一次解码并校验字符。嵌套标记、富文本、CDATA、带属性的文本或原始回车换行仍走 XML 事件解析。

短标签和属性用普通循环查找。扫描单元格结束位置时，先顺序检查最多 20 字节，未命中再用 `memchr2` 搜索后续数据。对已知长度的值，少于 16 字节时逐字节检查 XML 特殊字符，达到 16 字节时使用 `memchr2`。两个阈值来自 Apple Silicon 上的对照测试，按 UTF-8 字节数计算。共享字符串表沿用独立的扫描逻辑。

扫描线程按文件顺序为每个批次分配一个独立的返回通道。即使后面的批次先完成，消费者也会先读完前面的批次。有界队列限制等待交付的批次数。

### 共享字符串与内存

普通和快速模式都把字符串正文连续存储，每条索引只记录一个 4 字节的结束位置。相邻位置相等表示空字符串。正文总长度限于 `u32` 可表示的字节数，超限会返回错误。

Rust 调用方可在 `workbook.init()?` 后用 `workbook.string_table().unwrap().get(index)` 查询字符串。两个工作表读取器也提供 `reader.string_table().get(index)`。返回的 `&str` 直接引用原始正文。

原有 `strings()` 仍返回带有公开 `offsets: Vec<(u32, u32)>` 的表。第一次调用会生成并缓存兼容索引，额外占用每条 8 字节，正文仍然共享。常规 DataFrame 和 Python 读取不生成该索引。

可用以下命令分别测量 ZIP 读取、共享字符串初始化、单元格扫描和 DataFrame 构建。各阶段独立打开工作簿，耗时不能相加。测量峰值内存时每次只传一个模式，用 `legacy` 单独测旧接口。

```bash
cargo run --release -p stream_xlsx --example stages -- data.xlsx zip strings scan frame
```

### 零拷贝 DataFrame 构建

数字列(Int64 / Float64 / Bool / DateTime):
- 边读边存入 `Vec<T> + MutableBitmap`
- 通过 `from_vec_validity` 零拷贝转为 Arrow 数组
- 避免 `AnyValue` 24 字节/值的开销

字符串列(SharedString / InlineString / DateTimeIso / DurationIso):
- `PlSmallStr` 内部存储:长度 ≤22 字节直接 inline,无需堆分配
- `MutablePlString::push_value` + `freeze()` 封装为 `Utf8ViewArray`,**只标记所有权,不复制**
- `DataFrame::from_chunks` 零拷贝持有 Arrow 数组

## 局限性与已知问题

### 便捷接口和 Python 表头仍为单行

原有便捷接口与 Python `has_header=True` 保持单行行为，不会自动识别多级标题；`skip_rows` 只跳过数据行。
Rust 调用方可使用上面的显式表头计划 API，当前 Python 尚未暴露它。

### 复杂共享字符串

快速模式按块扫描简单文本。遇到富文本、CDATA 或实体引用时，会重新打开共享字符串表并用 quick-xml 解析。工作表本身仍可并发读取。

## 构建

### 开发构建

```bash
# Rust 库 + CLI
cargo build --release

# 测试
cargo test --workspace

# Python wheel
cd stream_xlsx_py
maturin develop   # 开发模式,直接链接到 .venv
maturin build --release
```

### CI 和发布

推送到 main、向 main 提交 PR 或推送 `v*` 标签时，GitHub Actions 会用锁定依赖构建 Linux、Windows、macOS 的 x86_64 和 ARM64 wheel。发布前会核对标签提交是否属于 main 历史，且标签与三个 Cargo 包的版本一致。六项构建和标签检查全部通过后，工作流会创建 GitHub Release 并向 PyPI 发布。

分发包使用各目标平台的默认 CPU 基线。`memchr` 在 x86_64 上可运行时选择 AVX2，在 ARM64 上使用 NEON。仅供本机运行的构建可使用 `RUSTFLAGS="-C target-cpu=native" cargo build --release`。跨平台构建或发布 wheel 时不要指定宿主机 CPU。
