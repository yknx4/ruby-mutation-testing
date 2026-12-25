//! Share verified evidence from a trusted CI run.
pub mod ci;
pub mod instrumented;
pub mod parallel;

use crate::{
    cache::update,
    options::{Level, Options},
    shard::digest,
};
use anyhow::{Context, Result, ensure};
use ruby_mutation_testing::{Test, coverage::Startup};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs,
    io::Write,
    path::Path,
    time::Duration,
};

#[derive(Deserialize)]
pub struct Original {
    #[serde(skip)]
    pub checksum: String,
    inputs: String,
    request: String,
    environment: String,
    shards: Option<u32>,
    pub tests: Vec<Test>,
    pub elapsed: Duration,
    pub startup: Startup,
    #[serde(default)]
    pub verify_startup: bool,
    pub instrumented: Option<instrumented::Verified>,
}

fn resource(name: &str, template: &str) -> bool {
    if template.matches("{shard}").count() != 1 {
        return false;
    }
    match name {
        "TEST_ENV_NUMBER" => template == "{shard}",
        "S3_BUCKET"
        | "S3_BUCKET_NAME"
        | "AWS_BUCKET"
        | "AWS_S3_BUCKET"
        | "AWS_S3_BUCKET_NAME"
        | "STORAGE_BUCKET"
        | "ACTIVE_STORAGE_BUCKET"
        | "TEST_BUCKET"
        | "TEST_OBJECT_STORE_BUCKET" => template.strip_suffix("-{shard}").is_some_and(|prefix| {
            !prefix.starts_with('-')
                && prefix.split('-').any(|part| part == "test")
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }),
        _ if name == "DATABASE_URL"
            || name.starts_with("RMT_") && name.ends_with("_DATABASE_URL") =>
        {
            // A common final slot across all database names prevents both
            // ambiguous digits and swapping shard/worker across connections.
            let path = template.split(['?', '#']).next().unwrap();
            let Some((_, db)) = path.rsplit_once('/') else {
                return false;
            };
            let db = db.strip_suffix(".sqlite3").unwrap_or(db);
            db.strip_suffix("{shard}")
                .is_some_and(|prefix| prefix.ends_with(['_', '-', '.']))
        }
        _ => {
            name == "TMPDIR"
                || [
                    "_NAMESPACE",
                    "_TMPDIR",
                    "_TMP_DIR",
                    "_CACHE_DIR",
                    "_STORAGE_ROOT",
                ]
                .iter()
                .any(|suffix| name.ends_with(suffix))
        }
    }
}

fn resource_value(
    name: &str,
    template: &str,
    slot: u32,
    total: Option<u32>,
    redis: &mut Vec<u32>,
) -> Result<String> {
    ensure!(
        name.bytes()
            .all(|c| c.is_ascii_uppercase() || c == b'_' || c.is_ascii_digit()),
        "Expected an uppercase test resource name"
    );
    let parallel_db = name == "DATABASE_URL"
        && template.matches("{parallel_tests}").count() == 1
        && template
            .split('?')
            .next()
            .and_then(|url| url.rsplit_once('/'))
            .is_some_and(|(_, db)| {
                db.strip_suffix(".sqlite3")
                    .unwrap_or(db)
                    .ends_with("{parallel_tests}")
            });
    if name == "TEST_ENV_NUMBER" && template == "{parallel_tests}" || parallel_db {
        ensure!(
            slot > 0,
            "Use --shard 1/N to prepare a parallel_tests baseline"
        );
        let number = if slot == 1 {
            String::new()
        } else {
            slot.to_string()
        };
        let value = template.replace("{parallel_tests}", &number);
        if parallel_db {
            crate::options::validate_database(&value, false)?;
        }
        return Ok(value);
    }
    let redis_db = match name {
        "REDIS_DB" | "VALKEY_DB" => Some(template),
        _ if matches!(name, "REDIS_URL" | "VALKEY_URL" | "SIDEKIQ_URL")
            || name.ends_with("_REDIS_URL")
            || name.ends_with("_VALKEY_URL") =>
        {
            let (scheme, address) = template.split_once("://").context("Expected a Redis URL")?;
            let (host, db) = address.split_once('/').context("Missing Redis database")?;
            ensure!(
                matches!(scheme, "redis" | "rediss" | "valkey" | "valkeys")
                    && !host.is_empty()
                    && !host.contains(['?', '#', '{', '}']),
                "Expected a fixed Redis endpoint"
            );
            Some(db)
        }
        _ => None,
    };
    if let Some(db) = redis_db {
        let offset = if db == "{shard}" {
            0
        } else {
            db.strip_prefix("{shard+")
                .and_then(|s| s.strip_suffix('}'))
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<u32>().ok())
                .context("Expected Redis database {shard} or {shard+N}")?
        };
        ensure!(
            total.is_some() || (redis.is_empty() && offset == 0),
            "Use --shard 1/N to prepare numbered Redis ranges"
        );
        let count = total.unwrap_or(1);
        ensure!(
            offset
                .checked_add(count)
                .is_some_and(|last| last <= i32::MAX as u32),
            "Redis database range overflow"
        );
        // Even different endpoints can be aliases for the same server.
        ensure!(
            redis.iter().all(|other| offset.abs_diff(*other) >= count),
            "Overlapping Redis database ranges"
        );
        redis.push(offset);
        return Ok(format!(
            "{}{}",
            template.strip_suffix(db).unwrap(),
            slot + offset
        ));
    }
    ensure!(
        resource(name, template),
        "Expected a supported test resource with one {{shard}} slot"
    );
    if name.contains("BUCKET") {
        ensure!(
            template
                .replace("{shard}", &total.unwrap_or(slot).to_string())
                .len()
                <= 63,
            "Test bucket name too long"
        );
    }
    Ok(template.replace("{shard}", &slot.to_string()))
}

pub fn environment(resources: &[String], slot: u32, total: Option<u32>) -> Result<String> {
    let mut redis = Vec::new();
    let mut variables = env::vars_os().collect::<BTreeMap<_, _>>();
    for entry in resources {
        let (name, template) = entry
            .split_once('=')
            .context("Expected --baseline-resource NAME=TEMPLATE")?;
        let expected = resource_value(name, template, slot, total, &mut redis)?;
        ensure!(
            variables.remove(std::ffi::OsStr::new(name)).as_deref()
                == Some(std::ffi::OsStr::new(&expected)),
            "Missing, duplicate or incorrect {name} for baseline slot {slot}"
        );
    }
    // The verified templates are part of the hard input fingerprint. Every
    // other environment difference requires an independent original run.
    let mut hash = Sha256::new();
    for (name, value) in variables {
        update(&mut hash, "key", name.as_encoded_bytes());
        update(&mut hash, "value", value.as_encoded_bytes());
    }
    Ok(format!("{:x}", hash.finalize()))
}

// Use the current runner's filtered identities and order. SimpleCov locations
// alone cannot distinguish multiple consumers of a shared definition. RSpec
// may only generate a description while the example runs, so ignore names.
fn selected(discovery: Vec<Test>, mut recorded: HashMap<String, Test>) -> Result<Vec<Test>> {
    ensure!(discovery.len() == recorded.len(), "selection");
    let mut tests = Vec::with_capacity(discovery.len());
    for test in discovery {
        let saved = recorded.remove(&test.id).context("selection")?;
        ensure!(
            saved.file == test.file
                && saved.line == test.line
                && (test.status == "excluded") == (saved.status == "excluded"),
            "selection"
        );
        tests.push(saved);
    }
    ensure!(tests.iter().any(|t| t.status == "passed"), "outcomes");
    Ok(tests)
}

pub type Evidence = (Vec<Test>, Duration, Startup);

fn combine(
    sources: &HashSet<&str>,
    discovery: Vec<Test>,
    passes: impl Iterator<Item = Result<Evidence>>,
) -> Result<Evidence> {
    let mut startup: Option<Startup> = None;
    let mut recorded = HashMap::new();
    let mut duration = 0u64;
    for pass in passes {
        let (tests, elapsed, boot) = pass?;
        if let Some(first) = &startup {
            ensure!(
                sources.iter().all(|path| first.agrees(&boot, path)),
                "startup"
            );
        } else {
            startup = Some(boot);
        }
        let mut examples = 0u64;
        for test in tests {
            ensure!(
                matches!(test.status.as_str(), "passed" | "skipped" | "excluded"),
                "outcomes"
            );
            examples = examples.checked_add(test.duration_ms).context("timings")?;
            ensure!(
                recorded.insert(test.id.clone(), test).is_none(),
                "duplicate"
            );
        }
        // Disjoint files and group hooks contribute to the serial deadline.
        // The overlap in worker boot costs cannot be separated from those hooks.
        duration = duration
            .checked_add(examples.max(elapsed.as_millis() as u64))
            .context("timings")?;
    }
    let elapsed = Duration::from_millis(duration);
    Ok((
        selected(discovery, recorded)?,
        elapsed,
        startup.context("startup")?,
    ))
}

pub fn save(
    o: &Options,
    path: &Path,
    request: &Value,
    (tests, elapsed, startup): (&[Test], Duration, &Startup),
    verify_startup: bool,
    instrumented: Option<&instrumented::Verified>,
) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let root = env::current_dir()?;
    if let Ok(relative) = dir.canonicalize()?.strip_prefix(&root) {
        ensure!(
            relative.starts_with("reports") || relative.starts_with("tmp"),
            "Save baseline evidence under reports/, tmp/ or outside the checkout"
        );
    }
    let mut original = json!({"inputs":o.baseline_key.as_ref().context("Missing baseline inputs")?,
        "request":digest(request)?, "environment":o.baseline_environment, "shards":o.baseline_shards, "tests":tests,
        "elapsed":elapsed, "startup":startup,"verify_startup":verify_startup});
    if let Some(verified) = instrumented {
        original["instrumented"] = serde_json::to_value(verified)?;
    }
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(
        &mut file,
        &json!({"sha256":digest(&original)?, "original":original}),
    )?;
    file.flush()?;
    file.persist_noclobber(path)
        .with_context(|| format!("Cannot create new baseline {}", path.display()))?;
    Ok(())
}

pub fn load(o: &Options) -> Result<Option<Original>> {
    let Some(path) = &o.baseline_file else {
        return Ok(None);
    };
    ensure!(
        !crate::conflicts_with_output(
            o,
            &path
                .canonicalize()
                .with_context(|| path.display().to_string())?
        ),
        "--baseline-file must be distinct from report and log outputs"
    );
    let mut data: Value =
        serde_json::from_slice(&fs::read(path).with_context(|| path.display().to_string())?)
            .context("Invalid original baseline")?;
    let original = data
        .get_mut("original")
        .context("Missing original baseline")?
        .take();
    let checksum = digest(&original)?;
    ensure!(
        original.is_object() && data["sha256"] == checksum,
        "Invalid original baseline checksum"
    );
    let mut original: Original = serde_json::from_value(original)?;
    original.checksum = checksum;
    ensure!(
        original.shards.is_none() || original.shards == o.baseline_shards,
        "Baseline shard count differs from preparation"
    );
    ensure!(
        Some(&original.inputs) == o.baseline_key.as_ref(),
        "Stale baseline or incompatible run, settings, source, tests or coverage"
    );
    ensure!(
        original.tests.iter().any(|t| t.status == "passed")
            && original
                .tests
                .iter()
                .all(|t| matches!(t.status.as_str(), "passed" | "skipped" | "excluded")),
        "Invalid original test outcomes"
    );
    Ok(Some(original))
}

impl Original {
    pub fn for_request(self, o: &Options, request: &Value) -> Result<Option<Self>> {
        let (reuse, status) = if self.request != digest(request)? {
            (false, "reuse=local reason=selection")
        } else if Some(&self.environment) != o.baseline_environment.as_ref() {
            (false, "reuse=local reason=environment")
        } else {
            (true, "reuse=shared")
        };
        log(o, status)?;
        Ok(reuse.then_some(self))
    }
}

pub fn timing(o: &Options, phase: &str, elapsed: Duration) -> Result<()> {
    if o.ci_baseline.is_some() {
        log(o, &format!("{phase}_ms={}", elapsed.as_millis()))?;
    }
    Ok(())
}

pub fn log(o: &Options, status: &str) -> Result<()> {
    if !o.quiet && o.reporter("progress-compact") {
        crate::stderr_line(format!(
            "shard {} phase=baseline {status}",
            o.shard.as_deref().unwrap_or("1/1")
        ))?;
        Ok(())
    } else {
        o.log(Level::Info, &format!("Original baseline {status}"))
    }
}

#[test]
fn only_resource_slots_can_vary() {
    assert!(resource(
        "RMT_DATABASE_URL",
        "postgresql://localhost/test_{worker}_{shard}"
    ));
    assert!(resource("TMPDIR", "/tmp/test-{shard}"));
    for (name, template) in [
        ("RUBYOPT", "-r{shard}"),
        ("CACHE_NAMESPACE", "fixed"),
        ("TEST_ENV_NUMBER", "{shard}{shard}"),
        ("RMT_DATABASE_URL", "postgresql://host{shard}/test_{worker}"),
        ("RMT_DATABASE_URL", "postgresql://host/test_{worker}{shard}"),
        (
            "RMT_DATABASE_URL",
            "postgresql://host/test_{shard}1{worker}",
        ),
        (
            "RMT_DATABASE_URL",
            "postgresql://host/test_{worker}1{shard}",
        ),
        (
            "RMT_DATABASE_URL",
            "postgresql://host/test_{shard}_{worker}",
        ),
        ("bad_REDIS_URL", "redis://host/{shard}"),
        ("REDIS_URL", "redis://host:{shard}/1"),
        ("REDIS_URL", "redis://host/1?slot={shard}"),
        ("REDIS_URL", "redis://host/{shard}?db=0"),
    ] {
        assert!(
            resource_value(name, template, 1, Some(64), &mut Vec::new()).is_err(),
            "{name}"
        );
    }
}

#[test]
fn isolated_resources_cover_every_slot_without_overlap() -> Result<()> {
    let mut offsets = Vec::new();
    for (name, template, slot, expected) in [
        ("TEST_ENV_NUMBER", "{parallel_tests}", 1, ""),
        ("TEST_ENV_NUMBER", "{parallel_tests}", 2, "2"),
        (
            "DATABASE_URL",
            "postgresql://localhost/shop_test{parallel_tests}",
            1,
            "postgresql://localhost/shop_test",
        ),
        (
            "DATABASE_URL",
            "postgresql://localhost/shop_test{parallel_tests}",
            2,
            "postgresql://localhost/shop_test2",
        ),
        (
            "QUEUE_REDIS_URL",
            "redis://localhost:6379/{shard+1}",
            64,
            "redis://localhost:6379/65",
        ),
        (
            "CACHE_REDIS_URL",
            "redis://localhost:6379/{shard+65}",
            1,
            "redis://localhost:6379/66",
        ),
        ("S3_BUCKET", "local-test-{shard}", 64, "local-test-64"),
    ] {
        assert_eq!(
            resource_value(name, template, slot, Some(64), &mut offsets)?,
            expected
        );
    }
    for (name, template) in [
        (
            "DATABASE_URL",
            "postgresql://host{parallel_tests}/shop_test",
        ),
        (
            "DATABASE_URL",
            "postgresql://host/production{parallel_tests}",
        ),
        (
            "DATABASE_URL",
            "postgresql://host/shop_test?pool={parallel_tests}",
        ),
        ("REDIS_DB", "{shard+64}"),
        ("REDIS_DB", "{shard+4294967295}"),
        ("REDIS_DB", "{shard+-1}"),
        ("S3_BUCKET", "production-{shard}"),
        ("AWS_BUCKET", "production-{shard}"),
        ("SIDEKIQ_URL", "redis://host{shard+1}/0"),
        ("CACHE_REDIS_URL", "redis://host{shard+1}/0"),
    ] {
        assert!(resource_value(name, template, 1, Some(64), &mut offsets).is_err());
    }
    Ok(())
}
