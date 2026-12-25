//! Incremental results are local evidence. A fresh dry run is still required.
//! Append one durable record per completed mutant, then compact atomically.
//! This avoids rewriting the whole report after each test on large projects.
use crate::{
    options::Options,
    project::{Project, Site},
    workspace::{project_file, save},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
};

const VERSION: u32 = 2;
#[derive(Serialize, Deserialize, Default)]
struct Snapshot {
    version: u32,
    fingerprint: String,
    entries: BTreeMap<String, Entry>,
}
#[derive(Serialize, Deserialize, PartialEq)]
struct Entry {
    path: String,
    offset: usize,
    // A confirmation can broaden or remove coveredBy. Keep its original
    // candidate list for cache validation only.
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_candidates: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line_candidates: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_digest: Option<String>,
    record: Value,
}
struct State {
    snapshot: Snapshot,
    path: PathBuf,
    journal: File,
    force: bool,
    offsets: HashMap<String, usize>,
    project_report: Option<PathBuf>,
}
impl Drop for State {
    fn drop(&mut self) {
        // Another thread may have forked between acquisition and close.
        // Unlock now even if a child still holds a duplicate descriptor.
        let _ = self.journal.unlock();
    }
}
pub struct Cache(Option<State>);

pub(crate) fn update(h: &mut Sha256, name: &str, bytes: &[u8]) {
    h.update((name.len() as u64).to_le_bytes());
    h.update(name.as_bytes());
    h.update(Sha256::digest(bytes));
}

fn fingerprint(
    o: &Options,
    p: &Project,
    sidecar: &Path,
) -> Result<(String, HashMap<String, usize>)> {
    let mut h = Sha256::new();
    // A range, PR base, force switch or report destination does not change a
    // test's behavior. Runner, dependency, source and test changes do.
    let settings = json!([
        VERSION,
        env!("CARGO_PKG_VERSION"),
        p.runtime,
        p.tests,
        o.runner,
        o.rails,
        o.shared_read_only,
        o.exclude_test,
        o.exclude_tag,
        o.coverage,
        o.ignored_coverage,
        o.counterless_coverage,
        o.static_policy,
        o.preload,
        o.no_bail,
        o.fast_first,
        o.timeout_factor,
        o.timeout_ms,
        o.selected_timeout_floor_ms,
        o.example_timeout_ms,
        o.ruby_arg,
        o.build_command,
        o.checker,
        o.plugin,
        o.exclude,
        o.in_place,
        o.concurrency,
        o.max_worker_reuse,
        o.database_urls
    ]);
    update(&mut h, "settings", &serde_json::to_vec(&settings)?);
    environment_inputs(&mut h, p, false)?;
    project_inputs(h, o, p, Some(sidecar))
}

// Shared baseline evidence compares its environment separately so a mismatch
// can run the original locally. Normal shard and incremental checks stay strict.
pub(crate) fn environment_inputs(
    h: &mut Sha256,
    p: &Project,
    normalize_bundle: bool,
) -> Result<()> {
    for name in [
        "RUBYOPT",
        "RUBYLIB",
        "BUNDLE_GEMFILE",
        "BUNDLE_WITHOUT",
        "RAILS_ENV",
        "RACK_ENV",
    ] {
        if let Ok(value) = std::env::var(name) {
            if normalize_bundle
                && name == "BUNDLE_GEMFILE"
                && let Ok(local) = Path::new(&value).strip_prefix(std::env::current_dir()?)
                && p.files.iter().any(|file| Path::new(file) == local)
            {
                update(h, name, local.as_os_str().as_encoded_bytes());
            } else {
                update(h, name, value.as_bytes())
            }
        }
    }
    Ok(())
}

// Include fixtures, configuration and plugin contents in both cache and shard
// identity. Only the incremental cache normalizes harmless leading blank lines.
pub(crate) fn project_inputs(
    mut h: Sha256,
    o: &Options,
    p: &Project,
    sidecar: Option<&Path>,
) -> Result<(String, HashMap<String, usize>)> {
    let mut offsets = HashMap::new();
    let tests: HashSet<_> = p.tests.iter().collect();
    let json = o
        .json_file
        .clone()
        .unwrap_or_else(|| o.output.join("mutation.json"));
    let html = o
        .html_file
        .clone()
        .unwrap_or_else(|| o.output.join("mutation.html"));
    let events = o
        .event_dir
        .clone()
        .unwrap_or_else(|| o.output.join("events"));
    // Preparation fingerprints every in-tree ID list before shard selection.
    // Consumers must include those same files, even their own list.
    let ids_file = if sidecar.is_none()
        && o.baseline_file.is_none()
        && let Some(ids) = &o.ids_file
    {
        let root = std::env::current_dir()?;
        // Resolve checkout aliases without excluding a symlink's target from the fingerprint.
        let name = ids.file_name().context("Invalid ID list path")?;
        let mut parent = root.join(ids);
        parent.pop();
        parent
            .canonicalize()?
            .strip_prefix(root)
            .ok()
            .map(|dir| dir.join(name))
    } else {
        None
    };
    for file in &p.files {
        let path = Path::new(file);
        if !tests.contains(file)
            && (path == o.incremental_file
                || Some(path) == sidecar
                || ids_file.as_deref() == Some(path)
                || path == o.output.join("project.json")
                || path == json
                || path == html
                || path.starts_with(&events) && path.extension().is_some_and(|ext| ext == "json")
                || o.log_file.as_deref() == Some(path))
        {
            continue;
        }
        let target;
        let input = if path.is_symlink() {
            ensure!(sidecar.is_none(), "cannot fingerprint symlink {file}");
            target = project_file(&std::env::current_dir()?.canonicalize()?, file)?;
            target.as_path()
        } else {
            path
        };
        let data = fs::read(input).with_context(|| format!("fingerprinting {file}"))?;
        // Only reuse shifted offsets for a leading blank-line change.
        // More general movement can alter binding, magic comments or __LINE__.
        let mut offset = 0;
        if sidecar.is_some()
            && file.ends_with(".rb")
            && !file.starts_with("test/")
            && !file.starts_with("spec/")
            && !file.starts_with("config/")
            && !tests.contains(file)
            && let Ok(source) = std::str::from_utf8(&data)
            && !source.contains("__LINE__")
            && !source.trim_start().starts_with('#')
        {
            offset = source.len() - source.trim_start_matches('\n').len();
        }
        offsets.insert(file.clone(), offset);
        update(&mut h, file, &data[offset..]);
    }
    for path in &o.plugin {
        let mut files = if path.is_dir() {
            fs::read_dir(path)?
                .map(|item| item.map(|f| f.path()))
                .collect::<std::io::Result<Vec<_>>>()?
        } else {
            vec![path.clone()]
        };
        files.sort();
        for f in files.into_iter().filter(|p| p.is_file()) {
            update(&mut h, &f.to_string_lossy(), &fs::read(&f)?);
        }
    }
    Ok((format!("{:x}", h.finalize()), offsets))
}

impl State {
    fn key(&self, site: &Site) -> Result<String> {
        let skip = self
            .offsets
            .get(site.path.as_ref())
            .copied()
            .unwrap_or_default();
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(
                site.path.as_ref(),
                site.edit
                    .start
                    .checked_sub(skip)
                    .context("bad mutation offset")?,
                site.edit
                    .end
                    .checked_sub(skip)
                    .context("bad mutation offset")?,
                &site.edit.operator,
                &site.edit.replacement,
                site.edit.static_site,
            ))?)
        ))
    }
}

impl Cache {
    pub fn open(o: &Options, p: &Project) -> Result<Self> {
        if !o.incremental {
            return Ok(Self(None));
        }
        let path = o.incremental_file.clone();
        let mut name = path.as_os_str().to_owned();
        name.push(".journal");
        let sidecar = PathBuf::from(name);
        ensure!(
            !path.is_symlink() && !sidecar.is_symlink(),
            "incremental files cannot be symlinks"
        );
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?
        }
        let journal = File::options()
            .read(true)
            .append(true)
            .create(true)
            .open(&sidecar)?;
        journal
            .try_lock()
            .context("another mutation run owns the incremental cache")?;
        let (fingerprint, offsets) = fingerprint(o, p, &sidecar)?;
        let mut snapshot = Snapshot {
            version: VERSION,
            fingerprint,
            ..Snapshot::default()
        };
        if path.try_exists()? {
            let reader = BufReader::new(File::open(&path)?);
            let old: Snapshot = serde_json::from_reader(reader).with_context(|| {
                format!(
                    "invalid incremental file {}; move it aside and retry",
                    path.display()
                )
            })?;
            if old.version == VERSION && old.fingerprint == snapshot.fingerprint {
                snapshot = old
            }
        }
        let mut reader = BufReader::new(&journal);
        let mut line = Vec::new();
        let mut valid = 0;
        while reader.read_until(b'\n', &mut line)? > 0 {
            if !line.ends_with(b"\n") {
                // An interrupted write may leave one unfinished final record.
                ensure!(line.starts_with(b"[") || valid > 0, "invalid cache journal");
                journal.set_len(valid)?;
                break;
            }
            let (context, key, entry): (String, String, Option<Entry>) =
                serde_json::from_slice(&line).context("invalid cache journal")?;
            if context == snapshot.fingerprint {
                if let Some(entry) = entry {
                    snapshot.entries.insert(key, entry);
                } else {
                    snapshot.entries.remove(&key);
                }
            }
            valid += line.len() as u64;
            line.clear();
        }

        let scoped = o.partition.is_some()
            || o.pr.is_some()
            || !o.mutate.is_empty()
            || std::env::var_os("RMT_EDITOR_IDS").is_some();
        let project_report = scoped.then(|| o.output.join("project.json"));
        if let Some(output) = &project_report {
            ensure!(
                output != &path && o.json_file.as_ref() != Some(output),
                "project.json must be distinct from cache and scoped report"
            );
        }
        Ok(Self(Some(State {
            snapshot,
            path,
            journal,
            force: o.force,
            offsets,
            project_report,
        })))
    }

    pub fn reuse(&self, site: &mut Site) -> Result<bool> {
        let Some(state) = &self.0 else {
            return Ok(false);
        };
        if state.force || !site.pending() {
            return Ok(false);
        }
        let Some(old) = state.snapshot.entries.get(&state.key(site)?) else {
            return Ok(false);
        };
        let record = &old.record;
        if old.path != site.path.as_ref()
            || old.line_candidates.as_ref() != site.line_candidates.as_deref()
            || old.scope_digest.as_ref() != site.file_scope.as_ref().map(|scope| &scope.digest)
            || record["static"] != site.record["static"]
            || old
                .fallback_candidates
                .as_ref()
                .unwrap_or(&record["coveredBy"])
                != &site.record["coveredBy"]
            || !matches!(record["status"].as_str(), Some("Killed" | "Survived"))
        {
            return Ok(false);
        }
        for field in [
            "status",
            "statusReason",
            "killedBy",
            "failureMessages",
            "duration",
            "testsCompleted",
        ] {
            if let Some(value) = record.get(field) {
                site.record[field] = value.clone()
            }
        }
        if old.fallback_candidates.is_some() {
            if let Some(ids) = record.get("coveredBy") {
                site.record["coveredBy"] = ids.clone();
            } else {
                site.record.as_object_mut().unwrap().remove("coveredBy");
            }
        }
        site.record["reused"] = json!(true);
        Ok(true)
    }

    pub fn record(&mut self, site: &Site, plan: &Site) -> Result<()> {
        let Some(state) = &mut self.0 else {
            return Ok(());
        };
        let key = state.key(site)?;
        let entry =
            matches!(site.record["status"].as_str(), Some("Killed" | "Survived")).then(|| Entry {
                path: site.path.to_string(),
                offset: state
                    .offsets
                    .get(site.path.as_ref())
                    .copied()
                    .unwrap_or_default(),
                line_candidates: plan.line_candidates.as_deref().cloned(),
                scope_digest: plan.file_scope.as_ref().map(|scope| scope.digest.clone()),
                fallback_candidates: plan
                    .record
                    .get("coveredBy")
                    .filter(|ids| Some(*ids) != site.record.get("coveredBy"))
                    .cloned(),
                record: site.record.clone(),
            });
        if state.snapshot.entries.get(&key) == entry.as_ref() {
            return Ok(());
        }
        let mut bytes = serde_json::to_vec(&(&state.snapshot.fingerprint, &key, &entry))?;
        bytes.push(b'\n');
        state.journal.write_all(&bytes)?;
        state.journal.sync_data()?;
        if let Some(entry) = entry {
            state.snapshot.entries.insert(key, entry);
        } else {
            state.snapshot.entries.remove(&key);
        }
        Ok(())
    }

    pub fn finish(&mut self, document: &Value) -> Result<()> {
        let Some(state) = &mut self.0 else {
            return Ok(());
        };
        save(&state.path, &serde_json::to_vec(&state.snapshot)?)?;
        state.journal.set_len(0)?;
        if let Some(path) = &state.project_report {
            // A scoped run never establishes project completeness. This
            // supplementary view is intentionally excluded from score gates.
            let mut view = document.clone();
            view["partial"] = json!(true);
            let mut seen = HashSet::new();
            for file in document["files"]
                .as_object()
                .context("missing report files")?
                .values()
            {
                for m in file["mutants"].as_array().context("missing results")? {
                    seen.insert(m["id"].as_str().context("missing result ID")?);
                }
            }
            for entry in state.snapshot.entries.values() {
                if state.offsets.get(&entry.path) != Some(&entry.offset)
                    || seen.contains(entry.record["id"].as_str().unwrap_or_default())
                {
                    continue;
                }
                let file = &mut view["files"][&entry.path];
                if file.is_null() {
                    *file = json!({"source":fs::read_to_string(&entry.path)?,
                        "language":if entry.path.ends_with(".erb"){"erb"}else{"ruby"},"mutants":[]});
                }
                let mut result = entry.record.clone();
                result["reused"] = json!(true);
                file["mutants"]
                    .as_array_mut()
                    .context("missing results")?
                    .push(result);
            }
            save(path, &serde_json::to_vec(&view)?)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruby_mutation_testing::mutate::generate;
    use tempfile::TempDir;

    fn fixture() -> Result<(TempDir, Options, Project)> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("age.rb");
        fs::write(&file, "age >= 18")?;
        let helper = dir.path().join("helper.rb");
        fs::write(&helper, "require 'minitest'")?;
        let mut o = Options::parse_options(vec!["--incremental".into()])?;
        o.incremental_file = dir.path().join("state.json");
        o.output = dir.path().join("reports");
        let p = Project {
            files: vec![file.display().to_string(), helper.display().to_string()],
            tests: vec!["test.rb".into()],
            sites: vec![],
            runtime: "4.0".to_owned(),
            ruby_build: String::new(),
            merge_base: None,
        };
        Ok((dir, o, p))
    }

    fn site(p: &Project, index: usize) -> Result<Site> {
        let source = fs::read_to_string(&p.files[0])?;
        let edit = generate("age.rb", &source, false)?[index].clone();
        let line = 1 + source[..edit.start].matches('\n').count();
        Ok(Site {
            path: p.files[0].as_str().into(),
            source: source.into(),
            edit,
            line,
            end_line: line,
            diagnostic: None,
            line_candidates: None,
            file_scope: None,
            index,
            record: json!({"id":format!("{index}-{line}"),"status":"Pending","coveredBy":["a"],"line":line}),
        })
    }

    #[test]
    fn resume_after_truncated_checkpoint_and_compact() -> Result<()> {
        let (_dir, o, p) = fixture()?;
        let mut s = site(&p, 0)?;
        s.status("Killed", "failed");
        s.record["killedBy"] = json!(["a"]);
        let mut cache = Cache::open(&o, &p)?;
        assert!(Cache::open(&o, &p).is_err());
        cache.record(&s, &s)?;
        cache.0.as_mut().unwrap().journal.write_all(b"[\"cut")?;
        let _inherited = cache.0.as_ref().unwrap().journal.try_clone()?;
        drop(cache);
        let mut cache = Cache::open(&o, &p)?;
        let mut fresh = site(&p, 0)?;
        assert!(cache.reuse(&mut fresh)?);
        assert_eq!(fresh.record["killedBy"], json!(["a"]));
        assert!(!cache.reuse(&mut site(&p, 1)?)?);
        cache.finish(&json!({}))?;
        drop(cache);
        assert!(Cache::open(&o, &p)?.reuse(&mut site(&p, 0)?)?);
        Ok(())
    }

    #[test]
    fn confirmed_line_selection_survives_reuse() -> Result<()> {
        let (_dir, mut o, p) = fixture()?;
        o.mutate = vec!["age.rb:1-1".into()];
        let mut cache = Cache::open(&o, &p)?;
        let mut plan = site(&p, 0)?;
        plan.line_candidates = Some(json!(["a", "b"]).into());
        let mut result = plan.clone();
        result.status("Killed", "failed");
        result.record["coveredBy"] = json!(["a", "b"]);
        result.record["killedBy"] = json!(["b"]);
        cache.record(&result, &plan)?;
        let mut changed = plan.clone();
        changed.line_candidates = Some(json!(["a", "b", "c"]).into());
        assert!(!cache.reuse(&mut changed)?);
        assert!(cache.reuse(&mut plan)?);
        assert_eq!(plan.record["coveredBy"], result.record["coveredBy"]);

        // A new selection replaces the same mutant, even in a later scoped report.
        let mut updated = changed.clone();
        updated.status("Survived", "");
        cache.record(&updated, &changed)?;
        drop(cache);
        let mut cache = Cache::open(&o, &p)?;
        assert!(cache.reuse(&mut changed)?);
        cache.finish(&json!({"files": {}}))?;
        let view: Value = serde_json::from_slice(&fs::read(o.output.join("project.json"))?)?;
        let mutants = view["files"][&p.files[0]]["mutants"].as_array().unwrap();
        assert_eq!(mutants.len(), 1);
        assert_eq!(mutants[0]["status"], "Survived");
        Ok(())
    }

    #[test]
    fn selected_test_bytes_always_affect_shard_inputs() -> Result<()> {
        let (_dir, mut o, mut p) = fixture()?;
        p.tests = vec![p.files[1].clone()];
        o.incremental = false;
        o.incremental_file = PathBuf::from(&p.tests[0]);
        let snapshot = || project_inputs(Sha256::new(), &o, &p, None);
        let before = snapshot()?.0;
        fs::write(&p.tests[0], "require 'minitest' # changed setup")?;
        assert_ne!(before, snapshot()?.0);
        Ok(())
    }

    #[test]
    fn invalidation_and_shifted_location() -> Result<()> {
        let (_dir, mut o, mut p) = fixture()?;
        let mut s = site(&p, 0)?;
        s.status("Survived", "");
        Cache::open(&o, &p)?.record(&s, &s)?;
        fs::write(&p.files[0], "\n\nage >= 18")?;
        let mut moved = site(&p, 0)?;
        assert!(Cache::open(&o, &p)?.reuse(&mut moved)?);
        assert_eq!(moved.record["line"], 3);
        let mut different = site(&p, 0)?;
        different.record["coveredBy"] = json!(["a", "b"]);
        assert!(!Cache::open(&o, &p)?.reuse(&mut different)?);
        different = site(&p, 0)?;
        different.edit.replacement = "!=".into();
        assert!(!Cache::open(&o, &p)?.reuse(&mut different)?);
        fs::write(&p.files[1], "require 'other'")?;
        assert!(!Cache::open(&o, &p)?.reuse(&mut site(&p, 0)?)?);
        fs::write(&p.files[1], "require 'minitest'")?;
        p.runtime = "4.1".to_owned();
        assert!(!Cache::open(&o, &p)?.reuse(&mut site(&p, 0)?)?);
        p.runtime = "4.0".to_owned();
        o.no_bail = true;
        assert!(!Cache::open(&o, &p)?.reuse(&mut site(&p, 0)?)?);
        Ok(())
    }

    #[test]
    fn scoped_force_preserves_unrelated_results_and_disposes_errors() -> Result<()> {
        let (_dir, mut o, p) = fixture()?;
        let mut cache = Cache::open(&o, &p)?;
        for index in 0..2 {
            let mut s = site(&p, index)?;
            s.status("Survived", "");
            cache.record(&s, &s)?;
        }
        drop(cache);
        o.force = true;
        o.mutate = vec!["age.rb:1-1".into()];
        let mut cache = Cache::open(&o, &p)?;
        let mut s = site(&p, 0)?;
        assert!(!cache.reuse(&mut s)?);
        s.status("Timeout", "");
        cache.record(&s, &s)?;
        let scoped = json!({"files":{(&p.files[0]):{"mutants":[s.record]}}});
        cache.finish(&scoped)?;
        drop(cache);
        let view: Value = serde_json::from_slice(&fs::read(o.output.join("project.json"))?)?;
        assert_eq!(view["partial"], true);
        assert_eq!(
            view["files"][&p.files[0]]["mutants"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            scoped["files"][&p.files[0]]["mutants"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        o.force = false;
        let cache = Cache::open(&o, &p)?;
        assert!(!cache.reuse(&mut site(&p, 0)?)?);
        assert!(cache.reuse(&mut site(&p, 1)?)?);
        Ok(())
    }

    #[test]
    fn reject_corrupt_cache_and_ignore_old_versions() -> Result<()> {
        let (_dir, mut o, p) = fixture()?;
        fs::write(&o.incremental_file, b"{")?;
        assert!(Cache::open(&o, &p).is_err());
        fs::write(
            &o.incremental_file,
            serde_json::to_vec(&Snapshot::default())?,
        )?;
        assert!(!Cache::open(&o, &p)?.reuse(&mut site(&p, 0)?)?);
        o.incremental = false;
        fs::remove_file(&p.files[0])?;
        assert!(Cache::open(&o, &p)?.0.is_none());
        Ok(())
    }
}
