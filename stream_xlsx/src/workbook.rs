use crate::utils::*;
use anyhow::{Context, Result, anyhow};
use polars_buffer::Buffer;
use quick_xml::Reader;
use quick_xml::events::Event;
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use zip::ZipArchive;

const SUPPORTED_WORKBOOK_EXTENSIONS: &[&str] = &["xlsx", "xltx", "xlsm", "xltm"];
const SUPPORTED_WORKBOOK_EXTENSIONS_DISPLAY: &str = ".xlsx, .xltx, .xlsm, .xltm";

fn validate_workbook_extension(path: &Path) -> Result<()> {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        return Err(anyhow!(
            "Unsupported workbook path '{}': expected one of {}",
            path.display(),
            SUPPORTED_WORKBOOK_EXTENSIONS_DISPLAY
        ));
    };

    if SUPPORTED_WORKBOOK_EXTENSIONS
        .iter()
        .any(|supported| extension.eq_ignore_ascii_case(supported))
    {
        return Ok(());
    }

    Err(anyhow!(
        "Unsupported workbook extension '.{}' for '{}': expected one of {}",
        extension,
        path.display(),
        SUPPORTED_WORKBOOK_EXTENSIONS_DISPLAY
    ))
}

/// 连续 buffer + offsets 形式的共享字符串表，可被 Arrow StringView 零拷贝引用。
#[derive(Debug)]
pub struct SharedStrings {
    pub buffer: Buffer<u8>,
    pub offsets: Vec<(u32, u32)>, // (offset, length)
}

/// Concatenated UTF-8 text with one exclusive end per entry. Equal
/// consecutive ends represent empty strings. The public pair-based table
/// is built only when a caller requests the legacy strings() interface.
#[derive(Debug, Default)]
pub struct StringTable {
    pub(crate) buffer: Buffer<u8>,
    ends: Vec<u32>,
    legacy: OnceLock<Arc<SharedStrings>>,
}

impl StringTable {
    fn new(bytes: Vec<u8>, ends: Vec<u32>) -> Self {
        Self {
            buffer: Buffer::from_vec(bytes),
            ends,
            legacy: OnceLock::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }
    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }
    pub fn text_bytes(&self) -> usize {
        self.buffer.len()
    }
    pub fn index_bytes(&self) -> usize {
        std::mem::size_of_val(self.ends.as_slice())
    }

    #[inline]
    pub(crate) fn bounds(&self, index: usize) -> Option<(u32, u32)> {
        let end = *self.ends.get(index)?;
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        Some((start, end - start))
    }

    pub fn get(&self, index: usize) -> Option<&str> {
        let (start, len) = self.bounds(index)?;
        std::str::from_utf8(&self.buffer[start as usize..(start + len) as usize]).ok()
    }

    pub(crate) fn legacy(&self) -> &Arc<SharedStrings> {
        self.legacy.get_or_init(|| {
            let mut start = 0;
            let offsets = self
                .ends
                .iter()
                .map(|&end| {
                    let pair = (start, end - start);
                    start = end;
                    pair
                })
                .collect();
            Arc::new(SharedStrings {
                buffer: self.buffer.clone(),
                offsets,
            })
        })
    }
}

// Reject overflow before appending instead of silently wrapping offsets.
fn append_string(buffer: &mut Vec<u8>, ends: &mut Vec<u32>, bytes: &[u8]) -> Result<()> {
    let end = buffer
        .len()
        .checked_add(bytes.len())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| anyhow!("Shared string text exceeds the 32-bit Arrow offset limit"))?;
    buffer.extend_from_slice(bytes);
    ends.push(end);
    Ok(())
}

/// 工作簿级共享数据，解析 sheet 列表立即完成，strings/styles 惰性加载。
#[derive(Debug)]
pub struct XlsxWorkbook {
    path: PathBuf,
    strings: OnceLock<Arc<StringTable>>,
    cell_xfs: OnceLock<Arc<Vec<u32>>>,
    custom_date_numfmts: OnceLock<Arc<HashSet<u32>>>,
    sheets: OrderdSheets,
    /// Excel 工作簿是否使用 1904 日期系统。
    is_1904: bool,
    /// Stream shared strings through the concurrent byte scanner.
    fast_shared_strings: bool,
}

impl XlsxWorkbook {
    /// Open workbook in low-memory mode (default).
    /// sharedStrings.xml is parsed streaming via quick-xml.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with_mode(path, false, true)
    }

    /// Open workbook in fast mode.
    /// Decompression overlaps with scanning bounded chunks.
    pub fn open_fast<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with_mode(path, true, true)
    }

    /// Open a workbook after the caller has verified its XLSX media type.
    ///
    /// This skips extension validation for uploads saved under names such as `.bin`, while still
    /// requiring a readable ZIP archive containing the XLSX workbook structure.
    pub fn open_with_verified_xlsx_media_type<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with_mode(path, false, false)
    }

    fn open_with_mode<P: AsRef<Path>>(
        path: P,
        fast_shared_strings: bool,
        validate_extension: bool,
    ) -> Result<Self> {
        let path = path.as_ref().to_owned();
        if validate_extension {
            validate_workbook_extension(&path)?;
        }
        let file = std::fs::File::open(&path)?;
        let reader = BufReader::new(file);
        let mut archive = ZipArchive::new(reader)?;

        let rels = Self::read_rels(&mut archive)?;
        let (sheets, is_1904) = Self::read_workbook_sheets(&mut archive, &rels)?;

        Ok(Self {
            path,
            strings: OnceLock::new(),
            cell_xfs: OnceLock::new(),
            custom_date_numfmts: OnceLock::new(),
            sheets,
            is_1904,
            fast_shared_strings,
        })
    }

    /// 惰性加载 sharedStrings 和 styles。线程安全，只执行一次。
    pub fn init(&self) -> Result<()> {
        if self.strings.get().is_some() {
            return Ok(());
        }

        // A complex string requires the XML reader. Retrying the same byte
        // scan on the entire decompressed file only repeats work and wastes RAM.
        let read_xml = || {
            let file = std::fs::File::open(&self.path)?;
            let mut archive = ZipArchive::new(BufReader::new(file))?;
            Self::read_shared_strings(&mut archive)
        };
        let strings = if self.fast_shared_strings {
            Self::parse_shared_strings_concurrent(&self.path).or_else(|_| read_xml())?
        } else {
            read_xml()?
        };
        let _ = self.strings.set(Arc::new(strings));

        // read_styles is fast enough to stay serial; open a fresh archive.
        let file = std::fs::File::open(&self.path)?;
        let reader = BufReader::new(file);
        let mut archive = ZipArchive::new(reader)?;
        let (cell_xfs, custom_date_numfmts) = Self::read_styles(&mut archive)?;
        let _ = self.cell_xfs.set(Arc::new(cell_xfs));
        let _ = self.custom_date_numfmts.set(Arc::new(custom_date_numfmts));
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Compatibility view. Allocates a pair per string once, sharing text.
    pub fn strings(&self) -> Option<&Arc<SharedStrings>> {
        self.string_table().map(|s| s.legacy())
    }

    /// Indexed lookup without materializing the compatibility view.
    pub fn string_table(&self) -> Option<&Arc<StringTable>> {
        self.strings.get()
    }

    pub fn cell_xfs(&self) -> Option<&Arc<Vec<u32>>> {
        self.cell_xfs.get()
    }

    pub fn custom_date_numfmts(&self) -> Option<&Arc<HashSet<u32>>> {
        self.custom_date_numfmts.get()
    }

    pub fn is_1904(&self) -> bool {
        self.is_1904
    }

    pub fn sheet_count(&self) -> usize {
        self.sheets.len()
    }

    pub fn sheet_names(&self) -> Vec<&str> {
        self.sheets.names()
    }

    pub fn sheet_path_by_name(&self, name: &str) -> Option<&str> {
        self.sheets.get_by_name(name).map(|s| s.as_str())
    }

    pub fn sheet_path_by_idx(&self, idx: usize) -> Option<&str> {
        self.sheets.get_by_idx(idx).map(|s| s.as_str())
    }

    // ------------------------------------------------------------------
    // internal helpers
    // ------------------------------------------------------------------

    fn read_rels<R: Read + Seek>(archive: &mut ZipArchive<R>) -> Result<HashMap<String, String>> {
        let mut rels = HashMap::new();
        let file = match archive.by_name("xl/_rels/workbook.xml.rels") {
            Ok(f) => f,
            Err(_) => return Ok(rels),
        };
        let mut reader = Reader::from_reader(BufReader::with_capacity(64 * 1024, file));
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_event_into(&mut buf) {
                Ok(Event::Empty(e)) | Ok(Event::Start(e))
                    if e.local_name().as_ref() == b"Relationship" =>
                {
                    let mut id = String::new();
                    let mut target = String::new();
                    for attr in e.attributes() {
                        let attr = attr?;
                        match attr.key.as_ref() {
                            b"Id" => id = String::from_utf8_lossy(&attr.value).into_owned(),
                            b"Target" => target = String::from_utf8_lossy(&attr.value).into_owned(),
                            _ => {}
                        }
                    }
                    if !id.is_empty() {
                        let path = if target.starts_with('/') {
                            target[1..].to_string()
                        } else {
                            format!("xl/{}", target)
                        };
                        rels.insert(id, path);
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == b"Relationships" => break,
                Ok(Event::Eof) => break,
                Err(e) => return Err(anyhow!("XML error in rels: {}", e)),
                _ => {}
            }
        }
        Ok(rels)
    }

    fn read_workbook_sheets<R: Read + Seek>(
        archive: &mut ZipArchive<R>,
        rels: &HashMap<String, String>,
    ) -> Result<(OrderdSheets, bool)> {
        let file = archive
            .by_name("xl/workbook.xml")
            .context("workbook.xml not found")?;
        let mut reader = Reader::from_reader(BufReader::with_capacity(64 * 1024, file));
        let mut buf = Vec::new();
        let mut sheets = OrderdSheets::new();
        let mut is_1904 = false;

        loop {
            buf.clear();
            match reader.read_event_into(&mut buf) {
                Ok(Event::Empty(e)) | Ok(Event::Start(e))
                    if e.local_name().as_ref() == b"workbookPr" =>
                {
                    for attr in e.attributes() {
                        let attr = attr?;
                        if attr.key.local_name().as_ref() == b"date1904" {
                            is_1904 = matches!(attr.value.as_ref(), b"1" | b"true" | b"TRUE");
                        }
                    }
                }
                Ok(Event::Empty(e)) | Ok(Event::Start(e))
                    if e.local_name().as_ref() == b"sheet" =>
                {
                    let mut name = String::new();
                    let mut id = String::new();
                    for attr in e.attributes() {
                        let attr = attr?;
                        match attr.key.local_name().as_ref() {
                            b"name" => {
                                name = attr
                                    .decode_and_unescape_value(reader.decoder())?
                                    .into_owned();
                            }
                            b"id" => {
                                id = String::from_utf8_lossy(&attr.value).into_owned();
                            }
                            _ => {}
                        }
                    }
                    if let Some(path) = rels.get(&id) {
                        sheets.insert(name, path.clone());
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == b"workbook" => break,
                Ok(Event::Eof) => break,
                Err(e) => return Err(anyhow!("XML error in workbook: {}", e)),
                _ => {}
            }
        }
        Ok((sheets, is_1904))
    }

    fn read_shared_strings<R: Read + Seek>(archive: &mut ZipArchive<R>) -> Result<StringTable> {
        match archive.by_name("xl/sharedStrings.xml") {
            Ok(file) => Self::parse_shared_strings_xml(file),
            Err(zip::result::ZipError::FileNotFound) => Ok(StringTable::default()),
            Err(error) => Err(error.into()),
        }
    }

    /// Concurrent fast path: background thread decompresses sharedStrings.xml
    /// while the main thread parses chunks via a bounded channel.
    /// Overlaps I/O and CPU; total time drops to ~max(decompress, parse).
    fn parse_shared_strings_concurrent(path: &Path) -> Result<StringTable> {
        // Probe uncompressed size so we can pre-allocate the text buffer.
        let uncompressed_size = {
            let file = std::fs::File::open(path)?;
            let reader = BufReader::new(file);
            let mut archive = ZipArchive::new(reader)?;
            let file = archive.by_name("xl/sharedStrings.xml")?;
            file.size() as usize
        };

        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(2);
        let path2 = path.to_path_buf();

        let decompress_handle = std::thread::spawn(move || -> Result<()> {
            let file = std::fs::File::open(&path2)?;
            let reader = BufReader::new(file);
            let mut archive = ZipArchive::new(reader)?;
            let mut file = archive.by_name("xl/sharedStrings.xml")?;
            loop {
                let chunk = read_zip_chunk(&mut file, 256 * 1024)?;
                if chunk.is_empty() {
                    break;
                }

                if tx.send(chunk).is_err() {
                    break;
                }
            }
            Ok(())
        });

        let mut buffer = Vec::new();
        let mut offsets = Vec::new();
        let mut accumulate = Vec::new();

        let mut text_hint = 0;
        for (index, data) in rx.into_iter().enumerate() {
            if index == 0 {
                let (text, count) = shared_string_capacity(&data, uncompressed_size);
                text_hint = text;
                buffer.try_reserve_exact(text.min(uncompressed_size / 2))?;
                offsets.try_reserve_exact(count)?;
            }
            if accumulate.is_empty() {
                accumulate = data;
            } else {
                accumulate.extend_from_slice(&data);
            }
            // Extend to the estimated payload only when needed. In particular,
            // avoid doubling a multi-GiB allocation near the last few chunks.
            if text_hint > buffer.capacity() && buffer.capacity() - buffer.len() < accumulate.len()
            {
                buffer.try_reserve_exact(text_hint - buffer.len())?;
            }
            let processed =
                process_complete_sis_concurrent(&accumulate, &mut buffer, &mut offsets, false)?;
            if processed > 0 {
                accumulate.drain(..processed);
            }
        }

        if !accumulate.is_empty() {
            let _processed =
                process_complete_sis_concurrent(&accumulate, &mut buffer, &mut offsets, true)?;
        }

        decompress_handle
            .join()
            .map_err(|e| anyhow!("Decompress thread panicked: {:?}", e))??;

        Ok(StringTable::new(buffer, offsets))
    }

    #[cfg(test)]
    /// Benchmark baseline: scan raw bytes for `<si><t>...</t></si>` patterns.
    /// In-place: reuses the decompressed XML buffer, eliminating the extra
    /// 2GB buffer allocation. With exact-capacity pre-allocation peak memory
    /// stays at ~2.4 GB (2 GB xml + 430 MB offsets) instead of ~5 GB.
    fn parse_shared_strings_fast(
        mut xml: Vec<u8>,
    ) -> Result<SharedStrings, (Vec<u8>, anyhow::Error)> {
        let mut offsets = Vec::with_capacity(xml.len() / 32);
        let mut write_pos = 0;
        let mut i = 0;

        while i < xml.len() {
            // Find <si>
            let si_pos = match find_subsequence(&xml[i..], b"<si>") {
                Some(p) => p,
                None => break,
            };
            i += si_pos + 4;

            // Find </si> to determine the boundary of this <si>
            let si_end = match find_subsequence(&xml[i..], b"</si>") {
                Some(p) => p,
                None => return Err((xml, anyhow!("No </si> found"))),
            };
            let si_content = &xml[i..i + si_end];

            // Check for rich text (<r>) or CDATA — not supported in fast path
            if si_content.windows(3).any(|w| w == b"<r>") {
                return Err((xml, anyhow!("Rich text <r> not supported in fast path")));
            }
            if si_content.windows(9).any(|w| w == b"<![CDATA[") {
                return Err((xml, anyhow!("CDATA not supported in fast path")));
            }

            // Find <t> or <t ...> within this <si>
            let t_pos = match find_subsequence(si_content, b"<t") {
                Some(p) => p,
                None => {
                    // Empty string: <si></si> or <si><t/></si>
                    offsets.push((write_pos as u32, 0));
                    i += si_end + 5;
                    continue;
                }
            };

            let mut t_start = t_pos + 2;
            // Skip attributes until '>'
            while t_start < si_content.len() && si_content[t_start] != b'>' {
                if si_content[t_start] == b'&' {
                    return Err((xml, anyhow!("XML entity in <t> attribute not supported")));
                }
                t_start += 1;
            }
            if t_start >= si_content.len() {
                return Err((xml, anyhow!("Unclosed <t> tag")));
            }
            // Detect self-closing tag <t/> or <t attr="val"/>
            if t_start > t_pos + 2 && si_content[t_start - 1] == b'/' {
                offsets.push((write_pos as u32, 0));
                i += si_end + 5;
                continue;
            }
            t_start += 1; // skip '>'

            // Find </t>
            let t_end = match find_subsequence(&si_content[t_start..], b"</t>") {
                Some(p) => p,
                None => return Err((xml, anyhow!("No </t> found"))),
            };

            let text_len = t_end;

            // XML entity check in text content
            if si_content[t_start..t_start + text_len].contains(&b'&') {
                return Err((
                    xml,
                    anyhow!("XML entity in text not supported in fast path"),
                ));
            }

            // In-place memmove: copy text forward to overwrite XML tags.
            // Safe because write_pos always lags behind the source (i + t_start),
            // since each <si> block contains ~16 bytes of tag overhead.
            unsafe {
                std::ptr::copy(
                    xml.as_ptr().add(i + t_start),
                    xml.as_mut_ptr().add(write_pos),
                    text_len,
                );
            }

            offsets.push((write_pos as u32, text_len as u32));
            write_pos += text_len;
            i += si_end + 5;
        }

        xml.truncate(write_pos);
        xml.shrink_to_fit();

        Ok(SharedStrings {
            buffer: Buffer::from_vec(xml),
            offsets,
        })
    }

    /// Fallback: full quick-xml parser for complex sharedStrings.
    fn parse_shared_strings_xml<R: Read>(reader: R) -> Result<StringTable> {
        let mut buffer = Vec::with_capacity(64 * 1024);
        let mut offsets = Vec::new();
        let mut reader = Reader::from_reader(BufReader::with_capacity(256 * 1024, reader));
        let mut buf = Vec::new();
        let mut in_si = false;
        let mut current_text = String::new();

        loop {
            buf.clear();
            match reader.read_event_into(&mut buf) {
                Ok(Event::Empty(e)) if e.local_name().as_ref() == b"si" => {
                    append_string(&mut buffer, &mut offsets, b"")?;
                }
                Ok(Event::Start(e)) if e.local_name().as_ref() == b"si" => {
                    in_si = true;
                    current_text.clear();
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == b"si" => {
                    in_si = false;
                    append_string(&mut buffer, &mut offsets, current_text.as_bytes())?;
                    current_text.clear();
                }
                Ok(Event::Start(e)) if e.local_name().as_ref() == b"t" && in_si => {
                    crate::utils::append_text_content(
                        &mut reader,
                        &mut buf,
                        b"t",
                        &mut current_text,
                    )?;
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == b"sst" => break,
                Ok(Event::Eof) => break,
                Err(e) => return Err(anyhow!("XML error in shared strings: {}", e)),
                _ => {}
            }
        }
        Ok(StringTable::new(buffer, offsets))
    }
}

impl XlsxWorkbook {
    fn read_styles<R: Read + Seek>(
        archive: &mut ZipArchive<R>,
    ) -> Result<(Vec<u32>, HashSet<u32>)> {
        let file = match archive.by_name("xl/styles.xml") {
            Ok(f) => f,
            Err(_) => return Ok((Vec::new(), HashSet::new())),
        };
        let mut reader = Reader::from_reader(BufReader::with_capacity(64 * 1024, file));
        let mut buf = Vec::new();
        let mut cell_xfs: Vec<u32> = Vec::new();
        let mut custom_date_numfmts: HashSet<u32> = HashSet::new();
        let mut in_cell_xfs = false;
        let mut in_num_fmts = false;

        loop {
            buf.clear();
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) if e.local_name().as_ref() == b"numFmts" => {
                    in_num_fmts = true;
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == b"numFmts" => {
                    in_num_fmts = false;
                }
                Ok(Event::Empty(e)) | Ok(Event::Start(e))
                    if in_num_fmts && e.local_name().as_ref() == b"numFmt" =>
                {
                    if let Some(id_str) = get_attribute(&e, b"numFmtId")? {
                        if let Ok(id) = id_str.parse::<u32>() {
                            if let Some(code) = get_attribute(&e, b"formatCode")? {
                                if is_date_format_code(&code) {
                                    custom_date_numfmts.insert(id);
                                }
                            }
                        }
                    }
                }
                Ok(Event::Start(e)) if e.local_name().as_ref() == b"cellXfs" => {
                    in_cell_xfs = true;
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == b"cellXfs" => {
                    in_cell_xfs = false;
                }
                Ok(Event::Empty(e)) | Ok(Event::Start(e))
                    if in_cell_xfs && e.local_name().as_ref() == b"xf" =>
                {
                    let num_fmt_id = get_attribute(&e, b"numFmtId")?
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(0);
                    cell_xfs.push(num_fmt_id);
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == b"styleSheet" => break,
                Ok(Event::Eof) => break,
                Err(e) => return Err(anyhow!("XML error in styles: {}", e)),
                _ => {}
            }
        }
        Ok((cell_xfs, custom_date_numfmts))
    }
}

/// Find the first occurrence of `needle` in `haystack` using byte-window comparison.
#[inline]
fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    const TEST_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../test_100w_60c.xlsx");
    const SMALL_TEST_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../inlineStr_cdata.xlsx");

    fn temporary_bin_path() -> PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "stream_xlsx_test_{}_{}.bin",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn compact_strings_keep_empty_entries_and_share_legacy_text() -> Result<()> {
        let xml = "<sst><si/><si><t>中</t></si><si><t/></si><si><t>&amp;</t></si><si/></sst>";
        let table = XlsxWorkbook::parse_shared_strings_xml(xml.as_bytes())?;
        assert_eq!(table.ends, [0, 3, 3, 4, 4]);
        assert_eq!(table.index_bytes(), 20);
        assert_eq!(table.get(usize::MAX), None);
        for (i, value) in ["", "中", "", "&", ""].iter().enumerate() {
            assert_eq!(table.get(i), Some(*value));
        }
        assert!(table.legacy.get().is_none());
        let original = table.legacy();
        assert_eq!(original.offsets, [(0, 0), (0, 3), (3, 0), (3, 1), (4, 0)]);
        assert_eq!(original.buffer.as_ptr(), table.buffer.as_ptr());
        assert!(Arc::ptr_eq(original, table.legacy()));
        Ok(())
    }

    #[test]
    fn shared_string_size_hint_is_bounded() {
        assert_eq!(
            shared_string_capacity(br#"<sst uniqueCount="3">"#, 100),
            (52, 3)
        );
        for head in [
            r#"<sst uniqueCount="999999999">"#,
            "<sst>",
            r#"<sst uniqueCount="bad">"#,
            "<ss",
        ] {
            assert_eq!(shared_string_capacity(head.as_bytes(), 100), (50, 3));
        }
    }

    #[test]
    fn shared_strings_survive_every_chunk_boundary() -> Result<()> {
        let xml = "<sst><si><t>one</t></si><si><t>你好</t></si><si><t></t></si><si><t>four</t></si></sst>".as_bytes();
        let expected = XlsxWorkbook::parse_shared_strings_xml(xml)?;
        for split in 0..=xml.len() {
            let mut bytes = Vec::new();
            let mut offsets = Vec::new();
            let consumed =
                process_complete_sis_concurrent(&xml[..split], &mut bytes, &mut offsets, false)?;
            process_complete_sis_concurrent(&xml[consumed..], &mut bytes, &mut offsets, true)?;
            assert_eq!(
                bytes.as_slice(),
                expected.buffer.as_slice(),
                "split {split}"
            );
            assert_eq!(offsets, expected.ends, "split {split}");
        }
        Ok(())
    }

    #[test]
    fn validates_supported_workbook_extensions_case_insensitively() {
        for extension in SUPPORTED_WORKBOOK_EXTENSIONS {
            let lowercase = format!("workbook.{extension}");
            assert!(validate_workbook_extension(Path::new(&lowercase)).is_ok());

            let uppercase = format!("workbook.{}", extension.to_ascii_uppercase());
            assert!(validate_workbook_extension(Path::new(&uppercase)).is_ok());
        }
    }

    #[test]
    fn rejects_unsupported_or_missing_workbook_extensions() {
        for path in [
            "workbook.xls",
            "workbook.xlsb",
            "workbook",
            "workbook.xlsx.zip",
        ] {
            let error = validate_workbook_extension(Path::new(path)).unwrap_err();
            let message = error.to_string();
            assert!(message.contains(SUPPORTED_WORKBOOK_EXTENSIONS_DISPLAY));
        }
    }

    #[test]
    fn open_applies_workbook_extension_validation() {
        let error = XlsxWorkbook::open("workbook.xls").unwrap_err();
        assert!(
            error
                .to_string()
                .contains(SUPPORTED_WORKBOOK_EXTENSIONS_DISPLAY)
        );
    }

    #[test]
    fn verified_xlsx_media_type_open_accepts_valid_bin_file() {
        let path = temporary_bin_path();
        std::fs::copy(SMALL_TEST_FILE, &path).unwrap();

        let workbook = XlsxWorkbook::open_with_verified_xlsx_media_type(&path);
        let strict_open = XlsxWorkbook::open(&path);
        std::fs::remove_file(&path).unwrap();

        let workbook = workbook.unwrap();
        assert_eq!(workbook.sheet_count(), 1);
        assert!(
            strict_open
                .unwrap_err()
                .to_string()
                .contains(SUPPORTED_WORKBOOK_EXTENSIONS_DISPLAY)
        );
    }

    #[test]
    fn verified_xlsx_media_type_open_rejects_non_zip_and_truncated_zip() {
        let non_zip_path = temporary_bin_path();
        std::fs::write(&non_zip_path, b"not a ZIP archive").unwrap();
        assert!(XlsxWorkbook::open_with_verified_xlsx_media_type(&non_zip_path).is_err());
        std::fs::remove_file(&non_zip_path).unwrap();

        let mut truncated_xlsx = std::fs::read(SMALL_TEST_FILE).unwrap();
        truncated_xlsx.truncate(truncated_xlsx.len().saturating_sub(32));
        let truncated_path = temporary_bin_path();
        std::fs::write(&truncated_path, truncated_xlsx).unwrap();
        assert!(XlsxWorkbook::open_with_verified_xlsx_media_type(&truncated_path).is_err());
        std::fs::remove_file(&truncated_path).unwrap();
    }

    /// 精确测量 init() 每个子阶段的耗时，找出 4.2s 与 2.5s 的差距。
    #[test]
    fn profile_init_breakdown() {
        let path = Path::new(TEST_FILE);
        if !path.exists() {
            eprintln!("跳过：{} 不存在", path.display());
            return;
        }

        let sep: String = std::iter::repeat('=').take(60).collect();
        eprintln!("\n{}", sep);
        eprintln!("init() 阶段拆分 — 找出理论 2.5s 与实际 4.2s 的差距");
        eprintln!("{}", sep);

        // 阶段 1: 打开文件 + ZipArchive::new
        let t0 = Instant::now();
        let file = std::fs::File::open(path).unwrap();
        let reader = BufReader::new(file);
        let mut archive = ZipArchive::new(reader).unwrap();
        let t_open = t0.elapsed().as_secs_f64();
        eprintln!("① 打开文件 + ZipArchive::new : {:.3}s", t_open);

        // 阶段 2: by_name sharedStrings.xml
        let t1 = Instant::now();
        let mut file = archive.by_name("xl/sharedStrings.xml").unwrap();
        let t_by_name = t1.elapsed().as_secs_f64();
        eprintln!("② by_name(sharedStrings)      : {:.3}s", t_by_name);

        // 阶段 3: 预分配
        let t2 = Instant::now();
        let size = file.size() as usize;
        let mut xml = Vec::with_capacity(size);
        let t_alloc = t2.elapsed().as_secs_f64();
        eprintln!(
            "③ Vec::with_capacity({:.0}MB) : {:.3}s",
            size as f64 / 1024.0 / 1024.0,
            t_alloc
        );

        // 阶段 4: read_to_end 解压
        let t3 = Instant::now();
        file.read_to_end(&mut xml).unwrap();
        drop(file); // release mutable borrow on archive
        let t_read = t3.elapsed().as_secs_f64();
        eprintln!(
            "④ read_to_end (解压)          : {:.3}s  [{:.0} MB/s]",
            t_read,
            xml.len() as f64 / 1024.0 / 1024.0 / t_read
        );

        // 阶段 5: parse_shared_strings_fast
        let t4 = Instant::now();
        let ss = XlsxWorkbook::parse_shared_strings_fast(xml).unwrap();
        let t_parse = t4.elapsed().as_secs_f64();
        eprintln!("⑤ parse_shared_strings_fast   : {:.3}s", t_parse);
        eprintln!("   → 解析 {} 个字符串", ss.offsets.len());

        // 阶段 6: by_name + read_styles
        let t5 = Instant::now();
        let _styles = XlsxWorkbook::read_styles(&mut archive).unwrap();
        let t_styles = t5.elapsed().as_secs_f64();
        eprintln!("⑥ read_styles                 : {:.3}s", t_styles);

        let total = t_open + t_by_name + t_alloc + t_read + t_parse + t_styles;
        eprintln!("{}", sep);
        eprintln!("总计: {:.3}s", total);
        eprintln!("理论下限 (④+⑤): {:.3}s", t_read + t_parse);
        eprintln!("差距: {:.3}s", total - t_read - t_parse);
        eprintln!("{}", sep);
    }

    /// 测量 parse_shared_strings_fast 各子步骤的耗时，定位 2.3s 的瓶颈。
    #[test]
    fn profile_parse_fast_breakdown() {
        let path = Path::new(TEST_FILE);
        if !path.exists() {
            return;
        }

        let file = std::fs::File::open(path).unwrap();
        let reader = BufReader::new(file);
        let mut archive = ZipArchive::new(reader).unwrap();
        let mut file = archive.by_name("xl/sharedStrings.xml").unwrap();
        let mut xml = Vec::with_capacity(file.size() as usize);
        file.read_to_end(&mut xml).unwrap();
        drop(file);

        let sep: String = std::iter::repeat('=').take(60).collect();
        eprintln!("\n{}", sep);
        eprintln!("parse_shared_strings_fast 子步骤拆分");
        eprintln!("{}", sep);

        // 方案 A: 完整版（当前实现）
        {
            let xml2 = xml.clone();
            let t0 = Instant::now();
            let _ss = XlsxWorkbook::parse_shared_strings_fast(xml2).unwrap();
            eprintln!(
                "A. 完整版（含检查）           : {:.3}s",
                t0.elapsed().as_secs_f64()
            );
        }

        // 方案 B: 仅 find_subsequence（4 次搜索）
        {
            let t0 = Instant::now();
            let mut count = 0usize;
            let mut i = 0;
            while i < xml.len() {
                if let Some(p) = find_subsequence(&xml[i..], b"<si>") {
                    i += p + 4;
                    if let Some(e) = find_subsequence(&xml[i..], b"</si>") {
                        let si_content = &xml[i..i + e];
                        if let Some(tp) = find_subsequence(si_content, b"<t") {
                            let mut ts = tp + 2;
                            while ts < si_content.len() && si_content[ts] != b'>' {
                                ts += 1;
                            }
                            ts += 1;
                            if let Some(_te) = find_subsequence(&si_content[ts..], b"</t>") {
                                count += 1;
                                i += e + 5;
                                continue;
                            }
                        }
                        count += 1;
                        i += e + 5;
                        continue;
                    }
                }
                break;
            }
            eprintln!(
                "B. 仅 find_subsequence（4次） : {:.3}s  [count={}]",
                t0.elapsed().as_secs_f64(),
                count
            );
        }

        // 方案 C: 仅 find_subsequence（2 次搜索，像 raw 测试）
        {
            let t0 = Instant::now();
            let mut count = 0usize;
            let mut i = 0;
            while i < xml.len() {
                if let Some(p) = find_subsequence(&xml[i..], b"<si><t>") {
                    i += p + 7;
                    if let Some(e) = find_subsequence(&xml[i..], b"</t></si>") {
                        count += 1;
                        i += e + 9;
                        continue;
                    }
                }
                break;
            }
            eprintln!(
                "C. 仅 find_subsequence（2次） : {:.3}s  [count={}]",
                t0.elapsed().as_secs_f64(),
                count
            );
        }

        // 方案 D: 4 次搜索 + <r>/CDATA 检查
        {
            let t0 = Instant::now();
            let mut count = 0usize;
            let mut i = 0;
            while i < xml.len() {
                if let Some(p) = find_subsequence(&xml[i..], b"<si>") {
                    i += p + 4;
                    if let Some(e) = find_subsequence(&xml[i..], b"</si>") {
                        let si_content = &xml[i..i + e];
                        let _has_r = si_content.windows(3).any(|w| w == b"<r>");
                        let _has_cdata = si_content.windows(9).any(|w| w == b"<![CDATA[");
                        if let Some(tp) = find_subsequence(si_content, b"<t") {
                            let mut ts = tp + 2;
                            while ts < si_content.len() && si_content[ts] != b'>' {
                                ts += 1;
                            }
                            ts += 1;
                            if let Some(_te) = find_subsequence(&si_content[ts..], b"</t>") {
                                count += 1;
                                i += e + 5;
                                continue;
                            }
                        }
                        count += 1;
                        i += e + 5;
                        continue;
                    }
                }
                break;
            }
            eprintln!(
                "D. 4次搜索 + <r>/CDATA 检查  : {:.3}s  [count={}]",
                t0.elapsed().as_secs_f64(),
                count
            );
        }

        // 方案 E: 4 次搜索 + <r>/CDATA 检查 + ptr::copy
        {
            let mut xml2 = xml.clone();
            let t0 = Instant::now();
            let mut write_pos = 0;
            let mut count = 0usize;
            let mut i = 0;
            while i < xml2.len() {
                if let Some(p) = find_subsequence(&xml2[i..], b"<si>") {
                    i += p + 4;
                    if let Some(e) = find_subsequence(&xml2[i..], b"</si>") {
                        let si_content = &xml2[i..i + e];
                        let _has_r = si_content.windows(3).any(|w| w == b"<r>");
                        let _has_cdata = si_content.windows(9).any(|w| w == b"<![CDATA[");
                        if let Some(tp) = find_subsequence(si_content, b"<t") {
                            let mut ts = tp + 2;
                            while ts < si_content.len() && si_content[ts] != b'>' {
                                ts += 1;
                            }
                            if ts > tp + 2 && si_content[ts - 1] == b'/' {
                                count += 1;
                                i += e + 5;
                                continue;
                            }
                            ts += 1;
                            if let Some(te) = find_subsequence(&si_content[ts..], b"</t>") {
                                unsafe {
                                    std::ptr::copy(
                                        xml2.as_ptr().add(i + ts),
                                        xml2.as_mut_ptr().add(write_pos),
                                        te,
                                    );
                                }
                                write_pos += te;
                                count += 1;
                                i += e + 5;
                                continue;
                            }
                        }
                        count += 1;
                        i += e + 5;
                        continue;
                    }
                }
                break;
            }
            xml2.truncate(write_pos);
            eprintln!(
                "E. 4次搜索 + 检查 + ptr::copy : {:.3}s  [count={}]",
                t0.elapsed().as_secs_f64(),
                count
            );
        }

        eprintln!("{}", sep);
    }

    /// 验证 offsets.push 的开销是否是瓶颈。
    #[test]
    fn profile_offsets_push() {
        let path = Path::new(TEST_FILE);
        if !path.exists() {
            return;
        }

        let file = std::fs::File::open(path).unwrap();
        let reader = BufReader::new(file);
        let mut archive = ZipArchive::new(reader).unwrap();
        let mut file = archive.by_name("xl/sharedStrings.xml").unwrap();
        let mut xml = Vec::with_capacity(file.size() as usize);
        file.read_to_end(&mut xml).unwrap();
        drop(file);

        // 先解析出所有字符串的位置信息
        let mut positions: Vec<(usize, usize)> = Vec::with_capacity(xml.len() / 32);
        let mut i = 0;
        while i < xml.len() {
            if let Some(p) = find_subsequence(&xml[i..], b"<si>") {
                i += p + 4;
                if let Some(e) = find_subsequence(&xml[i..], b"</si>") {
                    let si_content = &xml[i..i + e];
                    if let Some(tp) = find_subsequence(si_content, b"<t") {
                        let mut ts = tp + 2;
                        while ts < si_content.len() && si_content[ts] != b'>' {
                            ts += 1;
                        }
                        if ts > tp + 2 && si_content[ts - 1] == b'/' {
                            positions.push((0, 0));
                            i += e + 5;
                            continue;
                        }
                        ts += 1;
                        if let Some(te) = find_subsequence(&si_content[ts..], b"</t>") {
                            positions.push((i + ts, te));
                            i += e + 5;
                            continue;
                        }
                    }
                    positions.push((0, 0));
                    i += e + 5;
                    continue;
                }
            }
            break;
        }

        let sep: String = std::iter::repeat('=').take(60).collect();
        eprintln!("\n{}", sep);
        eprintln!("offsets.push 开销验证");
        eprintln!("{}", sep);
        eprintln!("positions.len() = {}", positions.len());

        // A: 直接 push 到 Vec<(u32, u32)>
        {
            let mut offsets: Vec<(u32, u32)> = Vec::with_capacity(positions.len());
            let t0 = Instant::now();
            for &(start, len) in &positions {
                offsets.push((start as u32, len as u32));
            }
            eprintln!(
                "A. push (u32,u32) × {}       : {:.3}s",
                positions.len(),
                t0.elapsed().as_secs_f64()
            );
        }

        // B: 同时做 ptr::copy + push
        {
            let mut xml2 = xml.clone();
            let mut offsets: Vec<(u32, u32)> = Vec::with_capacity(positions.len());
            let mut write_pos = 0;
            let t0 = Instant::now();
            for &(start, len) in &positions {
                unsafe {
                    std::ptr::copy(
                        xml2.as_ptr().add(start),
                        xml2.as_mut_ptr().add(write_pos),
                        len,
                    );
                }
                offsets.push((write_pos as u32, len as u32));
                write_pos += len;
            }
            xml2.truncate(write_pos);
            eprintln!(
                "B. ptr::copy + push × {}     : {:.3}s",
                positions.len(),
                t0.elapsed().as_secs_f64()
            );
        }

        // C: 用 extend_from_slice + push（像低内存模式）
        {
            let mut buffer = Vec::with_capacity(xml.len() / 4);
            let mut offsets: Vec<(u32, u32)> = Vec::with_capacity(positions.len());
            let t0 = Instant::now();
            for &(start, len) in &positions {
                let start_idx = buffer.len() as u32;
                buffer.extend_from_slice(&xml[start..start + len]);
                offsets.push((start_idx, len as u32));
            }
            eprintln!(
                "C. extend + push × {}        : {:.3}s",
                positions.len(),
                t0.elapsed().as_secs_f64()
            );
        }

        eprintln!("{}", sep);
    }

    /// 验证 contains(&b'&') 的开销。
    #[test]
    fn profile_contains_ampersand() {
        let path = Path::new(TEST_FILE);
        if !path.exists() {
            return;
        }

        let file = std::fs::File::open(path).unwrap();
        let reader = BufReader::new(file);
        let mut archive = ZipArchive::new(reader).unwrap();
        let mut file = archive.by_name("xl/sharedStrings.xml").unwrap();
        let mut xml = Vec::with_capacity(file.size() as usize);
        file.read_to_end(&mut xml).unwrap();
        drop(file);

        // 先解析出所有文本片段
        let mut texts: Vec<&[u8]> = Vec::with_capacity(xml.len() / 32);
        let mut i = 0;
        while i < xml.len() {
            if let Some(p) = find_subsequence(&xml[i..], b"<si>") {
                i += p + 4;
                if let Some(e) = find_subsequence(&xml[i..], b"</si>") {
                    let si_content = &xml[i..i + e];
                    if let Some(tp) = find_subsequence(si_content, b"<t") {
                        let mut ts = tp + 2;
                        while ts < si_content.len() && si_content[ts] != b'>' {
                            ts += 1;
                        }
                        if ts > tp + 2 && si_content[ts - 1] == b'/' {
                            texts.push(b"");
                            i += e + 5;
                            continue;
                        }
                        ts += 1;
                        if let Some(te) = find_subsequence(&si_content[ts..], b"</t>") {
                            texts.push(&si_content[ts..ts + te]);
                            i += e + 5;
                            continue;
                        }
                    }
                    texts.push(b"");
                    i += e + 5;
                    continue;
                }
            }
            break;
        }

        let sep: String = std::iter::repeat('=').take(60).collect();
        eprintln!("\n{}", sep);
        eprintln!("contains(&b'&') 开销验证");
        eprintln!("{}", sep);
        eprintln!("texts.len() = {}", texts.len());

        // A: 只做 contains
        {
            let mut count = 0usize;
            let t0 = Instant::now();
            for text in &texts {
                if text.contains(&b'&') {
                    count += 1;
                }
            }
            eprintln!(
                "A. contains(&b'&') × {}      : {:.3}s  [hits={}]",
                texts.len(),
                t0.elapsed().as_secs_f64(),
                count
            );
        }

        // B: 扫描文本中的每个字节（模拟最坏情况）
        {
            let mut count = 0usize;
            let t0 = Instant::now();
            for text in &texts {
                for &b in *text {
                    if b == b'&' {
                        count += 1;
                    }
                }
            }
            eprintln!(
                "B. 逐字节扫描 × {}           : {:.3}s  [hits={}]",
                texts.len(),
                t0.elapsed().as_secs_f64(),
                count
            );
        }

        eprintln!("{}", sep);
    }

    /// 对比 zip::ZipFile 的 read_to_end vs read 循环 vs 预期理论速度。
    #[test]
    fn profile_decompress_speed() {
        let path = Path::new(TEST_FILE);
        if !path.exists() {
            return;
        }

        let sep: String = std::iter::repeat('=').take(60).collect();
        eprintln!("\n{}", sep);
        eprintln!("解压速度对比 — sharedStrings.xml vs sheet1.xml");
        eprintln!("{}", sep);

        for (name, entry_name) in [
            ("sharedStrings.xml", "xl/sharedStrings.xml"),
            ("sheet1.xml", "xl/worksheets/sheet1.xml"),
        ] {
            let file = std::fs::File::open(path).unwrap();
            let reader = BufReader::new(file);
            let mut archive = ZipArchive::new(reader).unwrap();
            let f = archive.by_name(entry_name).unwrap();
            let compressed = f.compressed_size();
            let uncompressed = f.size();
            drop(f);
            drop(archive);

            // 方案 A: read_to_end
            {
                let file = std::fs::File::open(path).unwrap();
                let reader = BufReader::new(file);
                let mut archive = ZipArchive::new(reader).unwrap();
                let mut f = archive.by_name(entry_name).unwrap();
                let mut xml = Vec::with_capacity(uncompressed as usize);
                let t0 = Instant::now();
                f.read_to_end(&mut xml).unwrap();
                let dt = t0.elapsed().as_secs_f64();
                eprintln!(
                    "{} | read_to_end: {:.3}s  [{:.0} MB/s uncompressed, {:.0} MB/s compressed]",
                    name,
                    dt,
                    uncompressed as f64 / 1024.0 / 1024.0 / dt,
                    compressed as f64 / 1024.0 / 1024.0 / dt
                );
            }

            // 方案 B: read loop (1MB buf)
            {
                let file = std::fs::File::open(path).unwrap();
                let reader = BufReader::new(file);
                let mut archive = ZipArchive::new(reader).unwrap();
                let mut f = archive.by_name(entry_name).unwrap();
                let mut buf = vec![0u8; 1024 * 1024];
                let mut total = 0usize;
                let t0 = Instant::now();
                loop {
                    let n = f.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    total += n;
                }
                let dt = t0.elapsed().as_secs_f64();
                eprintln!(
                    "{} | read loop  : {:.3}s  [{:.0} MB/s uncompressed, {:.0} MB/s compressed]",
                    name,
                    dt,
                    total as f64 / 1024.0 / 1024.0 / dt,
                    compressed as f64 / 1024.0 / 1024.0 / dt
                );
            }

            // 方案 C: read loop (8MB buf)
            {
                let file = std::fs::File::open(path).unwrap();
                let reader = BufReader::new(file);
                let mut archive = ZipArchive::new(reader).unwrap();
                let mut f = archive.by_name(entry_name).unwrap();
                let mut buf = vec![0u8; 8 * 1024 * 1024];
                let mut total = 0usize;
                let t0 = Instant::now();
                loop {
                    let n = f.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    total += n;
                }
                let dt = t0.elapsed().as_secs_f64();
                eprintln!(
                    "{} | read loop8M: {:.3}s  [{:.0} MB/s uncompressed, {:.0} MB/s compressed]",
                    name,
                    dt,
                    total as f64 / 1024.0 / 1024.0 / dt,
                    compressed as f64 / 1024.0 / 1024.0 / dt
                );
            }
        }

        eprintln!("{}", sep);
    }

    /// 并发解压 + 解析 sharedStrings.xml 的可行性验证。
    /// 线程 A 边解压边发送 chunk，线程 B 边接收边解析。
    #[test]
    fn profile_concurrent_decompress_parse() {
        let path = Path::new(TEST_FILE);
        if !path.exists() {
            return;
        }

        let sep: String = std::iter::repeat('=').take(60).collect();
        eprintln!("\n{}", sep);
        eprintln!("并发解压+解析可行性验证");
        eprintln!("{}", sep);

        // 先获取文件大小用于预分配
        let file = std::fs::File::open(path).unwrap();
        let reader = BufReader::new(file);
        let mut archive = ZipArchive::new(reader).unwrap();
        let file = archive.by_name("xl/sharedStrings.xml").unwrap();
        let uncompressed_size = file.size() as usize;
        drop(file);
        drop(archive);

        // 方案 A: 串行（当前实现）
        {
            let file = std::fs::File::open(path).unwrap();
            let reader = BufReader::new(file);
            let mut archive = ZipArchive::new(reader).unwrap();
            let mut f = archive.by_name("xl/sharedStrings.xml").unwrap();
            let mut xml = Vec::with_capacity(uncompressed_size);
            let t0 = Instant::now();
            f.read_to_end(&mut xml).unwrap();
            let _ss = XlsxWorkbook::parse_shared_strings_fast(xml).unwrap();
            let dt = t0.elapsed().as_secs_f64();
            eprintln!("A. 串行 (read_to_end + fast)  : {:.3}s", dt);
        }

        // 方案 B: 并发 — channel + extend_from_slice（预分配1GB）
        {
            let t0 = Instant::now();
            let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(2);

            let path2 = path.to_path_buf();
            let decompress_handle = std::thread::spawn(move || {
                let file = std::fs::File::open(&path2).unwrap();
                let reader = BufReader::new(file);
                let mut archive = ZipArchive::new(reader).unwrap();
                let mut f = archive.by_name("xl/sharedStrings.xml").unwrap();
                let mut chunk = vec![0u8; 8 * 1024 * 1024];
                loop {
                    let n = f.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    if tx.send(chunk[..n].to_vec()).is_err() {
                        break;
                    }
                }
            });

            let mut buffer = Vec::with_capacity(uncompressed_size / 2);
            let mut offsets = Vec::with_capacity(uncompressed_size / 32);
            let mut accumulate = Vec::new();

            while let Ok(data) = rx.recv() {
                accumulate.extend_from_slice(&data);
                let processed =
                    process_complete_sis_concurrent(&accumulate, &mut buffer, &mut offsets, false)
                        .unwrap();
                if processed > 0 {
                    accumulate.drain(..processed);
                }
            }

            if !accumulate.is_empty() {
                let _processed =
                    process_complete_sis_concurrent(&accumulate, &mut buffer, &mut offsets, true)
                        .unwrap();
            }

            decompress_handle.join().unwrap();
            let dt = t0.elapsed().as_secs_f64();
            eprintln!(
                "B. 并发 (channel + extend 1GB) : {:.3}s  [offsets={}]",
                dt,
                offsets.len()
            );
        }

        // 方案 C: 并发 — 预分配更大 buffer（2GB）
        {
            let t0 = Instant::now();
            let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(2);

            let path2 = path.to_path_buf();
            let decompress_handle = std::thread::spawn(move || {
                let file = std::fs::File::open(&path2).unwrap();
                let reader = BufReader::new(file);
                let mut archive = ZipArchive::new(reader).unwrap();
                let mut f = archive.by_name("xl/sharedStrings.xml").unwrap();
                let mut chunk = vec![0u8; 8 * 1024 * 1024];
                loop {
                    let n = f.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    if tx.send(chunk[..n].to_vec()).is_err() {
                        break;
                    }
                }
            });

            let mut buffer = Vec::with_capacity(uncompressed_size);
            let mut offsets = Vec::with_capacity(uncompressed_size / 32);
            let mut accumulate = Vec::new();

            while let Ok(data) = rx.recv() {
                accumulate.extend_from_slice(&data);
                let processed =
                    process_complete_sis_concurrent(&accumulate, &mut buffer, &mut offsets, false)
                        .unwrap();
                if processed > 0 {
                    accumulate.drain(..processed);
                }
            }

            if !accumulate.is_empty() {
                let _processed =
                    process_complete_sis_concurrent(&accumulate, &mut buffer, &mut offsets, true)
                        .unwrap();
            }

            decompress_handle.join().unwrap();
            let dt = t0.elapsed().as_secs_f64();
            eprintln!(
                "C. 并发 (预分配2GB buffer)      : {:.3}s  [offsets={}]",
                dt,
                offsets.len()
            );
        }

        eprintln!("{}", sep);
    }
}

// Each plain <si><t>...</t></si> contributes 16 bytes of markup.
// uniqueCount is a sizing hint only. Bound it by the actual XML size and
// allow both vectors to grow normally on missing or inaccurate metadata.
fn shared_string_capacity(head: &[u8], size: usize) -> (usize, usize) {
    let mut xml = Reader::from_reader(head);
    while let Ok(event) = xml.read_event() {
        match event {
            Event::Start(tag) if tag.local_name().as_ref() == b"sst" => {
                if let Some(n) = get_attribute(&tag, b"uniqueCount")
                    .ok()
                    .flatten()
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|&n| n > 0 && n <= size / 16)
                {
                    return (size - 16 * n, n);
                }
                break;
            }
            Event::Eof | Event::Start(_) => break,
            _ => {}
        }
    }
    (size / 2, size / 32)
}

/// Streaming byte-scanner for `<si><t>...</t></si>` used by the concurrent
/// fast path.  Performs the same safety checks as `parse_shared_strings_fast`
/// so that malformed input can be rejected and the caller may fall back.
fn process_complete_sis_concurrent(
    data: &[u8],
    buffer: &mut Vec<u8>,
    offsets: &mut Vec<u32>,
    at_eof: bool,
) -> Result<usize> {
    let mut i = 0;
    while i < data.len() {
        // Common unformatted run. Search for either a tag or an entity
        // in one SIMD pass. Only consume a complete, literal <si>.
        if let Some(rest) = data[i..].strip_prefix(b"<si><t>") {
            let Some(len) = memchr::memchr2(b'<', b'&', rest) else {
                if at_eof {
                    return Err(anyhow!("Incomplete shared string at EOF"));
                }
                break;
            };
            if rest[len..].starts_with(b"</t></si>") {
                append_string(buffer, offsets, &rest[..len])?;
                i += b"<si><t>".len() + len + b"</t></si>".len();
                continue;
            }
        }
        let si_pos = match memchr::memmem::find(&data[i..], b"<si") {
            Some(p) => p,
            None => {
                if at_eof {
                    return Ok(data.len());
                }
                break;
            }
        };
        // Never skip an empty <si/>: doing so shifts every later index.
        // Leave incomplete opening tags for the next chunk.
        let tag = &data[i + si_pos..];
        if tag.len() < 4 && !at_eof {
            break;
        }
        if !tag.starts_with(b"<si>") {
            return Err(anyhow!("Shared string tag needs XML parsing"));
        }
        let si_content_start = i + si_pos + 4;
        let si_end = match find_subsequence(&data[si_content_start..], b"</si>") {
            Some(p) => p,
            None => {
                if at_eof {
                    return Err(anyhow!("Incomplete shared string at EOF"));
                }
                break;
            }
        };
        let si_content = &data[si_content_start..si_content_start + si_end];

        // Rich text / CDATA — fall back to full XML parser
        if si_content.windows(3).any(|w| w == b"<r>") {
            return Err(anyhow!("Rich text <r> not supported in fast path"));
        }
        if si_content.windows(9).any(|w| w == b"<![CDATA[") {
            return Err(anyhow!("CDATA not supported in fast path"));
        }

        let t_pos = match find_subsequence(si_content, b"<t") {
            Some(p) => p,
            None => {
                offsets.push(buffer.len() as u32);
                i = si_content_start + si_end + 5;
                continue;
            }
        };

        let mut t_start = t_pos + 2;
        while t_start < si_content.len() && si_content[t_start] != b'>' {
            if si_content[t_start] == b'&' {
                return Err(anyhow!("XML entity in <t> attribute not supported"));
            }
            t_start += 1;
        }
        if t_start >= si_content.len() {
            return Err(anyhow!("Unclosed <t> tag"));
        }
        if t_start > t_pos + 2 && si_content[t_start - 1] == b'/' {
            offsets.push(buffer.len() as u32);
            i = si_content_start + si_end + 5;
            continue;
        }
        t_start += 1;

        let t_end = match find_subsequence(&si_content[t_start..], b"</t>") {
            Some(p) => p,
            None => {
                if at_eof {
                    return Err(anyhow!("No </t> found at EOF"));
                }
                break;
            }
        };

        let text = &si_content[t_start..t_start + t_end];
        if text.contains(&b'&') {
            return Err(anyhow!("XML entity in text not supported in fast path"));
        }

        append_string(buffer, offsets, text)?;

        i = si_content_start + si_end + 5;
    }
    Ok(i)
}
