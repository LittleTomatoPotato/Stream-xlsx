//! Time a full sheet scan, including shared strings and decompression.
//! cargo run --release -p stream_xlsx --example scan -- file.xlsx 1 2 4
//! Output columns: parser threads, cells, initialization seconds, total seconds.
use std::{hint::black_box, path::Path, time::Instant};
use stream_xlsx::{FastConfig, sheet_fast::SheetFastReader};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("expected workbook path"))?;
    anyhow::ensure!(args.len() > 0, "supply one or more worker counts");
    for n in args {
        let config = FastConfig {
            parallelism: n.parse()?,
            ..Default::default()
        };
        let start = Instant::now();
        let mut reader = SheetFastReader::new(Path::new(&path), None, Some(0), Some(&config))?;
        let init = start.elapsed();
        let mut count = 0usize;
        while let Some(cell) = reader.next_cell()? {
            black_box(cell);
            count += 1;
        }
        println!(
            "{n} {count} {:.4} {:.4}",
            init.as_secs_f64(),
            start.elapsed().as_secs_f64()
        );
    }
    Ok(())
}
