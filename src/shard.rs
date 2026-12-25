//! A shard carries commitments to the complete selection and the run inputs.
//! Merge validates those commitments without loading the application again.
use crate::{cache::update, options::Options, project::Project, report};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashSet},
    env, fs,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Partition {
    // None denotes arbitrary ID lists. Numbered shards must all be present,
    // even those to which no ID hashes.
    pub(crate) number: Option<u32>,
    total: Option<u32>,
    inputs: String,
    commit: Option<String>,
    run: String,
    selection: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_baseline: Option<String>,
}

impl Partition {
    fn commitment(&self, selection: &BTreeMap<String, String>, config: &Value) -> Result<String> {
        digest((
            selection,
            config,
            self.total,
            &self.commit,
            &self.run,
            &self.inputs,
        ))
    }
}

// Start the most expensive sites first. Equal loads prefer the lower slot.
// At most one slot per mutation is needed, even for very large shard counts.
pub(crate) fn assign(mut costs: Vec<(String, u128)>, total: u32) -> BTreeMap<String, u32> {
    costs.sort_unstable_by(|(a, x), (b, y)| y.cmp(x).then_with(|| a.cmp(b)));
    let mut slots: BinaryHeap<_> = (1..=total)
        .take(costs.len())
        .map(|i| Reverse((0_u128, i)))
        .collect();
    let mut owners = BTreeMap::new();
    for (id, cost) in costs {
        let mut slot = slots.peek_mut().expect("a numbered shard");
        let Reverse((load, number)) = &mut *slot;
        owners.insert(id, *number);
        *load += cost;
    }
    owners
}

pub fn balance(
    part: &mut Partition,
    project: &mut Project,
    checksum: &str,
    costs: Vec<(String, u128)>,
) -> Result<()> {
    let total = part.total.context("Missing shard count")?;
    let number = part.number.context("Missing shard number")?;
    let owners = assign(costs, total);
    part.cost_baseline = Some(checksum.to_owned());
    part.selection = digest((&part.selection, checksum, &owners))?;
    project
        .sites
        .retain(|site| owners[site.record["id"].as_str().unwrap()] == number);
    for (index, site) in project.sites.iter_mut().enumerate() {
        site.index = index;
    }
    Ok(())
}

fn owner(id: &str, total: u32) -> Result<u32> {
    ensure!(
        id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid mutation ID"
    );
    Ok((u128::from_str_radix(id, 16)? % u128::from(total)) as u32 + 1)
}

pub(crate) fn digest(value: impl Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&value)?)))
}

fn inputs(o: &Options, p: &Project) -> Result<(String, Option<String>, String)> {
    let mut h = Sha256::new();
    let settings = json!([
        p.runtime,
        p.tests,
        o.runner,
        o.rails,
        o.shared_read_only,
        o.baseline_resource,
        o.exclude_test,
        o.exclude_tag,
        o.coverage,
        o.ignored_coverage,
        o.counterless_coverage,
        o.static_policy,
        o.pr,
        o.diff_scope,
        o.mutate,
        o.tests,
        o.exclude,
        o.ignore,
        o.no_bail,
        o.fast_first,
        o.preload,
        o.timeout_ms,
        o.selected_timeout_floor_ms,
        o.example_timeout_ms,
        o.timeout_factor,
        o.baseline_timeout,
        o.retries,
        o.ruby_arg,
        o.build_command,
        o.checker,
        o.plugin,
        o.in_place,
        o.max_worker_reuse
    ]);
    let commit = o.commit.clone();
    if let Some(head) = &commit {
        update(&mut h, "HEAD", head.as_bytes());
    }
    for name in [
        "GITHUB_RUN_ID",
        "GITHUB_RUN_ATTEMPT",
        "RMT_RUN_ID",
        "RMT_RUN_ATTEMPT",
    ] {
        if let Ok(id) = env::var(name) {
            update(&mut h, name, id.as_bytes());
        }
    }
    // These must match across suites. Test selection, plugins, coverage
    // artifacts and other runner inputs are checked within each suite.
    update(&mut h, "runtime", p.runtime.as_bytes());
    update(
        &mut h,
        "base",
        p.merge_base.as_deref().unwrap_or_default().as_bytes(),
    );
    let run = format!("{:x}", h.clone().finalize());
    update(&mut h, "settings", &serde_json::to_vec(&settings)?);
    for (name, path) in [
        (
            "coverage",
            o.coverage_file
                .as_deref()
                .map(ruby_mutation_testing::coverage::Coverage::report_path),
        ),
        ("manifest", o.coverage_manifest.clone()),
    ] {
        if let Some(path) = path {
            update(
                &mut h,
                name,
                &fs::read(&path).with_context(|| path.display().to_string())?,
            );
        }
    }
    Ok((crate::cache::project_inputs(h, o, p, None)?.0, commit, run))
}

fn identity(path: &str, source: &str, m: &Value) -> Result<String> {
    digest((
        path,
        source,
        &m["mutatorName"],
        &m["replacement"],
        &m["location"],
    ))
}

pub fn select(o: &mut Options, p: &mut Project) -> Result<()> {
    ensure!(
        env::var_os("RMT_EDITOR_IDS").is_none(),
        "Editor selections cannot be sharded"
    );
    let mut requested = HashSet::new();
    let (number, total) = if let Some(spec) = &o.shard {
        let (i, n) = spec.split_once('/').context("Expected --shard I/N")?;
        let (i, n) = (i.parse::<u32>()?, n.parse::<u32>()?);
        ensure!(i > 0 && i <= n, "Expected 1 <= shard number <= total");
        ensure!(
            o.prepare_baseline.is_none() || i == 1,
            "Numbered baseline preparation requires --shard 1/N"
        );
        (Some(i), Some(n))
    } else if o.prepare_baseline.is_some() {
        (None, None)
    } else {
        let path = o.ids_file.as_ref().context("Missing ID list")?;
        for line in fs::read_to_string(path)
            .with_context(|| path.display().to_string())?
            .lines()
        {
            let id = line.trim();
            ensure!(
                !id.is_empty() && requested.insert(id.to_owned()),
                "Empty or duplicate mutation ID in {}",
                path.display()
            );
        }
        (None, None)
    };
    let mut selection = BTreeMap::new();
    let mut sources = BTreeMap::new();
    let mut selected = vec![];
    for mut site in p.sites.drain(..) {
        let id = site.record["id"].as_str().context("Missing mutation ID")?;
        let source = sources
            .entry(site.path.clone())
            .or_insert_with(|| format!("{:x}", Sha256::digest(site.source.as_bytes())));
        selection.insert(id.to_owned(), identity(&site.path, source, &site.record)?);
        // A numbered preparation reserves slot 1 but covers the full plan.
        let keep = o.prepare_baseline.is_some()
            || o.shard_strategy == "cost"
            || if let Some(n) = total {
                Some(owner(id, n)?) == number
            } else {
                requested.remove(id)
            };
        if keep {
            site.index = selected.len();
            selected.push(site);
        }
    }
    ensure!(
        requested.is_empty(),
        "ID file contains mutations outside the selection"
    );
    p.sites = selected;
    o.baseline_resource.sort();
    let (inputs, commit, run) = inputs(o, p)?;
    if o.uses_baseline() {
        o.baseline_shards = total;
        o.baseline_environment = Some(crate::baseline::environment(
            &o.baseline_resource,
            number.unwrap_or(0),
            total,
        )?);
        // Bind to discovery before partitioning. The actual test request
        // is compared separately after coverage narrows each shard.
        o.baseline_key = Some(digest((
            env!("CARGO_PKG_VERSION"),
            &inputs,
            &p.ruby_build,
            &o.baseline_resource,
            &selection,
            &o.concurrency,
            &o.temp_dir,
            o.runner_log.is_some(),
        ))?);
        if o.prepare_baseline.is_some() {
            return Ok(());
        }
    }
    let mut h = Sha256::new();
    update(&mut h, "project", inputs.as_bytes());
    crate::cache::environment_inputs(&mut h, p, true)?;
    let inputs = format!("{:x}", h.finalize());
    let mut partition = Partition {
        number,
        total,
        selection: String::new(),
        cost_baseline: None,
        inputs,
        commit,
        run,
    };
    partition.selection = partition.commitment(&selection, &crate::report_config(o))?;
    o.partition = Some(partition);
    o.threshold = None;
    o.changed_threshold = None;
    o.reporters.retain(|r| r != "dashboard");
    if !o.reporter("json") {
        o.reporters.push("json".into());
    }
    Ok(())
}

#[derive(Default)]
struct Suite {
    config: Value,
    expected: Option<Partition>,
    numbers: HashSet<u32>,
    owners: BTreeMap<String, u32>,
    selection: BTreeMap<String, String>,
    files: BTreeMap<String, Value>,
    tests: BTreeMap<String, (String, Value)>,
}

impl Suite {
    fn add(&mut self, part: Value, config: Value, mut meta: Partition) -> Result<()> {
        let index = meta.number.take();
        if let Some(total) = meta.total {
            let i = index.context("Missing shard number")?;
            ensure!(
                i > 0 && i <= total && self.numbers.insert(i),
                "Duplicate or invalid shard {i}/{total}"
            );
        } else {
            ensure!(
                index.is_none() && meta.cost_baseline.is_none(),
                "Missing shard count"
            );
        }
        if self.expected.is_none() {
            self.config = config.clone();
            self.expected = Some(meta.clone());
        }
        ensure!(
            self.expected.as_ref() == Some(&meta) && config == self.config,
            "Mixed shard inputs"
        );
        for (path, file) in part["files"].as_object().context("Missing files")? {
            let source = format!(
                "{:x}",
                Sha256::digest(
                    file["source"]
                        .as_str()
                        .context("Missing source")?
                        .as_bytes()
                )
            );
            let items = file["mutants"].as_array().context("Missing mutants")?;
            ensure!(!items.is_empty(), "Empty file in shard report");
            for m in items {
                let id = report::completed_id(m)?;
                if meta.cost_baseline.is_some() {
                    self.owners
                        .insert(id.to_owned(), index.context("Missing shard number")?);
                } else if let Some(n) = meta.total {
                    ensure!(
                        Some(owner(id, n)?) == index,
                        "Mutation {id} assigned to the wrong shard"
                    );
                }
                ensure!(
                    self.selection
                        .insert(id.to_owned(), identity(path, &source, m)?)
                        .is_none(),
                    "Overlapping mutation {id}"
                );
            }
            let target = self.files.entry(path.clone()).or_default();
            if target.is_null() {
                *target = file.clone();
            } else {
                ensure!(
                    target["source"] == file["source"] && target["language"] == file["language"],
                    "Conflicting source for {path}"
                );
                target["mutants"]
                    .as_array_mut()
                    .context("Missing mutants")?
                    .extend_from_slice(items);
            }
        }
        for (path, file) in part["testFiles"].as_object().context("Missing testFiles")? {
            for test in file["tests"].as_array().context("Missing tests")? {
                let id = test["id"].as_str().context("Missing test ID")?;
                let entry = (path.clone(), test.clone());
                if let Some(old) = self.tests.insert(id.to_owned(), entry.clone()) {
                    ensure!(old == entry, "Conflicting test {id}");
                }
            }
        }
        Ok(())
    }

    fn validate(&self) -> Result<&Partition> {
        let meta = self.expected.as_ref().context("Missing shard metadata")?;
        ensure!(
            meta.total.is_none_or(|n| self.numbers.len() == n as usize),
            "Incomplete shard set"
        );
        let mut commitment = meta.commitment(&self.selection, &self.config)?;
        if let Some(checksum) = &meta.cost_baseline {
            commitment = digest((&commitment, checksum, &self.owners))?;
        }
        ensure!(
            commitment == meta.selection,
            "Incomplete or inconsistent mutation selection"
        );
        for file in self.files.values() {
            for mutant in file["mutants"].as_array().context("Missing mutants")? {
                for key in ["coveredBy", "killedBy"] {
                    if let Some(ids) = mutant.get(key) {
                        for id in ids.as_array().context("Invalid test references")? {
                            let id = id.as_str().context("Invalid test ID")?;
                            ensure!(self.tests.contains_key(id), "Unknown test {id} in {key}");
                        }
                    }
                }
            }
        }
        Ok(meta)
    }
}

fn combine_result(first: &mut Value, mut second: Value) -> Result<()> {
    // Ignored and uncovered suites provided no verdict. A compile failure
    // cannot confirm survival. A detection in either suite is definitive.
    let priority = |m: &Value| match m["status"].as_str() {
        Some("Killed") => 5,
        Some("Timeout") => 4,
        Some("CompileError") => 3,
        Some("Survived") => 2,
        Some("NoCoverage") => 1,
        _ => 0,
    };
    if priority(&second) > priority(first) {
        std::mem::swap(first, &mut second);
    }
    if second["status"] == "Ignored" {
        return Ok(());
    }
    for key in ["coveredBy", "killedBy"] {
        if key == "coveredBy" && (first.get(key).is_none() || second.get(key).is_none()) {
            first.as_object_mut().unwrap().remove(key);
        } else if let Some(ids) = second[key].as_array().filter(|ids| !ids.is_empty()) {
            let combined = first[key]
                .as_array_mut()
                .context("Missing test references")?;
            combined.extend_from_slice(ids);
            combined.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            combined.dedup();
        }
    }
    for key in ["testsCompleted", "duration"] {
        if let Some(value) = second.get(key) {
            let total = first[key]
                .as_u64()
                .unwrap_or_default()
                .checked_add(value.as_u64().context("Invalid test measurement")?)
                .context("Test measurement overflow")?;
            first[key] = json!(total);
        }
    }
    Ok(())
}

fn combine(mut mini: Suite, spec: Suite) -> Result<Suite> {
    let a = mini.validate()?;
    let b = spec.validate()?;
    ensure!(
        a.commit.is_some()
            && a.commit == b.commit
            && a.run == b.run
            && mini.config["pr"] == spec.config["pr"]
            && mini.config["diffScope"] == spec.config["diffScope"],
        "combine requires the same Git commit, run, Ruby runtime and diff scope"
    );
    for (id, identity) in &spec.selection {
        ensure!(
            mini.selection.get(id).is_none_or(|other| other == identity),
            "Conflicting mutation {id}"
        );
    }
    mini.config = json!({"commit":a.commit, "pr":mini.config["pr"], "diffScope":mini.config["diffScope"],
        "runners":{"minitest":mini.config,"rspec":spec.config}});
    for (id, test) in spec.tests {
        ensure!(
            mini.tests.insert(id.clone(), test).is_none(),
            "Conflicting test {id}"
        );
    }
    for (path, mut file) in spec.files {
        let Some(target) = mini.files.get_mut(&path) else {
            mini.files.insert(path, file);
            continue;
        };
        ensure!(
            target["source"] == file["source"] && target["language"] == file["language"],
            "Conflicting source for {path}"
        );
        let items = target["mutants"]
            .as_array_mut()
            .context("Missing mutants")?;
        let existing: BTreeMap<_, _> = items
            .iter()
            .enumerate()
            .map(|(i, m)| (m["id"].as_str().unwrap().to_owned(), i))
            .collect();
        for m in file["mutants"]
            .as_array_mut()
            .context("Missing mutants")?
            .drain(..)
        {
            if let Some(&i) = existing.get(m["id"].as_str().unwrap()) {
                combine_result(&mut items[i], m)?;
            } else {
                items.push(m);
            }
        }
    }
    Ok(mini)
}

pub fn merge(o: &Options, both: bool) -> Result<bool> {
    ensure!(!o.inputs.is_empty(), "Expected JSON shard reports");
    let mut merged = crate::document(o, &[], &[]);
    let mut mini = Suite::default();
    let mut spec = Suite::default();
    for path in &o.inputs {
        let mut part = report::read_report(path, &merged)?;
        let mut config = part["config"].take();
        let meta: Partition = serde_json::from_value(
            config
                .as_object_mut()
                .and_then(|v| v.remove("shard"))
                .context("Expected a shard report")?,
        )?;
        let suite = if both {
            match config["runner"].as_str() {
                Some("minitest") => &mut mini,
                Some("rspec") => &mut spec,
                _ => anyhow::bail!("combine requires RSpec and Minitest shard reports"),
            }
        } else {
            &mut mini
        };
        suite.add(part, config, meta)?;
    }
    // Combining verdicts unions test IDs and can drop coverage from the
    // other runner. Attribute repeated failures within each suite first.
    let mut clusters = report::fallback_clusters(&mini.config, &mini.files);
    let suite = if both {
        ensure!(
            mini.expected.is_some() && spec.expected.is_some(),
            "combine requires both RSpec and Minitest shard reports"
        );
        clusters.extend(report::fallback_clusters(&spec.config, &spec.files));
        combine(mini, spec)?
    } else {
        mini.validate()?;
        mini
    };
    merged["config"] = suite.config;
    for (path, mut file) in suite.files {
        file["mutants"]
            .as_array_mut()
            .context("Missing mutants")?
            .sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        merged["files"][path] = file;
    }
    for (path, test) in suite.tests.into_values() {
        let file = &mut merged["testFiles"][path];
        if file.is_null() {
            *file = json!({"tests":[]});
        }
        file["tests"]
            .as_array_mut()
            .context("Missing tests")?
            .push(test);
    }
    report::finish_with_clusters(o, &merged, &clusters)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balances_expensive_sites_deterministically() -> Result<()> {
        let mut costs: Vec<_> = (0..6)
            .map(|i| (format!("{i:024x}"), if i % 2 == 0 { 100 } else { 1 }))
            .collect();
        let plan = assign(costs.clone(), 2);
        let mut hash = [0; 2];
        let mut weighted = [0; 2];
        for (id, cost) in &costs {
            hash[owner(id, 2)? as usize - 1] += cost;
            weighted[plan[id] as usize - 1] += cost;
        }
        assert_eq!(hash, [300, 3]);
        assert_eq!(weighted, [200, 103]);
        costs.reverse();
        assert_eq!(assign(costs.clone(), 2), plan);
        assert!(assign(costs, u32::MAX).values().all(|&i| i <= 6));
        assert!(assign(vec![], 1).is_empty());
        Ok(())
    }

    #[test]
    fn shared_verdict_requires_every_applicable_suite_to_pass() -> Result<()> {
        for (left, right, verdict) in [
            ("NoCoverage", "Ignored", "NoCoverage"),
            ("NoCoverage", "NoCoverage", "NoCoverage"),
            ("Survived", "Survived", "Survived"),
            ("Survived", "NoCoverage", "Survived"),
            ("Survived", "CompileError", "CompileError"),
            ("Survived", "Timeout", "Timeout"),
            ("Timeout", "Killed", "Killed"),
            ("Killed", "Killed", "Killed"),
        ] {
            for (a, b) in [(left, right), (right, left)] {
                let record = |status: &str| match status {
                    "Survived" => json!({"status":status,"killedBy":[]}),
                    "Killed" => json!({"status":status,"killedBy":["example"]}),
                    _ => json!({"status":status}),
                };
                let mut first = record(a);
                combine_result(&mut first, record(b))?;
                assert_eq!(first["status"], verdict, "{a} and {b}");
            }
        }
        let mut result = json!({"status":"Killed", "coveredBy":["a"], "killedBy":["a"]});
        combine_result(&mut result, json!({"status":"Killed", "killedBy":["b"]}))?;
        assert_eq!(result["killedBy"], json!(["a", "b"]));
        assert!(result.get("coveredBy").is_none());
        Ok(())
    }
}
