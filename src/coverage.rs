use crate::Test;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    process::Command,
};

#[derive(Deserialize)]
struct Metadata {
    schema_version: String,
    line_coverage: bool,
    command_name: String,
    #[serde(default)]
    command_names: Vec<String>,
    commit: Option<String>,
}

#[derive(Deserialize)]
struct FileCoverage {
    lines: Vec<serde_json::Value>,
    #[serde(default)]
    contexts: HashMap<usize, String>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
pub struct Branch {
    line: usize,
    column: usize,
    hits: u64,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Startup {
    lines: HashMap<String, HashSet<usize>>,
    branches: HashMap<String, Vec<Branch>>,
}
impl Startup {
    pub fn load(dir: &Path) -> Result<Self> {
        let data = fs::read(dir.join("startup.json"))
            .context("Missing startup coverage before the first test")?;
        Ok(serde_json::from_slice(&data)?)
    }
    pub fn agrees(&self, other: &Self, path: &str) -> bool {
        self.lines.get(path) == other.lines.get(path)
            && self.branches.get(path) == other.branches.get(path)
    }

    pub fn validate_branches(&self, path: &str, totals: &HashMap<String, Vec<Branch>>) -> bool {
        self.branches.get(path).is_none_or(|entries| {
            totals.get(path).is_some_and(|all| {
                let hits: HashMap<_, _> =
                    all.iter().map(|b| ((b.line, b.column), b.hits)).collect();
                entries
                    .iter()
                    .all(|b| b.hits > 0 && hits.get(&(b.line, b.column)) >= Some(&b.hits))
            })
        })
    }

    pub fn reached(&self, path: &str, line: usize) -> bool {
        self.lines
            .get(path)
            .is_some_and(|lines| lines.contains(&line))
    }
    pub fn branch_hits(&self, path: &str, line: usize, column: usize) -> u64 {
        self.branches
            .get(path)
            .and_then(|branches| {
                branches
                    .iter()
                    .find(|b| b.line == line && b.column == column && b.hits > 0)
            })
            .map_or(0, |b| b.hits)
    }
    pub fn entered(&self, path: &str, line: usize, column: usize) -> bool {
        self.branch_hits(path, line, column) > 0
    }
}

#[derive(Deserialize)]
pub struct Coverage {
    meta: Metadata,
    coverage: HashMap<String, FileCoverage>,
    #[serde(default)]
    errors: HashMap<String, serde_json::Value>,
    #[serde(default)]
    contexts: Vec<String>,
    #[serde(skip)]
    branches: HashMap<String, Vec<Branch>>,
    #[serde(skip)]
    runner: Option<String>,
}

#[derive(Deserialize)]
struct Manifest {
    sha256: String,
    run_id: String,
    runner: String,
    expected: Vec<String>,
    shards: Vec<Shard>,
}

#[derive(Deserialize)]
struct Shard {
    command_name: String,
    status: String,
    commit: String,
    run_id: String,
    runner: String,
}

impl Manifest {
    fn verify(&self, commands: &[String], head: &str, data: &[u8]) -> Result<()> {
        ensure!(
            self.sha256 == format!("{:x}", Sha256::digest(data)),
            "Coverage manifest checksum mismatch"
        );
        let expected: HashSet<_> = self.expected.iter().collect();
        ensure!(
            !self.run_id.is_empty()
                && !expected.is_empty()
                && expected.len() == self.expected.len()
                && expected.len() == commands.len()
                && expected == commands.iter().collect()
                && expected.len() == self.shards.len()
                && expected == self.shards.iter().map(|s| &s.command_name).collect(),
            "Missing, duplicate or unexpected coverage shards"
        );
        for shard in &self.shards {
            ensure!(
                !shard.command_name.is_empty()
                    && shard.status == "passed"
                    && shard.commit == head
                    && shard.run_id == self.run_id
                    && shard.runner == self.runner,
                "Failed, stale or incompatible coverage shard: {}",
                shard.command_name
            );
        }
        Ok(())
    }
}

impl Test {
    pub fn coverage_aliases(&self) -> [&str; 3] {
        let runner_id = self
            .id
            .split_once(':')
            .map_or(self.id.as_str(), |(_, id)| id);
        [&self.file, &self.id, runner_id]
    }
}

pub struct ContextIndex<'a> {
    tests: &'a [Test],
    locations: HashMap<String, Vec<usize>>,
}

impl<'a> ContextIndex<'a> {
    pub fn new(tests: &'a [Test]) -> Self {
        Self {
            tests,
            locations: Self::locations(tests.iter().enumerate()),
        }
    }

    pub fn locations(
        tests: impl Iterator<Item = (usize, &'a Test)>,
    ) -> HashMap<String, Vec<usize>> {
        let mut locations = HashMap::<String, Vec<usize>>::new();
        for (index, test) in tests {
            let location = format!("{}:{}", test.file, test.line);
            for key in std::iter::once(location.as_str()).chain(test.coverage_aliases()) {
                locations.entry(key.to_owned()).or_default().push(index);
            }
        }
        locations
    }

    pub fn validate(&self, keys: &[String]) -> Result<()> {
        let missing: HashSet<_> = keys
            .iter()
            .map(String::as_str)
            .filter(|&key| !matches!(key, "*" | "<static>") && !self.locations.contains_key(key))
            .collect();
        ensure!(
            missing.is_empty(),
            "Coverage contexts absent from baseline: {missing:?}"
        );
        Ok(())
    }

    pub fn matching(&self, keys: &[String]) -> Result<Vec<String>> {
        self.validate(keys)?;
        if keys
            .iter()
            .any(|key| matches!(key.as_str(), "*" | "<static>"))
        {
            return Ok(self.tests.iter().map(|test| test.id.clone()).collect());
        }
        // Multiple aliases may name the same example. Preserve baseline order.
        let mut indices: Vec<_> = keys
            .iter()
            .flat_map(|key| &self.locations[key])
            .copied()
            .collect();
        indices.sort_unstable();
        indices.dedup();
        Ok(indices
            .into_iter()
            .map(|i| self.tests[i].id.clone())
            .collect())
    }
}

impl Coverage {
    pub fn report_path(dir_or_file: &Path) -> std::path::PathBuf {
        if dir_or_file.is_dir() {
            dir_or_file.join("coverage.json")
        } else {
            dir_or_file.to_owned()
        }
    }

    pub fn load(
        dir_or_file: &Path,
        per_test: bool,
        external: bool,
        manifest: Option<&Path>,
    ) -> Result<Self> {
        let path = Self::report_path(dir_or_file);
        let data = fs::read(&path)
            .with_context(|| format!("Reading SimpleCov report {}", path.display()))?;
        let mut report: Self =
            serde_json::from_slice(&data).context("Invalid SimpleCov coverage.json")?;
        ensure!(
            report.meta.schema_version.starts_with("1.") && report.meta.line_coverage,
            "Expected SimpleCov JSON schema 1.x with line coverage"
        );
        ensure!(
            report.errors.is_empty() && !report.coverage.is_empty(),
            "Empty or errored SimpleCov report"
        );
        if external {
            let git = Command::new("git")
                .args(["rev-parse", "--verify", "HEAD"])
                .output()?;
            ensure!(
                git.status.success(),
                "Cannot establish HEAD for external coverage"
            );
            let head = std::str::from_utf8(&git.stdout)?.trim();
            ensure!(
                report.meta.commit.as_deref() == Some(head),
                "External coverage commit missing or different from HEAD"
            );
            let tracked = Command::new("git")
                .args(["diff", "--name-only", "-z", "HEAD", "--"])
                .output()?;
            let added = Command::new("git")
                .args([
                    "ls-files",
                    "--others",
                    "--exclude-standard",
                    "-z",
                    "--",
                    "*.rb",
                    "*.erb",
                    "Gemfile*",
                    "config/",
                    // Match discovery's installed bundle exclusion only for untracked files.
                    ":(exclude)vendor/bundle/",
                ])
                .output()?;
            for changes in [tracked, added] {
                ensure!(
                    changes.status.success(),
                    "Cannot verify external coverage checkout"
                );
                if let Some(path) = changes
                    .stdout
                    .split(|&byte| byte == 0)
                    .find(|p| !p.is_empty())
                {
                    anyhow::bail!(
                        "External coverage requires a clean tracked checkout with no untracked Ruby, ERB or configuration files. Check {:?}",
                        String::from_utf8_lossy(path)
                    );
                }
            }
            let meta = &mut report.meta;
            if meta.command_names.is_empty() {
                meta.command_names = meta.command_name.split(", ").map(str::to_owned).collect();
            }
            if let Some(path) = manifest {
                let manifest: Manifest = serde_json::from_slice(&fs::read(path)?)
                    .context("Invalid coverage manifest")?;
                manifest.verify(&meta.command_names, head, &data)?;
                report.runner = Some(manifest.runner);
            } else {
                ensure!(
                    meta.command_names.len() == 1,
                    "Collated coverage requires --coverage-manifest"
                );
                if let Some(name) = meta.command_names.first() {
                    report.runner = match name.to_lowercase().as_str() {
                        "minitest" => Some("minitest".into()),
                        "rspec" => Some("rspec".into()),
                        _ => None,
                    };
                }
            }
        } else {
            let branches = path.with_file_name("branches.json");
            if branches.try_exists()? {
                report.branches = serde_json::from_slice(&fs::read(branches)?)?;
                for entries in report.branches.values_mut() {
                    entries.sort_unstable_by_key(|b| (b.line, b.column));
                }
            }
        }
        if per_test {
            ensure!(
                !report.contexts.is_empty() && report.contexts.iter().all(|s| !s.is_empty()),
                "Missing per-test contexts: enable SimpleCov track_tests or select aggregate coverage explicitly"
            );
            for (path, file) in &report.coverage {
                for (&index, bitmap) in &file.contexts {
                    ensure!(
                        index < report.contexts.len()
                            && !bitmap.is_empty()
                            && bitmap.bytes().all(|b| b.is_ascii_hexdigit()),
                        "Invalid context bitmap in {path}"
                    );
                }
            }
        } else {
            report.contexts.clear();
        }
        Ok(report)
    }

    pub fn verify_runner(&self, runner: &str) -> Result<()> {
        if let Some(expected) = &self.runner {
            ensure!(
                runner == expected,
                "Coverage manifest is for {expected}, requested {runner}"
            );
        }
        Ok(())
    }

    /// Only an explicit null denotes a missing MRI counter.
    pub fn counterless(&self, path: &str, start: usize, end: usize) -> bool {
        self.coverage
            .get(path)
            .and_then(|f| f.lines.get(start.saturating_sub(1)..end))
            .is_some_and(|lines| !lines.is_empty() && lines.iter().all(serde_json::Value::is_null))
    }

    pub fn unreached(&self, path: &str, line: usize) -> bool {
        self.coverage
            .get(path)
            .and_then(|file| file.lines.get(line.checked_sub(1)?))
            .is_some_and(|count| count.as_u64() == Some(0))
    }

    pub fn ignored(&self, path: &str, start: usize, end: usize) -> bool {
        self.coverage
            .get(path)
            .and_then(|file| file.lines.get(start.saturating_sub(1)..end))
            .is_some_and(|lines| {
                lines.iter().any(|v| v == "ignored")
                    && lines.iter().all(|v| v.is_null() || v == "ignored")
            })
    }

    /// Expand verified contexts to whole rerun files. None selects the full baseline.
    pub fn covering_files(
        &self,
        path: &str,
        tests: &[Test],
        configured: &[String],
    ) -> Option<Vec<String>> {
        self.covering_files_indexed(path, &ContextIndex::new(tests), configured)
    }

    pub fn covering_files_indexed(
        &self,
        path: &str,
        index: &ContextIndex<'_>,
        configured: &[String],
    ) -> Option<Vec<String>> {
        let tests = index.tests;
        if self.contexts.is_empty() {
            return None;
        }
        let keys: Vec<_> = self
            .coverage
            .get(path)?
            .contexts
            .iter()
            .filter(|(_, bits)| bits.bytes().any(|b| b != b'0'))
            .map(|(&i, _)| self.contexts[i].clone())
            .collect();
        let ids: HashSet<_> = index.matching(&keys).ok()?.into_iter().collect();
        if ids.is_empty() {
            return None;
        }
        fn rerun(test: &Test) -> &str {
            test.id
                .strip_prefix("rspec:")
                .and_then(|id| id.rsplit_once('['))
                .map_or(&test.file, |(file, _)| file)
        }
        let files: HashSet<_> = tests
            .iter()
            .filter(|t| t.status == "passed" && ids.contains(&t.id))
            .map(rerun)
            .collect();
        if files.is_empty()
            || !files
                .iter()
                .all(|file| configured.iter().any(|p| p == file))
        {
            return None;
        }
        let mut selected: Vec<_> = tests
            .iter()
            .filter(|t| t.status == "passed" && files.contains(rerun(t)))
            .map(|t| t.id.clone())
            .collect();
        selected.sort_unstable();
        Some(selected)
    }

    pub fn candidates(&self, path: &str, line: usize) -> Result<Option<Vec<String>>> {
        let bit = line
            .checked_sub(1)
            .context("Coverage line numbers start at 1")?;
        let Some(file) = self.coverage.get(path) else {
            return Ok(None);
        };
        let Some(count) = file.lines.get(bit) else {
            return Ok(None);
        };
        if count.is_null() || count == "ignored" {
            return Ok(None);
        }
        let hits = count
            .as_u64()
            .with_context(|| format!("Invalid hit count at {path}:{line}"))?;
        if self.contexts.is_empty() {
            return Ok(Some(if hits == 0 { vec![] } else { vec!["*".into()] }));
        }

        // SimpleCov's hex bitmap is an arbitrary-width integer with line 1 in its low bit.
        let mut tests = Vec::new();
        for (&index, bitmap) in &file.contexts {
            let Some(offset) = bitmap.len().checked_sub(1 + bit / 4) else {
                continue;
            };
            let nibble = (bitmap.as_bytes()[offset] as char)
                .to_digit(16)
                .context("Invalid bitmap")?;
            if nibble & (1 << (bit % 4)) != 0 {
                tests.push(self.contexts[index].clone());
            }
        }
        ensure!(
            hits > 0 || tests.is_empty(),
            "Conflicting coverage at {path}:{line}"
        );
        if hits > 0 && tests.is_empty() {
            tests.push("<static>".into());
        }
        tests.sort_unstable();
        tests.dedup();
        Ok(Some(tests))
    }

    pub fn matching(&self, keys: &[String], tests: &[Test]) -> Result<Vec<String>> {
        ContextIndex::new(tests).matching(keys)
    }

    pub fn branch_hits(&self, path: &str, line: usize, column: usize) -> Option<u64> {
        let entries = self.branches.get(path)?;
        let key = (line, column);
        let first = entries.partition_point(|b| (b.line, b.column) < key);
        let branch = entries.get(first)?;
        // Overlapping branch counters cannot identify a unique switch.
        ((branch.line, branch.column) == key
            && !entries
                .get(first + 1)
                .is_some_and(|b| (b.line, b.column) == key))
        .then_some(branch.hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_simplecov_bitmaps_and_preserves_duplicate_definitions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("coverage.json");
        let mut lines = vec![json!(0); 131];
        lines[..4].clone_from_slice(&[json!(1), json!(null), json!("ignored"), json!(3)]);
        lines[130] = json!(1);
        let mut report = json!({
            "meta":{"schema_version":"1.3","line_coverage":true,"command_name":"RSpec"},
            "coverage":{"app.rb":{"lines":lines, "contexts":{"0":format!("4{:032x}",8)}}},
            "contexts":["spec/a_spec.rb:9"]
        });
        fs::write(&file, report.to_string())?;
        fs::write(
            dir.path().join("branches.json"),
            r#"{"app.rb":[
                {"line":5,"column":6,"hits":1},
                {"line":4,"column":6,"hits":0},
                {"line":5,"column":6,"hits":2},
                {"line":4,"column":2,"hits":3}
            ]}"#,
        )?;
        let coverage = Coverage::load(dir.path(), true, false, None)?;
        assert_eq!(coverage.candidates("app.rb", 1)?.unwrap(), ["<static>"]);
        for line in [2, 3, 132] {
            assert!(coverage.candidates("app.rb", line)?.is_none());
        }
        assert_eq!(coverage.candidates("app.rb", 5)?, Some(vec![]));
        let keys = coverage.candidates("app.rb", 131)?.unwrap();
        assert_eq!(keys, ["spec/a_spec.rb:9"]);
        assert_eq!(coverage.candidates("app.rb", 4)?, Some(keys.clone()));
        let examples: Vec<_> = (1..=2)
            .map(|n| Test {
                id: format!("rspec:spec/a_spec.rb[1:{n}]"),
                file: "spec/a_spec.rb".into(),
                line: 9,
                name: "generated".into(),
                status: "passed".into(),
                duration_ms: 1,
                message: None,
            })
            .collect();
        assert_eq!(coverage.matching(&keys, &examples)?.len(), 2);
        assert!(coverage.matching(&keys, &[]).is_err());
        let mut mixed = examples.clone();
        mixed[0].status = "skipped".into();
        let index = ContextIndex::new(&mixed);
        let expected = [mixed[0].id.as_str(), mixed[1].id.as_str()];
        assert_eq!(
            index.matching(&[
                mixed[1].id.clone(),
                "spec/a_spec.rb[1:1]".into(),
                mixed[1].id.clone()
            ])?,
            expected
        );
        assert_eq!(
            index.matching(&[mixed[0].file.clone(), keys[0].clone()])?,
            expected
        );
        for special in ["*", "<static>"] {
            assert_eq!(index.matching(&[special.into()])?, expected);
            assert!(index.matching(&[special.into(), "missing".into()]).is_err());
        }
        assert_eq!(coverage.branch_hits("app.rb", 4, 6), Some(0));
        assert_eq!(coverage.branch_hits("app.rb", 4, 7), None);
        assert_eq!(coverage.branch_hits("app.rb", 4, 2), Some(3));
        assert_eq!(coverage.branch_hits("app.rb", 5, 6), None);
        assert_eq!(coverage.branch_hits("app.rb", 6, 6), None);
        for invalid in [json!([]), json!(null)] {
            report["contexts"] = invalid;
            fs::write(&file, report.to_string())?;
            assert!(Coverage::load(&file, true, false, None).is_err());
        }
        report.as_object_mut().unwrap().remove("contexts");
        fs::write(&file, report.to_string())?;
        assert!(Coverage::load(&file, true, false, None).is_err());
        assert_eq!(
            Coverage::load(&file, false, false, None)?
                .candidates("app.rb", 4)?
                .unwrap(),
            ["*"]
        );
        Ok(())
    }

    #[test]
    fn checks_every_expected_shard_and_report_identity() -> Result<()> {
        let data = b"collated";
        let commands = vec![String::from("A"), String::from("B")];
        let fixture = json!({
            "sha256":format!("{:x}",Sha256::digest(data)), "run_id":"ci-2","runner":"rspec",
            "expected":commands,"shards":commands.iter().map(|name|json!({
                "command_name":name,"status":"passed","commit":"abc","run_id":"ci-2","runner":"rspec"
            })).collect::<Vec<_>>()
        });
        let mut manifest: Manifest = serde_json::from_value(fixture.clone())?;
        manifest.verify(&commands, "abc", data)?;
        assert!(manifest.verify(&commands, "abc", b"other").is_err());
        assert!(manifest.verify(&commands[..1], "abc", data).is_err());
        for (field, value) in [
            ("status", "failed"),
            ("commit", "def"),
            ("run_id", "ci-1"),
            ("runner", "minitest"),
            ("command_name", "A"),
        ] {
            let mut changed = fixture.clone();
            changed["shards"][1][field] = json!(value);
            let invalid: Manifest = serde_json::from_value(changed)?;
            assert!(invalid.verify(&commands, "abc", data).is_err());
        }
        manifest.shards.pop();
        assert!(manifest.verify(&commands, "abc", data).is_err());
        Ok(())
    }
}
