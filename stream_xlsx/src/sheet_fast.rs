use crate::excel_types::{Cell, Data, Dimensions};
use crate::utils::*;
use crate::workbook::{SharedStrings, StringTable, XlsxWorkbook};
use anyhow::{Result, anyhow};
use bytes::{Buf, Bytes, BytesMut};
use crossbeam_channel::{Receiver, Sender, bounded};
use memchr::{memchr2, memmem};
use polars::datatypes::PlSmallStr;
use std::io::{BufReader, Read};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static AUTO_READERS: AtomicUsize = AtomicUsize::new(0);

fn available_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8)
}

// Only automatic scanners participate. No worker ever waits for a permit:
// even a paused consumer with a full output queue cannot starve other readers.
struct AutoReader<'a> {
    readers: &'a AtomicUsize,
    cores: usize,
}

impl<'a> AutoReader<'a> {
    fn new(readers: &'a AtomicUsize, cores: usize) -> Self {
        readers.fetch_add(1, Relaxed);
        Self { readers, cores }
    }

    fn limit(&self) -> usize {
        // Workers also wait for input. Allow modest oversubscription across
        // files, but only launch a worker when batches actually back up.
        let budget = self.cores * 2;
        budget
            .div_ceil(self.readers.load(Relaxed))
            .min(self.cores)
            .clamp(1, 10)
    }
}

impl Drop for AutoReader<'_> {
    fn drop(&mut self) {
        self.readers.fetch_sub(1, Relaxed);
    }
}

fn retire_surplus(workers: &AtomicUsize, limit: usize) -> bool {
    let mut n = workers.load(Relaxed);
    while n > limit {
        match workers.compare_exchange_weak(n, n - 1, Relaxed, Relaxed) {
            Ok(_) => return true,
            Err(current) => n = current,
        }
    }
    false
}

/// Fast mode 运行时配置。传入 None 时，同一进程内的自动读取器根据积压和
/// 活跃读取数调整解析线程上限。显式配置（含 Default）保持独立上限。
#[derive(Clone, Debug)]
pub struct FastConfig {
    /// 解析线程上限。根据等待解析的批次数启动线程，空闲时阻塞等待。
    pub parallelism: usize,
    /// 按每格 48 字节估算目标块大小，按完整行切分。回退路径仍按格数分批。
    pub chunk_size: usize,
    /// 管道容量倍数：实际容量 = parallelism * mul + 1
    pub queue_cap_mul: usize,
    /// 应用层读取缓冲区大小（字节）
    pub temp_size: usize,
    /// BufReader 缓冲区大小（字节）
    pub buf_size: usize,
}

impl FastConfig {
    pub fn queue_cap(&self) -> usize {
        self.parallelism
            .saturating_mul(self.queue_cap_mul)
            .saturating_add(1)
    }

    /// 显式配置的默认上限为 (cores / 2).clamp(1, 8)。传入 None 使用自动调节。
    pub fn with_defaults() -> Self {
        Self::for_cores(available_threads())
    }

    fn for_cores(cores: usize) -> Self {
        Self {
            parallelism: (cores / 2).clamp(1, 8),
            chunk_size: 1000,
            queue_cap_mul: 1,
            temp_size: 128 * 1024,
            buf_size: 1024 * 1024,
        }
    }
}

impl Default for FastConfig {
    fn default() -> Self {
        Self::with_defaults()
    }
}

// ------------------------------------------------------------------
// SheetFastReader: 对外 API
// ------------------------------------------------------------------

type ParsedCell = Result<Cell<Data>>;

type Batch = Vec<ParsedCell>;

// None: scan and parse this block on the worker. Some: fallback scanner
// has already found the cell boundaries (e.g. comments or CDATA).
struct Task {
    data: Bytes,
    cells: Option<Vec<Range<usize>>>,
    reply: Sender<Batch>,
}

pub struct SheetFastReader {
    ordered: Receiver<Result<Receiver<Batch>>>,
    pending: std::vec::IntoIter<ParsedCell>,
    total_cells: usize,
    handles: Vec<std::thread::JoinHandle<()>>,
    strings: Arc<StringTable>,
    dimensions: Dimensions,
}

impl SheetFastReader {
    /// Open a sheet and start background parsing (streaming: unzip + scan on the fly).
    pub fn new(
        path: &Path,
        sheet_name: Option<&str>,
        sheet_idx: Option<usize>,
        config: Option<&FastConfig>,
    ) -> Result<Self> {
        let workbook = Arc::new(XlsxWorkbook::open_fast(path)?);
        Self::from_workbook(workbook, sheet_name, sheet_idx, config)
    }

    /// 从已有工作簿启动 fast sheet reader。
    ///
    /// 多 sheet 切换时复用已初始化的 sharedStrings/styles，避免重复解压；sheet XML
    /// 仍由有限容量 channel 分块流式扫描。
    pub fn from_workbook(
        workbook: Arc<XlsxWorkbook>,
        sheet_name: Option<&str>,
        sheet_idx: Option<usize>,
        config: Option<&FastConfig>,
    ) -> Result<Self> {
        Self::from_workbook_with_numeric_lexemes(workbook, sheet_name, sheet_idx, config, false)
    }

    /// 固定 Schema 读取按需保留原始数值词法；普通 fast 模式避免额外分配。
    pub(crate) fn from_workbook_with_numeric_lexemes(
        workbook: Arc<XlsxWorkbook>,
        sheet_name: Option<&str>,
        sheet_idx: Option<usize>,
        config: Option<&FastConfig>,
        preserve_numeric_lexemes: bool,
    ) -> Result<Self> {
        let cores = available_threads();
        let default_cfg = FastConfig::for_cores(cores);
        let automatic = config.is_none();
        let config = config.unwrap_or(&default_cfg);
        if config.parallelism == 0 {
            return Err(anyhow!("FastConfig.parallelism 必须大于 0"));
        }
        if config.chunk_size == 0 {
            return Err(anyhow!("FastConfig.chunk_size 必须大于 0"));
        }
        if config.temp_size == 0 {
            return Err(anyhow!("FastConfig.temp_size 必须大于 0"));
        }
        if config.buf_size == 0 {
            return Err(anyhow!("FastConfig.buf_size 必须大于 0"));
        }
        workbook.init()?;
        let path = workbook.path();
        let sheet_path = match (sheet_name, sheet_idx) {
            (Some(name), _) => workbook
                .sheet_path_by_name(name)
                .ok_or_else(|| anyhow!("Worksheet '{}' not found", name))?
                .to_string(),
            (None, Some(idx)) => workbook
                .sheet_path_by_idx(idx)
                .ok_or_else(|| anyhow!("Worksheet idx '{}' not found", idx))?
                .to_string(),
            (None, None) => workbook
                .sheet_path_by_idx(0)
                .ok_or_else(|| anyhow!("Worksheet idx '0' not found"))?
                .to_string(),
        };

        // 1. 快速读取 XML 头部解析 dimensions（不需要完整解压）
        let dimensions = {
            let file = std::fs::File::open(path)?;
            let reader = BufReader::with_capacity(config.buf_size, file);
            let mut archive = zip::ZipArchive::new(reader)?;
            let mut f = archive.by_name(&sheet_path)?;
            let mut head = vec![0u8; 8192];
            let n = f.read(&mut head)?;
            parse_dimensions(&head[..n]).unwrap_or_default()
        };
        let strings = Arc::clone(workbook.string_table().unwrap());

        let auto = automatic.then(|| AutoReader::new(&AUTO_READERS, cores));
        // Keep queue memory independent of any later increase in worker count.
        let queue_cap = auto
            .as_ref()
            .map_or_else(|| config.queue_cap(), |a| a.limit() + 1);
        let (task_tx, task_rx) = bounded::<Task>(queue_cap);
        let (order_tx, ordered) = bounded(queue_cap);
        let mut handles = Vec::new();
        let chunk_size = config.chunk_size;
        let temp_size = config.temp_size;
        let buf_size = config.buf_size;

        // Decompression, boundary scanning and parsing can progress independently.
        let (data_tx, data_rx) = bounded(2);
        let path = path.to_path_buf();
        handles.push(std::thread::spawn(move || {
            let read = || -> Result<()> {
                let reader = BufReader::with_capacity(buf_size, std::fs::File::open(path)?);
                let mut archive = zip::ZipArchive::new(reader)?;
                let mut file = archive.by_name(&sheet_path)?;
                loop {
                    let data = read_zip_chunk(&mut file, temp_size)?;
                    if data.is_empty() {
                        break;
                    }

                    if data_tx.send(Ok(data)).is_err() {
                        break;
                    }
                }
                Ok(())
            };
            if let Err(err) = read() {
                let _ = data_tx.send(Err(err));
            }
        }));
        let strings_count = strings.len();
        let limit = config.parallelism;
        handles.push(std::thread::spawn(move || {
            let count = AtomicUsize::new(0);
            let workers = &count;
            let budget = auto.as_ref();
            std::thread::scope(move |scope| {
                let submit = |data, cells| {
                    // Grow only when previous batches still await a worker.
                    let n = workers.load(Relaxed);
                    if n == 0
                        || (n < budget.map_or(limit, AutoReader::limit)
                            && task_tx.len() >= n.min(queue_cap))
                    {
                        let tasks = task_rx.clone();
                        workers.fetch_add(1, Relaxed);
                        let worker = std::thread::Builder::new().spawn_scoped(scope, move || {
                            parse_tasks(tasks, strings_count, preserve_numeric_lexemes, || {
                                // The first worker stays even if a later spawn fails.
                                n != 0 && budget.is_some_and(|a| retire_surplus(workers, a.limit()))
                            })
                        });
                        if let Err(err) = worker {
                            workers.fetch_sub(1, Relaxed);
                            if n == 0 {
                                let _ = order_tx.send(Err(err.into()));
                                return false;
                            }
                        }
                    }
                    dispatch(data, cells, &task_tx, &order_tx)
                };
                // Estimate a byte budget from the requested number of cells.
                // A complete row can exceed this soft limit.
                let target = chunk_size.saturating_mul(48).min(temp_size);
                let mut buf = BytesMut::new();
                for data in data_rx {
                    match data {
                        Ok(bytes) => buf.extend_from_slice(&bytes),
                        Err(err) => {
                            let _ = order_tx.send(Err(err));
                            return;
                        }
                    }
                    // Special markup and oversized rows: retain the validated cell scanner.
                    if memchr::memchr2(b'!', b'?', &buf).is_some()
                        || buf.len() > temp_size.max(65536).saturating_mul(2)
                    {
                        let mut consumed = 0;
                        let mut cells = Vec::new();
                        while let Some(range) = next_range(&buf, &mut consumed) {
                            consumed = range.end;
                            cells.push(range);
                            if cells.len() == chunk_size {
                                if !submit(buf.split_to(consumed).freeze(), Some(cells)) {
                                    return;
                                }
                                consumed = 0;
                                cells = Vec::new();
                            }
                        }
                        if cells.is_empty() {
                            buf.advance(consumed);
                        } else if !submit(buf.split_to(consumed).freeze(), Some(cells)) {
                            return;
                        }
                        continue;
                    }

                    // Seek to the byte target and locate one safe row boundary.
                    while buf.len() >= target {
                        let Some(offset) =
                            memmem::find(&buf[target.saturating_sub(6)..], b"</row>")
                        else {
                            break;
                        };
                        let end = target.saturating_sub(6) + offset + 6;
                        if !submit(buf.split_to(end).freeze(), None) {
                            return;
                        }
                    }
                }
                if !buf.is_empty() {
                    submit(buf.freeze(), None);
                }
            });
        }));

        Ok(Self {
            ordered,
            pending: Vec::new().into_iter(),
            total_cells: 0,
            handles,
            strings,
            dimensions,
        })
    }

    pub fn dimensions(&self) -> Dimensions {
        self.dimensions
    }

    /// Compatibility view. Prefer string_table() for low-memory lookup.
    pub fn strings(&self) -> &Arc<SharedStrings> {
        self.strings.legacy()
    }

    pub fn string_table(&self) -> &Arc<StringTable> {
        &self.strings
    }

    pub fn total_cells(&self) -> usize {
        self.total_cells
    }

    /// Consume the next cell in strict ascending index order.
    pub fn next_cell(&mut self) -> Result<Option<Cell<Data>>> {
        loop {
            if let Some(cell) = self.pending.next() {
                return cell.map(Some);
            }
            let Ok(reply) = self.ordered.recv() else {
                // A disconnected queue alone does not prove that the scanner
                // and decompressor completed. Join only after draining replies;
                // dropping a reader early must never block on a full queue.
                for handle in self.handles.drain(..) {
                    handle
                        .join()
                        .map_err(|_| anyhow!("Worksheet background thread panicked"))?;
                }
                return Ok(None);
            };
            self.pending = reply?
                .recv()
                .map_err(|_| anyhow!("Sheet parser stopped before completing a batch"))?
                .into_iter();
        }
    }
}

fn parse_tasks(
    tasks: Receiver<Task>,
    strings_count: usize,
    preserve_numeric_lexemes: bool,
    should_retire: impl Fn() -> bool,
) {
    for Task { data, cells, reply } in tasks {
        let batch = if let Some(cells) = cells {
            cells
                .into_iter()
                .map(|range| {
                    parse_cell_fragment(&data[range], strings_count, preserve_numeric_lexemes)
                })
                .collect()
        } else {
            let mut out = Vec::with_capacity(data.len() / 40);
            let mut cursor = 0;
            while let Some((range, header_len)) = next_bounds(&data, &mut cursor) {
                cursor = range.end;
                out.push(parse_with_header(
                    &data[range],
                    header_len,
                    strings_count,
                    preserve_numeric_lexemes,
                ));
            }
            if data[cursor..].starts_with(b"<c") {
                out.push(Err(anyhow!("Incomplete cell at end of worksheet")));
            }
            out
        };
        if reply.send(batch).is_err() || should_retire() {
            break;
        }
    }
}

// Queue one reply slot per batch in input order. A slow batch applies backpressure
// through the bounded queue, without hashing or copying individual cells.
fn dispatch(
    data: Bytes,
    cells: Option<Vec<Range<usize>>>,
    tasks: &Sender<Task>,
    order: &Sender<Result<Receiver<Batch>>>,
) -> bool {
    let (reply, slot) = bounded(1);
    order.send(Ok(slot)).is_ok() && tasks.send(Task { data, cells, reply }).is_ok()
}

// On a partial tag, leave the cursor at its '<' for the next read.
// Discard non-cell XML even on sheets with a large prefix or tail.
fn next_range(buf: &[u8], cursor: &mut usize) -> Option<Range<usize>> {
    next_bounds(buf, cursor).map(|(range, _)| range)
}

// The worker uses the opening tag length immediately. Retain the range-only
// wrapper for the coordinator's fallback without growing its range vector.
fn next_bounds(buf: &[u8], cursor: &mut usize) -> Option<(Range<usize>, usize)> {
    while let Some(offset) = buf[*cursor..].iter().position(|&b| b == b'<') {
        *cursor += offset;
        let start = *cursor;
        let tag = buf.get(start..start + 3)?;
        if tag == b"<!-" || tag == b"<![" {
            let end = if tag[2] == b'-' { b"-->" } else { b"]]>" };
            *cursor += memmem::find(&buf[start..], end)? + 3;
            continue;
        }
        if tag[1] == b'c' && (tag[2].is_ascii_whitespace() || tag[2] == b'>') {
            let end = start + buf[start..].iter().position(|&b| b == b'>')? + 1;
            if buf[end - 2] == b'/' {
                return Some((start..end, end - start));
            }
            return Some((start..end + cell_end(&buf[end..])?, end - start));
        }
        *cursor += 1;
    }
    *cursor = buf.len();
    None
}

// ------------------------------------------------------------------
// XML boundary scanner — pure byte scan, no attribute parsing
// ------------------------------------------------------------------

fn parse_dimensions(xml: &[u8]) -> Result<Dimensions> {
    let dim_open = find_subsequence(xml, b"<dimension ");
    let dim_empty = find_subsequence(xml, b"<dimension");
    let start = match (dim_open, dim_empty) {
        (Some(p), _) => p + 11,    // len(b"<dimension ")
        (None, Some(p)) => p + 10, // len(b"<dimension")
        (None, None) => return Ok(Dimensions::default()),
    };
    let rest = &xml[start..];
    let tag_end = rest.iter().position(|&b| b == b'>').unwrap_or(rest.len());
    let attrs = &rest[..tag_end];
    if let Some(r_pos) = find_subsequence(attrs, b"ref=\"") {
        let r_start = r_pos + 5;
        if let Some(r_end) = attrs[r_start..].iter().position(|&b| b == b'"') {
            return crate::utils::parse_dimension(&attrs[r_start..r_start + r_end]);
        }
    }
    Ok(Dimensions::default())
}

// ------------------------------------------------------------------
// Cell fragment parser — zero-copy, no heap allocation in hot path
// ------------------------------------------------------------------

// The remaining slice can contain many cells, so its length cannot tell
// us how far away the next closing tag is. A 20-byte prefix covers common
// numeric values and shared string IDs, including <v>12345678</v></c>.
const CELL_SCAN_PREFIX: usize = 20;

// CDATA may contain literal closing tags, even across input chunks.
fn cell_end(data: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < data.len() {
        let rest = &data[i..];
        let (head, tail) = rest.split_at(rest.len().min(CELL_SCAN_PREFIX));
        let offset = head
            .iter()
            .position(|&b| matches!(b, b'c' | b'!'))
            .or_else(|| memchr2(b'c', b'!', tail).map(|n| head.len() + n))?;
        i += offset;
        if i >= 2 && data[i - 2..].starts_with(b"</c>") {
            return Some(i + 2);
        }
        if i > 0 && data[i - 1..].starts_with(b"<![CDATA[") {
            i += 8;
            i += find_subsequence(&data[i..], b"]]>")? + 3;
        } else if i > 0 && data[i - 1..].starts_with(b"<!--") {
            i += 3;
            i += find_subsequence(&data[i..], b"-->")? + 3;
        } else {
            i += 1;
        }
    }
    None
}

// For slices of known length, one 16-byte NEON vector was the crossover
// on Apple Silicon. memchr selects the available backend on other CPUs.
const TEXT_SEARCH_THRESHOLD: usize = 16;

#[inline]
fn has_xml_marker(bytes: &[u8], other: u8) -> bool {
    if bytes.len() < TEXT_SEARCH_THRESHOLD {
        bytes.iter().any(|&b| b == b'&' || b == other)
    } else {
        memchr2(b'&', other, bytes).is_some()
    }
}

fn parse_cell_fragment(
    raw: &[u8],
    strings_count: usize,
    preserve_numeric_lexemes: bool,
) -> Result<Cell<Data>> {
    let header_len = raw
        .iter()
        .position(|&b| b == b'>')
        .ok_or_else(|| anyhow!("Unclosed cell tag"))?
        + 1;
    parse_with_header(raw, header_len, strings_count, preserve_numeric_lexemes)
}

fn parse_with_header(
    raw: &[u8],
    header_len: usize,
    strings_count: usize,
    preserve_numeric_lexemes: bool,
) -> Result<Cell<Data>> {
    let (tag, body) = raw.split_at(header_len);
    let pos = parse_a1(cell_attribute(tag, b'r')?.ok_or_else(|| anyhow!("Missing r attribute"))?)?;
    if raw.ends_with(b"/>") {
        return Ok(Cell::new(pos, Data::Empty));
    }
    parse_body(body, tag, raw, pos, strings_count, preserve_numeric_lexemes)
        .map_err(|err| err.context(format!("单元格 {}", cell_reference(pos.0, pos.1))))
}

fn parse_body(
    body: &[u8],
    tag: &[u8],
    raw: &[u8],
    pos: (u32, u32),
    strings_count: usize,
    preserve: bool,
) -> Result<Cell<Data>> {
    let kind = cell_attribute(tag, b't')?
        .map(std::str::from_utf8)
        .transpose()?;
    // Only one plain inline run. Complex XML and CR normalization stay
    // on the event reader. Resolve references once, using the XML entity set.
    if kind == Some("inlineStr")
        && let Some(bytes) = body
            .strip_prefix(b"<is><t>")
            .and_then(|v| v.strip_suffix(b"</t></is></c>"))
        && memchr2(b'<', b'\r', bytes).is_none()
    {
        let text = quick_xml::escape::unescape_with(
            std::str::from_utf8(bytes)?,
            quick_xml::escape::resolve_xml_entity,
        )?;
        if text.chars().any(invalid_xml_char) {
            return Err(anyhow!("Invalid XML character in inline string"));
        }
        let value = match text {
            std::borrow::Cow::Borrowed(v) => PlSmallStr::from_str(v),
            std::borrow::Cow::Owned(v) => PlSmallStr::from_string(v),
        };
        return Ok(Cell::new(pos, Data::String(value)));
    }
    // Only a literal, single value can bypass XML event handling.
    let simple = body
        .strip_prefix(b"<v>")
        .and_then(|v| v.strip_suffix(b"</v></c>"));
    let decoded;
    let text = if let Some(v) =
        simple.filter(|v| !has_xml_marker(v, b'<') && !(kind == Some("str") && v.contains(&b'\r')))
    {
        std::str::from_utf8(v)?
    } else {
        let mut xml = quick_xml::Reader::from_reader(raw);
        loop {
            use quick_xml::events::Event;
            match xml.read_event()? {
                Event::Start(e) if e.local_name().as_ref() == b"is" => {
                    let text = read_inline_str(&mut xml, &mut Vec::new(), &mut Vec::new())?;
                    return Ok(Cell::new(pos, Data::String(PlSmallStr::from_string(text))));
                }
                Event::Start(e) if e.local_name().as_ref() == b"v" => {
                    decoded = read_text_content(&mut xml, &mut Vec::new(), b"v")?;
                    break decoded.as_str();
                }
                Event::Eof => return Ok(Cell::new(pos, Data::Empty)),
                _ => {}
            }
        }
    };
    let (value, lexeme) = parse_cell_text(text, kind, strings_count, preserve)?;
    Ok(Cell::with_raw_numeric_lexeme(pos, value, lexeme))
}

// XLSX cell attributes are single-letter names. Accept both XML quote
// styles and whitespace around '=' so a shared index cannot look numeric.
#[inline]
fn cell_attribute(tag: &[u8], name: u8) -> Result<Option<&[u8]>> {
    for (i, pair) in tag.windows(2).enumerate() {
        if pair[1] != name || !pair[0].is_ascii_whitespace() {
            continue;
        }
        let Some(rest) = tag[i + 2..].trim_ascii_start().strip_prefix(b"=") else {
            continue;
        };
        let Some((&quote @ (b'"' | b'\''), value)) = rest.trim_ascii_start().split_first() else {
            return Err(anyhow!("Invalid cell attribute"));
        };
        let end = value
            .iter()
            .position(|&v| v == quote)
            .ok_or_else(|| anyhow!("Unclosed cell attribute"))?;
        return Ok(Some(&value[..end]));
    }
    Ok(None)
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    memmem::find(haystack, needle)
}

// ------------------------------------------------------------------
// Tests
// ------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn automatic_limits_follow_active_scanners() {
        let readers = AtomicUsize::new(0);
        let first = AutoReader::new(&readers, 10);
        assert_eq!(first.limit(), 10);
        let others: Vec<_> = (0..3).map(|_| AutoReader::new(&readers, 10)).collect();
        assert_eq!(first.limit(), 5);
        assert_eq!(AutoReader::new(&readers, 1).limit(), 1);
        drop(others);
        assert_eq!(first.limit(), 10);
        drop(first);
        assert_eq!(readers.load(Relaxed), 0);
        assert_eq!(AutoReader::new(&readers, 64).limit(), 10);
        assert_eq!(FastConfig::for_cores(10).parallelism, 5);
    }

    #[test]
    fn simultaneous_retirement_always_leaves_a_worker() {
        let workers = AtomicUsize::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| retire_surplus(&workers, 1));
            }
        });
        assert_eq!(workers.load(Relaxed), 1);
    }

    const TEST_FILE: &str = "../test_100w_60c.xlsx";

    #[test]
    fn search_thresholds_preserve_xml_markers_and_cell_boundaries() -> Result<()> {
        for len in [0, 1, 14, 15, 16, 17, 19, 20, 21, 31, 32, 33, 128, 4096] {
            for other in [b'<', b'!'] {
                let mut text = vec![b'x'; len];
                assert!(!has_xml_marker(&text, other));
                for pos in [0, len / 2, len.saturating_sub(1)] {
                    if pos < len {
                        for marker in [b'&', other] {
                            text[pos] = marker;
                            assert!(has_xml_marker(&text, other));
                        }
                        text[pos] = b'x';
                    }
                }
            }
            let filler = "x".repeat(len);
            let xml = format!(r#"<c r="A1" t="str"><v>{filler}<![CDATA[</c>]]>&amp;中</v></c>"#);
            let mut cursor = 0;
            let range = next_range(xml.as_bytes(), &mut cursor).unwrap();
            assert_eq!(range, 0..xml.len());
            let cell = parse_cell_fragment(xml.as_bytes(), 0, false)?;
            assert_eq!(String::from(cell), format!("{filler}</c>&中"));
            let invalid = format!(r#"<c r="A1" t="str"><v>{filler}&bad;</v></c>"#);
            assert!(parse_cell_fragment(invalid.as_bytes(), 0, false).is_err());
        }
        Ok(())
    }

    #[test]
    fn reverse_batch_completion_preserves_cells_and_errors() -> Result<()> {
        let (tasks, work) = bounded(3);
        let (order, ordered) = bounded(3);
        for id in 0..3 {
            assert!(dispatch(
                Bytes::from(vec![id; 2]),
                Some(vec![0..1, 1..2]),
                &tasks,
                &order
            ));
        }
        drop(tasks);
        drop(order);

        // Force C, B, A completion without depending on scheduler timing.
        // Every reply must fit in its own slot before the consumer starts.
        let jobs: Vec<_> = work.iter().collect();
        for task in jobs.into_iter().rev() {
            let batch = task
                .cells
                .unwrap()
                .into_iter()
                .map(|range| {
                    let index = u32::from(task.data[range.start]) * 2 + range.start as u32;
                    if index == 3 {
                        Err(anyhow!("error in B"))
                    } else {
                        Ok(Cell::new((index, 0), Data::Int(index.into())))
                    }
                })
                .collect();
            task.reply.try_send(batch).unwrap();
        }
        let mut reader = SheetFastReader {
            ordered,
            pending: Vec::new().into_iter(),
            total_cells: 0,
            handles: Vec::new(),
            strings: Arc::new(StringTable::default()),
            dimensions: Dimensions::default(),
        };
        for index in 0..6 {
            if index == 3 {
                assert_eq!(reader.next_cell().unwrap_err().to_string(), "error in B");
            } else {
                assert_eq!(reader.next_cell()?.unwrap().get_position(), (index, 0));
            }
        }
        assert!(reader.next_cell()?.is_none());
        Ok(())
    }

    #[test]
    fn producer_panic_is_reported_after_queued_cells() -> Result<()> {
        let (order, ordered) = bounded(1);
        let (tx, rx) = bounded(1);
        order.send(Ok(rx)).unwrap();
        tx.send(vec![Ok(Cell::new((0, 0), Data::Int(7)))]).unwrap();
        let handle = std::thread::spawn(move || {
            drop(order);
            panic!("simulated producer failure");
        });
        let mut reader = SheetFastReader {
            ordered,
            pending: Vec::new().into_iter(),
            total_cells: 0,
            handles: vec![handle],
            strings: Arc::new(StringTable::default()),
            dimensions: Dimensions::default(),
        };
        assert_eq!(reader.next_cell()?.unwrap().get_value(), &Data::Int(7));
        assert!(
            reader
                .next_cell()
                .unwrap_err()
                .to_string()
                .contains("panicked")
        );
        Ok(())
    }

    #[test]
    fn fast_parser_preserves_untyped_numeric_lexemes() {
        let integer = parse_cell_fragment(b"<c r=\"A1\"><v>00123</v></c>", 0, true).unwrap();
        assert_eq!(integer.get_value(), &Data::Int(123));
        assert_eq!(integer.raw_numeric_lexeme(), Some("00123"));
        let same_value = parse_cell_fragment(b"<c r=\"A1\"><v>123</v></c>", 0, true).unwrap();
        assert_eq!(integer, same_value);
        assert_eq!(
            parse_cell_fragment(b"<c r=\"A1\"><v>00123</v></c>", 0, false)
                .unwrap()
                .raw_numeric_lexeme(),
            None
        );

        let decimal = parse_cell_fragment(b"<c r=\"A2\"><v>12.3400</v></c>", 0, true).unwrap();
        assert_eq!(decimal.get_value(), &Data::Float(12.34));
        assert_eq!(decimal.raw_numeric_lexeme(), Some("12.3400"));

        let scientific = parse_cell_fragment(b"<c r=\"A3\"><v>1.25E+03</v></c>", 0, true).unwrap();
        assert_eq!(scientific.get_value(), &Data::Float(1250.0));
        assert_eq!(scientific.raw_numeric_lexeme(), Some("1.25E+03"));

        let explicit_numeric =
            parse_cell_fragment(b"<c r=\"A3\" t=\"n\"><v>2.500</v></c>", 0, true).unwrap();
        assert_eq!(explicit_numeric.raw_numeric_lexeme(), Some("2.500"));

        let text = parse_cell_fragment(b"<c r=\"A4\" t=\"str\"><v>00123</v></c>", 0, true).unwrap();
        assert_eq!(
            text.get_value(),
            &Data::String(PlSmallStr::from_str("00123"))
        );
        assert_eq!(text.raw_numeric_lexeme(), None);

        let non_numeric_lexemes: [&[u8]; 6] = [
            b"<c r=\"A5\" t=\"s\"><v>123</v></c>",
            b"<c r=\"A6\" t=\"b\"><v>1</v></c>",
            b"<c r=\"A7\" t=\"e\"><v>#N/A</v></c>",
            b"<c r=\"A8\" t=\"d\"><v>2026-01-01</v></c>",
            b"<c r=\"A9\" t=\"inlineStr\"><is><t>00123</t></is></c>",
            b"<c r=\"A10\" />",
        ];
        for raw in non_numeric_lexemes {
            assert_eq!(
                parse_cell_fragment(raw, 124, true)
                    .unwrap()
                    .raw_numeric_lexeme(),
                None
            );
        }
    }

    #[test]
    fn profile_sheet_fast() {
        let path = Path::new(TEST_FILE);
        if !path.exists() {
            eprintln!("Skip: {} not found", path.display());
            return;
        }

        let sep: String = std::iter::repeat('=').take(60).collect();
        eprintln!("\n{}", sep);
        eprintln!(
            "SheetFastReader prototype validation (batch CHUNK_SIZE={})",
            FastConfig::default().chunk_size
        );
        eprintln!("Baseline reference: 14.4s  [cells=59500954]");
        eprintln!("{}", sep);

        {
            let t_new = Instant::now();
            let mut reader =
                SheetFastReader::new(path, None, Some(0), Some(&FastConfig::default())).unwrap();
            let new_elapsed = t_new.elapsed().as_secs_f64();
            eprintln!(
                "B. SheetFastReader::new()          : {:.3}s  (includes unzip+scan+dispatch start)",
                new_elapsed
            );

            let t_read = Instant::now();
            let mut count = 0usize;
            while let Ok(Some(_cell)) = reader.next_cell() {
                count += 1;
            }
            eprintln!(
                "B. SheetFastReader (concurrent)  : {:.3}s  [cells={}]",
                t_read.elapsed().as_secs_f64(),
                count
            );
        }

        eprintln!("{}", sep);
    }

    #[test]
    fn profile_sheet_fast_streaming() {
        let path = Path::new(TEST_FILE);
        if !path.exists() {
            eprintln!("Skip: {} not found", path.display());
            return;
        }

        let sep: String = std::iter::repeat('=').take(60).collect();
        eprintln!("\n{}", sep);
        eprintln!(
            "SheetFastReader STREAMING (zero-copy)  [CHUNK_SIZE={}]",
            FastConfig::default().chunk_size
        );
        eprintln!("Baseline reference: 14.4s  [cells=59500954]");
        eprintln!("{}", sep);

        {
            let t_new = Instant::now();
            let mut reader =
                SheetFastReader::new(path, None, Some(0), Some(&FastConfig::default())).unwrap();
            let new_elapsed = t_new.elapsed().as_secs_f64();
            eprintln!(
                "C. Streaming::new()                : {:.3}s  (includes unzip+scan+dispatch start)",
                new_elapsed
            );

            let t_read = Instant::now();
            let mut count = 0usize;
            while let Ok(Some(_cell)) = reader.next_cell() {
                count += 1;
            }
            eprintln!(
                "C. Streaming (concurrent)        : {:.3}s  [cells={}]",
                t_read.elapsed().as_secs_f64(),
                count
            );
        }

        eprintln!("{}", sep);
    }
}
