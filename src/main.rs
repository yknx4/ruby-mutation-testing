mod baseline;
mod cache;
mod engine;
mod options;
mod plugins;
mod process;
mod project;
mod report;
mod server;
mod shard;
mod workspace;

use anyhow::{Context, Result, bail, ensure};
use clap::CommandFactory;
use options::{CONFIG, Options};
use project::Site;
use ruby_mutation_testing::Test;
use serde_json::{Value, json};
use std::{env, fs, io::Write, path::Path, process::ExitCode};

// Format before writing so concurrent shards sharing a pipe cannot interleave
// fragments of a short line. Writes larger than PIPE_BUF may still interleave.
fn stderr_line(mut line: String) -> std::io::Result<()> {
    line.push('\n');
    std::io::stderr().write_all(line.as_bytes())
}

fn report_config(o: &Options) -> Value {
    json!({"runner":o.runner,"rails":o.rails,"coverage":o.coverage,"commit":o.commit,
        "mutate":o.mutate,"ignore":o.ignore,"exclude":o.exclude,
        "ignoredCoverage":o.ignored_coverage,
        "counterlessCoverage":o.counterless_coverage,"pr":o.pr,"diffScope":o.diff_scope})
}

fn document(o: &Options, sites: &[Site], tests: &[Test]) -> Value {
    let mut result = json!({"schemaVersion":"2.0","thresholds":{"high":o.high,"low":o.low},
        "framework":{"name":"ruby-mutation-testing","version":env!("CARGO_PKG_VERSION")},
        "config":report_config(o),"files":{},"testFiles":{}});
    if let Some(partition) = &o.partition {
        result["config"]["shard"] = json!(partition);
    }
    for site in sites {
        let file = &mut result["files"][site.path.as_ref()];
        if file.is_null() {
            *file = json!({"language":if site.path.ends_with(".erb"){"erb"}else{"ruby"},"source":site.source.as_ref(),"mutants":[]});
        }
        file["mutants"]
            .as_array_mut()
            .unwrap()
            .push(site.record.clone());
    }
    for test in tests {
        let entry = &mut result["testFiles"][&test.file];
        if entry.is_null() {
            *entry = json!({"tests":[]})
        }
        let mut definition = json!({"id":test.id,"name":test.name,
            "location":{"start":{"line":test.line,"column":1}}});
        if test.status != "passed" {
            definition["status"] = json!(test.status);
        }
        entry["tests"].as_array_mut().unwrap().push(definition);
    }
    result
}

fn root() -> Result<()> {
    let cwd = env::current_dir()?;
    for dir in cwd.ancestors() {
        if [CONFIG, "Gemfile", ".git", "config/application.rb"]
            .iter()
            .any(|f| dir.join(f).exists())
            || ["lib", "app", "test", "spec"]
                .iter()
                .filter(|f| dir.join(f).is_dir())
                .count()
                >= 2
        {
            env::set_current_dir(dir)?;
            break;
        }
    }
    Ok(())
}

fn owner_only(file: &fs::File) -> bool {
    use std::os::unix::fs::MetadataExt;
    #[cfg(target_os = "macos")]
    if !no_extended_acl(file) {
        return false;
    }
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    file.metadata()
        .is_ok_and(|m| m.uid() == uid && m.mode() & 0o077 == 0)
}

// Darwin can grant inherited access even when the file mode is 0600.
#[cfg(target_os = "macos")]
fn no_extended_acl(file: &fs::File) -> bool {
    use std::{ffi::c_void, os::fd::AsRawFd};
    unsafe extern "C" {
        fn acl_get_fd(fd: libc::c_int) -> *mut c_void;
        fn acl_free(acl: *mut c_void) -> libc::c_int;
    }
    // SAFETY: file owns the live descriptor and any returned ACL is freed once.
    unsafe {
        let acl = acl_get_fd(file.as_raw_fd());
        if acl.is_null() {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT);
        }
        acl_free(acl);
    }
    false
}

// Resolve aliases while the new file is still empty, so even previously
// dangling report symlinks and case-insensitive names resolve correctly.
fn conflicts_with_output(o: &Options, log: &Path) -> bool {
    // Writers create missing directories. Only a missing suffix of ordinary
    // names is safe to ignore: '..' or a dangling link could redirect it.
    let conflicts = |path: &Path, events: bool| {
        for part in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            match part.canonicalize() {
                Ok(dest) => return dest == log || events && part == path && log.starts_with(dest),
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        && part.file_name().is_some()
                        && !part.is_symlink() =>
                {
                    continue;
                }
                Err(_) => return true,
            }
        }
        false
    };
    let same = |path: &Path| conflicts(path, false);
    let report = |file: &Option<std::path::PathBuf>, default: &str| {
        same(file.as_deref().unwrap_or(&o.output.join(default)))
    };
    o.log_file.as_deref().is_some_and(same)
        || !o.in_place && o.temp_dir.as_deref().is_some_and(same)
        || o.reporter("json") && report(&o.json_file, "mutation.json")
        || o.reporter("html") && report(&o.html_file, "mutation.html")
        || o.reporter("event-recorder")
            && conflicts(
                o.event_dir.as_ref().unwrap_or(&o.output.join("events")),
                true,
            )
        || o.incremental
            && (same(&o.incremental_file)
                || same(&o.incremental_file.with_added_extension("journal"))
                || same(&o.output.join("project.json")))
}

fn execute() -> Result<bool> {
    let mut args: Vec<_> = env::args().skip(1).collect();
    let action = if args.first().is_some_and(|s| !s.starts_with('-')) {
        args.remove(0)
    } else {
        "run".into()
    };
    if matches!(args.first().map(String::as_str), Some("-V" | "--version")) {
        println!("ruby-mutation-testing {}", env!("CARGO_PKG_VERSION"));
        return Ok(true);
    }
    if action == "help" || args.iter().any(|s| s == "--help" || s == "-h") {
        println!(
            "ruby-mutation-testing [init|discover|run|merge REPORT...|combine REPORT...|score REPORT|recover|serve stdio|serve socket] [--config PATH] [OPTIONS]\n"
        );
        Options::command().print_long_help()?;
        return Ok(true);
    }
    root()?;
    match action.as_str() {
        "serve" => {
            tokio::runtime::Runtime::new()?.block_on(server::serve(args))?;
            return Ok(true);
        }
        "recover" => {
            ensure!(args.is_empty(), "recover takes no arguments");
            workspace::recover()?;
            return Ok(true);
        }
        "run" | "discover" | "init" | "merge" | "combine" | "score" => {}
        _ => bail!("Unknown subcommand {action}"),
    }
    let mut o = Options::parse_options(args)?;
    ensure!(
        !o.share_instrumentation || o.prepare_baseline.is_some() || o.baseline_file.is_some(),
        "--share-instrumentation requires --prepare-baseline or --baseline-file"
    );
    ensure!(
        o.baseline_resource.is_empty()
            || o.prepare_baseline.is_some()
            || o.uses_baseline() && o.shard.is_some(),
        "--baseline-resource requires --prepare-baseline or a numbered baseline run"
    );
    ensure!(
        o.shard_strategy != "cost" || o.baseline_file.is_some(),
        "--shard-strategy cost requires --baseline-file and --shard"
    );
    if o.uses_baseline() {
        ensure!(
            o.ci_baseline.is_none()
                || o.prepare_baseline.is_some()
                || matches!(o.shard.as_deref(), None | Some("1/1")),
            "Use --prepare-baseline with --ci-baseline for multiple shards"
        );
        ensure!(
            action == "run" && o.coverage == options::CoverageMode::PerTest,
            "Shared baselines require run with per-test coverage"
        );
        ensure!(
            o.baseline_file.is_none() || o.shard.is_some() || o.ids_file.is_some(),
            "--baseline-file requires --shard or --ids-file"
        );
    }
    if matches!(action.as_str(), "merge" | "combine" | "score") {
        ensure!(
            o.shard.is_none() && o.ids_file.is_none() && !o.dry_run_only,
            "{action} requires completed reports, not a new selection"
        );
        if action == "score" {
            return report::score_saved(o);
        }
        return shard::merge(&o, action == "combine");
    }
    ensure!(
        o.inputs.is_empty(),
        "Unexpected arguments. Only score, merge and combine accept report paths"
    );
    if action == "init" {
        let mut config = json!({"version":1,"coverage":"per-test","reporters":["clear-text","progress","html","json"]});
        if let Some(r) = o.runner {
            config["runner"] = json!(r)
        }
        let mut file = fs::File::create_new(CONFIG)
            .context("Cannot initialize without overwriting configuration")?;
        writeln!(file, "{}", serde_json::to_string_pretty(&config)?)?;
        println!("Created {CONFIG}. Preview changes with ruby-mutation-testing discover.");
        return Ok(true);
    }
    if let Some(path) = &o.log_file
        && let Some(dir) = path.parent()
    {
        fs::create_dir_all(dir)?
    }
    ensure!(
        !Path::new(".ruby-mutation-recovery.json").exists(),
        "Unrestored edits found. Run ruby-mutation-testing recover first."
    );
    let discovery = std::time::Instant::now();
    let mut project = project::discover(&mut o)?;
    if o.uses_baseline() {
        let present = |name| env::var(name).is_ok_and(|s| !s.trim().is_empty());
        ensure!(
            o.commit.is_some()
                && (present("GITHUB_RUN_ID") && present("GITHUB_RUN_ATTEMPT")
                    || present("RMT_RUN_ID") && present("RMT_RUN_ATTEMPT")),
            "Shared baselines require a Git commit and both a run ID and attempt (GITHUB_RUN_ID and GITHUB_RUN_ATTEMPT or RMT_RUN_ID and RMT_RUN_ATTEMPT)"
        );
    }
    // Retain global switch IDs before hash or cost partitioning.
    let common =
        (o.share_instrumentation && o.baseline_file.is_some()).then(|| project.sites.clone());
    if o.shard.is_some() || o.ids_file.is_some() || o.prepare_baseline.is_some() {
        ensure!(
            action == "discover" || o.pr.is_some() || o.allow_empty || !project.sites.is_empty(),
            "No matching mutations. Check --mutate or use --allow-empty"
        );
        shard::select(&mut o, &mut project)?;
    }
    baseline::timing(&o, "project_discovery", discovery.elapsed())?;
    if action == "discover" {
        let mut result = document(&o, &project.sites, &[]);
        result["testPaths"] = json!(project.tests);
        result["runtime"] = json!(project.runtime);
        println!("{result}");
        return Ok(true);
    }
    if let Some(path) = &o.runner_log {
        use std::os::unix::fs::OpenOptionsExt;
        let path = std::path::absolute(path)?;
        let dir = path
            .parent()
            .context("Missing runner log directory")?
            .canonicalize()?;
        ensure!(
            !dir.starts_with(fs::canonicalize(".")?),
            "--runner-log must be outside the project"
        );
        let path = dir.join(path.file_name().context("Missing runner log filename")?);
        let file = fs::OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .context("Cannot create private runner log")?;
        if !owner_only(&file) {
            fs::remove_file(path)?;
            bail!(
                "Cannot guarantee a private runner log. Choose a directory with private permissions and no inherited ACLs"
            );
        }
        if conflicts_with_output(&o, &path.canonicalize()?) {
            fs::remove_file(path)?;
            bail!("--runner-log must be distinct from other outputs");
        }
        o.runner_output = Some(file.into());
    }
    let workers = o.workers()?;
    let mut runtime = if workers == 1 {
        tokio::runtime::Builder::new_current_thread()
    } else {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        if env::var_os("TOKIO_WORKER_THREADS").is_none() {
            let cpus = std::thread::available_parallelism().map_or(1, usize::from);
            builder.worker_threads(workers.min(cpus));
        }
        builder
    };
    runtime.enable_all().build()?.block_on(async {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result=engine::run(o,project,common)=>result,
            _=tokio::signal::ctrl_c()=>bail!("Interrupted"),
            _=terminate.recv()=>bail!("Terminated"),
        }
    })
}

fn main() -> ExitCode {
    match execute() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            let _ = stderr_line(format!("ruby-mutation-testing: {e:#}"));
            ExitCode::from(2)
        }
    }
}
