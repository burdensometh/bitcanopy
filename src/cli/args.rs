use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use bitcanopy::encode::LayoutOrder;
use bitcanopy::{Compression, EncodeOptions, Limits, Rect};

use super::Failure;

type Result<T> = std::result::Result<T, Failure>;

const SWITCHES: &[&str] = &["details", "layout", "metrics", "planes", "stream", "strict"];
const VALUES: &[&str] = &[
    "band",
    "band-heights",
    "band-order",
    "band-rows",
    "codec",
    "coverage",
    "fill",
    "max-archive-bytes",
    "max-band-bytes",
    "max-directory-entries",
    "max-diffs",
    "max-input-bytes",
    "max-output-pixels",
    "max-plane-rows",
    "max-row-cache-bytes",
    "max-row-packets",
    "max-stage-bytes",
    "plane-order",
    "window",
];

pub(super) enum Command {
    Help,
    Pack {
        destination: PathBuf,
        source: PathBuf,
        encoding: Encoding,
    },
    PackMasks {
        destination: PathBuf,
        masks: Vec<PathBuf>,
        encoding: Encoding,
    },
    Catalog {
        source: PathBuf,
        reading: Reading,
        layout: bool,
    },
    Audit {
        source: PathBuf,
        reading: Reading,
        band: Option<u32>,
        planes: bool,
    },
    Extract {
        source: PathBuf,
        destination: PathBuf,
        export: Export,
        strict: bool,
        stream: bool,
    },
    Compare {
        source: PathBuf,
        reference: PathBuf,
        reading: Reading,
        max_diffs: usize,
    },
    Repack {
        source: PathBuf,
        destination: PathBuf,
        export: Export,
        encoding: Encoding,
    },
}

pub(super) struct Encoding {
    pub(super) options: EncodeOptions,
    pub(super) details: bool,
    pub(super) stream: bool,
    pub(super) band_heights: Option<Vec<u16>>,
}

pub(super) struct Reading {
    pub(super) window: Option<Rect>,
    pub(super) limits: Limits,
    pub(super) metrics: bool,
}

pub(super) struct Export {
    pub(super) reading: Reading,
    pub(super) coverage: Option<PathBuf>,
    pub(super) fill: Option<u8>,
}

pub(super) fn parse(mut words: impl Iterator<Item = OsString>) -> Result<Command> {
    let verb = words.next().ok_or_else(|| Failure::usage("expected a command"))?;
    if matches!(verb.to_str(), Some("--help" | "-h" | "help")) {
        return Ok(Command::Help);
    }
    let mut args = Args::read(words)?;
    let limits = args.limits()?;
    let result = match verb.to_str() {
        Some("pack") => {
            let [source, destination] = args.paths::<2>()?;
            let mut encoding = args.encode(limits)?;
            encoding.stream = args.switch("stream");
            Command::Pack { destination, source, encoding }
        }
        Some("pack-masks") => {
            let mut paths = args.take_paths();
            if !(2..=9).contains(&paths.len()) {
                return Err(Failure::usage("pack-masks expects an output and one to eight mask files"));
            }
            let destination = paths.remove(0);
            let mut encoding = args.encode(limits)?;
            encoding.stream = args.switch("stream");
            Command::PackMasks { destination, masks: paths, encoding }
        }
        Some("catalog") => {
            let [source] = args.paths::<1>()?;
            let reading = args.reading(limits)?;
            Command::Catalog { source, reading, layout: args.switch("layout") }
        }
        Some("audit") => {
            let [source] = args.paths::<1>()?;
            let reading = args.reading(limits)?;
            let band = args.number("band")?;
            if reading.window.is_some() && band.is_some() {
                return Err(Failure::usage("--band and --window cannot be combined"));
            }
            Command::Audit { source, reading, band, planes: args.switch("planes") }
        }
        Some("extract") => {
            let [source, destination] = args.paths::<2>()?;
            let export = args.export(limits)?;
            let strict = args.switch("strict");
            if strict && export.fill.is_some() {
                return Err(Failure::usage("--fill cannot be combined with --strict"));
            }
            let stream = args.switch("stream");
            Command::Extract { source, destination, export, strict, stream }
        }
        Some("compare") => {
            let [source, reference] = args.paths::<2>()?;
            let reading = args.reading(limits)?;
            let max_diffs = args.number::<usize>("max-diffs")?.unwrap_or(8);
            if max_diffs > 10_000 {
                return Err(Failure::usage("--max-diffs must be between 0 and 10000"));
            }
            Command::Compare { source, reference, reading, max_diffs }
        }
        Some("repack") => {
            let [source, destination] = args.paths::<2>()?;
            let export = args.export(limits)?;
            let encoding = args.encode(limits)?;
            Command::Repack { source, destination, export, encoding }
        }
        _ => return Err(Failure::usage(format!("unknown command {}", verb.to_string_lossy()))),
    };
    args.finish()?;
    Ok(result)
}

struct Args {
    values: BTreeMap<String, OsString>,
    switches: BTreeSet<String>,
    positionals: Vec<PathBuf>,
}

impl Args {
    fn read(mut words: impl Iterator<Item = OsString>) -> Result<Self> {
        let mut result = Self {
            values: BTreeMap::new(),
            switches: BTreeSet::new(),
            positionals: Vec::new(),
        };
        while let Some(word) = words.next() {
            if word == OsStr::new("--") {
                result.positionals.extend(words.map(PathBuf::from));
                break;
            }
            let flag = word.to_str().and_then(|name| name.strip_prefix("--"));
            let Some(flag) = flag else {
                result.positionals.push(PathBuf::from(word));
                continue;
            };
            if SWITCHES.contains(&flag) {
                if !result.switches.insert(flag.to_owned()) {
                    return Err(Failure::usage(format!("duplicate --{flag}")));
                }
                continue;
            }
            if !VALUES.contains(&flag) {
                return Err(Failure::usage(format!("unknown option --{flag}")));
            }
            let value = words.next().ok_or_else(|| Failure::usage(format!("missing value for --{flag}")))?;
            if value.to_str().is_some_and(|name| name.starts_with("--")) {
                return Err(Failure::usage(format!("missing value for --{flag}")));
            }
            if result.values.insert(flag.to_owned(), value).is_some() {
                return Err(Failure::usage(format!("duplicate --{flag}")));
            }
        }
        Ok(result)
    }

    fn take_paths(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.positionals)
    }

    fn paths<const N: usize>(&mut self) -> Result<[PathBuf; N]> {
        self.take_paths().try_into().map_err(|paths: Vec<PathBuf>| {
            Failure::usage(format!("expected {N} path arguments, received {}", paths.len()))
        })
    }

    fn finish(self) -> Result<()> {
        if let Some(flag) = self.values.keys().next().or_else(|| self.switches.iter().next()) {
            return Err(Failure::usage(format!("--{flag} does not apply to this command")));
        }
        Ok(())
    }

    fn switch(&mut self, flag: &str) -> bool {
        self.switches.remove(flag)
    }

    fn text(&mut self, flag: &str) -> Result<Option<String>> {
        self.values.remove(flag).map(|value| {
            value.into_string().map_err(|_| Failure::usage(format!("--{flag} expects text")))
        }).transpose()
    }

    fn number<T: std::str::FromStr>(&mut self, flag: &str) -> Result<Option<T>> {
        self.text(flag)?.map(|value| {
            value.parse().map_err(|_| Failure::usage(format!("invalid numeric value for --{flag}: {value}")))
        }).transpose()
    }

    fn encode(&mut self, limits: Limits) -> Result<Encoding> {
        let mut options = EncodeOptions { limits, ..EncodeOptions::default() };
        let band_heights = match self.text("band-heights")? {
            Some(text) => Some(parse_band_heights(&text)?),
            None => None,
        };
        if let Some(value) = self.number("band-rows")? {
            if band_heights.is_some() {
                return Err(Failure::usage("--band-rows and --band-heights are mutually exclusive"));
            }
            options.band_rows = value;
        }
        if let Some(codec) = self.text("codec")? {
            options.compression = match codec.as_str() {
                "adaptive" => Compression::Adaptive,
                "raw" => Compression::Raw,
                "zero-runs" => Compression::ZeroRuns,
                "xor-runs" => Compression::XorRuns,
                _ => return Err(Failure::usage(format!("unrecognized codec {codec}"))),
            };
        }
        options.band_order = self.order("band-order")?;
        options.plane_order = self.order("plane-order")?;
        Ok(Encoding { options, details: self.switch("details"), stream: false, band_heights })
    }

    fn order(&mut self, flag: &str) -> Result<LayoutOrder> {
        match self.text(flag)?.as_deref() {
            None | Some("forward") => Ok(LayoutOrder::Forward),
            Some("reverse") => Ok(LayoutOrder::Reverse),
            Some(value) => Err(Failure::usage(format!("invalid --{flag} value {value}"))),
        }
    }

    fn reading(&mut self, limits: Limits) -> Result<Reading> {
        let window = self.text("window")?.as_deref().map(window).transpose()?;
        Ok(Reading { window, limits, metrics: self.switch("metrics") })
    }

    fn export(&mut self, limits: Limits) -> Result<Export> {
        let reading = self.reading(limits)?;
        let coverage = self.values.remove("coverage").map(PathBuf::from);
        let fill = self.number("fill")?;
        Ok(Export { reading, coverage, fill })
    }

    fn limits(&mut self) -> Result<Limits> {
        let limits = Limits::default();
        Ok(Limits {
            max_archive_bytes: self.number("max-archive-bytes")?.unwrap_or(limits.max_archive_bytes),
            max_directory_entries: self.number("max-directory-entries")?.unwrap_or(limits.max_directory_entries),
            max_band_bytes: self.number("max-band-bytes")?.unwrap_or(limits.max_band_bytes),
            max_input_bytes: self.number("max-input-bytes")?.unwrap_or(limits.max_input_bytes),
            max_plane_rows: self.number("max-plane-rows")?.unwrap_or(limits.max_plane_rows),
            max_row_packets: self.number("max-row-packets")?.unwrap_or(limits.max_row_packets),
            max_row_cache_bytes: self.number("max-row-cache-bytes")?.unwrap_or(limits.max_row_cache_bytes),
            max_stage_bytes: self.number("max-stage-bytes")?.unwrap_or(limits.max_stage_bytes),
            max_output_pixels: self.number("max-output-pixels")?.unwrap_or(limits.max_output_pixels),
        })
    }
}

fn window(text: &str) -> Result<Rect> {
    let invalid = || Failure::usage("window must be x,y,width,height using unsigned integers");
    let mut pieces = text.split(',');
    let mut next = || pieces.next().ok_or_else(invalid)?.parse::<u32>().map_err(|_| invalid());
    let [x, y, width, height] = [next()?, next()?, next()?, next()?];
    if pieces.next().is_some() {
        return Err(invalid());
    }
    let rect = Rect::new(x, y, width, height)?;
    Ok(rect)
}

fn parse_band_heights(text: &str) -> Result<Vec<u16>> {
    let mut heights = Vec::new();
    for piece in text.split(',') {
        let rows = piece.parse::<u16>().map_err(|_| {
            Failure::usage("band heights must be a comma-separated list of 1..=1024 row counts")
        })?;
        if !(1..=1024).contains(&rows) {
            return Err(Failure::usage("each band height must be between 1 and 1024 rows"));
        }
        heights.push(rows);
    }
    if heights.is_empty() {
        return Err(Failure::usage("--band-heights requires at least one band"));
    }
    Ok(heights)
}
