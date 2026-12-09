use std::{
    collections::HashSet,
    env, error,
    ffi::OsString,
    num,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process,
    process::Command,
};

use clap::{ColorChoice, Parser};
use regex::Regex;

use crate::{
    BenchmarkId,
    bencher::BenchMode,
    reporter::{Logger, Verbosity},
};

const DEFAULT_CACHEGRIND_WRAPPER: &[&str] = &[
    "setarch",
    "-R",
    "valgrind",
    "--tool=cachegrind",
    "--cache-sim=yes",
    #[cfg(feature = "instrumentation")]
    "--instr-at-start=no",
    "--I1=32768,8,64",
    "--D1=32768,8,64",
    "--LL=8388608,16,64",
];

fn positive_u64(raw: &str) -> Result<u64, Box<dyn error::Error + Send + Sync>> {
    let val = raw.parse::<u64>()?;
    if val == 0 {
        Err("must be a positive number".into())
    } else {
        Ok(val)
    }
}

fn f64_ratio(mut raw: &str) -> Result<f64, Box<dyn error::Error + Send + Sync>> {
    let mut scale = 1.0;
    if let Some(percent) = raw.strip_suffix('%') {
        scale = 0.01;
        raw = percent;
    }

    let val = raw.parse::<f64>()? * scale;
    if !val.is_normal() {
        return Err("must be a finite number".into());
    }
    if !(0.0..=1.0).contains(&val) {
        return Err("ratio must be between 0 and 1".into());
    }
    Ok(val)
}

#[allow(clippy::struct_excessive_bools)] // fine for command-line args
#[derive(Debug, Clone, Parser)]
pub(crate) struct BenchOptions {
    /// Whether to run benchmarks as opposed to tests.
    #[arg(long, hide = true)]
    bench: bool,
    /// Name of the bench.
    #[arg(skip)]
    pub bench_name: &'static str,

    /// Wrapper to call `cachegrind` as. Beware that changing params will likely render results not comparable.
    #[arg(
        long,
        alias = "cg",
        env = "CACHEGRIND_WRAPPER",
        value_delimiter = ':',
        default_values_t = DEFAULT_CACHEGRIND_WRAPPER.iter().copied().map(str::to_owned)
    )]
    cachegrind_wrapper: Vec<String>,
    /// Target number of instructions for the benchmark warm-up. Note that this number may not be reached
    /// for very fast benchmarks.
    #[arg(long = "warm-up", default_value_t = 1_000_000, value_name = "INSTR", value_parser = positive_u64)]
    pub warm_up_instructions: u64,
    /// Maximum number of iterations for a single benchmark.
    #[arg(long, default_value_t = 1_000, value_name = "ITER", value_parser = positive_u64)]
    pub max_iterations: u64,
    /// Base directory to put cachegrind outputs into. Will be created if absent.
    #[arg(
        long,
        value_name = "PATH",
        default_value = "target/yab",
        env = "CACHEGRIND_OUT_DIR"
    )]
    pub cachegrind_out_dir: PathBuf,
    /// Maximum number of benchmarks to run in parallel.
    #[arg(
        long,
        short = 'j',
        env = "CACHEGRIND_JOBS",
        default_value_t = NonZeroUsize::new(num_cpus::get().max(1)).unwrap()
    )]
    pub jobs: NonZeroUsize,

    /// Sets coloring of the program output.
    #[arg(long, env = "COLOR", default_value_t = ColorChoice::Auto)]
    pub color: ColorChoice,
    /// Output detailed benchmarking information.
    #[arg(long)]
    pub verbose: bool,
    /// Output only basic benchmarking information.
    #[arg(long, short = 'q', conflicts_with = "verbose")]
    pub quiet: bool,
    /// Output stats breakdown by function.
    #[arg(long)]
    pub breakdown: bool,

    /// Saves the full results as a named baseline.
    #[arg(long, visible_alias = "save", value_name = "BASELINE")]
    save_baseline: Option<String>,
    /// Compares results against the specified baseline.
    #[arg(long, short = 'B', visible_alias = "vs", value_name = "BASELINE")]
    baseline: Option<String>,
    /// Regression threshold (e.g., 0.1 or 10%). Only active with `--baseline`.
    #[arg(
        long,
        env = "CACHEGRIND_REGRESSION_THRESHOLD",
        value_name = "RATIO",
        value_parser = f64_ratio,
        default_value_t = 0.05
    )]
    threshold: f64,

    /// List all benchmarks instead of running them.
    #[arg(long, conflicts_with = "print")]
    list: bool,
    /// Prints latest benchmark results without running benchmarks. If `BASELINE` is specified, prints
    /// the specified baseline instead.
    #[arg(long, value_name = "BASELINE", conflicts_with = "list")]
    #[allow(clippy::option_option)] // necessary for clap
    print: Option<Option<String>>,

    /// Match benchmark names exactly (including `--skip`ped benchmarks), rather than interpreting them
    /// as regular expressions.
    #[arg(long)]
    exact: bool,
    /// Skip benchmarks whose names match FILTER (a regular expression). May be specified multiple times.
    /// Takes precedence over filters specified as positional arguments.
    #[arg(long, value_name = "FILTER")]
    skip: Vec<String>,
    /// Skip benchmarks whose names do not match FILTER (a regular expression). May be specified multiple times.
    #[arg(name = "FILTER")]
    filter: Vec<String>,
}

impl BenchOptions {
    pub(crate) fn report(&self, logger: &impl Logger) {
        logger.debug(&format_args!("started benchmarking with options: {self:?}"));
    }

    pub(crate) fn mode(&self) -> BenchMode {
        if self.list {
            BenchMode::List
        } else if self.print.is_some() {
            BenchMode::PrintResults
        } else if self.bench {
            BenchMode::Bench
        } else {
            BenchMode::Test
        }
    }

    pub(crate) fn styling(&self) -> anstream::ColorChoice {
        match self.color {
            ColorChoice::Always => anstream::ColorChoice::AlwaysAnsi,
            ColorChoice::Never => anstream::ColorChoice::Never,
            ColorChoice::Auto => anstream::ColorChoice::Auto,
        }
    }

    pub(crate) fn verbosity(&self) -> Verbosity {
        if self.quiet {
            Verbosity::Quiet
        } else if self.verbose {
            Verbosity::Verbose
        } else {
            Verbosity::Normal
        }
    }

    pub(crate) fn id_filter(&self) -> Result<IdFilter, regex::Error> {
        Ok(IdFilter {
            skipped: IdMatcher::new(&self.skip, self.exact)?,
            included: IdMatcher::new(&self.filter, self.exact)?,
        })
    }

    pub(crate) fn cachegrind_wrapper(&self, out_file: &Path) -> Command {
        let mut command = Command::new(&self.cachegrind_wrapper[0]);
        command.args(&self.cachegrind_wrapper[1..]);
        let mut out_file_arg = OsString::from("--cachegrind-out-file=");
        out_file_arg.push(out_file);
        command.arg(out_file_arg);
        command
    }

    pub(crate) fn save_baseline_path(&self) -> Option<PathBuf> {
        let path = self.save_baseline.as_ref()?;
        Some(self.resolve_baseline_path(path))
    }

    fn resolve_baseline_path(&self, name: &str) -> PathBuf {
        let (dir, name) = if let Some(pub_name) = name.strip_prefix("pub:") {
            (Path::new("benches").join(self.bench_name), pub_name)
        } else {
            (self.cachegrind_out_dir.join("_baselines"), name)
        };
        dir.join(format!("{name}.baseline.json"))
    }

    pub(crate) fn baseline_path(&self) -> Option<PathBuf> {
        let path = self.baseline.as_ref()?;
        Some(self.resolve_baseline_path(path))
    }

    pub(crate) fn has_print_baseline(&self) -> bool {
        matches!(&self.print, Some(Some(_)))
    }

    pub(crate) fn print_baseline_path(&self) -> Option<PathBuf> {
        let path = self.print.as_ref()?.as_ref()?;
        Some(self.resolve_baseline_path(path))
    }

    pub(crate) fn regression_threshold(&self) -> Option<f64> {
        self.baseline.is_some().then_some(self.threshold)
    }
}

#[derive(Debug, thiserror::Error)]
enum CachegrindOptionsError {
    #[error("too few args; should be used as `--cachegrind-instrument ITERS +|- ID")]
    TooFewArgs,
    #[error("failed parsing iterations (must be a positive integer): {0}")]
    Iterations(#[source] num::ParseIntError),
    #[error("failed parsing active capture (must be a non-negative integer): {0}")]
    ActiveCapture(#[source] num::ParseIntError),
    #[error("failed parsing baseline flag")]
    IsBaseline,
}

#[derive(Debug)]
pub(crate) struct CachegrindOptions {
    pub iterations: u64,
    pub is_baseline: bool,
    pub id: String,
    pub active_capture: usize,
}

impl CachegrindOptions {
    const MARKER: &'static str = "--cachegrind-instrument";

    fn new() -> Result<Option<Self>, CachegrindOptionsError> {
        Self::parse_args(env::args())
    }

    pub(crate) fn push_args(&self, command: &mut Command) {
        let is_baseline = if self.is_baseline { "+" } else { "-" };
        command.args([
            Self::MARKER,
            &self.iterations.to_string(),
            is_baseline,
            &self.id,
            &self.active_capture.to_string(),
        ]);
    }

    fn parse_args(
        mut args: impl Iterator<Item = String>,
    ) -> Result<Option<Self>, CachegrindOptionsError> {
        args.next();
        if args.next().as_deref() != Some(Self::MARKER) {
            return Ok(None);
        }

        let iterations = args.next().ok_or(CachegrindOptionsError::TooFewArgs)?;
        let iterations: u64 = iterations
            .parse()
            .map_err(CachegrindOptionsError::Iterations)?;
        let is_baseline = args.next().ok_or(CachegrindOptionsError::TooFewArgs)?;
        let is_baseline = match is_baseline.as_str() {
            "+" => true,
            "-" => false,
            _ => return Err(CachegrindOptionsError::IsBaseline),
        };
        let id = args.next().ok_or(CachegrindOptionsError::TooFewArgs)?;

        let active_capture = if let Some(raw) = args.next() {
            raw.parse::<usize>()
                .map_err(CachegrindOptionsError::ActiveCapture)?
        } else {
            0
        };

        Ok(Some(Self {
            iterations,
            is_baseline,
            id,
            active_capture,
        }))
    }
}

#[derive(Debug)]
pub(crate) struct IdFilter {
    skipped: Option<IdMatcher>,
    included: Option<IdMatcher>,
}

impl IdFilter {
    pub(crate) fn matches(&self, id: &BenchmarkId) -> bool {
        if let Some(matcher) = &self.skipped
            && matcher.matches(id)
        {
            return false;
        }

        self.included
            .as_ref()
            .is_none_or(|matcher| matcher.matches(id))
    }
}

#[derive(Debug)]
pub(crate) enum IdMatcher {
    Exact(HashSet<String>),
    Regex(Vec<Regex>),
}

impl IdMatcher {
    fn new(strings: &[String], exact: bool) -> Result<Option<Self>, regex::Error> {
        if strings.is_empty() {
            return Ok(None);
        }

        Ok(Some(if exact {
            Self::Exact(strings.iter().cloned().collect())
        } else {
            let regexes = strings
                .iter()
                .map(|re| Regex::new(re))
                .collect::<Result<_, _>>();
            Self::Regex(regexes?)
        }))
    }

    fn matches(&self, id: &BenchmarkId) -> bool {
        match self {
            Self::Exact(strings) => strings.contains(&id.to_string()),
            Self::Regex(regexes) => regexes.iter().any(|regex| regex.is_match(&id.to_string())),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Options {
    Bench(BenchOptions),
    Cachegrind(CachegrindOptions),
}

impl Options {
    pub(crate) fn new() -> Self {
        match CachegrindOptions::new() {
            Err(err) => {
                eprintln!("Failed starting instrumented binary: {err}");
                process::exit(1);
            }
            Ok(Some(options)) => return Self::Cachegrind(options),
            Ok(None) => { /* continue */ }
        }

        let options = BenchOptions::parse();
        Self::Bench(options)
    }
}

#[cfg(test)]
mod tests {
    use std::iter;

    use assert_matches::assert_matches;

    use super::*;

    #[test]
    fn parsing_cachegrind_options() {
        let options = CachegrindOptions::parse_args(iter::empty());
        assert_matches!(options, Ok(None));
        let args = ["yab", "--bench", "fib"].map(str::to_owned).into_iter();
        let options = CachegrindOptions::parse_args(args);
        assert_matches!(options, Ok(None));

        let args = ["yab", "--cachegrind-instrument", "123", "+", "fib"]
            .map(str::to_owned)
            .into_iter();
        let options = CachegrindOptions::parse_args(args)
            .unwrap()
            .expect("no options");
        assert_eq!(options.iterations, 123);
        assert!(options.is_baseline);
        assert_eq!(options.id, "fib");
    }

    #[allow(clippy::float_cmp)] // intentional
    #[test]
    fn parsing_threshold() {
        let options = BenchOptions::parse_from(["yab", "--baseline=main", "--threshold", "0.01"]);
        assert_eq!(options.threshold, 0.01);

        let options = BenchOptions::parse_from(["yab", "--baseline=main", "--threshold", "1%"]);
        assert_eq!(options.threshold, 0.01);

        let options = BenchOptions::parse_from(["yab", "--baseline=main", "--threshold", "2.5%"]);
        assert!((options.threshold - 0.025).abs() < 1e-6, "{options:?}");

        let err = BenchOptions::try_parse_from(["yab", "--baseline=main", "--threshold", "100"])
            .unwrap_err();
        assert!(
            err.to_string().contains("ratio must be between 0 and 1"),
            "{err}"
        );

        let err = BenchOptions::try_parse_from(["yab", "--baseline=main", "--threshold", "Inf"])
            .unwrap_err();
        assert!(err.to_string().contains("must be a finite number"), "{err}");
    }

    #[test]
    fn resolving_baseline_paths() {
        let mut options =
            BenchOptions::parse_from(["yab", "--baseline", "main", "--save-baseline", "pub:new"]);
        options.bench_name = "yab";

        assert_eq!(
            options.baseline_path().unwrap(),
            Path::new("target/yab/_baselines/main.baseline.json")
        );
        assert_eq!(
            options.save_baseline_path().unwrap(),
            Path::new("benches/yab/new.baseline.json")
        );
        assert!(options.print_baseline_path().is_none());

        let mut options =
            BenchOptions::parse_from(["yab", "--vs", "pub:main", "--print", "feature/alloc"]);
        options.bench_name = "yab";
        assert_eq!(
            options.baseline_path().unwrap(),
            Path::new("benches/yab/main.baseline.json")
        );
        assert_eq!(
            options.print_baseline_path().unwrap(),
            Path::new("target/yab/_baselines/feature/alloc.baseline.json")
        );
    }
}
