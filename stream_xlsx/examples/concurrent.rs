//! Measure simultaneous Fast reads in one process. Pass auto or a worker
//! ceiling followed by one or more workbook paths (first sheet, header row).
use std::sync::Barrier;
use std::time::Instant;
use stream_xlsx::{FastConfig, df_iter_fast};
fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let limit = match args.next().as_deref() {
        Some("auto") => None,
        Some(n) => Some(n.parse::<usize>()?),
        None => anyhow::bail!("expected auto or a worker ceiling"),
    };
    let paths: Vec<_> = args.collect();
    anyhow::ensure!(!paths.is_empty(), "expected workbook paths");
    let start = &Barrier::new(paths.len() + 1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = paths
            .into_iter()
            .map(|path| {
                scope.spawn(move || -> anyhow::Result<usize> {
                    let cfg = limit.map(|parallelism| FastConfig {
                        parallelism,
                        ..Default::default()
                    });
                    start.wait();
                    let mut rows = 0;
                    for frame in df_iter_fast(Some(8192), path, None, Some(0), true, None, cfg)? {
                        rows += frame?.height();
                    }
                    Ok(rows)
                })
            })
            .collect();
        let now = Instant::now();
        start.wait();
        let counts = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<anyhow::Result<Vec<_>>>()?;
        println!(
            "{:.3} {:?} {}",
            now.elapsed().as_secs_f64() * 1000.,
            counts,
            std::thread::available_parallelism()?.get()
        );
        Ok(())
    })
}
