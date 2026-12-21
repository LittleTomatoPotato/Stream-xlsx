//! Compare ZIP read throughput, shared strings, sheet scanning and Polars.
//! cargo run --release -p stream_xlsx --example stages -- file.xlsx zip strings scan frame
use std::{
    fs::File,
    hint::black_box,
    io::{BufReader, Read},
    path::Path,
    time::Instant,
};
use stream_xlsx::{df_iter_fast, sheet_fast::SheetFastReader, workbook::XlsxWorkbook};
fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("expected path"))?;
    let path = Path::new(&path);
    for mode in args {
        let start = Instant::now();
        match mode.as_str() {
            "zip" => {
                let mut archive =
                    zip::ZipArchive::new(BufReader::with_capacity(1024 * 1024, File::open(path)?))?;
                let mut buf = vec![0; 1024 * 1024];
                let wb = XlsxWorkbook::open(path)?;
                for name in [wb.sheet_path_by_idx(0).unwrap(), "xl/sharedStrings.xml"] {
                    if archive.index_for_name(name).is_none() {
                        continue;
                    }
                    let mut file = archive.by_name(name)?;
                    let t = Instant::now();
                    let mut n = 0;
                    loop {
                        let k = file.read(&mut buf)?;
                        if k == 0 {
                            break;
                        }
                        n += k;
                    }
                    println!("{name} {n} bytes {:.4}s", t.elapsed().as_secs_f64());
                }
            }
            "strings" => {
                let wb = XlsxWorkbook::open_fast(path)?;
                wb.init()?;
                let s = wb.string_table().unwrap();
                println!(
                    "strings {} text_bytes {} index_bytes {} {:.4}s",
                    s.len(),
                    s.text_bytes(),
                    s.index_bytes(),
                    start.elapsed().as_secs_f64()
                );
            }
            "legacy" => {
                let wb = XlsxWorkbook::open_fast(path)?;
                wb.init()?;
                let s = wb.strings().unwrap();
                println!(
                    "legacy {} text_bytes {} extra_index_bytes {} {:.4}s",
                    s.offsets.len(),
                    s.buffer.len(),
                    std::mem::size_of_val(s.offsets.as_slice()),
                    start.elapsed().as_secs_f64()
                );
            }
            "frame" => {
                let iter = df_iter_fast(Some(10000), path, None, Some(0), true, None, None)?;
                let mut rows = 0;
                for df in iter {
                    rows += black_box(df?).height();
                }
                println!("frame {rows} rows {:.4}s", start.elapsed().as_secs_f64());
            }
            "scan" => {
                let mut r = SheetFastReader::new(path, None, Some(0), None)?;
                let mut cells = 0;
                while let Some(c) = r.next_cell()? {
                    black_box(c);
                    cells += 1;
                }
                println!("scan {cells} cells {:.4}s", start.elapsed().as_secs_f64());
            }
            _ => anyhow::bail!("expected zip, strings, legacy, scan or frame"),
        }
    }
    Ok(())
}
