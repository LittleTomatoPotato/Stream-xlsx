use crate::excel_types::{CellErrorType, Data, Dimensions};
use anyhow::{Result, anyhow};
use polars::datatypes::PlSmallStr;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use std::collections::{HashMap, HashSet};

// ZIP readers commonly return a few dozen KiB per call. Coalesce short
// reads before handing work to another thread. Keep reading until EOF to
// let the ZIP reader verify its checksum.
pub(crate) fn read_zip_chunk(
    reader: &mut impl std::io::Read,
    size: usize,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut chunk = Vec::with_capacity(size);
    reader.take(size as u64).read_to_end(&mut chunk)?;
    Ok(chunk)
}

#[derive(Debug)]
pub struct OrderdSheets {
    order: Vec<(String, String)>,
    index: HashMap<String, usize>,
}

impl OrderdSheets {
    pub fn new() -> Self {
        Self {
            order: Vec::new(),
            index: HashMap::new(),
        }
    }
    pub fn insert(&mut self, name: String, path: String) {
        let idx = self.order.len();
        self.index.insert(name.clone(), idx);
        self.order.push((name, path));
    }
    pub fn get_by_name(&self, name: &str) -> Option<&String> {
        self.index
            .get(name)
            .and_then(|&idx| self.order.get(idx))
            .map(|(_, path)| path)
    }
    pub fn get_by_idx(&self, idx: usize) -> Option<&String> {
        self.order.get(idx).map(|(_, path)| path)
    }
    pub fn len(&self) -> usize {
        self.order.len()
    }
    pub fn names(&self) -> Vec<&str> {
        self.order.iter().map(|(name, _)| name.as_str()).collect()
    }
}

pub fn is_date_format_code(code: &str) -> bool {
    let code_lower = code.to_lowercase();
    let date_keywords = ['y', 'm', 'd', 'h', 's'];
    date_keywords.iter().any(|&k| code_lower.contains(k))
        && !code_lower.contains("0")
        && !code_lower.contains("#")
}

pub fn is_date_numfmt(num_fmt_id: u32, custom_date_numfmts: &HashSet<u32>) -> bool {
    matches!(num_fmt_id, 14..=22 | 45..=47) || custom_date_numfmts.contains(&num_fmt_id)
}

pub fn get_attribute(e: &BytesStart, key: &[u8]) -> Result<Option<String>> {
    for attr in e.attributes() {
        let attr = attr?;
        if attr.key.as_ref() == key {
            return Ok(Some(String::from_utf8_lossy(&attr.value).into_owned()));
        }
    }
    Ok(None)
}

pub fn parse_a1(s: &[u8]) -> Result<(u32, u32)> {
    let mut i = 0;
    let mut col = 0u32;
    while i < s.len() && s[i].is_ascii_alphabetic() {
        col = col
            .checked_mul(26)
            .and_then(|value| value.checked_add(u32::from(s[i].to_ascii_uppercase() - b'A' + 1)))
            .filter(|value| *value <= 16_384)
            .ok_or_else(|| anyhow!("单元格列坐标超过 Excel 上限"))?;
        i += 1;
    }
    let mut row = 0u32;
    while i < s.len() && s[i].is_ascii_digit() {
        row = row
            .checked_mul(10)
            .and_then(|value| value.checked_add(u32::from(s[i] - b'0')))
            .filter(|value| *value <= 1_048_576)
            .ok_or_else(|| anyhow!("单元格行坐标超过 Excel 上限"))?;
        i += 1;
    }
    if i != s.len() || row == 0 || col == 0 {
        return Err(anyhow!("单元格引用必须包含有效的列字母和正整数行号"));
    }
    Ok((row - 1, col - 1))
}

pub fn parse_dimension(ref_attr: &[u8]) -> Result<Dimensions> {
    let parts: Vec<&[u8]> = ref_attr.split(|&b| b == b':').collect();
    if parts.len() == 1 {
        let (row, col) = parse_a1(parts[0])?;
        Ok(Dimensions {
            start: (row, col),
            end: (row, col),
        })
    } else if parts.len() == 2 {
        let (start_row, start_col) = parse_a1(parts[0])?;
        let (end_row, end_col) = parse_a1(parts[1])?;
        if start_row > end_row || start_col > end_col {
            return Err(anyhow!("工作表 dimension 起点不能大于终点"));
        }
        Ok(Dimensions {
            start: (start_row, start_col),
            end: (end_row, end_col),
        })
    } else {
        Err(anyhow!(
            "Invalid dimension: {}",
            String::from_utf8_lossy(ref_attr)
        ))
    }
}

#[cfg(test)]
mod coordinate_bounds_tests {
    use super::{parse_a1, parse_dimension};

    #[test]
    fn excel_coordinates_are_bounded_and_consume_the_entire_reference() {
        assert_eq!(parse_a1(b"A1").unwrap(), (0, 0));
        assert_eq!(parse_a1(b"a1").unwrap(), (0, 0));
        assert_eq!(parse_a1(b"XFD1048576").unwrap(), (1_048_575, 16_383));
        for reference in [
            b"".as_slice(),
            b"A0",
            b"0",
            b"A",
            b"A1x",
            b"XFE1",
            b"A1048577",
            b"AAAAAAAAAAAA1",
            b"A999999999999999999999",
        ] {
            assert!(parse_a1(reference).is_err(), "{reference:?}");
        }
        assert!(parse_dimension(b"B2:A1").is_err());
    }
}

pub fn parse_cell_pos(e: &BytesStart, default_row: u32, default_col: u32) -> Result<(u32, u32)> {
    if let Some(r) = get_attribute(e, b"r")? {
        parse_a1(r.as_bytes())
    } else {
        Ok((default_row, default_col))
    }
}

pub fn read_text_content<R: std::io::BufRead>(
    xml: &mut Reader<R>,
    scratch_buf: &mut Vec<u8>,
    end_tag: &[u8],
) -> Result<String> {
    let mut text = String::new();
    append_text_content(xml, scratch_buf, end_tag, &mut text)?;
    Ok(text)
}

#[inline]
pub(crate) fn invalid_xml_char(c: char) -> bool {
    matches!(c, '\0'..='\u{8}' | '\u{B}' | '\u{C}' | '\u{E}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}')
}

// quick-xml emits references separately. Decode only those events, never the
// assembled string (CDATA and &amp;#65; must stay literal).
pub(crate) fn append_text_content<R: std::io::BufRead>(
    xml: &mut Reader<R>,
    scratch_buf: &mut Vec<u8>,
    end_tag: &[u8],
    text: &mut String,
) -> Result<()> {
    loop {
        scratch_buf.clear();
        match xml.read_event_into(scratch_buf) {
            Ok(Event::Text(t)) => text.push_str(&t.xml10_content()?),
            Ok(Event::CData(t)) => text.push_str(&t.xml10_content()?),
            Ok(Event::GeneralRef(r)) => {
                if let Some(c) = r.resolve_char_ref()? {
                    if invalid_xml_char(c) {
                        return Err(anyhow!(
                            "Invalid XML character reference U+{:04X}",
                            c as u32
                        ));
                    }
                    text.push(c);
                } else {
                    let name = r.decode()?;
                    text.push_str(
                        quick_xml::escape::resolve_xml_entity(&name)
                            .ok_or_else(|| anyhow!("Unknown XML entity &{name};"))?,
                    );
                }
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == end_tag => break,
            Ok(Event::Comment(_) | Event::PI(_)) => {}
            Ok(Event::Eof) => return Err(anyhow!("Unexpected EOF in text content")),
            Err(e) => return Err(anyhow!("XML error: {}", e)),
            _ => return Err(anyhow!("Unexpected markup in XML text content")),
        }
    }
    Ok(())
}

pub fn read_inline_str<R: std::io::BufRead>(
    xml: &mut Reader<R>,
    cell_buf: &mut Vec<u8>,
    scratch_buf: &mut Vec<u8>,
) -> Result<String> {
    let mut text = String::new();
    read_rich_text(xml, cell_buf, scratch_buf, b"is", &mut text)?;
    Ok(text)
}

// Inline and shared rich strings have the same runs. Phonetic annotations
// describe pronunciation and do not belong to the displayed cell value.
pub(crate) fn read_rich_text<R: std::io::BufRead>(
    xml: &mut Reader<R>,
    cell_buf: &mut Vec<u8>,
    scratch_buf: &mut Vec<u8>,
    end: &[u8],
    text: &mut String,
) -> Result<()> {
    loop {
        cell_buf.clear();
        match xml.read_event_into(cell_buf)? {
            Event::Start(e) if e.local_name().as_ref() == b"rPh" => {
                xml.read_to_end_into(e.name(), scratch_buf)?;
            }
            Event::Start(e) if e.local_name().as_ref() == b"t" => {
                append_text_content(xml, scratch_buf, b"t", text)?;
            }
            Event::End(e) if e.local_name().as_ref() == end => return Ok(()),
            Event::Eof => return Err(anyhow!("Unexpected EOF in rich text")),
            _ => {}
        }
    }
}

pub(crate) fn cell_reference(row: u32, col: u32) -> String {
    let mut n = col as usize + 1;
    let mut letters = Vec::with_capacity(3);
    while n > 0 {
        let remainder = (n - 1) % 26;
        letters.push((b'A' + remainder as u8) as char);
        n = (n - 1) / 26;
    }
    letters.reverse();
    format!("{}{}", letters.into_iter().collect::<String>(), row + 1)
}

// Normalize only after joining XML events. Keep cached string whitespace
// and the original numeric spelling consumed by strict numeric adapters.
pub(crate) fn parse_cell_text(
    text: &str,
    kind: Option<&str>,
    strings_count: usize,
    preserve_numeric_lexemes: bool,
) -> Result<(Data, Option<Box<str>>)> {
    let text = if kind == Some("str") {
        text
    } else {
        text.trim_ascii()
    };
    if text.is_empty() {
        return Ok((Data::Empty, None));
    }
    if kind == Some("s") {
        let index = text
            .parse::<usize>()
            .map_err(|_| anyhow!("Invalid shared string index"))?;
        if index >= strings_count {
            return Err(anyhow!(
                "Shared string index {index} out of bounds (count {strings_count})"
            ));
        }
        return Ok((Data::SharedStringRef(index), None));
    }
    let value = parse_raw_value(text, kind)?;
    let raw = (preserve_numeric_lexemes
        && matches!(kind, None | Some("n"))
        && matches!(value, Data::Int(_) | Data::Float(_)))
    .then(|| text.into());
    Ok((value, raw))
}

pub fn parse_raw_value(text: &str, t_attr: Option<&str>) -> Result<Data> {
    match t_attr {
        Some("s") => Ok(Data::String(PlSmallStr::from_str(text))),
        Some("b") => Ok(Data::Bool(text != "0")),
        Some("e") => {
            let err = text
                .parse::<CellErrorType>()
                .unwrap_or(CellErrorType::Value);
            Ok(Data::Error(err))
        }
        Some("str") => Ok(Data::String(PlSmallStr::from_str(text))),
        Some("d") => Ok(Data::DateTimeIso(PlSmallStr::from_str(text))),
        _ => match atoi_simd::parse::<i64, true, true>(text.as_bytes()) {
            Ok(v) => Ok(Data::Int(v)),
            Err(_) => match fast_float::parse::<f64, _>(text) {
                Ok(v) => Ok(Data::Float(v)),
                Err(_) => Ok(Data::String(PlSmallStr::from_str(text))),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_chunks_coalesce_short_reads_and_propagate_errors() -> Result<()> {
        use std::io::{self, Read};
        struct Short(u8);
        impl Read for Short {
            fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
                if b.is_empty() {
                    return Ok(0);
                }
                if self.0 == 4 {
                    return Err(io::Error::other("ZIP checksum error"));
                }
                b[0] = self.0;
                self.0 += 1;
                Ok(1)
            }
        }
        let mut src = Short(0);
        assert_eq!(read_zip_chunk(&mut src, 3)?, [0, 1, 2]);
        assert!(read_zip_chunk(&mut src, 3).is_err());
        Ok(())
    }

    #[test]
    fn mixed_xml_references() -> Result<()> {
        let mut xml = Reader::from_str(
            "<t>&#35746;&#x5355;ID &amp; &lt;&gt;&apos;&quot;&#x1F600; &amp;#65;<![CDATA[&amp;]]></t>",
        );
        xml.read_event()?;
        assert_eq!(
            read_text_content(&mut xml, &mut vec![], b"t")?,
            "订单ID & <>'\"😀 &#65;&amp;"
        );
        Ok(())
    }
}
