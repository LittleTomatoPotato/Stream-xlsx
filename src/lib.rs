pub mod generate_test_xlsx;
pub mod shell_completion;
pub mod transform;
pub use transform::*;
pub mod testmode;
pub use testmode::*;

use clap::{Parser, Subcommand};
pub use stream_xlsx;
use stream_xlsx::df_iter::df_iter;

// Preserve the public explicit-config builder for existing callers. Both CLI
// paths must pass None when only --fast is set, including after sheet changes.
fn cli_fast_config(args: &Args) -> Option<stream_xlsx::FastConfig> {
    [
        args.fast_parallelism,
        args.fast_chunk_size,
        args.fast_queue_cap,
        args.fast_temp_kb,
        args.fast_buf_kb,
    ]
    .iter()
    .any(Option::is_some)
    .then(|| build_fast_config(args))
}

pub fn build_fast_config(args: &Args) -> stream_xlsx::FastConfig {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8);
    let mut cfg = stream_xlsx::FastConfig::default();
    if let Some(v) = args.fast_parallelism {
        cfg.parallelism = if v > cores {
            cores.saturating_sub(2)
        } else {
            v
        };
    }
    if let Some(v) = args.fast_chunk_size {
        cfg.chunk_size = v;
    }
    if let Some(v) = args.fast_queue_cap {
        cfg.queue_cap_mul = v;
    }
    if let Some(v) = args.fast_temp_kb {
        cfg.temp_size = v * 1024;
    }
    if let Some(v) = args.fast_buf_kb {
        cfg.buf_size = v * 1024;
    }
    cfg
}

#[derive(Debug, Parser)]
#[command(author, version, about, long_about = None)]
pub struct Args {
    #[command(subcommand)]
    pub pattern: Pattern,
    #[arg(
        short = 'B',
        long = "batchsize",
        default_value = "10000",
        global = true
    )]
    pub batch_size: Option<usize>,
    #[arg(short = 'i', long, global = true)]
    pub ignore_case: bool,
    #[arg(short, long, global = true)]
    pub ext: Option<String>,
    /// (保留占位，reader 参数已移除)
    #[arg(
        short = 'R',
        long = "reader",
        default_value = "lm",
        global = true,
        hide = true
    )]
    pub reader: Option<String>,
    /// Use parallel Fast parsing. Any --fast-* tuning flag selects independent limits.
    #[arg(long, global = true)]
    pub fast: bool,
    /// Fast mode: parser worker ceiling (automatic without tuning flags)
    #[arg(long, global = true, value_name = "N")]
    pub fast_parallelism: Option<usize>,
    /// Fast mode: target chunk size in estimated cells (48 bytes each)
    #[arg(long, global = true, value_name = "N")]
    pub fast_chunk_size: Option<usize>,
    /// Fast mode: queue capacity multiplier (queue = threads * mul + 1)
    #[arg(long, global = true, value_name = "MUL")]
    pub fast_queue_cap: Option<usize>,
    /// Fast mode: read temp buffer size (KB)
    #[arg(long, global = true, value_name = "KB")]
    pub fast_temp_kb: Option<usize>,
    /// Fast mode: BufReader size (KB)
    #[arg(long, global = true, value_name = "KB")]
    pub fast_buf_kb: Option<usize>,
}

#[derive(Debug, Subcommand)]
pub enum Pattern {
    /// 流式转化为其他文件格式(csv、parquet)
    Tf {
        // Transform
        #[arg(value_enum)]
        format: Format,
        path: std::path::PathBuf,
        #[arg(default_value=None,short='N',long)]
        sheet_name: Option<String>,
        #[arg(default_value = "0", short = 'I', long)]
        sheet_idx: usize,
        #[arg(default_value = None)]
        output: Option<std::path::PathBuf>,
    },
    /// 测试: 可生成测试xlsx文件、测试读取速度
    Test {
        #[arg(value_enum)]
        parttern: TestMod,
        #[arg(default_value = "test_data.xlsx")]
        path: std::path::PathBuf,
        #[arg(default_value = "100000", short = 'r', long)]
        rows: usize,
        #[arg(default_value = "7", short = 'c', long)]
        col: usize,
        #[arg(short = 'l', long)]
        no_limit: bool,
    },
    /// 安装 shell 自动补全脚本
    Completion {
        /// 指定 shell（不指定则自动检测）
        #[arg(value_enum)]
        shell: Option<clap_complete::Shell>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_without_tuning_uses_automatic_limits() {
        let args = Args::try_parse_from(["sxlsx", "test", "count", "--fast", "-B", "17"]).unwrap();
        assert!(cli_fast_config(&args).is_none());
        for (flag, value) in [
            ("--fast-parallelism", "1"),
            ("--fast-chunk-size", "42"),
            ("--fast-queue-cap", "0"),
            ("--fast-temp-kb", "4"),
            ("--fast-buf-kb", "8"),
        ] {
            let args =
                Args::try_parse_from(["sxlsx", "test", "count", "--fast", flag, value]).unwrap();
            let cfg = cli_fast_config(&args).unwrap();
            match flag {
                "--fast-parallelism" => assert_eq!(cfg.parallelism, 1),
                "--fast-chunk-size" => assert_eq!(cfg.chunk_size, 42),
                "--fast-queue-cap" => assert_eq!(cfg.queue_cap(), 1),
                "--fast-temp-kb" => assert_eq!(cfg.temp_size, 4096),
                "--fast-buf-kb" => assert_eq!(cfg.buf_size, 8192),
                _ => unreachable!(),
            }
        }
    }
}
