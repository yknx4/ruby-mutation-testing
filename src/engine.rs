use crate::{
    baseline::instrumented::{Plan, Verified, take_outside},
    document,
    options::{
        CounterlessCoverage, CoverageMode, IgnoredCoverage, Level, Options, Preload, Static,
    },
    plugins,
    process::{Response, Worker},
    project::{Project, Site},
    report,
    workspace::Workspace,
};
use anyhow::{Context, Result, bail, ensure};
use ruby_mutation_testing::{
    Test,
    coverage::{ContextIndex, Coverage, Startup},
    mutate,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinSet};

const ENCLOSING_REASON: &str = "Tests selected from the enclosing statement";

fn ignored_fallback(o: &Options, c: &Coverage, site: &Site) -> bool {
    o.ignored_coverage == IgnoredCoverage::Fallback
        && c.ignored(&site.path, site.line, site.end_line)
}

// MRI counts the definition even when every call supplies the argument.
fn probe_default(o: &Options, site: &Site) -> bool {
    o.coverage == CoverageMode::PerTest
        && !o.in_place
        && site.path.ends_with(".rb")
        && site.edit.default_definition_line == Some(site.line)
}

// Any test reaching this expression must first reach the enclosing statement.
// None keeps the full suite when no counter names every such test.
fn enclosing(o: &Options, c: &Coverage, site: &Site) -> Result<Option<Vec<String>>> {
    if o.counterless_coverage != CounterlessCoverage::Enclosing
        || site.edit.static_site
        || !site.path.ends_with(".rb")
        || !c.counterless(&site.path, site.line, site.end_line)
    {
        return Ok(None);
    }
    for line in site.edit.entry_lines() {
        if let Some(contexts) = c.candidates(&site.path, line)? {
            let attributed = if contexts.is_empty() {
                // Hits without a test come from boot or suite setup.
                c.unreached(&site.path, line)
            } else {
                contexts.iter().all(|key| key != "*" && key != "<static>")
            };
            return Ok(attributed.then_some(contexts));
        }
    }
    Ok(None)
}

// The remaining expressions without a counter need every configured test.
fn unlocated(o: &Options, c: &Coverage, site: &Site) -> Result<bool> {
    Ok(c.counterless(&site.path, site.line, site.end_line) && enclosing(o, c, site)?.is_none())
}

fn keys(o: &Options, c: &Coverage, site: &Site) -> Result<Vec<String>> {
    let mut keys = BTreeSet::new();
    let mut any = false;
    for line in site.line..=site.end_line {
        if let Some(contexts) = c.candidates(&site.path, line)? {
            any = true;
            keys.extend(contexts);
        }
    }
    if any {
        return Ok(keys.into_iter().collect());
    }
    ensure!(
        site.path.ends_with(".rb") && c.counterless(&site.path, site.line, site.end_line),
        "No executable coverage for {}:{} (check SimpleCov filters or explicitly use --coverage off)",
        site.path,
        site.line
    );
    if let Some(contexts) = enclosing(o, c, site)? {
        return Ok(contexts);
    }
    // An enclosing hit selects candidates, not a verdict. Leave these sites
    // pending for the disabled-switch baseline, even when the entry has no hits.
    if let Some(line) = site.edit.array_entry
        && let Some(contexts) = c.candidates(&site.path, line)?
        && !contexts.is_empty()
    {
        return Ok(contexts);
    }
    Ok(vec!["*".into()])
}

// A numeric zero proves that no example or boot code in the import reached the
// line. Every other selection still needs a baseline to classify the edit.
fn unhit(o: &Options, c: &Coverage, site: &Site) -> Result<bool> {
    Ok(!site.edit.static_site
        && !ignored_fallback(o, c, site)
        && !probe_default(o, site)
        && keys(o, c, site)?.is_empty())
}

pub(crate) fn rspec_path(id: &str) -> Option<&str> {
    let (path, scope) = id.strip_prefix("rspec:")?.rsplit_once('[')?;
    scope.ends_with(']').then_some(path)
}

async fn narrow(
    project: &Project,
    coverage: &Coverage,
    worker: &mut Worker,
    o: &Options,
    request: &mut Value,
) -> Result<(Vec<String>, &'static str)> {
    let mut locations = BTreeSet::new();
    let mut files = BTreeSet::new();
    let mut discover = false;
    let known: HashSet<_> = project.tests.iter().map(String::as_str).collect();
    for site in project.sites.iter().filter(|s| s.pending()) {
        // An array entry hit in a group hook can be credited to the preceding
        // example. Measure counterless switches before filtering out any tests.
        let reason = if site.edit.static_site {
            Some("original full suite (static mutation)")
        } else if ignored_fallback(o, coverage, site) {
            Some("original full suite (ignored coverage fallback)")
        } else if probe_default(o, site) {
            Some("original full suite (parameter default)")
        } else if unlocated(o, coverage, site)? {
            Some("original full suite (counterless expression)")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Ok((project.tests.clone(), reason));
        }
        for key in keys(o, coverage, site)? {
            let reason = match key.as_str() {
                "<static>" => "original full suite (static coverage)",
                "*" => "original full suite (unscoped coverage)",
                _ => "original full suite (unresolved coverage location)",
            };
            let Some((file, line)) = key.rsplit_once(':') else {
                return Ok((project.tests.clone(), reason));
            };
            if line.parse::<usize>().is_err()
                || (o.runner.as_deref() != Some("rspec") && !known.contains(file))
            {
                return Ok((project.tests.clone(), reason));
            }
            discover |= !known.contains(file);
            files.insert(file.to_owned());
            locations.insert(key);
        }
    }
    if files.is_empty() {
        return Ok((
            project.tests.clone(),
            "original full suite (no coverage locations)",
        ));
    }
    let locations: Vec<_> = locations.into_iter().collect();
    if !discover {
        request["locations"] = json!(locations);
        return Ok((files.into_iter().collect(), "original (imported locations)"));
    }

    // Shared definitions can belong to several rerun files. Let RSpec enumerate
    // every instance, then require those exact IDs in the real baseline.
    let discovery = json!({"files":project.tests,"dry_run":true,"bail":false});
    if let Ok(response) = worker
        .baseline(
            "discovery (shared examples)",
            "discovery",
            discovery,
            None,
            None,
        )
        .await
        && let Ok(examples) = original(response, true)
        && let Ok(ids) = coverage.matching(&locations, &examples)
        && !ids.is_empty()
        && let Some(consumers) = ids
            .iter()
            .map(|id| rspec_path(id))
            .collect::<Option<BTreeSet<_>>>()
        && consumers.iter().all(|path| known.contains(path))
    {
        request["tests"] = json!(ids);
        return Ok((
            consumers.into_iter().map(str::to_owned).collect(),
            "original (discovered examples)",
        ));
    }
    Ok((
        project.tests.clone(),
        "original full suite (shared example discovery unresolved)",
    ))
}

// Descriptions can be generated during the example or contain changing values.
// The scoped ID and location identify the example without them.
fn test_identity(test: &Test) -> (&str, &str, usize, &str) {
    (&test.id, &test.file, test.line, &test.status)
}

pub(crate) fn original(response: Response, allow_skips: bool) -> Result<Vec<Test>> {
    ensure!(response.timeout.is_none(), "Original tests timed out");
    if let Some(e) = response.diagnostic.or(response.error) {
        bail!("Original suite failed: {e}")
    }
    if let Some(test) = response.tests.iter().find(|t| t.status == "failed") {
        bail!(
            "Original test {} failed: {}",
            test.id,
            test.message.as_deref().unwrap_or_default()
        )
    }
    ensure!(
        response
            .tests
            .iter()
            .any(|t| matches!(t.status.as_str(), "passed" | "excluded")
                || allow_skips && t.status == "skipped"),
        "No passing tests were executed"
    );
    Ok(response.tests)
}

pub(crate) async fn prepare(
    o: &Options,
    worker: &mut Worker,
) -> Result<Vec<BTreeMap<String, usize>>> {
    if let Some(cmd) = &o.build_command {
        ensure!(worker.shell(cmd).await?, "Build command failed: {cmd}");
    }
    let mut checks = Vec::new();
    for cmd in &o.checker {
        checks.push(worker.diagnostics(cmd).await?);
    }
    Ok(checks)
}

#[derive(Default)]
struct Baseline {
    checks: Vec<BTreeMap<String, usize>>,
    tests: Vec<Test>,
    files: Vec<String>,
    timeout_ms: u64,
    shared_probe_timeout_ms: u64,
    overhead_ms: u64,
    durations: HashMap<String, u64>,
    slot_databases: Value,
    switched: HashMap<String, String>,
    switch_ids: HashSet<usize>,
    fallbacks: HashSet<usize>,
}

impl Baseline {
    fn timeout_for(&self, o: &Options, tests: &Value, eligible_count: usize) -> u64 {
        if tests
            .as_array()
            .is_some_and(|ids| ids.len() == eligible_count)
        {
            return self.timeout_ms.max(self.shared_probe_timeout_ms);
        }
        self.selected_timeout(o, tests).unwrap_or(self.timeout_ms)
    }

    fn selected_timeout(&self, o: &Options, tests: &Value) -> Option<u64> {
        let floor = o.selected_timeout_floor_ms?;
        let ids = tests.as_array()?;
        if ids.is_empty() || ids.len() >= self.durations.len() {
            return None;
        }
        let elapsed = ids.iter().try_fold(self.overhead_ms, |ms, id| {
            ms.checked_add(self.durations.get(id.as_str()?)?.saturating_sub(1))
        })?;
        Some(
            o.timeout_ms
                .saturating_add((elapsed as f64 * o.timeout_factor) as u64)
                .clamp(floor.min(self.timeout_ms), self.timeout_ms),
        )
    }
}

fn static_policy(o: &Options, site: &mut Site) -> Result<()> {
    site.record["static"] = json!(true);
    site.edit.static_site = true;
    match o.static_policy {
        None => bail!(
            "Load-time mutation at {}:{}. Choose --static run or --static ignore",
            site.path,
            site.line
        ),
        Some(Static::Ignore) => site.status("Ignored", "Static mutation excluded by policy"),
        Some(Static::Run) => {}
    }
    Ok(())
}

// Estimate once per shard from the same saved pass, before narrowing its
// test request. Index locations so planning doesn't scan the suite per edit.
fn costs(
    o: &Options,
    sites: &[Site],
    coverage: &Coverage,
    original: &crate::baseline::Original,
) -> Result<Vec<(String, u128)>> {
    let passing = original
        .tests
        .iter()
        .enumerate()
        .filter(|(_, test)| test.status == "passed");
    let contexts = ContextIndex::locations(passing.clone());
    let duration = |index: usize| u128::from(original.tests[index].duration_ms.max(1));
    let full: u128 = passing.map(|(index, _)| duration(index)).sum();
    let mut estimates = Vec::with_capacity(sites.len());
    for site in sites {
        let time = if !site.pending()
            || site.edit.static_site && o.static_policy == Some(Static::Ignore)
        {
            1
        } else if site.edit.static_site
            || probe_default(o, site)
            || ignored_fallback(o, coverage, site)
            || unlocated(o, coverage, site)?
            || (site.line..=site.end_line).any(|line| original.startup.reached(&site.path, line))
        {
            full
        } else {
            let mut selected = HashSet::new();
            let mut sum = 0;
            for key in keys(o, coverage, site)? {
                let Some(tests) = contexts.get(&key) else {
                    sum = full;
                    break;
                };
                for &index in tests {
                    if selected.insert(index) {
                        sum += duration(index);
                    }
                }
            }
            sum.max(1)
        };
        estimates.push((
            site.record["id"]
                .as_str()
                .context("Missing mutation ID")?
                .to_owned(),
            time,
        ));
    }
    Ok(estimates)
}

// Baseline-only wrappers preserve the expression and its line numbers.
// A continued string shares one wrapper across all its literal parts.
// Ruby evaluates array elements left to right, so exceptions skip the second hit.
fn probe_expressions(
    code: &str,
    fragments: Vec<mutate::ExpressionProbe>,
    needs_probe: &BTreeSet<usize>,
    sites: &[Site],
    groups: &mut HashMap<usize, Vec<usize>>,
) -> Option<String> {
    let mut insertions = vec![];
    for mut fragment in fragments {
        fragment
            .ids
            .retain(|id| needs_probe.contains(id) && sites[*id].record.get("coveredBy").is_none());
        let Some(&id) = fragment.ids.first() else {
            continue;
        };
        // Completion counters follow the real site IDs in the runner response.
        let done = sites.len() + id;
        insertions.push((
            fragment.start,
            format!("(::ENV['RMT_ACTIVE'] == '{id}' ? nil : ([("),
        ));
        insertions.push((fragment.end, format!("), (defined?(::RubyMutationTesting.record_probe?) && ::RubyMutationTesting.record_probe?({done}))][0]))")));
        groups.insert(id, fragment.ids);
    }
    if insertions.is_empty() {
        return None;
    }
    insertions.sort_by_key(|(offset, _)| *offset);
    let mut output = String::new();
    let mut cursor = 0;
    for (offset, snippet) in insertions {
        output.push_str(&code[cursor..offset]);
        output.push_str(&snippet);
        cursor = offset;
    }
    output.push_str(&code[cursor..]);
    Some(output)
}

async fn baseline(
    o: &Options,
    project: &mut Project,
    saved: Option<crate::baseline::Original>,
    imported: Option<Coverage>,
    common: Option<Vec<Site>>,
    retry: Option<(Workspace, Worker)>,
) -> Result<Baseline> {
    let ci = o.ci_baseline.as_ref().filter(|_| retry.is_none());
    let direct = ci.is_some() && o.prepare_baseline.is_none();
    let per_test = o.coverage == CoverageMode::PerTest;
    let imported = match imported {
        Some(c) => Some(c),
        None => {
            let start = Instant::now();
            let coverage = imported_coverage(o)?;
            crate::baseline::timing(o, "coverage_import", start.elapsed())?;
            coverage
        }
    };
    let (workspace, mut worker) = if let Some(pair) = retry {
        pair
    } else {
        let start = Instant::now();
        let workspace = Workspace::new(o, &project.files)?;
        let worker = Worker::new(o, &workspace.root, 0)?;
        crate::baseline::timing(o, "setup", start.elapsed())?;
        (workspace, worker)
    };
    let checks = prepare(o, &mut worker).await?;
    // Without a covered edit there is no test to select. Narrowing would fall
    // back to the full suite only to report the same result.
    if !o.dry_run_only
        && o.prepare_baseline.is_none()
        && let Some(c) = &imported
    {
        let mut uncovered = project.sites.iter().any(Site::pending);
        for site in project.sites.iter().filter(|s| s.pending()) {
            // The shared original run can record a boot hit the import missed.
            let booted = saved.as_ref().is_some_and(|original| {
                (site.line..=site.end_line).any(|line| original.startup.reached(&site.path, line))
            });
            if booted || !unhit(o, c, site)? {
                uncovered = false;
                break;
            }
        }
        if uncovered {
            for site in project.sites.iter_mut().filter(|s| s.pending()) {
                if enclosing(o, c, site)?.is_some() {
                    site.record["coverageReason"] = json!(ENCLOSING_REASON);
                }
                site.status("NoCoverage", "No tests reached this line");
                site.record["coveredBy"] = json!([]);
            }
            crate::baseline::log(o, "skipped reason=no-covered-mutations")?;
            return Ok(Baseline::default());
        }
    }
    // Both probes still measure startup and branches. Only a local baseline
    // needs to collect the per-test map used for selection.
    let track_tests = imported.is_none();
    let mut request = json!({"bail":false, "track_tests":track_tests});
    let (mut files, phase) = if let Some(c) = &imported {
        narrow(project, c, &mut worker, o, &mut request).await?
    } else {
        (project.tests.clone(), "original full suite")
    };
    let narrowed = request.get("tests").is_some() || request.get("locations").is_some();
    // Record how the selection was made before a zero-hit or skipped test
    // can end the run. Later probe diagnostics may supply a more specific reason.
    if narrowed
        && o.counterless_coverage == CounterlessCoverage::Enclosing
        && let Some(c) = &imported
    {
        for site in project.sites.iter_mut().filter(|s| s.pending()) {
            if enclosing(o, c, site)?.is_some() {
                site.record["coverageReason"] = json!(ENCLOSING_REASON);
            }
        }
    }
    request["files"] = json!(files);
    let dir = tempfile::tempdir()?;
    let capture = o.coverage != CoverageMode::Off;
    // Coverage and successful switch placement decide whether a second pass runs.
    // A local retry has already reported why it discarded the common plan.
    let requested = o.share_instrumentation && (o.prepare_baseline.is_some() || common.is_some());
    let eligible = requested
        && !narrowed
        && o.pr.is_none()
        && o.plugin.is_empty()
        && o.ruby_arg.is_empty()
        && o.checker.is_empty()
        && o.build_command.is_none()
        && (!o.fixed_database()
            || o.rails_slots()
            || o.baseline_resource
                .iter()
                .any(|r| r.starts_with("DATABASE_URL=")));
    let slots = if eligible {
        crate::baseline::parallel::consumer_slots(o, &mut worker).await?
    } else {
        if requested {
            crate::baseline::log(o, "instrumentation=local reason=selection-or-settings")?;
        }
        None
    };
    let share = slots.is_some();
    let pass = if o.prepare_baseline.is_some() && !share
        || !capture
        || o.in_place
        || !project
            .sites
            .iter()
            .any(|s| s.pending() && !s.edit.static_site)
    {
        "1/1"
    } else {
        "1/2"
    };
    let mut shared = match saved {
        Some(saved) => saved.for_request(o, &request)?,
        None => None,
    };
    // A direct run is its own consumer, including when CI discovery falls
    // back to a local original. Apply the same disabled pass and deadline.
    let reused = shared.is_some() || direct;
    let mut verify_startup = shared.as_ref().is_some_and(|s| s.verify_startup);
    let verified = if share && common.is_some() {
        shared.as_mut().and_then(|s| s.instrumented.take())
    } else {
        None
    };
    let evidence = if let Some(original) = shared {
        Some((original.tests, original.elapsed, original.startup))
    } else if let Some(path) = ci {
        let start = Instant::now();
        let result = crate::baseline::ci::load(o, project, &mut worker, &request, path).await;
        crate::baseline::timing(o, "ci_validation", start.elapsed())?;
        match result {
            Ok(evidence) => {
                verify_startup = direct;
                crate::baseline::log(o, "reuse=ci")?;
                Some(evidence)
            }
            Err(reason) => {
                crate::baseline::log(o, &format!("reuse=local reason={reason}"))?;
                None
            }
        }
    } else {
        None
    };
    let evidence = if evidence.is_none() && o.baseline_workers.unwrap_or(1) > 1 {
        crate::baseline::parallel::run(o, project, &mut worker, &request).await?
    } else {
        evidence
    };
    let exported = evidence.is_some();
    let (mut tests, mut elapsed, saved_startup) = if let Some((tests, elapsed, startup)) = evidence
    {
        (tests, elapsed, Some(startup))
    } else {
        let start = Instant::now();
        let tests = original(
            worker
                .baseline(
                    phase,
                    pass,
                    request.clone(),
                    capture.then_some(dir.path()),
                    None,
                )
                .await?,
            imported.is_some(),
        )?;
        let elapsed = start.elapsed();
        crate::baseline::timing(o, "original", elapsed)?;
        (tests, elapsed, None)
    };
    let suite_timeout = |duration: Duration| {
        o.timeout_ms
            .saturating_add((duration.as_secs_f64() * 1000. * o.timeout_factor) as u64)
    };
    let mut timeout_ms = suite_timeout(elapsed);
    let mut shared_probe_timeout_ms = 0;
    let index = std::cell::LazyCell::new(|| ContextIndex::new(&tests));
    if !tests.iter().any(|t| t.status == "passed") {
        ensure!(
            o.prepare_baseline.is_none() && !direct,
            "Cannot share a baseline without passing tests"
        );
        // Imported locations may resolve only to excluded or skipped examples.
        // Verify the original map before treating that selection as uncovered.
        for site in project.sites.iter_mut().filter(|s| s.pending()) {
            if let Some(c) = &imported
                && !site.edit.static_site
                && !ignored_fallback(o, c, site)
            {
                index.validate(&keys(o, c, site)?)?;
            }
            site.status("NoCoverage", "No eligible tests reached this line");
            site.record["coveredBy"] = json!([]);
        }
        report::event(o, 0, "onDryRunCompleted", &json!({"tests":tests}))?;
        return Ok(Baseline {
            tests,
            ..Baseline::default()
        });
    }
    let startup = if let Some(startup) = saved_startup {
        startup
    } else if capture {
        Startup::load(dir.path())?
    } else {
        Startup::default()
    };
    let original_request = request.clone();
    let save = |path: &std::path::Path, instrumented: Option<&Verified>| {
        crate::baseline::save(
            o,
            path,
            &original_request,
            (&tests, elapsed, &startup),
            exported,
            instrumented,
        )
    };
    if let Some(path) = &o.prepare_baseline
        && !share
    {
        save(path, None)?;
        return Ok(Baseline {
            tests,
            ..Baseline::default()
        });
    }
    let coverage = if capture && imported.is_none() {
        Some(Coverage::load(dir.path(), per_test, false, None)?)
    } else {
        imported
    };

    // External workers may have loaded a different first group or run suite
    // hooks with different filters. Keep the untouched selection for fallback.
    let initial_sites = (verify_startup && verified.is_none()).then(|| project.sites.clone());
    let owned = if verified.is_some() {
        let mut full = common.context("Missing common instrumentation selection")?;
        for site in full
            .iter_mut()
            .filter(|s| s.pending() && s.edit.static_site)
        {
            static_policy(o, site)?;
        }
        Some(std::mem::replace(&mut project.sites, full))
    } else {
        if share && common.is_some() {
            crate::baseline::log(o, "instrumentation=local reason=no-matching-plan")?;
        }
        None
    };
    // Keep all identities for validation, including shared example locations.
    let inactive: HashSet<_> = tests
        .iter()
        .filter(|t| t.status != "passed")
        .map(|t| &t.id)
        .collect();
    let mut fallbacks = HashSet::new();
    let mut unscoped = false;
    let mut file_tests = HashMap::new();
    let mut uncertain = BTreeSet::new();
    let mut needs_probe = BTreeSet::new();
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let sharing = verified.is_some() || o.prepare_baseline.is_some();
    let keep_sources = sharing || direct && verify_startup;
    let mut plan = Plan {
        track_tests: per_test && track_tests,
        ..Plan::default()
    };
    for site in project.sites.iter_mut().filter(|s| s.pending()) {
        // Empty imported coverage can hide a new boot hit. Keep these sites
        // for startup comparisons even after classification as NoCoverage.
        if verify_startup || sharing {
            plan.startup_sites.push(site.index);
        }
        let mut ids = None;
        if let Some(c) = &coverage
            && !site.edit.static_site
        {
            if (site.line..=site.end_line).any(|line| startup.reached(&site.path, line)) {
                uncertain.insert(site.index);
            }
            if ignored_fallback(o, c, site) {
                fallbacks.insert(site.index);
                if !o.no_bail {
                    ids = file_tests
                        .entry(site.path.clone())
                        .or_insert_with(|| {
                            c.covering_files_indexed(&site.path, &index, &project.tests)
                        })
                        .clone();
                }
            } else {
                let probe =
                    probe_default(o, site) || c.counterless(&site.path, site.line, site.end_line);
                if probe {
                    needs_probe.insert(site.index);
                }
                let contexts = keys(o, c, site)?;
                if contexts.iter().any(|s| s == "<static>") {
                    // A method definition and its body can occupy one line. A
                    // load-time line hit alone cannot tell which expression ran.
                    uncertain.insert(site.index);
                } else if probe {
                    // Validate imported locations even though only
                    // the switch can prove which tests reached this expression.
                    if !contexts.iter().any(|key| key == "*") {
                        index.validate(&contexts)?;
                    }
                } else {
                    let mut matched = index.matching(&contexts)?;
                    matched.retain(|id| !inactive.contains(id));
                    matched.sort();
                    // Only instrument shared lines where control flow can skip the edit.
                    if per_test
                        && matched.len() > 1
                        && site.edit.inline_branch
                        && site.path.ends_with(".rb")
                        && !o.in_place
                    {
                        needs_probe.insert(site.index);
                    }
                    ids = Some(matched);
                }
            }
        }
        if !site.pending() {
            continue;
        }
        // A filtered runtime call can share a line with an initializer. Let
        // the disabled switch distinguish a boot hit from a declaration.
        if let Some(ids) = ids
            && !(ids.is_empty() && uncertain.contains(&site.index))
        {
            if ids.is_empty() {
                site.status("NoCoverage", "No tests reached this line");
            }
            if per_test || ids.is_empty() {
                site.record["coveredBy"] = json!(ids);
            }
        }
        if site.pending()
            && !site.edit.static_site
            && !o.in_place
            && o.coverage != CoverageMode::Off
        {
            groups
                .entry(site.path.to_string())
                .or_default()
                .push(site.index);
        }
    }
    drop(index);
    if !fallbacks.is_empty() {
        o.log(
            Level::Info,
            &format!(
                "Ignored coverage fallback used for {} mutation sites",
                fallbacks.len()
            ),
        )?;
    }
    let mut switched = HashMap::new();
    let mut switch_ids = HashSet::new();
    let mut markers = vec![];
    let mut probe_groups = HashMap::new();
    let branch_dir = tempfile::tempdir()?;
    let mut slot_databases = Value::Null;
    // Only the producer executes the disabled bytes. A consumer rebuilds them
    // in memory, including the original literal used by fork/exec markers.
    let marker_dir = match &verified {
        Some(saved) => saved.probe_dir.clone(),
        None => std::path::absolute(branch_dir.path())?,
    };
    let probe_dir = serde_json::to_string(&marker_dir)?.replace('#', r"\#");
    let pattern = regex::Regex::new(r"::ENV\['RMT_ACTIVE'\] == '([0-9]+)'")?;
    for (path, indices) in groups {
        let source = &project.sites[indices[0]].source;
        if source.contains("RMT_ACTIVE") {
            continue;
        }
        let edits: Vec<_> = indices
            .iter()
            .map(|&i| (i, &project.sites[i].edit))
            .collect();
        if path.ends_with(".erb") {
            if let Some((template, probes)) = mutate::instrument_erb(source, &edits)? {
                if verified.is_none() {
                    workspace.edit(&path, source, &template)?;
                }
                if keep_sources {
                    plan.sources.insert(path, (source.clone(), template));
                }
                markers.extend(probes);
            }
            continue;
        }
        let mut fragments = vec![];
        let Some((code, placed)) = mutate::instrument_with_probes(source, &edits, &mut fragments)
        else {
            continue;
        };
        let probed = if per_test {
            probe_expressions(
                &code,
                fragments,
                &needs_probe,
                &project.sites,
                &mut probe_groups,
            )
        } else {
            None
        };
        if placed.is_empty() && probed.is_none() {
            continue;
        }
        let baseline_code = probed.as_deref().unwrap_or(&code);
        // Count switches with missing or broad line evidence only in the disabled
        // baseline. Keep the actual preloader source free of tracing calls.
        let disabled = if probed.is_some() || placed.iter().any(|id| needs_probe.contains(id)) {
            request["track_probes"] = json!(per_test);
            pattern.replace_all(baseline_code, |m: &regex::Captures| {
                if let Ok(id) = m[1].parse::<usize>()
                    && needs_probe.contains(&id)
                {
                    // A fork can exit! before Ruby flushes coverage. An exec
                    // may not load the runner at all. Persist the visit inline.
                    format!(
                        "(defined?(::RubyMutationTesting.record_probe?) && ::RubyMutationTesting.record_probe?({id})) || ::File.binwrite({probe_dir} + '/outside-{id}', ''); {}",
                        &m[0]
                    )
                } else {
                    m[0].to_owned()
                }
            })
        } else {
            std::borrow::Cow::Borrowed(code.as_str())
        };
        if verified.is_none() {
            workspace.edit(&path, source, &disabled)?;
            // Latest Prism can accept syntax an older target Ruby rejects.
            let escaped = path.replace('\'', "'\\''");
            if !worker.shell(&format!("ruby -c './{escaped}'")).await? {
                workspace.restore(&path, source)?;
                if let Some(path) = &o.prepare_baseline {
                    crate::baseline::log(o, "instrumentation=local reason=syntax")?;
                    save(path, None)?;
                    return Ok(Baseline {
                        tests,
                        ..Baseline::default()
                    });
                }
                continue;
            }
        }
        for (n, line) in disabled.lines().enumerate() {
            for m in pattern.captures_iter(line) {
                markers.push((m[1].parse::<usize>()?, n + 1, m.get(0).unwrap().start()));
            }
        }
        if keep_sources {
            plan.sources
                .insert(path.clone(), (source.clone(), disabled.into_owned()));
        }
        if !placed.is_empty() {
            switch_ids.extend(placed);
            switched.insert(path, code);
        }
    }
    // On late CI mismatches restore every edit, including ERB and probe-only
    // expressions. File-based consumers keep their fresh-workspace fallback.
    let local_retry = |plan: &Plan, workspace: Workspace, worker: Worker| -> Result<_> {
        if !direct {
            return Ok(None);
        }
        for (path, (source, disabled)) in &plan.sources {
            workspace.edit(path, disabled, source)?;
        }
        Ok(Some((workspace, worker)))
    };
    // A full preparation verifies even the case where no switch fits.
    if !markers.is_empty() || reused || sharing {
        plan.locations = markers
            .iter()
            .map(|&(id, line, col)| (project.sites[id].path.clone(), line, col))
            .collect();
        let plan = Arc::new(plan);
        let fingerprint = if sharing {
            crate::shard::digest((
                plan.fingerprint(
                    project,
                    &request,
                    &markers,
                    &probe_groups,
                    &switched,
                    &switch_ids,
                )?,
                &slots,
            ))?
        } else {
            String::new()
        };
        let (observation, outside) = if let Some(saved) = verified {
            if saved.fingerprint != fingerprint || saved.observation.hits.len() != markers.len() {
                crate::baseline::log(o, "instrumentation=local reason=plan")?;
                project.sites = owned.context("Missing shard sites")?;
                let saved = crate::baseline::load(o)?;
                return Box::pin(baseline(o, project, saved, None, None, None)).await;
            }
            (saved.observation, saved.outside)
        } else {
            let parallel = if sharing && o.baseline_workers.unwrap_or(1) > 1 {
                crate::baseline::parallel::instrumented(
                    o,
                    project,
                    &mut worker,
                    &request,
                    plan.clone(),
                    branch_dir.path(),
                )
                .await?
            } else {
                None
            };
            let measured = if let Some(observation) = parallel {
                observation
            } else {
                if sharing && o.baseline_workers.unwrap_or(1) > 1 {
                    take_outside(branch_dir.path())?;
                }
                let start = Instant::now();
                let response = worker
                    .baseline(
                        "instrumented",
                        "2/2",
                        request,
                        Some(branch_dir.path()),
                        Some(&tests),
                    )
                    .await?;
                let elapsed = start.elapsed();
                crate::baseline::timing(o, "verification", elapsed)?;
                // CI can prove an ordered prefix only if the disabled run still
                // observes the same examples in order. Keep runner errors fatal.
                if narrowed
                    && verify_startup
                    && o.runner.as_deref() == Some("rspec")
                    && response.timeout.is_none()
                    && response.error.is_none()
                    && response.diagnostic.is_none()
                    && !response
                        .tests
                        .iter()
                        .map(test_identity)
                        .eq(tests.iter().map(test_identity))
                {
                    crate::baseline::log(o, "reuse=local reason=selected-outcomes")?;
                    project.sites = initial_sites.context("Missing original selection")?;
                    let retry = local_retry(&plan, workspace, worker)?;
                    return Box::pin(baseline(o, project, None, coverage, None, retry)).await;
                }
                plan.measure(response, branch_dir.path(), elapsed, false)?
            };
            (measured, take_outside(branch_dir.path())?)
        };
        let probe = &observation.tests;
        let outcomes = |suite: &[Test]| {
            suite
                .iter()
                .map(|t| (t.id.clone(), t.status.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        let observed = outcomes(probe);
        if sharing {
            let identities: HashMap<_, _> =
                tests.iter().map(|t| (&t.id, (&t.file, t.line))).collect();
            ensure!(
                probe
                    .iter()
                    .all(|t| identities.get(&t.id) == Some(&(&t.file, t.line))),
                "Instrumented baseline changed test identities"
            );
        }
        ensure!(
            outcomes(&tests) == observed
                && (!(reused || sharing)
                    || tests.len() == observed.len() && probe.len() == observed.len()),
            "Instrumented baseline ran different tests"
        );
        let boot = &observation.startup;
        let startup_changed = plan.startup_sites.iter().any(|&i| {
            let site = &project.sites[i];
            (site.line..=site.end_line)
                .any(|line| startup.reached(&site.path, line) != boot.reached(&site.path, line))
        });
        if let Some(path) = &o.prepare_baseline {
            if startup_changed {
                crate::baseline::log(o, "instrumentation=local reason=startup")?;
                save(path, None)?;
            } else {
                save(
                    path,
                    Some(&Verified {
                        fingerprint,
                        probe_dir: marker_dir,
                        observation,
                        outside,
                    }),
                )?;
                crate::baseline::log(o, "instrumentation=verified")?;
            }
            return Ok(Baseline {
                tests,
                ..Baseline::default()
            });
        }
        if startup_changed {
            let sites = owned
                .or(initial_sites)
                .context("Missing original selection")?;
            crate::baseline::log(o, "reuse=local reason=startup")?;
            project.sites = sites;
            let retry = local_retry(&plan, workspace, worker)?;
            return Box::pin(baseline(o, project, None, coverage, None, retry)).await;
        }
        if sharing {
            if let Some(Value::Array(slots)) = slots {
                let number = o
                    .partition
                    .as_ref()
                    .and_then(|p| p.number)
                    .context("Missing shard number")?;
                slot_databases = slots
                    .into_iter()
                    .nth(number as usize - 1)
                    .context("Missing worker databases")?;
            }
            crate::baseline::log(o, "instrumentation=shared")?;
        }
        if reused {
            shared_probe_timeout_ms = suite_timeout(observation.elapsed);
        }
        let probes = observation.probes;
        let context_groups = observation.context_groups;
        let site_count = project.sites.len();
        for (i, id, line, col, hits) in
            markers
                .iter()
                .zip(&observation.hits)
                .flat_map(|((id, line, col), hits)| {
                    probe_groups
                        .get(id)
                        .map(Vec::as_slice)
                        .unwrap_or(std::slice::from_ref(id))
                        .iter()
                        .map(move |&i| (i, *id, *line, *col, *hits))
                })
        {
            let site = &mut project.sites[i];
            ensure!(
                hits.is_some() || !site.path.ends_with(".erb"),
                "Unresolved ERB expression coverage in {} at line {}. Check cover_views and branch coverage.",
                site.path,
                site.line
            );
            // Prefer expression-level boot evidence to declaration hits on the same line.
            if boot.entered(&site.path, line, col) {
                uncertain.insert(i);
            } else if hits.is_some() {
                uncertain.remove(&i);
            }
            if needs_probe.contains(&i) && outside.contains(&id) {
                // No parent counter can establish how a child used the code.
                // A fresh edit also works when a subprocess clears RMT_ACTIVE.
                if per_test {
                    site.record["coverageReason"] =
                        json!("Expression reached outside the runner process");
                }
                site.record.as_object_mut().unwrap().remove("coveredBy");
                unscoped = true;
                switch_ids.remove(&i);
                needs_probe.remove(&i);
                continue;
            }
            if probe_groups.contains_key(&id) && probes.get(&id) != probes.get(&(site_count + id)) {
                site.record["coverageReason"] = json!(if site.edit.operator == "StringLiteral" {
                    "String did not finish evaluating"
                } else {
                    "Expression did not finish evaluating"
                });
                needs_probe.remove(&i);
                continue;
            }
            // A known conflicting visit invalidates line evidence even when
            // a hook or another thread prevents a complete attribution.
            if let Some(ids) = site.record["coveredBy"].as_array()
                && let Some(counts) = probes.get(&id)
                && counts.keys().any(|id| {
                    !inactive.contains(id)
                        && ids
                            .binary_search_by_key(&Some(id.as_str()), Value::as_str)
                            .is_err()
                })
            {
                site.record["coverageReason"] =
                    json!("Expression reached by a test missing from line coverage");
                site.record.as_object_mut().unwrap().remove("coveredBy");
                unscoped = true;
                if narrowed {
                    // The disabled switches never ran in the added tests.
                    switch_ids.remove(&i);
                }
                needs_probe.remove(&i);
                continue;
            }
            if let Some(total) = hits {
                let measured = needs_probe.remove(&i);
                // Do not narrow on partial evidence from suite hooks or other threads.
                if measured
                    && per_test
                    && total > 0
                    && let Some(counts) = probes.get(&id)
                    && counts.keys().all(|id| observed.contains_key(id))
                    && counts.values().sum::<u64>() == total
                {
                    let eligible: Vec<_> =
                        counts.keys().filter(|id| !inactive.contains(*id)).collect();
                    if let Some(ids) = site.record["coveredBy"].as_array() {
                        // --no-bail also collects failures in later tests
                        // that only observe side effects of the expression.
                        if o.no_bail || eligible.is_empty() || eligible.len() == ids.len() {
                            continue;
                        }
                        if !context_groups.is_empty() {
                            let kept: HashSet<_> = eligible
                                .iter()
                                .filter_map(|id| context_groups.get(*id))
                                .collect();
                            if ids
                                .iter()
                                .filter_map(Value::as_str)
                                .filter_map(|id| context_groups.get(id))
                                .any(|g| !kept.contains(g))
                            {
                                site.record["coverageReason"] =
                                    json!("Preserved RSpec context hooks");
                                continue;
                            }
                        }
                        site.line_candidates = Some(site.record["coveredBy"].take().into());
                    } else if eligible.is_empty() {
                        site.status("NoCoverage", "Only skipped tests reached this expression");
                    }
                    site.record["coveredBy"] = json!(eligible);
                } else if measured && per_test && total > 0 {
                    site.record["coverageReason"] =
                        json!("Could not attribute every expression hit to a test");
                }
            }
            if hits == Some(0) {
                site.status(
                    "NoCoverage",
                    "Unreached expression in instrumented baseline",
                );
                site.record["coveredBy"] = json!([]);
            }
        }
    }
    for &i in &needs_probe {
        let site = &mut project.sites[i];
        // A missing switch leaves the original line selection intact.
        if site.record.get("coveredBy").is_some() {
            continue;
        }
        ensure!(
            !o.in_place && !switch_ids.contains(&i),
            "Cannot verify expression coverage for {}:{} without a branch probe. Use a temporary copy and check instrumentation, or explicitly choose --coverage off.",
            site.path,
            site.line
        );
        // No switch fits this expression. Run the edit in a fresh process
        // with every configured test, without claiming measured coverage.
        if per_test {
            site.record["coverageReason"] = json!("No safe expression probe could be installed");
        }
    }
    for index in uncertain {
        let site = &mut project.sites[index];
        if site.pending() {
            static_policy(o, site)?;
            switch_ids.remove(&index);
        }
    }
    if let Some(owned) = owned {
        let selected: HashSet<_> = owned
            .iter()
            .map(|site| site.record["id"].as_str().unwrap())
            .collect();
        project
            .sites
            .retain(|s| selected.contains(s.record["id"].as_str().unwrap()));
        ensure!(
            project.sites.len() == owned.len(),
            "Missing common instrumentation sites"
        );
    }
    // Minitest requires files before filtering names. RSpec also needs setup-only
    // files when the original candidates span the entire verified selection.
    // Preserve that scope before any unrelated site widens the baseline.
    {
        let minitest = o.runner.as_deref() == Some("minitest");
        let count = tests.iter().filter(|t| t.status == "passed").count();
        let scope = Arc::new(crate::project::TestScope {
            digest: crate::shard::digest(&files)?,
            files: files.clone(),
        });
        for site in project.sites.iter_mut().filter(|s| s.pending()) {
            let ids = site
                .line_candidates
                .as_deref()
                .unwrap_or(&site.record["coveredBy"]);
            if !site.edit.static_site
                && ids
                    .as_array()
                    .is_some_and(|ids| minitest || ids.len() == count)
            {
                site.file_scope = Some(scope.clone());
            }
        }
    }
    // Boot-time values or conflicting probes may affect tests outside the imported selection.
    // Verify the full suite on the original sources.
    if narrowed
        && (unscoped
            || project
                .sites
                .iter()
                .any(|s| s.pending() && s.edit.static_site))
    {
        let setup = Instant::now();
        let ws = Workspace::new(o, &project.files)?;
        let mut full = Worker::new(o, &ws.root, 0)?;
        prepare(o, &mut full).await?;
        crate::baseline::timing(o, "full_setup", setup.elapsed())?;
        files = project.tests.clone();
        let start = Instant::now();
        tests = original(
            full.baseline(
                if unscoped {
                    "original full suite rerun (unscoped expression)"
                } else {
                    "original full suite rerun (startup mutation)"
                },
                "rerun",
                json!({"files":files,"bail":false}),
                None,
                None,
            )
            .await?,
            false,
        )?;
        elapsed = start.elapsed();
        crate::baseline::timing(o, "full_original", elapsed)?;
        timeout_ms = timeout_ms.max(suite_timeout(elapsed));
        // This local rerun replaced the narrower shared selection.
        shared_probe_timeout_ms = 0;
    }
    report::event(o, 0, "onDryRunCompleted", &json!({"tests":tests}))?;
    let mut durations = HashMap::new();
    let mut overhead_ms = elapsed.as_millis() as u64;
    if per_test && o.selected_timeout_floor_ms.is_some() || o.fast_first && !o.no_bail {
        // Runners round to milliseconds. Keep rounding uncertainty in the overhead.
        for test in tests.iter().filter(|t| t.status == "passed") {
            let ms = test.duration_ms.saturating_sub(1);
            if ms > overhead_ms
                || durations
                    .insert(test.id.clone(), test.duration_ms)
                    .is_some()
            {
                durations.clear();
                break;
            }
            overhead_ms -= ms;
        }
    }
    Ok(Baseline {
        durations,
        overhead_ms,
        checks,
        files,
        tests,
        timeout_ms,
        shared_probe_timeout_ms,
        slot_databases,
        switched,
        switch_ids,
        fallbacks,
    })
}

fn classify(site: &mut Site, mut r: Response, coverage: CoverageMode) {
    if let Some(timeout) = r.timeout {
        let progress = timeout.progress;
        site.record["testsCompleted"] = json!(progress.completed);
        site.record["duration"] = json!(progress.duration_ms);
        site.record["elapsed"] = json!(timeout.elapsed.as_millis());
        site.record["timeoutDeadline"] = json!(timeout.deadline);
        site.record["timeoutLimitMs"] = json!(timeout.limit_ms);
        if let Some(id) = progress.id {
            site.record["timedOutTest"] = json!(id);
        }
        return site.status(
            "Timeout",
            r.error.as_deref().unwrap_or("Mutation exceeded time limit"),
        );
    }
    let summary = r.summary.unwrap_or_else(|| {
        let selected = r.tests.len();
        r.tests
            .retain(|t| t.status != "skipped" && t.status != "excluded");
        crate::process::Summary {
            completed: r.tests.len(),
            skipped: selected - r.tests.len(),
            duration_ms: r.tests.iter().map(|t| t.duration_ms).sum(),
        }
    });
    site.record["testsCompleted"] = json!(summary.completed);
    site.record["duration"] = json!(summary.duration_ms);
    if r.compile_error {
        site.status("CompileError", r.error.unwrap_or_default())
    } else if let Some(e) = r.error {
        site.diagnostic = r.diagnostic;
        site.status("RuntimeError", e)
    } else if summary.completed == 0 {
        site.status("RuntimeError", "No tests executed")
    } else {
        let failed: Vec<_> = r.tests.iter().filter(|t| t.status == "failed").collect();
        site.record["killedBy"] = json!(failed.iter().map(|t| &t.id).collect::<Vec<_>>());
        if failed.is_empty() && summary.skipped > 0 {
            site.status("RuntimeError", "Selected test skipped during mutation");
        } else if failed.is_empty() {
            site.status("Survived", "")
        } else {
            // With --no-bail, the joined status reason cannot identify which
            // failure belongs to which example after shards are merged.
            if failed.len() > 1
                && coverage == CoverageMode::PerTest
                && site.record.get("coveredBy").is_none()
                && !site.edit.static_site
            {
                site.record["failureMessages"] = json!(
                    failed
                        .iter()
                        .filter_map(|t| Some((&t.id, t.message.as_deref()?)))
                        .collect::<BTreeMap<_, _>>()
                );
            }
            site.status(
                "Killed",
                failed
                    .iter()
                    .filter_map(|t| t.message.as_deref())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
    }
}

async fn fresh(
    o: &Options,
    worker: &mut Worker,
    ws: &Workspace,
    site: &mut Site,
    request: Value,
    checks: &[BTreeMap<String, usize>],
    timeout_ms: u64,
) -> Result<()> {
    let changed = site.changed();
    if site.path.ends_with(".erb")
        && let Err(e) = mutate::validate_erb(&changed)
    {
        site.status("CompileError", e.to_string());
        return Ok(());
    }
    ws.edit(&site.path, &site.source, &changed)?;
    let result: Result<()> = async {
        if site.path.ends_with(".rb") {
            let escaped = site.path.replace('\'', "'\\''");
            if !worker.shell(&format!("ruby -c './{escaped}'")).await? {
                site.status("CompileError", "Ruby syntax check failed");
                return Ok(());
            }
        }
        for (cmd, original) in o.checker.iter().zip(checks) {
            let diagnostics = worker.diagnostics(cmd).await?;
            if let Some((diagnostic, _)) = diagnostics
                .iter()
                .find(|(line, n)| **n > original.get(*line).copied().unwrap_or_default())
            {
                site.status("CompileError", diagnostic.clone());
                return Ok(());
            }
        }
        classify(
            site,
            worker.run(request, None, timeout_ms).await?,
            o.coverage,
        );
        Ok(())
    }
    .await;
    ws.restore(&site.path, &site.source)?;
    result
}

fn preload_eligible(o: &Options, base: &Baseline, site: &Site) -> bool {
    cfg!(target_os = "linux")
        && o.preload != Preload::Off
        && o.checker.is_empty()
        && o.plugin.is_empty()
        && !site.edit.static_site
        && base.switch_ids.contains(&site.index)
}

// Reserve one job per worker before any worker can claim the remaining jobs.
fn dispatch<T>(jobs: Vec<T>, count: usize) -> impl Iterator<Item = impl Iterator<Item = T>> {
    let mut jobs = jobs.into_iter();
    let reserved: Vec<_> = jobs.by_ref().take(count).collect();
    let pending = Arc::new(Mutex::new(jobs));
    reserved.into_iter().map(move |first| {
        let pending = pending.clone();
        std::iter::once(first).chain(std::iter::from_fn(move || pending.lock().unwrap().next()))
    })
}

async fn execute(
    o: Arc<Options>,
    base: Arc<Baseline>,
    files: Arc<Vec<String>>,
    id: usize,
    mut jobs: impl Iterator<Item = Site>,
    tx: mpsc::Sender<Site>,
) -> Result<(usize, usize)> {
    let ws = Workspace::new(&o, &files)?;
    let mut worker = Worker::new(&o, &ws.root, id)?;
    worker.slot_databases = base.slot_databases.clone();
    if let Some(cmd) = &o.build_command {
        ensure!(worker.shell(cmd).await?, "Worker build failed")
    }
    let mut loaded = false;
    let mut preload_failed = false;
    let mut uses = 0;
    let mut installed = HashMap::new();
    let all_tests = json!(
        base.tests
            .iter()
            .filter(|t| t.status == "passed")
            .map(|t| &t.id)
            .collect::<Vec<_>>()
    );
    let eligible_count = all_tests.as_array().unwrap().len();
    let example_timeout = o.example_timeout_ms.map(|ms| {
        if ms != 0 {
            return ms;
        }
        let slowest = base
            .tests
            .iter()
            .filter(|t| t.status == "passed")
            .map(|t| t.duration_ms)
            .max()
            .unwrap_or_default();
        slowest
            .saturating_add(slowest.div_ceil(2))
            .saturating_add(5000)
    });
    let mut retry = None;
    let mut confirming = false;
    while let Some(mut site) = retry.take().or_else(|| jobs.next()) {
        let tests = if site.edit.static_site {
            &all_tests
        } else {
            site.record.get("coveredBy").unwrap_or(&all_tests)
        };
        let timeout_ms = base.timeout_for(&o, tests, eligible_count);
        let files = site
            .file_scope
            .as_ref()
            .map_or(&base.files, |scope| &scope.files);
        let mut req = json!({"files":files,"tests":tests,"active":site.index.to_string()});
        if o.plugin.is_empty() {
            req["failures_only"] = json!(true);
        } else {
            req["mutant"] = site.record.clone();
        }
        // The same request reaches fresh workers and forked preload children.
        // Keep the selection intact and let each framework order its tests.
        if o.fast_first
            && !o.no_bail
            && let Some(ids) = tests.as_array().filter(|ids| ids.len() > 1)
            && let Some(times) = ids
                .iter()
                .map(|id| base.durations.get(id.as_str()?))
                .collect::<Option<Vec<_>>>()
        {
            req["fast_first"] = json!(times);
        }
        let candidates = site.line_candidates.as_deref();
        // Load the same spec files as the line selection, including suite hooks,
        // while filtering execution down to the measured example IDs.
        if o.runner.as_deref() == Some("rspec") {
            if site.edit.static_site
                || site.record.get("coveredBy").is_none()
                || site.file_scope.is_some()
            {
                req["full_suite"] = json!(true);
            } else if let Some(ids) = candidates.and_then(Value::as_array) {
                let paths = ids
                    .iter()
                    .map(|id| rspec_path(id.as_str()?))
                    .collect::<Option<BTreeSet<_>>>()
                    .context("Invalid RSpec example ID")?;
                req["files"] = json!(paths);
                req["full_suite"] = json!(true);
            }
        }
        if let Some(ms) = example_timeout {
            req["example_timeout_ms"] = json!(ms);
        }
        let can_preload = !preload_failed && preload_eligible(&o, &base, &site);
        if can_preload {
            if !loaded || o.max_worker_reuse > 0 && uses >= o.max_worker_reuse {
                worker.stop();
                if installed.is_empty() {
                    for (path, code) in &base.switched {
                        let original = std::fs::read_to_string(ws.root.join(path))?;
                        ws.edit(path, &original, code)?;
                        installed.insert(path, original);
                    }
                }
                if let Some(state) = &o.compact {
                    state
                        .lock()
                        .unwrap()
                        .begin(id, &site, "preload", confirming);
                }
                match worker.preload(json!({"files":base.files})).await {
                    Ok(()) => {
                        loaded = true;
                        uses = 0;
                    }
                    Err(e) if o.preload == Preload::Auto => {
                        preload_failed = true;
                        o.log(
                            Level::Warn,
                            &format!("Preload unavailable, using fresh Ruby: {e:#}"),
                        )?;
                        loaded = false;
                    }
                    Err(e) => return Err(e),
                }
            }
        } else if o.preload == Preload::Required && !site.edit.static_site {
            bail!("No safe preload for {}:{}", site.path, site.line)
        }
        // SimpleCov can attribute before(:context) to the preceding spec. A
        // candidate kill is conclusive, but a survivor needs the full suite.
        // A test can assert a value cached by an earlier example without
        // reaching its expression. Confirm survivors against the original IDs.
        let confirm = !confirming
            && (candidates.is_some()
                || (base.fallbacks.contains(&site.index)
                    && tests
                        .as_array()
                        .is_some_and(|ids| ids.len() < eligible_count)));
        if let Some(state) = &o.compact {
            state
                .lock()
                .unwrap()
                .begin(id, &site, "mutation", confirming);
        }
        if can_preload && loaded {
            let r = worker.run(req, None, timeout_ms).await?;
            if r.timeout.is_some() || r.error.is_some() {
                loaded = false;
                worker.stop();
            }
            classify(&mut site, r, o.coverage);
            uses += 1;
        } else {
            worker.stop();
            loaded = false;
            for (path, original) in installed.drain() {
                ws.restore(path, &original)?
            }
            fresh(
                &o,
                &mut worker,
                &ws,
                &mut site,
                req,
                &base.checks,
                timeout_ms,
            )
            .await?;
        }
        if let Some(state) = &o.compact {
            state.lock().unwrap().end(id);
        }
        confirming = confirm && site.record["status"] == "Survived";
        if confirming {
            site.status("Pending", "");
            if let Some(ids) = site.line_candidates.as_deref() {
                site.record["coveredBy"] = ids.clone();
            } else {
                site.record.as_object_mut().unwrap().remove("coveredBy");
            }
            retry = Some(site);
        } else {
            tx.send(site).await?;
        }
    }
    Ok((worker.preloaded, worker.fresh))
}

fn progress(
    o: &Options,
    site: &Site,
    done: usize,
    total: usize,
    start: Option<(Instant, usize)>,
) -> Result<()> {
    o.log(
        Level::Trace,
        &format!(
            "{}:{} {} {}",
            site.path, site.line, site.record["id"], site.record["status"]
        ),
    )?;
    report::progress(o, &site.path, &site.record, done, total, start)?;
    if std::env::var("RMT_EDITOR_PROGRESS").as_deref() == Ok("1") {
        println!(
            "{}",
            json!({"file":site.path.as_ref(),"mutant":site.record})
        );
        std::io::stdout().flush()?;
    }
    Ok(())
}

fn imported_coverage(o: &Options) -> Result<Option<Coverage>> {
    let imported = o
        .coverage_file
        .as_ref()
        .map(|path| {
            Coverage::load(
                path,
                o.coverage == CoverageMode::PerTest,
                true,
                o.coverage_manifest.as_deref(),
            )
        })
        .transpose()?;
    if let Some(c) = &imported {
        c.verify_runner(o.runner.as_deref().context("Missing runner")?)?;
    }
    Ok(imported)
}

pub async fn run(mut o: Options, mut project: Project, common: Option<Vec<Site>>) -> Result<bool> {
    let saved = crate::baseline::load(&o)?;
    let mut imported = None;
    if o.shard_strategy == "cost" {
        imported = imported_coverage(&o)?;
        let original = saved.as_ref().context("Missing shared baseline")?;
        let estimates = costs(
            &o,
            &project.sites,
            imported.as_ref().context("Missing coverage")?,
            original,
        )?;
        crate::shard::balance(
            o.partition.as_mut().context("Missing partition")?,
            &mut project,
            &original.checksum,
            estimates,
        )?;
    }
    if o.quiet || !o.reporter("progress-compact") {
        return run_inner(o, project, saved, imported, common).await;
    }
    let state = Arc::new(std::sync::Mutex::new(report::Compact::new(
        &o,
        project.sites.len(),
    )));
    o.compact = Some(state.clone());
    let interval = std::time::Duration::from_secs(o.progress_interval.get().into());
    let run = run_inner(o, project, saved, imported, common);
    tokio::pin!(run);
    loop {
        tokio::select! {
            result = &mut run => {
                state.lock().unwrap().summary(matches!(result, Ok(true)))?;
                return result;
            }
            _ = tokio::time::sleep(interval) => state.lock().unwrap().heartbeat()?,
        }
    }
}

async fn run_inner(
    mut o: Options,
    mut project: Project,
    saved: Option<crate::baseline::Original>,
    imported: Option<Coverage>,
    common: Option<Vec<Site>>,
) -> Result<bool> {
    ensure!(
        o.partition.is_some() || o.pr.is_some() || o.allow_empty || !project.sites.is_empty(),
        "No matching mutations. Check --mutate or use --allow-empty"
    );
    for site in project
        .sites
        .iter_mut()
        .filter(|s| s.pending() && s.edit.static_site)
    {
        static_policy(&o, site)?
    }
    if project.sites.is_empty()
        && o.prepare_baseline.is_none()
        && (!o.dry_run_only || o.partition.is_some())
    {
        return report::finish(&o, &document(&o, &[], &[]));
    }
    ensure!(
        o.runner.is_some() && !project.tests.is_empty(),
        "No matching test files. Set --runner and --tests"
    );
    o.log(
        Level::Debug,
        &format!(
            "Ruby {} with {:?}, {} files selected",
            project.runtime,
            o.runner,
            project.tests.len()
        ),
    )?;
    // Shared instrumentation verifies the common plan, even on a Ruby-only shard.
    o.cover_views = common
        .as_deref()
        .unwrap_or(&project.sites)
        .iter()
        .any(|s| s.pending() && s.path.ends_with(".erb"));
    let base = Arc::new(
        if o.partition.is_some() && !o.dry_run_only && !project.sites.iter().any(Site::pending) {
            Baseline::default()
        } else {
            baseline(&o, &mut project, saved, imported, common, None).await?
        },
    );
    if o.dry_run_only || o.prepare_baseline.is_some() {
        if let Some(state) = &o.compact {
            state.lock().unwrap().baseline_tests =
                crate::process::BaselineProgress::selected(&base.tests);
        }
        if !o.quiet {
            let passed = base.tests.iter().filter(|t| t.status == "passed").count();
            crate::stderr_line(if passed == 0 {
                "No eligible tests. No mutations executed.".to_owned()
            } else {
                format!("Original suite passed ({passed} tests). No mutations executed.")
            })?;
        }
        return Ok(true);
    }
    let mut cache = crate::cache::Cache::open(&o, &project)?;
    let o = Arc::new(o);
    let total = project.sites.len();
    let mut done = 0;
    let mut jobs = Vec::new();
    for site in &mut project.sites {
        if site.pending() && !cache.reuse(site)? {
            jobs.push(site.clone());
        }
    }
    if o.reporter("event-recorder") {
        report::event(
            &o,
            1,
            "onMutationTestingPlanReady",
            &document(&o, &project.sites, &base.tests),
        )?;
    }
    for site in project.sites.iter().filter(|s| !s.pending()) {
        done += 1;
        progress(&o, site, done, total, None)?;
    }
    let count = o.workers()?.min(jobs.len());
    jobs.sort_by_key(|site| !preload_eligible(&o, &base, site));
    let files = Arc::new(project.files);
    let (tx, mut rx) = mpsc::channel(count.max(1));
    let mut workers = JoinSet::new();
    let start = Some((Instant::now(), done));
    if let Some(state) = &o.compact {
        state.lock().unwrap().mutation_start = start;
    }
    for (n, jobs) in dispatch(jobs, count).enumerate() {
        let id = n + 1;
        let task = execute(o.clone(), base.clone(), files.clone(), id, jobs, tx.clone());
        let compact = o.compact.clone();
        workers.spawn(async move {
            let result = task.await;
            // The receiver drains sibling workers before join errors surface.
            if result.is_err()
                && let Some(state) = compact
            {
                state.lock().unwrap().failed(id)?;
            }
            result
        });
    }
    drop(tx);
    while let Some(site) = rx.recv().await {
        done += 1;
        // Common switch IDs stay global even after filtering to one shard.
        let i = if project
            .sites
            .get(site.index)
            .is_some_and(|s| s.index == site.index)
        {
            site.index
        } else {
            project
                .sites
                .binary_search_by_key(&site.index, |s| s.index)
                .map_err(|_| anyhow::anyhow!("Unknown mutation result"))?
        };
        cache.record(&site, &project.sites[i])?;
        progress(&o, &site, done, total, start)?;
        project.sites[i] = site;
    }
    let (mut preloaded, mut fresh) = (0, 0);
    while let Some(result) = workers.join_next().await {
        let (p, f) = result??;
        preloaded += p;
        fresh += f;
    }
    ensure!(done == total, "Missing results");
    if o.verbose {
        o.log(
            Level::Info,
            &format!("Mutations executed: {preloaded} preloaded, {fresh} fresh"),
        )?;
    }
    let doc = document(&o, &project.sites, &base.tests);
    cache.finish(&doc)?;
    plugins::report(&o, &doc)?;
    let result = report::finish(&o, &doc);
    if let Some(s) = project
        .sites
        .iter()
        .filter(|s| s.record["status"] == "RuntimeError")
        .min_by_key(|s| s.diagnostic.is_none())
    {
        let message = format!(
            "Mutation at {}:{} had a runner error: {}",
            s.path,
            s.line,
            s.diagnostic
                .clone()
                .unwrap_or_else(|| s.record["statusReason"].to_string())
        );
        if let Err(error) = result {
            return Err(error.context(message));
        }
        bail!(message);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn idle_worker_claims_all_unreserved_jobs() {
        let mut workers = dispatch(vec![1, 2, 3, 4, 5], 2);
        let busy = workers.next().unwrap();
        let idle = workers.next().unwrap();
        assert_eq!(idle.collect::<Vec<_>>(), [2, 3, 4, 5]);
        assert_eq!(busy.collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn cost_uses_distinct_passing_examples_and_falls_back_for_missing_evidence() -> Result<()> {
        let o = Options::try_parse_from(["run"])?;
        let original = serde_json::from_value(json!({
            "inputs":"", "request":"", "environment":"", "elapsed":{"secs":1,"nanos":0},
            "startup":{"lines":{},"branches":{}},
            "tests":[
                {"id":"rspec:a", "file":"spec.rb", "line":1, "name":"fast","duration_ms":2, "status":"passed"},
                {"id":"rspec:b", "file":"spec.rb", "line":2, "name":"slow","duration_ms":90, "status":"passed"},
                {"id":"rspec:c", "file":"spec.rb", "line":2, "name":"skip","duration_ms":700, "status":"skipped"}
            ]
        }))?;
        let coverage = serde_json::from_value(json!({
            "meta":{"schema_version":"1.0","line_coverage":true,"command_name":"RSpec"},
            "contexts":["spec.rb:1","rspec:a","spec.rb:2"],
            "coverage":{"fee.rb":{"lines":[1,1,1,null],"contexts":{"0":"1","1":"1","2":"2"}}}
        }))?;
        let sites = fee_sites()?;
        let weights: Vec<_> = costs(&o, &sites, &coverage, &original)?
            .into_iter()
            .map(|(_, cost)| cost)
            .collect();
        assert_eq!(weights, [2, 90, 92, 92]);
        Ok(())
    }

    fn fee_sites() -> Result<Vec<Site>> {
        let source = "def fee(n)\n  n + 1\nend\n";
        let edit = mutate::generate("fee.rb", source, false)?
            .into_iter()
            .find(|e| e.replacement == "-")
            .context("fee addition")?;
        Ok((1..=4)
            .map(|line| Site {
                path: "fee.rb".into(),
                source: source.into(),
                edit: edit.clone(),
                line,
                end_line: line,
                record: json!({"id":line.to_string(),"status":"Pending"}),
                diagnostic: None,
                line_candidates: None,
                file_scope: None,
                index: line - 1,
            })
            .collect())
    }

    #[test]
    fn shared_switches_count_boot_once_and_keep_disjoint_worker_evidence() -> Result<()> {
        use crate::baseline::instrumented::{Observation, combine};
        let project = Project {
            sites: fee_sites()?,
            files: vec![],
            tests: vec![],
            runtime: String::new(),
            ruby_build: String::new(),
            merge_base: None,
        };
        let plan = Plan {
            locations: vec![("fee.rb".into(), 2, 3)],
            startup_sites: vec![1],
            ..Plan::default()
        };
        let pass = |id: &str, boot: u64| -> Result<Observation> {
            let test = serde_json::from_value(json!({
                "id":id,"name":id,"file":"spec.rb","line":1,"status":"passed"
            }))?;
            Ok(Observation {
                tests: vec![test],
                elapsed: Duration::from_millis(20),
                startup: serde_json::from_value(json!({
                    "lines":{"fee.rb":[2]},
                    "branches":{"fee.rb":[{"line":2,"column":3,"hits":boot}]}
                }))?,
                hits: vec![Some(boot + 1)],
                probes: HashMap::from([(0, BTreeMap::from([(id.to_owned(), 1)]))]),
                context_groups: HashMap::from([(id.to_owned(), format!("group-{id}"))]),
            })
        };
        let merge = |boot| {
            let passes = vec![pass("a", 2)?, pass("b", boot)?];
            let tests = passes.iter().flat_map(|p| p.tests.clone()).collect();
            combine(&plan, &project, tests, passes)
        };
        let measured = merge(2)?;
        assert_eq!(measured.hits, [Some(4)]);
        assert!(measured.startup.entered("fee.rb", 2, 3));
        assert_eq!(measured.probes[&0].len(), 2);
        assert_eq!(measured.context_groups["b"], "group-b");
        assert_eq!(measured.elapsed, Duration::from_millis(40));
        assert!(merge(1).is_err());
        Ok(())
    }

    #[test]
    fn mutation_summary_counts_passes_without_test_metadata() -> Result<()> {
        for (skipped, status) in [(0, "Survived"), (1, "RuntimeError")] {
            let mut site = fee_sites()?.remove(0);
            let response = serde_json::from_value(json!({
                "tests":[], "summary":{"completed":3,"skipped":skipped,"duration_ms":42}
            }))?;
            classify(&mut site, response, CoverageMode::PerTest);
            assert_eq!(site.record["status"], status);
            assert_eq!(site.record["testsCompleted"], 3);
            assert_eq!(site.record["duration"], 42);
        }
        Ok(())
    }

    #[test]
    fn shared_probe_extends_only_the_full_selection_deadline() {
        let mut base = Baseline {
            timeout_ms: 5000,
            shared_probe_timeout_ms: 8000,
            ..Default::default()
        };
        let mut o = Options::try_parse_from(["run", "--timeout-ms", "250"]).unwrap();
        let full = json!(["fast", "slow"]);
        let subset = json!(["fast"]);
        assert_eq!(base.timeout_for(&o, &full, 2), 8000);
        assert_eq!(base.timeout_for(&o, &subset, 2), 5000);

        base.durations = HashMap::from([("fast".into(), 1), ("slow".into(), 2001)]);
        o.selected_timeout_floor_ms = Some(800);
        assert_eq!(base.timeout_for(&o, &subset, 2), 800);
        assert_eq!(base.timeout_for(&o, &full, 2), 8000);
        o.selected_timeout_floor_ms = Some(9000);
        assert_eq!(base.timeout_for(&o, &subset, 2), 5000);
        base.shared_probe_timeout_ms = 4000;
        assert_eq!(base.timeout_for(&o, &full, 2), 5000);
    }

    #[test]
    fn selected_timeout_preserves_full_budget_for_unknown_or_full_selection() {
        let base = Baseline {
            timeout_ms: 5000,
            overhead_ms: 100,
            durations: HashMap::from([("fast".into(), 0), ("slow".into(), 2001)]),
            ..Default::default()
        };
        let mut o = Options::try_parse_from(["run", "--timeout-ms", "250"]).unwrap();
        assert_eq!(base.selected_timeout(&o, &json!(["fast"])), None);
        o.selected_timeout_floor_ms = Some(800);
        assert_eq!(base.selected_timeout(&o, &json!(["fast"])), Some(800));
        assert_eq!(base.selected_timeout(&o, &json!(["slow"])), Some(3400));
        for ids in [json!([]), json!(["unknown"]), json!(["fast", "slow"])] {
            assert_eq!(base.selected_timeout(&o, &ids), None);
        }
    }
}
