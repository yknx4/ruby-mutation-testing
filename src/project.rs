use crate::{
    options::{CounterlessCoverage, CoverageMode, DiffScope, Options, Static},
    plugins,
};
use anyhow::{Context, Result, bail, ensure};
use globset::{GlobBuilder, GlobMatcher};
use regex::Regex;
use ruby_mutation_testing::mutate::{self, Mutation};
use ruby_prism::Version;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::Path,
    process::Command,
    sync::Arc,
};

#[derive(Debug)]
pub struct TestScope {
    pub files: Vec<String>,
    pub digest: String,
}

#[derive(Debug, Clone)]
pub struct Site {
    pub path: Arc<str>,
    pub source: Arc<str>,
    pub edit: Mutation,
    pub line: usize,
    pub end_line: usize,
    pub record: Value,
    // Private runner details must never enter the serialized mutant record.
    pub diagnostic: Option<String>,
    pub line_candidates: Option<Arc<Value>>,
    pub file_scope: Option<Arc<TestScope>>,
    pub index: usize,
}

impl Site {
    pub fn changed(&self) -> String {
        let mut s = self.source.to_string();
        s.replace_range(self.edit.start..self.edit.end, &self.edit.replacement);
        s
    }
    pub fn status(&mut self, status: &str, reason: impl Into<String>) {
        self.record["status"] = json!(status);
        let reason = reason.into();
        if !reason.is_empty() {
            self.record["statusReason"] = json!(reason)
        }
    }
    pub fn pending(&self) -> bool {
        self.record["status"] == "Pending"
    }
}

pub struct Project {
    pub files: Vec<String>,
    pub tests: Vec<String>,
    pub sites: Vec<Site>,
    pub runtime: String,
    pub ruby_build: String,
    pub merge_base: Option<String>,
}

type Point = (usize, usize);
struct Pattern {
    glob: GlobMatcher,
    include: bool,
    range: Option<(Point, Point)>,
}
fn patterns(values: &[String]) -> Result<Vec<Pattern>> {
    fn point(s: &str, default: usize) -> Result<Point> {
        let (line, col) = s
            .split_once(':')
            .map_or((s, Ok(default)), |(a, b)| (a, b.parse()));
        let line: usize = line.parse()?;
        ensure!(line > 0, "line numbers start at 1");
        Ok((line, col?))
    }
    values
        .iter()
        .map(|value| {
            let (include, p) = value
                .strip_prefix('!')
                .map_or((true, value.as_str()), |v| (false, v));
            let (p, range) = if let Some((p, r)) = p.split_once(':') {
                let (a, b) = r.split_once('-').unwrap_or((r, r));
                let (a, b) = (point(a, 0)?, point(b, usize::MAX)?);
                ensure!(a <= b, "invalid range {value}");
                (p, Some((a, b)))
            } else {
                (p, None)
            };
            ensure!(
                !p.is_empty() && !p.starts_with('/') && !p.split('/').any(|s| s == ".."),
                "expected a relative project path: {p}"
            );
            let mut p = p.strip_prefix("./").unwrap_or(p).to_string();
            if p == "." {
                p = "**/*".into()
            } else if Path::new(&p).is_dir() {
                p = format!("{}/**/*", p.trim_end_matches('/'))
            }
            let glob = GlobBuilder::new(&p)
                .literal_separator(true)
                .build()?
                .compile_matcher();
            Ok(Pattern {
                glob,
                include,
                range,
            })
        })
        .collect()
}
fn selected(ps: &[Pattern], file: &str, a: Point, b: Point) -> bool {
    ps.iter()
        .rev()
        .find(|p| p.glob.is_match(file) && p.range.is_none_or(|(start, end)| a <= end && b > start))
        .is_some_and(|p| p.include)
}

fn git(args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .env_remove("GIT_DIFF_OPTS")
        .args(args)
        .output()?;
    ensure!(
        out.status.success(),
        "git {}: {}",
        args[0],
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}
fn files(o: &Options) -> Result<Vec<String>> {
    let mut paths = vec![];
    fn scan(dir: &Path, paths: &mut Vec<String>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let p = entry.path();
            let name = p
                .strip_prefix(".")?
                .to_str()
                .context("non-UTF-8 project path")?;
            if skip(name) {
                continue;
            }
            if entry.file_type()?.is_dir() {
                scan(&p, paths)?
            } else if entry.file_type()?.is_file() || entry.file_type()?.is_symlink() {
                paths.push(name.into())
            }
        }
        Ok(())
    }
    fn skip(p: &str) -> bool {
        matches!(
            p.split('/').next(),
            Some(
                ".git"
                    | ".bundle"
                    | "tmp"
                    | "log"
                    | "coverage"
                    | "reports"
                    | "target"
                    | "pkg"
                    | "node_modules"
            )
        ) || p.starts_with("vendor/bundle/")
            || p.starts_with(".ruby-mutation-")
    }
    if Path::new(".git").exists() {
        paths = git(&[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])?
        .split_terminator('\0')
        .filter(|p| !skip(p) && Path::new(p).is_file())
        .map(str::to_owned)
        .collect();
    } else {
        scan(Path::new("."), &mut paths)?
    }
    let ignored = patterns(&o.ignore)?;
    paths.retain(|p| !selected(&ignored, p, (1, 0), (usize::MAX, 0)));
    paths.sort();
    paths.dedup();
    Ok(paths)
}
pub type Changes = BTreeMap<String, Vec<(usize, usize)>>;

pub fn overlaps(hunks: &[(usize, usize)], line: usize, end: Point) -> bool {
    hunks.iter().any(|&(a, b)| line <= b && end > (a, 0))
}

fn diff(base: &str, scope: DiffScope) -> Result<(String, Changes)> {
    let rev = git(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{base}^{{commit}}"),
    ])?;
    let base = git(&["merge-base", rev.trim(), "HEAD"])?;
    ensure!(
        git(&["diff", "--name-only", "HEAD", "--"])?.is_empty(),
        "--pr requires a clean tracked checkout"
    );
    let files = git(&[
        "diff",
        "--name-status",
        "--relative",
        "--find-renames",
        "--diff-filter=AMRT",
        "-z",
        base.trim(),
        "HEAD",
        "--",
    ])?;
    let hunk = Regex::new(r"(?m)^@@ -[0-9,]+ \+([0-9]+)(?:,([0-9]+))? @@")?;
    let mut changes = BTreeMap::new();
    let mut fields = files.split_terminator('\0');
    while let Some(status) = fields.next() {
        let path = fields.next().context("Missing Git path")?;
        let renamed = status.starts_with('R');
        let file = if renamed {
            fields.next().context("Missing Git rename destination")?
        } else {
            path
        };
        if !file.ends_with(".rb") && !file.ends_with(".erb") {
            continue;
        }
        if scope == DiffScope::Files {
            changes.insert(file.to_string(), vec![(1, usize::MAX)]);
            continue;
        }
        let mut args = vec![
            "--literal-pathspecs",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--unified=0",
            "--inter-hunk-context=0",
        ];
        // A pathspec limited to the destination makes a rename look like a
        // whole-file addition. Compare the exact old and new blobs instead.
        let (before, after);
        if renamed {
            before = format!("{}:./{path}", base.trim());
            after = format!("HEAD:./{file}");
            args.extend([before.as_str(), after.as_str(), "--"]);
        } else {
            args.extend([base.trim(), "HEAD", "--", file]);
        }
        let patch = git(&args)?;
        let mut hunks = vec![];
        for m in hunk.captures_iter(&patch) {
            let line: usize = m[1].parse()?;
            let count: usize = m.get(2).map_or(Ok(1), |n| n.as_str().parse())?;
            if count > 0 {
                hunks.push((line, line + count - 1))
            }
        }
        if !hunks.is_empty() {
            changes.insert(file.to_string(), hunks);
        }
    }
    Ok((base.trim().to_owned(), changes))
}

fn coordinate(source: &str, starts: &[usize], offset: usize) -> Point {
    let line = starts.partition_point(|p| *p <= offset);
    (
        line,
        source[starts[line - 1]..offset].encode_utf16().count(),
    )
}
fn runtime(rails: bool, shared: bool) -> Result<(Version, String, String)> {
    let mut ruby = Command::new("ruby");
    if Path::new("Gemfile").exists() {
        ruby.arg("-rbundler/setup");
    }
    let output = ruby
        .args([
            "-e",
            r#"abort "Ruby 4+ required" if RUBY_VERSION.to_i < 4
print RUBY_VERSION
if ARGV.first == 'rails'
  require 'rails/version'
  abort "Rails 8.1+ required" if Rails.gem_version < Gem::Version.new('8.1')
  print " Rails ", Rails.version
end
if ARGV[1] == 'shared'
  require 'digest'
  require 'rbconfig'
  puts
  versions = %w[simplecov minitest rspec-core rspec-expectations rspec-mocks rails].map do |name|
    (Gem.loaded_specs[name] || Gem::Specification.find_all_by_name(name).max_by(&:version))&.version.to_s
  end
  print [RUBY_ENGINE, RUBY_ENGINE_VERSION, RUBY_PLATFORM, RUBY_REVISION, RUBY_PATCHLEVEL,
         Digest::SHA256.file(RbConfig.ruby).hexdigest, *versions].join(' ')
end"#,
            if rails { "rails" } else { "ruby" },
            if shared { "shared" } else { "local" },
        ])
        .output()
        .context("Ruby 4+ required")?;
    ensure!(
        output.status.success(),
        "Ruby environment: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let runtime = String::from_utf8(output.stdout)?;
    let grammar = if runtime.starts_with("4.0.") {
        Version::CRuby4_0
    } else if runtime.starts_with("4.1.") {
        Version::CRuby4_1
    } else {
        Version::Latest
    };
    let (version, build) = runtime.split_once('\n').unwrap_or((&runtime, ""));
    ensure!(
        !shared || !build.is_empty(),
        "Cannot identify the Ruby build for baseline reuse"
    );
    Ok((grammar, version.to_owned(), build.to_owned()))
}

fn head() -> Result<String> {
    Ok(git(&["rev-parse", "--verify", "HEAD"])?.trim().to_owned())
}

pub fn changed_sites(o: &Options, base: &str, config: &Value) -> Result<(Changes, Vec<Site>)> {
    ensure!(
        config["commit"] == head()?,
        "Report commit does not match HEAD"
    );
    let (_, changes) = diff(base, DiffScope::Lines)?;
    // A live run has already checked that every planned result arrived.
    // Reconstruct the expected edits only for imported reports or a different base.
    if changes.is_empty() || (o.inputs.is_empty() && o.pr.as_deref().is_none_or(|p| p == base)) {
        return Ok((changes, vec![]));
    }
    // Suites can select different sources. Reuse only data, never load commands
    // or plugin paths from a report.
    let configs = match config.get("runners") {
        Some(runners) => vec![&runners["minitest"], &runners["rspec"]],
        None => vec![config],
    };
    let mut scopes = HashSet::new();
    let mut sites = Vec::new();
    let mut selection = o.clone();
    for scope in configs {
        if !scopes.insert((
            &scope["rails"],
            &scope["mutate"],
            &scope["ignore"],
            &scope["exclude"],
        )) {
            continue;
        }
        selection.rails = scope["rails"].as_bool().context("Missing Rails mode")?;
        selection.mutate = serde_json::from_value(scope["mutate"].clone())?;
        selection.ignore = serde_json::from_value(scope["ignore"].clone())?;
        selection.exclude = serde_json::from_value(scope["exclude"].clone())?;
        let (grammar, _, _) = runtime(selection.rails, false)?;
        sites.extend(discover_sites(
            &selection,
            &files(&selection)?,
            grammar,
            Some(&changes),
            None,
        )?);
    }
    Ok((changes, sites))
}

fn discover_sites(
    o: &Options,
    files: &[String],
    grammar: Version,
    changes: Option<&Changes>,
    requested: Option<HashSet<String>>,
) -> Result<Vec<Site>> {
    let sources = if o.mutate.is_empty() {
        patterns(&[
            "lib/**/*.rb".into(),
            "app/**/*.rb".into(),
            "app/views/**/*.erb".into(),
            "config/routes.rb".into(),
            "config/initializers/**/*.rb".into(),
        ])?
    } else {
        patterns(&o.mutate)?
    };
    let mut sites = vec![];
    let mut found = HashSet::new();
    for path in files {
        if !path.ends_with(".rb") && !path.ends_with(".erb")
            || !sources
                .iter()
                .rev()
                // A range exclusion can leave other edits in the file eligible.
                .find(|p| (p.include || p.range.is_none()) && p.glob.is_match(path))
                .is_some_and(|p| p.include)
            || changes.is_some_and(|map| !map.contains_key(path))
        {
            continue;
        }
        ensure!(
            !Path::new(path).is_symlink(),
            "Refusing to mutate symlink {path}"
        );
        let source: Arc<str> = fs::read_to_string(path)
            .with_context(|| format!("reading {path}"))?
            .into();
        let mut starts = vec![0];
        starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
        let collect_entries = o.counterless_coverage == CounterlessCoverage::Enclosing
            && o.coverage == CoverageMode::PerTest
            && o.coverage_file.is_some();
        let edits = mutate::generate_for_coverage(
            path,
            &source,
            o.rails,
            grammar,
            collect_entries,
            |edits| {
                plugins::ignore(o, path, &source, edits)?;
                if sources.iter().any(|p| p.range.is_some()) {
                    edits.retain(|m| {
                        selected(
                            &sources,
                            path,
                            coordinate(&source, &starts, m.start),
                            coordinate(&source, &starts, m.end),
                        )
                    });
                }
                for edit in edits {
                    if o.exclude.contains(&edit.operator) {
                        edit.ignored = Some("Excluded operator".into())
                    }
                }
                Ok(())
            },
        )?;
        let path: Arc<str> = path.as_str().into();
        for mut edit in edits {
            let (line, col) = coordinate(&source, &starts, edit.start);
            let (end_line, end_col) = coordinate(&source, &starts, edit.end);
            if let Some(map) = changes
                && !overlaps(&map[path.as_ref()], line, (end_line, end_col))
            {
                continue;
            }
            let id = format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&(
                    &path.as_ref(),
                    edit.start,
                    edit.end,
                    &edit.operator,
                    &edit.replacement
                ))?)
            )[..24]
                .to_string();
            if let Some(ids) = &requested
                && !ids.contains(&id)
            {
                continue;
            }
            ensure!(found.insert(id.clone()), "duplicate mutant id {id}");
            if edit.static_site && o.static_policy == Some(Static::Ignore) && edit.ignored.is_none()
            {
                edit.ignored = Some("Static mutation excluded by policy".into())
            }
            let record = json!({"id":id,"mutatorName":edit.operator,"replacement":edit.replacement,"static":edit.static_site,"status":"Pending",
                "location":{"start":{"line":line,"column":col+1},"end":{"line":end_line,"column":end_col+1}}});
            let mut site = Site {
                path: path.clone(),
                source: source.clone(),
                line,
                end_line,
                edit,
                record,
                diagnostic: None,
                line_candidates: None,
                file_scope: None,
                index: sites.len(),
            };
            if let Some(reason) = site.edit.ignored.clone() {
                site.status("Ignored", reason)
            }
            sites.push(site);
        }
    }
    ensure!(
        requested.is_none_or(|set| set == found),
        "one or more requested mutant IDs no longer exist"
    );
    Ok(sites)
}

pub fn discover(o: &mut Options) -> Result<Project> {
    if std::env::current_dir()?
        .ancestors()
        .any(|dir| dir.join(".git").exists())
    {
        let commit = head();
        // An uncommitted project can still run locally without a comparison base.
        o.commit = if o.shard.is_some()
            || o.ids_file.is_some()
            || o.uses_baseline()
            || o.changed_threshold.is_some()
        {
            Some(commit?)
        } else {
            commit.ok()
        };
    }
    let files = files(o)?;
    let (grammar, runtime, ruby_build) = runtime(o.rails, o.uses_baseline())?;
    let (merge_base, changes) =
        o.pr.as_deref()
            .map(|base| diff(base, o.diff_scope))
            .transpose()?
            .unzip();
    let requested: Option<HashSet<String>> = std::env::var("RMT_EDITOR_IDS")
        .ok()
        .map(|s| serde_json::from_str(&s))
        .transpose()?;
    let sites = discover_sites(o, &files, grammar, changes.as_ref(), requested)?;
    let mini = patterns(&["test/**/*_test.rb".into(), "test/**/test_*.rb".into()])?;
    let spec = patterns(&["spec/**/*_spec.rb".into()])?;
    let tests = patterns(&o.tests)?;
    let find = |p: &[Pattern]| {
        files
            .iter()
            .filter(|f| selected(p, f, (1, 0), (usize::MAX, 0)))
            .cloned()
            .collect::<Vec<_>>()
    };
    let all = if tests.is_empty() {
        files.clone()
    } else {
        find(&tests)
    };
    if o.runner.is_none() {
        let matches = |p: &[Pattern]| all.iter().any(|f| selected(p, f, (1, 0), (usize::MAX, 0)));
        o.runner = match (matches(&mini), matches(&spec)) {
            (true, false) => Some("minitest".into()),
            (false, true) => Some("rspec".into()),
            (true, true)
                if o.diff_scope == DiffScope::Files && sites.is_empty() && !o.dry_run_only =>
            {
                None
            }
            (true, true) => {
                bail!("Both Minitest and RSpec found. Select --runner minitest or --runner rspec")
            }
            _ => None,
        };
    }
    if let Some(runner) = o.runner.as_deref() {
        ensure!(
            runner == "rspec" || o.exclude_tag.is_empty(),
            "--exclude-tag requires RSpec"
        );
        for tag in &o.exclude_tag {
            ensure!(
                !tag.is_empty()
                    && tag
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-')),
                "Expected a bare RSpec tag for --exclude-tag"
            );
        }
        for id in &o.exclude_test {
            ensure!(
                id.split_once(':')
                    .is_some_and(|(kind, name)| kind == runner && !name.trim().is_empty()),
                "Expected a {runner}: test ID for --exclude-test"
            );
        }
    }
    let tests = if !tests.is_empty() {
        all
    } else if o.runner.as_deref() == Some("rspec") {
        find(&spec)
    } else {
        find(&mini)
    };
    Ok(Project {
        files,
        tests,
        sites,
        runtime,
        ruby_build,
        merge_base,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ranges_intersect_only_edited_bytes() -> Result<()> {
        let rules = patterns(&[
            "**/*.rb".into(),
            "!test/**".into(),
            "!app/x.rb".into(),
            "app/x.rb:2:2-2:4".into(),
        ])?;
        assert!(!selected(&rules, "test/x.rb", (1, 0), (2, 0)));
        assert!(!selected(&rules, "app/x.rb", (1, 0), (2, 2)));
        assert!(selected(&rules, "app/x.rb", (2, 4), (2, 5)));
        assert!(!selected(&rules, "app/x.rb", (2, 5), (2, 6)));
        assert_eq!(coordinate("é\n😀>", &[0, 3], 7), (2, 2));
        assert!(patterns(&["../out.rb".into()]).is_err());
        Ok(())
    }
}
