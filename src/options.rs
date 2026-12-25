use anyhow::{Context, Result, bail, ensure};
use clap::{CommandFactory, Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CoverageMode {
    PerTest,
    All,
    Off,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum IgnoredCoverage {
    Strict,
    Fallback,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CounterlessCoverage {
    Full,
    Enclosing,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffScope {
    Lines,
    Files,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum, Serialize)]
pub enum Static {
    Run,
    Ignore,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum, Serialize)]
pub enum Preload {
    Auto,
    Off,
    Required,
}

#[derive(Clone, Copy, Debug, Default, PartialOrd, Ord, PartialEq, Eq, ValueEnum, Serialize)]
pub enum Level {
    Off,
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

#[derive(Clone, Debug, Parser, Serialize)]
#[command(
    name = "ruby-mutation-testing run",
    about = "Run isolated Ruby mutations. Use discover to inspect the candidate edits."
)]
pub struct Options {
    /// Ordered include/exclude globs or path:start[:column]-end[:column]
    #[arg(short = 'm', long, value_delimiter = ',')]
    pub mutate: Vec<String>,
    /// Select test files independently of the source selection
    #[arg(short = 't', long, value_delimiter = ',')]
    pub tests: Vec<String>,
    /// Omit an exact runner ID, e.g. rspec:spec/age_spec.rb[1:2] or minitest:AgeTest#test_age
    #[arg(long, value_name = "ID")]
    pub exclude_test: Vec<String>,
    /// Omit RSpec examples with a truthy metadata tag, including inherited tags
    #[arg(long, value_name = "TAG")]
    pub exclude_tag: Vec<String>,
    #[arg(long,value_parser=["rspec","minitest"])]
    pub runner: Option<String>,
    /// Select edits touching the diff from the merge base of this ref
    #[arg(long)]
    pub pr: Option<String>,
    #[arg(skip)]
    #[serde(skip)]
    pub commit: Option<String>,
    /// Select changed lines or all eligible edits in changed files
    #[arg(long, value_enum, default_value = "lines", requires = "pr")]
    pub diff_scope: DiffScope,
    /// Select partition I/N of the discovered mutation IDs, numbered from 1
    #[arg(long, value_name = "I/N", conflicts_with = "ids_file")]
    pub shard: Option<String>,
    /// Balance numbered shards by ID or by saved per-test durations
    #[arg(long, value_parser = ["hash", "cost"], default_value = "hash", requires = "shard")]
    pub shard_strategy: String,
    /// Select IDs from a UTF-8 file, one per line
    #[arg(long)]
    pub ids_file: Option<PathBuf>,
    #[arg(skip)]
    #[serde(skip)]
    pub partition: Option<crate::shard::Partition>,
    /// JSON reports for score, merge or combine
    #[arg(value_name = "REPORT")]
    pub inputs: Vec<PathBuf>,
    #[arg(long, value_enum, default_value = "per-test")]
    pub coverage: CoverageMode,
    /// Select tests conservatively for explicitly ignored SimpleCov lines
    #[arg(long, value_enum, default_value = "strict")]
    pub ignored_coverage: IgnoredCoverage,
    /// Select tests for lines without a Ruby counter from the full suite or the enclosing statement
    #[arg(long, value_enum, default_value = "full")]
    pub counterless_coverage: CounterlessCoverage,
    /// Reuse public SimpleCov coverage.json for the exact tested commit
    #[arg(long)]
    pub coverage_file: Option<PathBuf>,
    #[arg(long)]
    pub coverage_manifest: Option<PathBuf>,
    /// Verify one common disabled switch plan across numbered baseline shards
    #[arg(long, requires = "shard")]
    pub share_instrumentation: bool,
    /// Maximum isolated processes for each pass during preparation
    #[arg(long, requires = "prepare_baseline", value_parser=clap::value_parser!(u32).range(1..=1024))]
    pub baseline_workers: Option<u32>,
    /// Use verified CI results directly for one shard, or during shared preparation
    #[arg(long, value_name="FILE", requires_all=["coverage_file","coverage_manifest"], conflicts_with_all=["baseline_file","ids_file","dry_run_only","in_place"])]
    pub ci_baseline: Option<PathBuf>,
    /// Run the original selection once and save evidence for sibling shards
    #[arg(long, value_name="FILE", requires="coverage_file", conflicts_with_all=["baseline_file","ids_file","dry_run_only","in_place"])]
    pub prepare_baseline: Option<PathBuf>,
    /// Reuse verified original results from --prepare-baseline in this run
    #[arg(
        long,
        value_name = "FILE",
        requires = "coverage_file",
        conflicts_with = "in_place"
    )]
    pub baseline_file: Option<PathBuf>,
    /// Verify an isolated test resource against slot 0 or the numbered shard
    #[arg(long, value_name = "NAME=TEMPLATE")]
    #[serde(skip)]
    pub baseline_resource: Vec<String>,
    #[arg(skip)]
    #[serde(skip)]
    pub baseline_key: Option<String>,
    #[arg(skip)]
    #[serde(skip)]
    pub baseline_environment: Option<String>,
    #[arg(skip)]
    #[serde(skip)]
    pub baseline_shards: Option<u32>,
    /// Required if load-time changes are found
    #[arg(long = "static", value_enum)]
    pub static_policy: Option<Static>,
    #[arg(short = 'c', long, default_value = "100%")]
    pub concurrency: String,
    #[arg(long, value_enum, default_value = "auto")]
    pub preload: Preload,
    /// Named Rails PostgreSQL test connections to verify and share read-only
    #[arg(long, value_delimiter = ',')]
    pub shared_read_only: Vec<String>,
    #[arg(skip)]
    #[serde(skip)]
    pub database_urls: BTreeMap<String, String>,
    #[arg(long, default_value_t = 0)]
    pub max_worker_reuse: usize,
    #[arg(long, default_value_t = 1)]
    pub retries: usize,
    #[arg(long, default_value_t = 1.5)]
    pub timeout_factor: f64,
    #[arg(long, default_value_t = 5000)]
    pub timeout_ms: u64,
    /// Scale per-test timeouts by selected examples and overhead, with this minimum in ms
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub selected_timeout_floor_ms: Option<u64>,
    /// Limit each mutation example independently (auto uses 1.5 × slowest baseline + 5000 ms)
    #[arg(long, value_name = "auto|MS", value_parser = example_timeout)]
    pub example_timeout_ms: Option<u64>,
    #[arg(long, default_value_t = 300)]
    pub baseline_timeout: u64,
    #[arg(long)]
    pub dry_run_only: bool,
    #[arg(long)]
    pub no_bail: bool,
    /// Try faster tests first during fail-fast mutations
    #[arg(long)]
    pub fast_first: bool,
    #[arg(long)]
    pub allow_empty: bool,
    #[arg(long)]
    pub incremental: bool,
    #[arg(long, default_value = "reports/mutation/incremental.json")]
    pub incremental_file: PathBuf,
    #[arg(long)]
    pub force: bool,
    #[arg(long, value_delimiter = ',')]
    pub exclude: Vec<String>,
    #[arg(long, value_delimiter = ',')]
    pub ignore: Vec<String>,
    #[arg(long, default_value = "reports/mutation")]
    pub output: PathBuf,
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "clear-text,progress,html"
    )]
    pub reporters: Vec<String>,
    /// Seconds between progress-compact heartbeats
    #[arg(long, default_value = "60", value_name = "SECONDS")]
    pub progress_interval: std::num::NonZeroU32,
    #[arg(skip)]
    #[serde(skip)]
    pub compact: Option<std::sync::Arc<std::sync::Mutex<crate::report::Compact>>>,
    #[arg(long)]
    pub json_file: Option<PathBuf>,
    #[arg(long)]
    pub html_file: Option<PathBuf>,
    #[arg(long)]
    pub event_dir: Option<PathBuf>,
    #[arg(long, default_value_t = 80)]
    pub high: u8,
    #[arg(long, default_value_t = 60)]
    pub low: u8,
    #[arg(short = 'b', long)]
    pub threshold: Option<f64>,
    /// Minimum score for edits touching changed lines, independent of the overall threshold
    #[arg(long)]
    pub changed_threshold: Option<f64>,
    /// Compare changed lines to this merge base without narrowing the run (defaults to --pr)
    #[arg(long, requires = "changed_threshold", value_name = "REF")]
    pub changed_base: Option<String>,
    #[arg(long)]
    pub dashboard_project: Option<String>,
    #[arg(long)]
    pub dashboard_version: Option<String>,
    #[arg(long)]
    pub dashboard_module: Option<String>,
    #[arg(
        long,
        default_value = "https://dashboard.stryker-mutator.io/api/reports"
    )]
    pub dashboard_url: String,
    #[arg(long)]
    pub score_only: bool,
    #[arg(long)]
    pub in_place: bool,
    #[arg(long)]
    pub temp_dir: Option<PathBuf>,
    #[arg(long)]
    pub keep_temp: bool,
    #[arg(long)]
    pub build_command: Option<String>,
    /// Run configured validation commands in the sandbox before testing
    #[arg(long)]
    pub checker: Vec<String>,
    /// Ruby files implementing the extension hooks
    #[arg(long)]
    pub plugin: Vec<PathBuf>,
    #[arg(long)]
    pub append_plugin: Vec<PathBuf>,
    #[arg(long)]
    pub ruby_arg: Vec<String>,
    #[arg(long)]
    pub log_file: Option<PathBuf>,
    /// Write sensitive runner stdout and stderr to a NEW file outside the project
    #[arg(long, value_name = "PATH")]
    #[serde(skip)]
    pub runner_log: Option<PathBuf>,
    #[arg(skip)]
    #[serde(skip)]
    pub runner_output: Option<std::sync::Arc<fs::File>>,
    #[arg(long, value_enum, default_value = "info")]
    pub log_level: Level,
    #[arg(long, value_enum, default_value = "info")]
    pub file_log_level: Level,
    #[arg(long)]
    pub verbose: bool,
    #[arg(long)]
    pub quiet: bool,
    #[arg(long)]
    pub no_color: bool,
    #[arg(long)]
    pub emojis: bool,
    #[arg(long)]
    pub log_tests: bool,
    #[arg(long, default_value_t = 10)]
    pub max_tests_to_log: usize,
    #[arg(long)]
    pub skip_full: bool,
    #[arg(long)]
    pub hide_mutants: bool,
    #[arg(long)]
    pub hide_tests: bool,
    #[arg(long)]
    pub hide_score_table: bool,
    #[arg(long)]
    pub no_warnings: bool,
    #[arg(long)]
    pub rails: bool,
    #[arg(skip)]
    #[serde(skip)]
    pub cover_views: bool,
}

pub const CONFIG: &str = ".ruby-mutation.json";
impl Options {
    pub fn parse_options(mut args: Vec<String>) -> Result<Self> {
        let config = if let Some(i) = args.iter().position(|a| a.starts_with("--config=")) {
            Some(args.remove(i)["--config=".len()..].to_string())
        } else if let Some(i) = args.iter().position(|a| a == "--config") {
            ensure!(i + 1 < args.len(), "--config requires a path");
            let path = args.remove(i + 1);
            args.remove(i);
            Some(path)
        } else {
            Path::new(CONFIG).is_file().then(|| CONFIG.to_owned())
        };
        let mut defaults = vec!["ruby-mutation-testing".to_string()];
        if let Some(path) = config {
            let mut cfg: serde_json::Map<String, serde_json::Value> =
                serde_json::from_slice(&fs::read(&path).with_context(|| path.clone())?)?;
            if let Some(schema) = cfg.remove("version") {
                ensure!(schema == 1, "Expected configuration version 1");
            }
            if let Some(dashboard) = cfg.remove("dashboard") {
                for (name, value) in dashboard
                    .as_object()
                    .context("dashboard must be an object")?
                {
                    let key = match name.as_str() {
                        "score_only" | "score-only" => "score-only".to_string(),
                        _ => format!("dashboard-{name}"),
                    };
                    ensure!(
                        cfg.insert(key.clone(), value.clone()).is_none(),
                        "duplicate setting {key}"
                    );
                }
            }
            let command = Self::command();
            for (key, val) in cfg {
                let name = key.replace('_', "-");
                ensure!(
                    name != "runner-log",
                    "--runner-log requires explicit CLI opt-in"
                );
                let opt = command
                    .get_arguments()
                    .find(|o| o.get_long() == Some(&name))
                    .with_context(|| format!("unknown option {key}"))?;
                let flag = format!("--{name}");
                if args.iter().any(|a| {
                    a == &flag
                        || a.starts_with(&format!("{flag}="))
                        || opt
                            .get_short()
                            .is_some_and(|c| a.starts_with(&format!("-{c}")))
                }) {
                    continue;
                }
                if val.as_array().is_some_and(Vec::is_empty) {
                    ensure!(
                        matches!(opt.get_action(), clap::ArgAction::Append),
                        "expected a scalar for {key}"
                    );
                    match name.as_str() {
                        "tests" | "mutate" => defaults.push(format!("{flag}=!**/*")),
                        "reporters" => defaults.push("--reporters=".into()),
                        _ => (),
                    }
                } else if opt.get_action().takes_values() {
                    for v in val
                        .as_array()
                        .map_or(std::slice::from_ref(&val), Vec::as_slice)
                    {
                        ensure!(v.is_string() || v.is_number(), "invalid value for {key}");
                        defaults.push(format!(
                            "{flag}={}",
                            v.as_str()
                                .map(String::from)
                                .unwrap_or_else(|| v.to_string())
                        ))
                    }
                } else {
                    ensure!(val.is_boolean(), "expected true or false for {key}");
                    if val == true {
                        defaults.push(flag)
                    }
                }
            }
        }
        defaults.extend(args);
        let mut o = Self::try_parse_from(defaults)?;
        if o.reporters == [""] {
            o.reporters.clear()
        }
        for list in [&mut o.mutate, &mut o.tests] {
            if *list == [""] {
                *list = vec!["!**/*".into()]
            }
        }
        for list in [
            &mut o.exclude,
            &mut o.exclude_test,
            &mut o.exclude_tag,
            &mut o.ignore,
            &mut o.checker,
            &mut o.ruby_arg,
        ] {
            if *list == [""] {
                list.clear()
            }
        }
        if o.plugin == [PathBuf::new()] {
            o.plugin.clear()
        }
        if o.log_level >= Level::Debug {
            o.verbose = true
        }
        if o.log_level < Level::Warn {
            o.no_warnings = true
        }
        if o.log_level == Level::Off {
            o.quiet = true
        }
        o.rails |= Path::new("config/application.rb").exists()
            || Path::new("config/environment.rb").exists();
        ensure!(
            o.rails || o.shared_read_only.is_empty(),
            "--shared-read-only requires Rails"
        );
        o.shared_read_only.sort();
        let valid_name = regex::Regex::new(r"^[a-z][a-z0-9_]*$")?;
        for (i, name) in o.shared_read_only.iter().enumerate() {
            ensure!(
                name != "primary" && valid_name.is_match(name),
                "Expected a non-primary database name for --shared-read-only"
            );
            ensure!(
                i == 0 || &o.shared_read_only[i - 1] != name,
                "Duplicate --shared-read-only database"
            );
        }
        let postgres_user = regex::Regex::new(r"^postgres(?:ql)?://[^:/@?#\s]+(?::[^/@?#\s]*)?@")?;
        let mut shared = BTreeSet::new();
        let mut database_names = Vec::new();
        let named = regex::Regex::new(r"^RMT_([A-Z][A-Z0-9_]*)_DATABASE_URL$")?;
        for (key, value) in std::env::vars_os() {
            let key = key.to_str().unwrap_or_default();
            let name = if key == "RMT_DATABASE_URL" {
                "primary"
            } else if let Some(groups) = named.captures(key) {
                let name = groups.get(1).unwrap().as_str();
                ensure!(name != "PRIMARY", "Use RMT_DATABASE_URL for primary");
                ensure!(
                    name != "RMT" && !name.starts_with("RMT_"),
                    "{key} conflicts with the RMT environment"
                );
                name
            } else {
                continue;
            };
            let url = value
                .into_string()
                .map_err(|_| anyhow::anyhow!("{key} must be UTF-8"))?;
            let name = name.to_ascii_lowercase();
            if o.shared_read_only.contains(&name) {
                let database =
                    validate_database(&url, false).with_context(|| format!("Invalid {key}"))?;
                ensure!(
                    !url.contains("{worker}") && postgres_user.is_match(&url),
                    "{key} requires a fixed PostgreSQL test URL with an explicit username"
                );
                shared.insert(database.to_ascii_lowercase());
            } else {
                let database = validate_database(&url, true)
                    .with_context(|| format!("Invalid {key} template"))?;
                database_names.push(database.to_ascii_lowercase());
            }
            o.database_urls.insert(name, url);
        }
        ensure!(
            o.database_urls.is_empty() || o.database_urls.contains_key("primary"),
            "Named databases require RMT_DATABASE_URL"
        );
        for name in &o.shared_read_only {
            ensure!(
                o.database_urls.contains_key(name) || o.rails_slots(),
                "Missing RMT_{}_DATABASE_URL for --shared-read-only",
                name.to_ascii_uppercase()
            );
        }
        if o.database_urls.is_empty()
            && let Some(db) = std::env::var_os("DATABASE_URL")
        {
            validate_database(db.to_str().context("DATABASE_URL must be UTF-8")?, false)?;
        }
        ensure!(
            o.low <= o.high
                && o.high <= 100
                && [o.threshold, o.changed_threshold]
                    .into_iter()
                    .flatten()
                    .all(|v| (0.0..=100.0).contains(&v)),
            "thresholds must be ordered percentages"
        );
        ensure!(
            o.changed_threshold.is_none() || o.changed_base.is_some() || o.pr.is_some(),
            "--changed-threshold requires --changed-base or --pr"
        );
        ensure!(
            (0.0..=1000.).contains(&o.timeout_factor) && o.timeout_ms > 0 && o.baseline_timeout > 0,
            "invalid timeout"
        );
        ensure!(
            o.coverage_manifest.is_none() || o.coverage_file.is_some(),
            "--coverage-manifest requires --coverage-file"
        );
        ensure!(
            o.coverage_file.is_none() || o.coverage != CoverageMode::Off,
            "--coverage-file conflicts with --coverage off"
        );
        ensure!(
            !o.in_place || o.preload != Preload::Required,
            "in-place runs need isolated processes"
        );
        if o.preload == Preload::Required && !cfg!(target_os = "linux") {
            bail!("preloading requires Linux")
        }
        for name in &o.reporters {
            ensure!(
                matches!(
                    name.as_str(),
                    "progress"
                        | "progress-append-only"
                        | "progress-compact"
                        | "clear-text"
                        | "dots"
                        | "html"
                        | "json"
                        | "event-recorder"
                        | "dashboard"
                ),
                "unknown reporter {name}"
            );
        }
        if o.reporter("progress-compact") {
            if !o.verbose && o.log_level == Level::Info {
                o.log_level = Level::Warn;
            }
            o.reporters.retain(|name| {
                !matches!(name.as_str(), "progress" | "progress-append-only" | "dots")
            });
        }
        o.plugin.append(&mut o.append_plugin);
        let workers = o.workers()?.max(o.baseline_workers.unwrap_or(1) as usize);
        if o.database_urls.len() > 1 {
            let mut owners = BTreeMap::new();
            for worker in 0..=workers {
                for template in &database_names {
                    let database = template.replace("{worker}", &worker.to_string());
                    ensure!(
                        !shared.contains(&database),
                        "Shared database overlaps writable worker {worker}"
                    );
                    if let Some(previous) = owners.insert(database, worker) {
                        ensure!(
                            previous == worker,
                            "Database templates overlap for workers {previous} and {worker}"
                        );
                    }
                }
            }
        }
        Ok(o)
    }

    pub fn workers(&self) -> Result<usize> {
        let cpu = std::thread::available_parallelism().map_or(1, usize::from);
        let count = if let Some(p) = self.concurrency.strip_suffix('%') {
            let percent: usize = p.parse()?;
            ensure!(
                (1..=100).contains(&percent),
                "concurrency percentage must be 1..100"
            );
            (cpu * percent / 100).max(1)
        } else {
            self.concurrency.parse()?
        };
        ensure!((1..=1024).contains(&count), "invalid worker count");
        Ok(if self.in_place || self.fixed_database() {
            1
        } else {
            count
        })
    }

    pub fn uses_baseline(&self) -> bool {
        self.prepare_baseline.is_some()
            || self.baseline_file.is_some()
            || self.ci_baseline.is_some()
    }

    pub fn rails_slots(&self) -> bool {
        self.rails
            && self.database_urls.is_empty()
            && self.shard.is_some()
            && self.uses_baseline()
            && self
                .baseline_resource
                .iter()
                .any(|v| v.starts_with("TEST_ENV_NUMBER=") || v.starts_with("DATABASE_URL="))
            && Path::new("config/database.yml").is_file()
    }

    pub fn fixed_database(&self) -> bool {
        self.database_urls.is_empty()
            && (Path::new("config/database.yml").exists()
                || std::env::var_os("DATABASE_URL").is_some())
    }
    pub fn log(&self, level: Level, message: &str) -> Result<()> {
        use std::io::Write;
        if self.log_level >= level && !self.quiet && (level != Level::Warn || !self.no_warnings) {
            if self.compact.is_some() {
                crate::stderr_line(format!(
                    "shard {} {message}",
                    self.shard.as_deref().unwrap_or("1/1")
                ))?;
            } else {
                crate::stderr_line(message.to_owned())?;
            }
        }
        if let Some(path) = &self.log_file
            && self.file_log_level >= level
        {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            file.write_all(format!("{level:?} {message}\n").as_bytes())?;
        }
        Ok(())
    }
    pub fn reporter(&self, name: &str) -> bool {
        self.reporters.iter().any(|s| s == name)
    }
}

// Zero is reserved internally for auto and rejected as an explicit limit.
fn example_timeout(value: &str) -> Result<u64> {
    if value == "auto" {
        return Ok(0);
    }
    Ok(value
        .parse::<std::num::NonZeroU64>()
        .context("expected auto or positive milliseconds")?
        .get())
}

// Query options and credentials cannot establish database isolation.
pub(crate) fn validate_database(url: &str, workers: bool) -> Result<&str> {
    ensure!(
        !url.contains('#'),
        "DATABASE_URL must not contain a URI fragment"
    );
    let (scheme, address) = url
        .split_once("://")
        .context("Expected a test database URL")?;
    ensure!(
        matches!(
            scheme,
            "postgres" | "postgresql" | "mysql" | "mysql2" | "trilogy" | "sqlite3"
        ),
        "Unsupported database scheme"
    );
    let (address, query) = address.split_once('?').unwrap_or((address, ""));
    let (_, path) = address
        .split_once('/')
        .context("Missing test database name")?;
    let name = if scheme == "sqlite3" {
        path.rsplit('/').next().unwrap_or_default()
    } else {
        path
    };
    let resolved = name.replace("{worker}", "1");
    let test_name = regex::Regex::new(r"(^|[_.-])test([_.-]|[0-9]|$)")?;
    ensure!(
        test_name.is_match(&resolved)
            && resolved.len() <= 63
            && resolved
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            && query.split('&').all(|pair| matches!(
                pair.split('=').next(),
                Some(
                    "" | "pool"
                        | "timeout"
                        | "encoding"
                        | "sslmode"
                        | "connect_timeout"
                        | "application_name"
                )
            )),
        "DATABASE_URL must select a named test database without database overrides"
    );
    if workers {
        ensure!(
            name.contains("{worker}")
                && url.matches("{worker}").count() == 1
                && resolved.len() <= 60,
            "RMT_DATABASE_URL must include {{worker}} in the test database name"
        );
    }
    Ok(name)
}
#[test]
fn database_name_must_establish_isolation() {
    for url in [
        "postgresql://test@localhost/shared?application_name=worker{worker}",
        "postgresql://host/test?application_name={worker}",
        "mysql2://host/contest{worker}",
        "postgresql://host/test_{worker}?dbname=shared",
        "sqlite3:///tmp/shared.sqlite3#/shop_test_{worker}.sqlite3",
    ] {
        assert!(validate_database(url, true).is_err());
    }
    assert!(validate_database("sqlite3:///tmp/shared#/shop_test.sqlite3", false).is_err());
    assert!(validate_database("postgresql://user:p%23ss@host/shop_test_{worker}", true).is_ok());
    assert!(validate_database("postgresql://host/production", false).is_err());
    assert!(validate_database("postgresql://host/shop_test_{worker}?pool=5", true).is_ok());
    assert!(validate_database("sqlite3:///tmp/shop_test.sqlite3", false).is_ok());
}
