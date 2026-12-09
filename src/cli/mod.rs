mod args;
mod commands;
mod files;
mod report;

use std::fmt;
use std::process::ExitCode;

use bitcanopy::Fault;

const USAGE: &str = "\
BitCanopy, seekable raster band codec

Usage:
  bitcanopy pack <source.pgm> <output.btc> [encoding options]
  bitcanopy pack-masks <output.btc> <bit0.pgm> ... <bit7.pgm> [encoding options]
  bitcanopy catalog <archive.btc> [--window x,y,w,h] [--layout] [--metrics]
  bitcanopy audit <archive.btc> [--window x,y,w,h | --band n] [--planes] [--metrics]
  bitcanopy extract <archive.btc> <output.pgm> [extraction options]
  bitcanopy compare <archive.btc> <reference.pgm> [--window x,y,w,h] [--max-diffs n] [--metrics]
  bitcanopy repack <archive.btc> <output.btc> [extraction and encoding options]

Encoding options: --band-rows n, --codec adaptive|raw|zero-runs|xor-runs,
  --band-order forward|reverse, --plane-order forward|reverse, --details
  pack and pack-masks: --stream for forward row input
Extraction options: --window x,y,w,h, --coverage <coverage.pgm>, --fill n, --metrics
  extract: --strict, --stream
  repack rejects holes unless --fill is supplied
  repack --depth n publishes a shallower archive; a verified sample that loses
  high bits fails before any output is written, while holes stay unverifiable
Budget options: --max-input-bytes n, --max-plane-rows n, --max-row-packets n,
  --max-row-cache-bytes n, --max-stage-bytes n, --max-output-pixels n,
  --max-archive-bytes n, --max-directory-entries n, --max-band-bytes n
Status codes: 0 complete, 2 partial/corrupt, 1 operation failed, 64 usage error
";

pub fn run() -> ExitCode {
    let outcome = args::parse(std::env::args_os().skip(1)).and_then(commands::execute);
    match outcome {
        Ok(complete) => ExitCode::from(if complete { 0 } else { 2 }),
        Err(Failure::Usage(message)) => {
            eprintln!("{message}\nRun bitcanopy --help for command syntax.");
            ExitCode::from(64)
        }
        Err(Failure::Fault(fault)) => {
            eprintln!("{fault}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug)]
enum Failure {
    Usage(String),
    Fault(Fault),
}

impl Failure {
    fn usage(message: impl Into<String>) -> Self {
        Self::Usage(message.into())
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) => f.write_str(message),
            Self::Fault(fault) => fmt::Display::fmt(fault, f),
        }
    }
}

impl From<Fault> for Failure {
    fn from(value: Fault) -> Self {
        Self::Fault(value)
    }
}
