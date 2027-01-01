use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    env, fs,
    path::Path,
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const SOURCE: &str = "lib/age.rb";
const REPORT: &str = "reports/mutation/mutation.json";
const JOURNAL: &str = ".ruby-mutation-recovery.json";
const CODE: &str = "def adult?(enabled, age)\n  enabled && age >= 18\nend\n";
const DUPLICATE_EDITS: &str =
    "def adult?(enabled, age)\n  !!enabled && age >= 18 if age.positive?\nend\n";
const MINI: &str = r#"require "minitest/autorun"
require "age"
class AgeTest < Minitest::Test
  def test_adult = assert adult?(true, 18)
end
"#;
const SPEC: &str = r#"require "age"
RSpec.describe "adult?" do
  it("checks the boundary") { expect(adult?(true, 18)).to be(true) }
end
"#;

fn project(source: &str, file: &str, tests: &str) -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    for path in [SOURCE, file] {
        fs::create_dir_all(dir.path().join(path).parent().unwrap())?;
    }
    fs::write(dir.path().join(SOURCE), source)?;
    fs::write(dir.path().join(file), tests)?;
    Ok(dir)
}

fn command(root: &Path, program: &str) -> Result<Command> {
    // Resolve any Ruby version manager before moving outside the repository.
    let ruby = Command::new("ruby")
        .args(["-rrbconfig", "-e", "print File.dirname(RbConfig.ruby)"])
        .output()?;
    ensure!(ruby.status.success(), "Ruby 4 is required");
    let mut cmd = Command::new(program);
    cmd.current_dir(root)
        .env(
            "PATH",
            format!("{}:{}", String::from_utf8(ruby.stdout)?, env::var("PATH")?),
        )
        .env("HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("RUBYOPT")
        .env_remove("BUNDLE_GEMFILE")
        .env_remove("RMT_EDITOR_IDS")
        .env_remove("RMT_LIB")
        .env_remove("RMT_DATABASE_URL");
    Ok(cmd)
}

fn cli(root: &Path) -> Result<Command> {
    command(root, env!("CARGO_BIN_EXE_ruby-mutation-testing"))
}

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    let output = cli(root)?.args(args).output()?;
    ensure!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn rejects(root: &Path, args: &[&str], message: &str) -> Result<()> {
    let output = cli(root)?.args(args).output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        output.status.code() == Some(2) && stderr.contains(message),
        "{args:?}: {stderr}"
    );
    Ok(())
}

fn mutants(root: &Path, args: &[&str]) -> Result<Vec<Value>> {
    run(
        root,
        &[
            &["run", "--reporters", "json", "--concurrency", "1"][..],
            args,
        ]
        .concat(),
    )?;
    let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    Ok(report["files"][SOURCE]["mutants"]
        .as_array()
        .context("Missing mutants")?
        .clone())
}

#[test]
fn both_runners_distinguish_kills_survivors_and_short_circuits() -> Result<()> {
    for (file, tests) in [("test/age_test.rb", MINI), ("spec/age_spec.rb", SPEC)] {
        let dir = project(CODE, file, tests)?;
        let root = dir.path();
        let cases = [
            (tests.to_owned(), "Killed"),
            (tests.replace("true, 18", "true, 19"), "Survived"),
            (
                tests
                    .replace("true, 18", "false, 18")
                    .replace("assert adult?", "refute adult?")
                    .replace("be(true)", "be(false)"),
                "NoCoverage",
            ),
        ];
        for (source, expected) in cases {
            fs::write(root.join(file), source)?;
            let records = mutants(root, &[])?;
            let boundary = records
                .iter()
                .find(|m| m["replacement"] == ">")
                .context("Missing comparison")?;
            assert_eq!(boundary["status"], expected, "{file}: {boundary}");
            assert_eq!(fs::read_to_string(root.join(SOURCE))?, CODE);
        }
        fs::remove_file(root.join(REPORT))?;
        fs::write(root.join(file), tests.replace("true, 18", "true, 17"))?;
        rejects(root, &["run", "--reporters", "json"], "Original test")?;
        assert!(!root.join(REPORT).exists());
    }
    Ok(())
}

#[test]
fn binary_failures_keep_their_verdict_and_diagnostics() -> Result<()> {
    let code = "def fee(n)\n  n + 1\nend\n";
    for (file, tests, reason) in [
        (
            "spec/age_spec.rb",
            r#"require "age"
RSpec.describe "fee" do
  it "compares binary data" do
    jpeg = "\xff\xd8jpeg\n".b
    expect(fee(3) == 4 ? jpeg : "".b).to eq(jpeg)
  end
end"#,
            "��jpeg",
        ),
        (
            "test/age_test.rb",
            r#"require "minitest/autorun"
require "age"
class FeeTest < Minitest::Test
  def test_fee = (flunk "image:\xff".b unless fee(3) == 4)
end"#,
            "image:�",
        ),
    ] {
        let dir = project(code, file, tests)?;
        let edits = mutants(dir.path(), &["--retries", "0"])?;
        assert_eq!(edits.len(), 3);
        for edit in edits {
            assert_eq!(edit["status"], "Killed", "{edit}");
            assert!(
                edit["statusReason"].as_str().unwrap().contains(reason),
                "{edit}"
            );
        }
        fs::write(dir.path().join(file), r#"raise "startup:\xff".b"#)?;
        rejects(dir.path(), &["run", "--retries", "0"], "startup:�")?;
        fs::write(dir.path().join(file), r#"raise "café \xff 終""#)?;
        rejects(dir.path(), &["run", "--retries", "0"], "café � 終")?;
    }
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> Result<()> {
    let out = command(root, "git")?
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}
fn init_project(root: &Path) -> Result<()> {
    git(root, &["init", "-q"])?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "test: define age boundary"])?;
    Ok(())
}
fn write_coverage(root: &Path) -> Result<()> {
    let rev = command(root, "git")?.args(["rev-parse", "HEAD"]).output()?;
    let coverage = serde_json::json!({
        "meta":{"schema_version":"1.3","command_name":"Minitest","commit":String::from_utf8(rev.stdout)?.trim(),"line_coverage":true},
        "coverage":{"lib/age.rb":{"lines":[1,1,null],"contexts":{"0":"2"}}},
        "contexts":["test/age_test.rb:4"]
    });
    fs::write(root.join("coverage.json"), coverage.to_string())?;
    Ok(())
}

fn assert_canonical_edits(edits: &[Value]) {
    let unary_columns = edits
        .iter()
        .filter(|m| m["mutatorName"] == "UnaryOperator")
        .map(|m| m["location"]["start"]["column"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(unary_columns, [3]);
    // age.positive? starts at column 29.
    let mut predicate = edits
        .iter()
        .filter(|m| m["location"]["start"]["column"] == 29);
    assert!(!predicate.clone().any(|m| m["replacement"] == "nil"));
    assert!(
        predicate
            .any(|m| m["mutatorName"] == "ConditionalExpression" && m["replacement"] == "false")
    );
}

#[test]
fn and_predicate_keeps_the_left_call_when_the_false_edit_is_unavailable() -> Result<()> {
    let src = "def both(record)\n  return :yes if record.ready? && record.active?\n  :no\nend\n";
    let dir = project(src, "spec/age_spec.rb", SPEC)?;
    let root = dir.path();
    fs::write(
        root.join("hooks.rb"),
        r#"
class Hooks
  def ignore(_path, _source, edit)
    "filtered" if edit["replacement"] == "false"
  end
end
RubyMutationTesting.register("sample", Hooks.new)
"#,
    )?;
    let discover = |args: &[&str]| -> Result<_> {
        let doc: Value =
            serde_json::from_slice(&run(root, &[&["discover"][..], args].concat())?.stdout)?;
        let edits = doc["files"][SOURCE]["mutants"].as_array().unwrap();
        Ok(edits
            .iter()
            .filter(|m| {
                m["mutatorName"] == "CallExpression"
                    && m["status"] == "Pending"
                    && m["location"]["start"]["column"] == 18
            })
            .map(|m| m["id"].clone())
            .collect::<Vec<_>>())
    };
    assert!(discover(&[])?.is_empty());
    let left = discover(&["--exclude", "ConditionalExpression"])?;
    assert_eq!(left.len(), 1);
    assert_eq!(discover(&["--plugin", "hooks.rb"])?, left);
    assert_eq!(
        discover(&["--mutate", "lib/age.rb,!lib/age.rb:2:40-2:40"])?,
        left
    );
    Ok(())
}

#[test]
fn ci_shards_partition_and_merge_shared_coverage() -> Result<()> {
    let dir = project(DUPLICATE_EDITS, "test/age_test.rb", MINI)?;
    let root = dir.path();
    init_project(root)?;
    write_coverage(root)?;
    let ids_of = |doc: &Value| {
        let mut ids = doc["files"][SOURCE]["mutants"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| m["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    };
    let discover = |args: &[&str]| -> Result<Vec<String>> {
        let doc: Value =
            serde_json::from_slice(&run(root, &[&["discover"][..], args].concat())?.stdout)?;
        Ok(ids_of(&doc))
    };
    let doc: Value = serde_json::from_slice(&run(root, &["discover"])?.stdout)?;
    let edits = doc["files"][SOURCE]["mutants"].as_array().unwrap();
    assert_canonical_edits(edits);
    let all = ids_of(&doc);
    let first = discover(&["--shard", "1/2"])?;
    assert_eq!(first, discover(&["--shard", "1/2"])?);
    let mut both = [first, discover(&["--shard", "2/2"])?].concat();
    both.sort();
    assert_eq!(both, all);
    rejects(root, &["discover", "--shard", "0/2"], "")?;
    let ci = [
        "run",
        "--ci-baseline",
        "ci.json",
        "--coverage-file",
        "coverage.json",
        "--coverage-manifest",
        "manifest.json",
    ];
    for (extra, reason) in [
        (["--shard", "1/2"], "--prepare-baseline"),
        (["--coverage", "all"], "per-test"),
        (["--baseline-file", "original.json"], "--baseline-file"),
        (["--ids-file", "ids"], "--ids-file"),
    ] {
        rejects(root, &[&ci[..], &extra].concat(), reason)?;
    }
    rejects(root, &ci[..5], "--coverage-manifest")?;
    rejects(
        root,
        &["run", "--shard", "1/2", "--shard-strategy", "cost"],
        "requires --baseline-file",
    )?;
    rejects(
        root,
        &["run", "--shard", "1/2", "--mutate", "missing.rb"],
        "No matching mutations",
    )?;
    for invalid in ["unknown".to_owned(), vec![all[0].clone(); 2].join("\n")] {
        fs::write(root.join("ids"), invalid)?;
        rejects(root, &["discover", "--ids-file", "ids"], "")?;
    }
    for (name, ids) in [
        ("reports/one", &all[..1]),
        ("reports/rest", &all[1..]),
        ("reports/empty", &all[..0]),
    ] {
        fs::write(root.join("ids"), ids.join("\n"))?;
        run(
            root,
            &[
                "run",
                "--ids-file",
                root.join("ids").to_str().unwrap(),
                "--output",
                name,
                "--coverage-file",
                if ids.is_empty() { "coverage.json" } else { "." },
                "--threshold",
                "100",
            ],
        )?;
        let report: Value =
            serde_json::from_slice(&fs::read(root.join(name).join("mutation.json"))?)?;
        assert_eq!(ids_of(&report), ids);
    }
    let one = "reports/one/mutation.json";
    let rest = "reports/rest/mutation.json";
    let empty = "reports/empty/mutation.json";
    rejects(root, &["merge", one, empty], "")?;
    rejects(root, &["merge", one, rest, one], "")?;
    // The last ID list is empty. A different coverage mode must still be rejected.
    run(
        root,
        &[
            "run",
            "--ids-file",
            "ids",
            "--coverage",
            "off",
            "--output",
            "reports/other",
        ],
    )?;
    rejects(
        root,
        &["merge", one, rest, "reports/other/mutation.json"],
        "",
    )?;
    fs::write(root.join("switch.txt"), "different fixture")?;
    run(
        root,
        &[
            "run",
            "--ids-file",
            "ids",
            "--coverage-file",
            "coverage.json",
            "--output",
            "reports/changed",
        ],
    )?;
    rejects(
        root,
        &["merge", one, rest, "reports/changed/mutation.json"],
        "Mixed shard inputs",
    )?;
    let merge = |threshold: &str| {
        cli(root)?
            .args([
                "merge",
                rest,
                empty,
                one,
                "--reporters",
                "json",
                "--output",
                "reports/merged",
                "--threshold",
                threshold,
            ])
            .output()
            .map_err(anyhow::Error::from)
    };
    assert_eq!(merge("100")?.status.code(), Some(1));
    let path = root.join("reports/merged/mutation.json");
    let report: Value = serde_json::from_slice(&fs::read(path)?)?;
    let records = report["files"][SOURCE]["mutants"].as_array().unwrap();
    assert_eq!(ids_of(&report), all);
    for status in ["Killed", "Survived"] {
        assert!(records.iter().any(|m| m["status"] == status));
    }
    assert!(merge("0")?.status.success());
    let mut shard: Value = serde_json::from_slice(&fs::read(root.join(one))?)?;
    for key in ["coveredBy", "killedBy"] {
        let mut invalid = shard.clone();
        invalid["files"][SOURCE]["mutants"][0][key] = serde_json::json!(["missing"]);
        fs::write(root.join(one), invalid.to_string())?;
        rejects(
            root,
            &["merge", one, rest],
            &format!("Unknown test missing in {key}"),
        )?;
    }
    shard["partial"] = true.into();
    fs::write(root.join(one), shard.to_string())?;
    assert_eq!(merge("0")?.status.code(), Some(2));
    shard.as_object_mut().unwrap().remove("partial");
    for status in ["Pending", "RuntimeError"] {
        shard["files"][SOURCE]["mutants"][0]["status"] = status.into();
        fs::write(root.join(one), shard.to_string())?;
        assert_eq!(merge("0")?.status.code(), Some(2));
    }
    Ok(())
}

#[test]
fn ci_shards_compare_nested_projects_across_checkout_paths() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let first = repo.path().join("first");
    let second = repo.path().join("second");
    for root in [&first, &second] {
        let dir = project(CODE, "test/age_test.rb", MINI)?;
        fs::rename(dir.path(), root)?;
        fs::write(root.join("Gemfile.ci"), "")?;
    }
    init_project(repo.path())?;
    let shard = |root: &Path, number: &str| -> Result<()> {
        let out = cli(root)?
            .env("BUNDLE_GEMFILE", root.canonicalize()?.join("Gemfile.ci"))
            .args([
                "run",
                "--coverage",
                "off",
                "--shard",
                number,
                "--reporters",
                if number == "1/2" {
                    "progress,json"
                } else {
                    "progress-append-only,json"
                },
            ])
            .output()?;
        let log = String::from_utf8(out.stderr)?;
        ensure!(out.status.success(), "{log}");
        let prefix = format!("shard {number} ");
        ensure!(
            log.ends_with('\n')
                && log.lines().all(|line| line.starts_with(&prefix))
                && log.contains(&format!("{prefix}baseline original"))
                && log.contains(&format!("{prefix}[1/"))
                && log.lines().any(|line| line.ends_with(" eta=0s")),
            "{log}"
        );
        Ok(())
    };
    shard(&first, "1/2")?;
    shard(&second, "2/2")?;
    let other = second.join(REPORT);
    let merge = [
        "merge",
        REPORT,
        other.to_str().unwrap(),
        "--reporters",
        "clear-text",
    ];
    run(&first, &merge)?;
    git(
        repo.path(),
        &["commit", "--allow-empty", "-qm", "test: change only HEAD"],
    )?;
    shard(&second, "2/2")?;
    rejects(&first, &merge, "Mixed shard inputs")?;

    // Git's default paths include the containing repository's prefix.
    fs::write(first.join(SOURCE), CODE.replace("18", "19"))?;
    git(&first, &["mv", SOURCE, "lib/renamed.rb"])?;
    git(
        &first,
        &["commit", "-qam", "feat: change a nested age boundary"],
    )?;
    let out = run(&first, &["discover", "--pr", "HEAD^"])?;
    let result: Value = serde_json::from_slice(&out.stdout)?;
    assert!(
        result["files"]["lib/renamed.rb"]["mutants"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    );
    Ok(())
}

#[test]
fn compact_progress_distinguishes_baseline_passes() -> Result<()> {
    let tests = MINI.replace(
        "assert adult?(true, 18)",
        "(sleep 1.3; assert adult?(true, 18))",
    );
    let dir = project(CODE, "test/age_test.rb", &tests)?;
    let root = dir.path();
    let output = run(
        root,
        &[
            "run",
            "--dry-run-only",
            "--reporters",
            "progress-compact,json",
            "--progress-interval",
            "1",
        ],
    )?;
    let log = String::from_utf8(output.stderr)?;
    let summary = log.lines().last().context("Missing dry run summary")?;
    assert!(
        summary.contains("phase=dry-run-only outcome=passed tests=1/1 ")
            && summary.ends_with("mutations=not-run")
            && !log.contains("phase=summary"),
        "{log}"
    );
    for phase in [
        "original full suite files=1 pass=1/2",
        "instrumented files=1 pass=2/2",
    ] {
        ensure!(
            log.lines().any(|line| line.contains(phase)
                && line.contains("tests=0/")
                && line.contains(" eta=? ")
                && line.contains("mutations=pending")),
            "{log}"
        );
    }
    Ok(())
}

#[test]
fn compact_progress_batches_shards_and_preserves_results() -> Result<()> {
    let mut source = CODE.to_owned();
    for i in 0..100 {
        source.push_str(&format!("FLAG_{i} = true\n"));
    }
    // Only the MethodBody mutation returns nil. Its shard depends on the site ID.
    let tests = MINI.replace(
        "def test_adult = assert adult?(true, 18)",
        "def test_adult\n    result = adult?(true, 18)\n    sleep 1.5 if result.nil?\n    assert result\n  end",
    );
    let dir = project(&source, "test/age_test.rb", &tests)?;
    let root = dir.path();
    rejects(
        root,
        &["run", "--progress-interval", "0"],
        "--progress-interval",
    )?;
    let mut heartbeat = false;
    for shard in ["1/2", "2/2"] {
        let execute = |reporters: &str| -> Result<_> {
            let output = run(
                root,
                &[
                    "run",
                    "--coverage",
                    "off",
                    "--static",
                    "ignore",
                    "--concurrency",
                    "1",
                    "--timeout-ms",
                    "10000",
                    "--shard",
                    shard,
                    "--reporters",
                    reporters,
                    "--progress-interval",
                    "1",
                ],
            )?;
            let mut report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
            for mutant in report["files"][SOURCE]["mutants"].as_array_mut().unwrap() {
                mutant.as_object_mut().unwrap().remove("duration");
            }
            Ok((output, report))
        };
        let (normal, expected) = execute("progress,json")?;
        let (compact, actual) = execute("progress-compact,json")?;
        assert_eq!(compact.status.code(), normal.status.code());
        assert_eq!(actual, expected);
        let mutants = actual["files"][SOURCE]["mutants"].as_array().unwrap();
        let total = mutants.len();
        let ignored = mutants.iter().filter(|m| m["status"] == "Ignored").count();
        let log = String::from_utf8(compact.stderr)?;
        let prefix = format!("shard {shard} ");
        ensure!(
            ignored > 20
                && log.lines().count() < 20
                && log.lines().all(|line| line.starts_with(&prefix)),
            "{log}"
        );
        let summary = log.lines().last().context("Missing compact summary")?;
        ensure!(
            summary.contains("phase=summary")
                && summary.contains(&format!("mutations={total}/{total}"))
                && summary.contains(&format!("Ignored={ignored}")),
            "{log}"
        );
        heartbeat |= log.lines().any(|line| {
            line.contains("phase=mutation")
                && line.contains("elapsed=")
                && line.contains(" eta=")
                && line.contains("lib/age.rb:2")
        });
    }
    ensure!(heartbeat, "Missing heartbeat for slow mutation");
    Ok(())
}

#[test]
fn ci_shards_skip_ignored_baseline_unless_dry_run_requested() -> Result<()> {
    let observed = tempfile::tempdir()?;
    let witness = observed.path().join("witness");
    let dir = project(
        "class Age\n  LIMIT = 5\nend\n",
        "spec/age_spec.rb",
        &format!(
            r#"require "age"
RSpec.describe Age do
  it "reads the limit" do
    File.write({witness:?}, "ran")
    expect(Age::LIMIT).to eq(5)
  end
end
"#
        ),
    )?;
    let root = dir.path();
    let args = ["--shard", "1/1", "--static", "ignore"];
    fs::write(
        root.join("hooks.rb"),
        r#"
class Hooks
  def report(result)
    File.write("summary.json", JSON.generate(result))
  end
end
RubyMutationTesting.register("project", Hooks.new)
"#,
    )?;
    run(
        root,
        &[
            &[
                "run",
                "--reporters",
                "json,event-recorder",
                "--plugin",
                "hooks.rb",
            ][..],
            &args,
        ]
        .concat(),
    )?;
    assert!(!witness.exists());
    for file in [
        "00001-onMutationTestingPlanReady.json",
        "00002-onMutantTested.json",
        "00003-onMutationTestReportReady.json",
    ] {
        assert!(
            root.join("reports/mutation/events").join(file).exists(),
            "{file}"
        );
    }
    let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    let summary: Value = serde_json::from_slice(&fs::read(root.join("summary.json"))?)?;
    assert_eq!(summary, report);
    let records = report["files"][SOURCE]["mutants"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["status"], "Ignored");
    run(root, &["merge", REPORT, "--reporters", "clear-text"])?;
    run(root, &[&["run", "--dry-run-only"][..], &args].concat())?;
    assert!(witness.exists());
    Ok(())
}

#[test]
fn ci_shards_require_the_empty_partition_and_check_assignment() -> Result<()> {
    // Only MethodBody mutates here. Returning nil still passes the negative case.
    let dir = project(
        "def adult?(enabled, age)\n  enabled\nend\n",
        "test/age_test.rb",
        &MINI.replace("assert adult?(true", "refute adult?(false"),
    )?;
    let root = dir.path();
    std::os::unix::fs::symlink(SOURCE, root.join("fixture_link"))?;
    let mut empty_shards = 0;
    for (shard, output) in [("1/2", "reports/one"), ("2/2", "reports/two")] {
        let result = run(
            root,
            &[
                "run",
                "--coverage",
                "off",
                "--shard",
                shard,
                "--threshold",
                "100",
                "--reporters",
                "progress-compact,json",
                "--output",
                output,
            ],
        )?;
        let log = String::from_utf8(result.stderr)?;
        assert!(log.contains("phase=summary outcome=passed"), "{log}");
        empty_shards += usize::from(log.contains("mutations=0/0"));
    }
    assert_eq!(empty_shards, 1);
    let one = "reports/one/mutation.json";
    let two = "reports/two/mutation.json";
    let merge = ["merge", one, two, "--reporters", "clear-text"];
    let output = run(root, &merge)?;
    assert!(String::from_utf8(output.stdout)?.contains("Mutation score 0.00% · 1 mutants"));
    let mut a: Value = serde_json::from_slice(&fs::read(root.join(one))?)?;
    let mut b: Value = serde_json::from_slice(&fs::read(root.join(two))?)?;
    let (empty, full) = if a["files"][SOURCE]["mutants"]
        .as_array()
        .is_some_and(|m| !m.is_empty())
    {
        (two, one)
    } else {
        (one, two)
    };
    rejects(root, &["merge", full], "")?;
    rejects(root, &["merge", full, empty, empty], "")?;
    // Reject trailing data even when the first value ends in an earlier buffer.
    fs::write(
        root.join("reports/bad.json"),
        format!("{a}{}!", " ".repeat(16_384)),
    )?;
    for action in ["merge", "combine"] {
        rejects(
            root,
            &[action, "reports/bad.json"],
            "Invalid report reports/bad.json",
        )?;
    }

    // All IDs are still present exactly once, but assigned to the wrong shard.
    std::mem::swap(&mut a["files"], &mut b["files"]);
    fs::write(root.join(one), a.to_string())?;
    fs::write(root.join(two), b.to_string())?;
    rejects(root, &merge, "")?;
    let outside = tempfile::NamedTempFile::new()?;
    std::os::unix::fs::symlink(outside.path(), root.join("external_link"))?;
    rejects(root, &["run", "--shard", "1/2"], "File escapes project")
}

fn write_rspec_coverage(root: &Path) -> Result<()> {
    let output = command(root, "ruby")?.args([
        "-Ilib", "-rrspec/core", "-rsimplecov", "-e",
        "SimpleCov.start { track_tests; formats :json; merging false }; exit RSpec::Core::Runner.run(['spec'])"
    ]).output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn numbered_workers_keep_local_and_imported_coverage() -> Result<()> {
    let spec = format!(
        "raise 'worker number lost' if ENV['RMT_WORKER'] && ENV['TEST_ENV_NUMBER'] != '2'\n{SPEC}"
    );
    let dir = project(CODE, "spec/age_spec.rb", &spec)?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    for extra in [&[][..], &["--coverage-file", "coverage/coverage.json"]] {
        let output = cli(root)?
            .env("TEST_ENV_NUMBER", "2")
            .args([
                "run",
                "--dry-run-only",
                "--mutate",
                "lib/age.rb:2",
                "--static",
                "ignore",
            ])
            .args(extra)
            .output()?;
        ensure!(
            output.status.success(),
            "{extra:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

#[test]
fn only_skipped_imported_contexts_are_uncovered_but_an_empty_suite_still_fails() -> Result<()> {
    let suite = SPEC.replace(
        "it(\"checks the boundary\")",
        "it(\"checks the boundary\", skip: !!ENV['RMT_WORKER'])",
    );
    let dir = project(&format!("{CODE}{RECEIPT}"), "spec/age_spec.rb", &suite)?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    let args = [
        "--coverage-file",
        "coverage/coverage.json",
        "--mutate",
        "lib/age.rb:2",
    ];
    let edits = mutants(root, &args)?;
    ensure!(
        !edits.is_empty() && edits.iter().all(|m| m["status"] == "NoCoverage"),
        "{edits:?}"
    );
    let output = run(
        root,
        &[
            &["run", "--dry-run-only", "--reporters", "progress-compact"][..],
            &args,
        ]
        .concat(),
    )?;
    let log = String::from_utf8(output.stderr)?;
    assert!(log.contains("No eligible tests."), "{log}");
    assert!(
        log.contains("phase=dry-run-only outcome=passed tests=1/1 "),
        "{log}"
    );
    // A counterless expression also forces the imported baseline to load every file.
    let full = mutants(
        root,
        &[
            "--coverage-file",
            "coverage/coverage.json",
            "--mutate",
            "lib/age.rb:2,lib/age.rb:7",
        ],
    )?;
    assert!(full.iter().all(|m| m["status"] == "NoCoverage"), "{full:?}");
    rejects(root, &["run"], "No passing tests were executed")
}

#[test]
fn skipped_only_probe_hits_do_not_select_unrelated_tests() -> Result<()> {
    let dir = project(
        RECEIPT,
        "spec/receipt_spec.rb",
        r#"require "age"
RSpec.describe "receipt" do
  it("passes") { expect(1).to eq(1) }
  it("pending") { pending; expect(receipt(2)[:total]).to eq(99) }
end
"#,
    )?;
    let cases = mutants(dir.path(), &["--mutate", "lib/age.rb:4"])?;
    let edit = cases
        .iter()
        .find(|m| m["mutatorName"] == "ArithmeticOperator")
        .context("addition")?;
    assert_eq!(edit["status"], "NoCoverage", "{edit}");
    assert_eq!(edit["coveredBy"], serde_json::json!([]));
    Ok(())
}

#[test]
fn excluding_a_runtime_call_preserves_startup_coverage() -> Result<()> {
    let dir = project(
        "def fee(n)\n  n >= 5\nend\nFEE = fee(5)\ndef fast(n)\n  n >= 5\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "fee" do
  it("uses the cached fee") { expect(fast(6) && FEE).to be(true) }
  it("calls fee", :slow) { expect(fee(5)).to be(true) }
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    let cases = mutants(
        root,
        &[
            "--mutate",
            "lib/age.rb:2,lib/age.rb:6",
            "--coverage-file",
            "coverage/coverage.json",
            "--exclude-tag",
            "slow",
            "--static",
            "run",
        ],
    )?;
    let edit = cases
        .iter()
        .find(|m| m["replacement"] == ">" && m["location"]["start"]["line"] == 2)
        .context("fee boundary")?;
    assert_eq!(edit["status"], "Killed", "{edit}");
    assert_eq!(edit["static"], true);
    assert_eq!(edit["testsCompleted"], 1);
    Ok(())
}

#[test]
fn minitest_reporters_tracking_loop_fails_before_running_tests_or_retrying() -> Result<()> {
    let dir = project(
        CODE,
        "test/age_test.rb",
        r#"require "minitest/autorun"
require "age"
class Minitest::Test
  prepend(Module.new { def run = super }) if ENV["EXTRA_WRAPPER"] == "yes"
  alias run_without_hooks run
  def run_with_hooks
    raise "unsafe reporter hook entered twice" if @entered
    @entered = true
    File.write(ENV.fetch("ENTERED"), "hook")
    run_without_hooks
  end
  alias run run_with_hooks
end
class AgeTest < Minitest::Test
  def test_adult = File.write(ENV.fetch("ENTERED"), "test")
end
"#,
    )?;
    let markers = tempfile::tempdir()?;
    let entered = markers.path().join("entered");
    for wrapped in ["no", "yes"] {
        let output = cli(dir.path())?
            .env("EXTRA_WRAPPER", wrapped)
            .env("ENTERED", &entered)
            .args(["run", "--verbose", "--retries", "2"])
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        ensure!(
            output.status.code() == Some(2)
                && stderr.contains("minitest-reporters")
                && stderr.contains("RMT_WORKER")
                && !stderr.contains("retrying")
                && !entered.exists(),
            "{stderr}"
        );
    }

    // The same aliases without the prepended tracker are safe.
    let safe = cli(dir.path())?
        .env("ENTERED", &entered)
        .args(["run", "--dry-run-only", "--coverage", "off"])
        .output()?;
    ensure!(
        safe.status.success(),
        "{}",
        String::from_utf8_lossy(&safe.stderr)
    );
    assert_eq!(fs::read_to_string(entered)?, "test");
    Ok(())
}

#[test]
fn imported_minitest_exclusions_require_an_observed_id() -> Result<()> {
    let dir = project(CODE, "test/age_test.rb", MINI)?;
    let root = dir.path();
    init_project(root)?;
    write_coverage(root)?;
    let args = [
        "--coverage-file",
        "coverage.json",
        "--exclude-test",
        "minitest:AgeTest#test_adult",
    ];
    let edits = mutants(root, &args)?;
    ensure!(
        !edits.is_empty() && edits.iter().all(|m| m["status"] == "NoCoverage"),
        "{edits:?}"
    );
    let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    assert_eq!(
        report["testFiles"]["test/age_test.rb"]["tests"][0]["status"],
        "excluded"
    );
    let output = run(
        root,
        &[
            &["run", "--dry-run-only", "--reporters", "progress-compact"][..],
            &args,
        ]
        .concat(),
    )?;
    let log = String::from_utf8(output.stderr)?;
    assert!(
        log.contains("phase=dry-run-only outcome=passed tests=0/0 "),
        "{log}"
    );
    let path = root.join("coverage.json");
    fs::write(
        &path,
        fs::read_to_string(&path)?.replace("age_test.rb:4", "age_test.rb:99"),
    )?;
    rejects(
        root,
        &[&["run"][..], &args].concat(),
        "No Minitest tests match",
    )?;
    rejects(root, &["run", "--exclude-tag", "slow"], "requires RSpec")
}

#[test]
fn imported_rspec_exclusions_preserve_uncovered_edits_and_validate_other_contexts() -> Result<()> {
    let dir = project(
        "def shared?(n)\n  n >= 5\nend\ndef slow_only?(n)\n  n >= 7\nend\n",
        "spec/fast_spec.rb",
        r#"require "age"
RSpec.describe "shared" do
  it("passes") { expect($suite_ready && shared?(6)).to be(true) }
  it("skips in workers", skip: !!ENV["RMT_WORKER"]) { expect(shared?(5)).to be(true) }
end
"#,
    )?;
    let root = dir.path();
    fs::write(
        root.join("spec/slow_spec.rb"),
        r#"require "age"
RSpec.configure do |config|
  config.fail_if_no_examples = true
  config.before(:suite) { $suite_ready = true }
end
RSpec.describe "slow", :slow do
  it "checks both boundaries" do
    raise "excluded example ran" if ENV["RMT_WORKER"]
    expect(shared?(5)).to be(true)
    expect(slow_only?(7)).to be(true)
  end
end
"#,
    )?;
    init_project(root)?;
    write_rspec_coverage(root)?;
    let file = "coverage/coverage.json";
    let args = [
        "--coverage-file",
        file,
        "--mutate",
        "lib/age.rb:2,lib/age.rb:5",
        "--exclude-tag",
        "slow",
    ];
    let edits = mutants(root, &args)?;
    let boundary = |line: usize| {
        edits
            .iter()
            .find(|m| m["replacement"] == ">" && m["location"]["start"]["line"] == line)
            .unwrap()
    };
    let shared = boundary(2);
    assert_eq!(shared["status"], "Survived");
    assert_eq!(
        shared["coveredBy"],
        serde_json::json!(["rspec:spec/fast_spec.rb[1:1]"])
    );
    assert_eq!(shared["testsCompleted"], 1);
    assert_eq!(boundary(5)["status"], "NoCoverage");
    assert_eq!(boundary(5)["coveredBy"], serde_json::json!([]));
    let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    let tests = &report["testFiles"];
    assert_eq!(tests["spec/slow_spec.rb"]["tests"][0]["status"], "excluded");
    assert!(
        tests["spec/fast_spec.rb"]["tests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == "rspec:spec/fast_spec.rb[1:2]" && t["status"] == "skipped")
    );

    let isolated = mutants(
        root,
        &[
            "--coverage-file",
            file,
            "--mutate",
            "lib/age.rb:5",
            "--exclude-test",
            "rspec:spec/slow_spec.rb[1:1]",
        ],
    )?;
    assert!(
        isolated
            .iter()
            .any(|m| m["replacement"] == ">" && m["status"] == "NoCoverage")
    );

    let path = root.join(file);
    let stale = fs::read_to_string(&path)?.replace("spec/fast_spec.rb:4", "spec/fast_spec.rb:999");
    fs::write(path, stale)?;
    rejects(
        root,
        &[&["run", "--dry-run-only"][..], &args].concat(),
        "Coverage contexts absent from baseline",
    )
}

#[test]
fn imported_contexts_skip_tracking_in_both_probes_without_changing_results() -> Result<()> {
    let dir = project(
        &format!("def next_age(age)\n  age + 1\nend\nAT_BOOT = next_age(17)\n{CODE}"),
        "spec/age_spec.rb",
        r#"require "age"
if ENV["TRACKERS"] && defined?(SimpleCov)
  File.open(ENV.fetch("TRACKERS"), "a") { |f| f.puts !SimpleCov.test_tracker.nil? }
end
RSpec.describe "age" do
  32.times do |i|
    it(i.to_s) do
      expect(next_age(17)).to eq(AT_BOOT)
      expect(adult?(false, 18)).to be(false)
    end
  end
  it("unrelated") { expect(1).to eq(1) }
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;

    let collect = |extra: &[&str]| -> Result<(Value, String)> {
        let log = tempfile::NamedTempFile::new()?;
        let output = cli(root)?
            .env("TRACKERS", log.path())
            .args([
                "run",
                "--mutate",
                "lib/age.rb:2,lib/age.rb:6",
                "--static",
                "ignore",
                "--reporters",
                "json",
            ])
            .args(extra)
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
        Ok((report, fs::read_to_string(log.path())?))
    };
    let (local, tracked) = collect(&[])?;
    let (imported, probes) = collect(&["--coverage-file", "coverage/coverage.json"])?;
    assert_eq!(tracked, "true\ntrue\n");
    let selected = imported["testFiles"]["spec/age_spec.rb"]["tests"]
        .as_array()
        .unwrap();
    assert_eq!(selected.len(), 32);
    assert!(
        selected
            .iter()
            .all(|t| !t["name"].as_str().unwrap().contains("unrelated"))
    );
    let expected = local["files"][SOURCE]["mutants"].as_array().unwrap();
    let actual = imported["files"][SOURCE]["mutants"].as_array().unwrap();
    assert_eq!(actual.len(), expected.len());
    for (a, b) in actual.iter().zip(expected) {
        for field in ["id", "coveredBy", "status", "static"] {
            assert_eq!(a[field], b[field], "{field} for {a}");
        }
    }
    assert!(
        actual
            .iter()
            .any(|m| m["static"] == true && m["status"] == "Ignored")
    );
    assert!(
        actual
            .iter()
            .any(|m| m["replacement"] == ">" && m["status"] == "NoCoverage")
    );
    assert!(
        actual.iter().any(|m| m["status"] == "Killed"
            && m["coveredBy"].as_array().is_some_and(|ids| ids.len() == 32))
    );
    assert_eq!(probes, "false\nfalse\n");
    Ok(())
}

const RECEIPT: &str =
    "def receipt(price)\n  {\n    subtotal: price,\n    total: price + 2,\n  }\nend\n";

#[test]
fn shared_line_selects_only_the_reached_arm_locally_and_on_import() -> Result<()> {
    let dir = project(
        "def fee(flag)\n  flag ? 42 : 17\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "fee" do
  after(:context) { fee(false) }
  it("other") { expect(fee(false)).to eq(17) }
  it("target") { expect(fee(true)).to eq(42) }
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    for extra in [&[][..], &["--coverage-file", "coverage/coverage.json"]] {
        let cases = mutants(root, &[&["--static", "ignore"][..], extra].concat())?;
        let edit = cases
            .iter()
            .find(|m| m["replacement"] == "0" && m["location"]["start"]["column"] == 10)
            .context("42 to 0")?;
        assert_eq!(edit["status"], "Killed", "{edit}");
        assert_eq!(edit["testsCompleted"], 1, "{edit}");
        assert_eq!(
            edit["coveredBy"],
            serde_json::json!(["rspec:spec/fee_spec.rb[1:2]"])
        );
        // The other arm also ran outside an example. Keep both candidates.
        let other = cases
            .iter()
            .find(|m| m["replacement"] == "0" && m["location"]["start"]["column"] == 15)
            .context("17 to 0")?;
        assert_eq!(other["coveredBy"].as_array().unwrap().len(), 2, "{other}");
        assert_eq!(
            other["coverageReason"],
            "Could not attribute every expression hit to a test"
        );
    }
    Ok(())
}

#[test]
fn shared_line_child_hit_runs_a_fresh_edit_with_all_examples() -> Result<()> {
    let dir = project(
        "def fee(flag)\n  flag ? 42 : nil\nend\ndef enabled?\n  true\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "fee" do
  2.times { |i| it("parent #{i}") { expect(fee(false)).to be_nil } }
  it "charges in a child" do
    expect(enabled?).to be(true) # Include this example in the imported baseline.
    expect(system({"RMT_ACTIVE" => nil}, RbConfig.ruby, "-Ilib", "-rage", "-e", "exit fee(true) == 42")).to be(true)
  end
  it("unrelated") { expect(true).to be(true) }
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    for extra in [&[][..], &["--coverage-file", "coverage/coverage.json"]] {
        let cases = mutants(
            root,
            &[&["--static", "ignore", "--no-bail"][..], extra].concat(),
        )?;
        let edit = cases
            .iter()
            .find(|m| m["replacement"] == "0")
            .context("42 to 0")?;
        assert_eq!(
            edit["killedBy"],
            serde_json::json!(["rspec:spec/fee_spec.rb[1:3]"]),
            "{edit}"
        );
        assert_eq!(edit["testsCompleted"], 4, "{edit}");
        assert!(edit.get("coveredBy").is_none(), "{edit}");
    }
    Ok(())
}

#[test]
fn shared_line_distrusts_an_import_that_omits_a_switch_hit() -> Result<()> {
    let dir = project(
        "def fee(flag)\n  flag ? 42 : nil\nend\ndef enabled?\n  true\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "fee" do
  it("first") { expect(fee(false)).to be_nil }
  it("second") { expect(fee(false)).to be_nil }
  it("checks fee") { expect(fee(true)).to be_even if enabled? }
  it("child outside the import") do
    raise "suite hook missing" unless $prepared
    expect(system({"RMT_ACTIVE" => nil}, RbConfig.ruby, "-Ilib", "-rage", "-e", "exit fee(true) == 42")).to be(true)
  end
  after(:context) { fee(true) } # Unattributed hits must not mask the conflict.
end
"#,
    )?;
    let root = dir.path();
    fs::write(
        root.join("spec/setup_spec.rb"),
        "RSpec.configure { |c| c.before(:suite) { $prepared = true } }",
    )?;
    init_project(root)?;
    write_rspec_coverage(root)?;
    let path = root.join("coverage/coverage.json");
    let mut map: Value = serde_json::from_slice(&fs::read(&path)?)?;
    map["contexts"] = serde_json::json!([
        "spec/fee_spec.rb:3",
        "spec/fee_spec.rb:4",
        "spec/fee_spec.rb:5"
    ]);
    // The third example is selected by line 5 but is missing from line 2.
    map["coverage"][SOURCE]["contexts"] = serde_json::json!({"0":"2","1":"2","2":"10"});
    fs::write(&path, map.to_string())?;
    let cases = mutants(
        root,
        &[
            "--coverage-file",
            "coverage/coverage.json",
            "--static",
            "ignore",
        ],
    )?;
    let edit = cases
        .iter()
        .find(|m| m["replacement"] == "0")
        .context("42 to 0")?;
    assert_eq!(
        edit["killedBy"],
        serde_json::json!(["rspec:spec/fee_spec.rb[1:4]"])
    );
    assert!(
        edit["statusReason"]
            .as_str()
            .unwrap_or_default()
            .contains("expected"),
        "{edit}"
    );
    assert!(edit.get("coveredBy").is_none(), "{edit}");
    assert_eq!(
        edit["coverageReason"],
        "Expression reached by a test missing from line coverage"
    );
    Ok(())
}

#[test]
fn shared_line_keeps_suite_setup_from_an_unselected_spec() -> Result<()> {
    let dir = project(
        "def fee(flag)\n  flag ? 42 + 0 : nil\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "fee" do
  it "checks the fee" do
    raise "missing setup" unless $ready
    expect(fee(true)).to be_even
  end
end
"#,
    )?;
    fs::write(
        dir.path().join("spec/a_setup_spec.rb"),
        "RSpec.configure { |c| c.before(:suite) { $ready = true } }",
    )?;
    fs::write(
        dir.path().join("spec/b_candidate_spec.rb"),
        r#"require "age"
RSpec.configure { |c| c.before(:suite) { raise "setup file missing" unless $ready } }
RSpec.describe "setup" do
  it("skips the fee") { expect(fee(false)).to be_nil }
end
"#,
    )?;
    let cases = mutants(dir.path(), &["--static", "ignore"])?;
    let edit = cases
        .iter()
        .find(|m| m["replacement"] == "-")
        .context("addition")?;
    assert_eq!(edit["status"], "Survived", "{edit}");
    let killed = cases
        .iter()
        .find(|m| m["replacement"] == "1" && m["location"]["start"]["column"] == 15)
        .context("0 to 1")?;
    assert_eq!(killed["status"], "Killed", "{killed}");
    assert_eq!(killed["testsCompleted"], 1, "{killed}");
    Ok(())
}

#[test]
fn shared_line_preserves_context_hooks_when_an_entire_group_would_be_dropped() -> Result<()> {
    let dir = project(
        "def fee(flag)\n  flag ? 42 : nil\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "setup" do
  before(:context) { $ready = true }
  it("prepares") { expect(fee(false)).to be_nil }
end
RSpec.describe "fee" do
  it("checks the fee") do
    raise "missing setup" unless $ready
    expect(fee(true)).to be_even
  end
end
"#,
    )?;
    let cases = mutants(dir.path(), &["--static", "ignore"])?;
    let edit = cases
        .iter()
        .find(|m| m["replacement"] == "0")
        .context("42 to 0")?;
    assert_eq!(edit["status"], "Survived", "{edit}");
    assert_eq!(edit["testsCompleted"], 2);
    Ok(())
}

#[test]
fn shared_line_preserves_singleton_context_hooks() -> Result<()> {
    let dir = project(
        "def fee(flag)\n  flag ? 42 : nil\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.configure { |c| c.before(:context, :setup) { $ready = true } }
RSpec.describe "unavailable" do
  before(:context) { skip "not installed" }
  it("never runs") { raise "skipped" }
end
RSpec.describe "fee" do
  it("prepares", :setup) { expect(fee(false)).to be_nil }
  it("checks the fee") do
    raise "missing setup" unless $ready
    expect(fee(true)).to be_even
  end
end
"#,
    )?;
    let cases = mutants(dir.path(), &["--static", "ignore"])?;
    let edit = cases
        .iter()
        .find(|m| m["replacement"] == "0")
        .context("42 to 0")?;
    assert_eq!(edit["status"], "Survived", "{edit}");
    assert_eq!(edit["testsCompleted"], 2);
    Ok(())
}

#[test]
fn shared_line_no_bail_collects_every_cached_failure() -> Result<()> {
    let dir = project(
        "def fee(flag)\n  flag ? ($fee ||= 42) : nil\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "fee" do
  2.times { |i| it("checks #{i}") { expect(fee(true)).to eq(42) } }
end
"#,
    )?;
    let cases = mutants(dir.path(), &["--static", "ignore", "--no-bail"])?;
    let edit = cases
        .iter()
        .find(|m| m["replacement"] == "0")
        .context("42 to 0")?;
    assert_eq!(edit["killedBy"].as_array().unwrap().len(), 2, "{edit}");
    Ok(())
}

#[test]
fn shared_line_confirms_a_memoized_value_with_the_other_candidate() -> Result<()> {
    let dir = project(
        "def fee(flag)\n  flag ? ($fee ||= 42) : nil\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "fee" do
  it("warms the cache") { fee(true) }
  it("checks the cached fee") { expect(fee(true)).to eq(42) }
end
"#,
    )?;
    let cases = mutants(dir.path(), &["--static", "ignore"])?;
    let edit = cases
        .iter()
        .find(|m| m["replacement"] == "0")
        .context("42 to 0")?;
    assert_eq!(
        edit["killedBy"],
        serde_json::json!(["rspec:spec/fee_spec.rb[1:2]"]),
        "{edit}"
    );
    Ok(())
}

#[test]
fn declaration_defaults_select_only_omitted_arguments_locally_and_on_import() -> Result<()> {
    let dir = project(
        "def fee(pos = true, kw: true, unused: true)\n  [pos, kw, unused]\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "fee" do
  it("explicit") { expect(fee(false, kw: false, unused: false)).to eq([false, false, false]) }
  it("positional") { expect(fee(kw: false, unused: false)).to eq([true, false, false]) }
  it("keyword") { expect(fee(false, unused: false)).to eq([false, true, false]) }
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    for extra in [&[][..], &["--coverage-file", "coverage/coverage.json"]] {
        let cases = mutants(
            root,
            &[
                &[
                    "--static",
                    "ignore",
                    "--no-bail",
                    "--mutate",
                    "lib/age.rb:1",
                ][..],
                extra,
            ]
            .concat(),
        )?;
        assert_eq!(cases.len(), 6, "{cases:?}");
        for (i, edit) in cases.iter().enumerate() {
            if i >= 4 {
                assert_eq!(edit["status"], "NoCoverage", "{edit}");
            } else {
                assert_eq!(edit["status"], "Killed", "{edit}");
                assert_eq!(edit["testsCompleted"], 1, "{edit}");
                assert_eq!(
                    edit["coveredBy"],
                    serde_json::json!([format!("rspec:spec/fee_spec.rb[1:{}]", i / 2 + 2)])
                );
            }
        }
    }
    Ok(())
}

#[test]
fn lambda_defaults_probe_omissions_and_preserve_unscoped_visits() -> Result<()> {
    let source = "FILTER = ->(genres: [], flag: false) do\n  [genres, flag]\nend\n";
    let spec = r#"require "age"
RSpec.describe "filter" do
  it("omits") { FILTER.call }
  it("supplies") { FILTER.call(genres: ["x"], flag: true) }
  context "shared" do
    # setup
    it("other") { expect(1).to eq(1) }
  end
end
"#;
    let dir = project(source, "spec/filter_spec.rb", spec)?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    let args = ["--mutate", "lib/age.rb:1", "--static", "ignore"];
    let cases = mutants(
        root,
        &[&args[..], &["--coverage-file", "coverage/coverage.json"]].concat(),
    )?;
    assert_eq!(cases.len(), 4, "{cases:?}");
    for edit in cases {
        assert_eq!(edit["testsCompleted"], 1, "{edit}");
        assert_eq!(
            edit["coveredBy"],
            serde_json::json!(["rspec:spec/filter_spec.rb[1:1]"])
        );
    }
    fs::write(
        root.join("spec/filter_spec.rb"),
        spec.replace("# setup", "before(:context) { FILTER.call }"),
    )?;
    let cases = mutants(root, &args)?;
    assert_eq!(cases.len(), 4);
    for edit in cases {
        assert_eq!(edit["testsCompleted"], 3, "{edit}");
        assert!(edit.get("coveredBy").is_none(), "{edit}");
        assert_eq!(
            edit["coverageReason"], "Could not attribute every expression hit to a test",
            "{edit}"
        );
    }
    fs::write(root.join("spec/filter_spec.rb"), spec)?;
    fs::write(root.join(SOURCE), format!("{source}FILTER.call\n"))?;
    let cases = mutants(root, &["--mutate", "lib/age.rb:1", "--static", "run"])?;
    assert_eq!(cases.len(), 4);
    for edit in cases {
        assert_eq!(edit["static"], true, "{edit}");
        assert_eq!(edit["testsCompleted"], 3, "{edit}");
        assert!(
            edit.get("coveredBy").is_none() && edit["coverageReason"].is_string(),
            "{edit}"
        );
    }
    Ok(())
}

#[test]
fn declaration_defaults_preserve_setup_and_startup_hits() -> Result<()> {
    let dir = project(
        "def fee(extra: true)\n  extra\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "fee" do
  it("direct") { expect(fee).to eq(true) }
  context "shared fee" do
    before(:context) { @fee = fee }
    it("shared") { expect(@fee).to eq(true) }
  end
end
"#,
    )?;
    let args = [
        "--mutate",
        "lib/age.rb:1",
        "--static",
        "ignore",
        "--no-bail",
    ];
    let cases = mutants(dir.path(), &args)?;
    assert_eq!(cases.len(), 2);
    for edit in cases {
        assert_eq!(edit["testsCompleted"], 2, "{edit}");
        assert!(edit.get("coveredBy").is_none(), "{edit}");
    }
    fs::write(
        dir.path().join(SOURCE),
        "def fee(extra: true)\n  extra\nend\nFEE = fee\n",
    )?;
    let cases = mutants(dir.path(), &args)?;
    assert_eq!(cases.len(), 2);
    assert!(cases.iter().all(|m| m["status"] == "Ignored"), "{cases:?}");
    Ok(())
}

#[test]
fn counterless_hash_selects_only_the_charging_example_locally_and_on_import() -> Result<()> {
    let dir = project(
        RECEIPT,
        "spec/receipt_spec.rb",
        r#"require "age"
RSpec.describe "receipt" do
  it("charges the fee") { expect(receipt(3)).to eq(subtotal: 3, total: 5) }
end
"#,
    )?;
    let root = dir.path();
    fs::write(
        root.join("spec/other_spec.rb"),
        r#"RSpec.describe "other" do
  10.times { |i| it("unrelated " + i.to_s) { expect(i).to be >= 0 } }
end
"#,
    )?;
    init_project(root)?;
    write_rspec_coverage(root)?;
    let args = ["--static", "ignore", "--no-bail"];
    for extra in [&[][..], &["--coverage-file", "coverage/coverage.json"]] {
        let cases = mutants(root, &[&args[..], extra].concat())?;
        for operator in ["ArithmeticOperator", "NumericLiteral"] {
            let edit = cases
                .iter()
                .find(|m| m["mutatorName"] == operator)
                .context(operator)?;
            assert_eq!(edit["status"], "Killed", "{edit}");
            assert_eq!(edit["testsCompleted"], 1, "{edit}");
            assert_eq!(
                edit["coveredBy"],
                serde_json::json!(["rspec:spec/receipt_spec.rb[1:1]"])
            );
        }
    }
    Ok(())
}

#[test]
fn counterless_hash_preserves_child_process_kills_with_or_without_parent_hits() -> Result<()> {
    for child in [
        "Process.wait2(fork { exit! receipt(3)[:total] == 5 }).last.success?",
        "system(RbConfig.ruby, '-Ilib', '-rage', '-e', 'exit receipt(3)[:total] == 5')",
    ] {
        for (parent, coverage) in [
            ("expect(receipt(3)[:subtotal]).to eq(3)", "per-test"),
            ("expect(true).to be(true)", "per-test"),
            ("expect(true).to be(true)", "all"),
        ] {
            let dir = project(
                RECEIPT,
                "spec/receipt_spec.rb",
                &format!(
                    r#"require "age"
RSpec.describe "receipt" do
  it("runs in the parent") {{ {parent} }}
  it("charges in a child") {{ expect({child}).to be(true) }}
end
"#
                ),
            )?;
            let cases = mutants(
                dir.path(),
                &[
                    "--mutate",
                    "lib/age.rb:4",
                    "--no-bail",
                    "--coverage",
                    coverage,
                ],
            )?;
            let edit = cases
                .iter()
                .find(|m| m["mutatorName"] == "ArithmeticOperator")
                .context("addition")?;
            assert_eq!(edit["status"], "Killed", "{child} / {parent}: {edit}");
            assert_eq!(
                edit["killedBy"],
                serde_json::json!(["rspec:spec/receipt_spec.rb[1:2]"])
            );
            assert_eq!(edit["testsCompleted"], 2, "{edit}");
            assert!(edit.get("coveredBy").is_none(), "{edit}");
            if coverage == "per-test" {
                assert_eq!(
                    edit["coverageReason"],
                    "Expression reached outside the runner process"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn counterless_hash_counts_repeated_hits_by_test_id_and_joined_threads() -> Result<()> {
    let dir = project(
        RECEIPT,
        "test/receipt_test.rb",
        r#"require "minitest/autorun"
require "age"
class ReceiptTest < Minitest::Test
  def test_charge = 2.times { assert_equal 5, receipt(3)[:total] }
  def test_unrelated = assert true
end
"#,
    )?;
    let root = dir.path();
    let check = || -> Result<Value> {
        let cases = mutants(root, &["--mutate", "lib/age.rb:4", "--no-bail"])?;
        cases
            .into_iter()
            .find(|m| m["mutatorName"] == "ArithmeticOperator")
            .context("addition")
    };
    let exact = check()?;
    assert_eq!(
        exact["coveredBy"],
        serde_json::json!(["minitest:ReceiptTest#test_charge"])
    );
    assert_eq!(exact["testsCompleted"], 1);
    let file = root.join("test/receipt_test.rb");
    fs::write(
        &file,
        fs::read_to_string(&file)?.replace(
            "assert true",
            "assert_equal 5, Thread.new { receipt(3) }.value[:total]",
        ),
    )?;
    let mixed = check()?;
    assert_eq!(mixed["testsCompleted"], 2, "{mixed}");
    assert_eq!(mixed["killedBy"].as_array().unwrap().len(), 2);
    assert_eq!(
        mixed["coveredBy"],
        serde_json::json!([
            "minitest:ReceiptTest#test_charge",
            "minitest:ReceiptTest#test_unrelated"
        ])
    );
    Ok(())
}

#[test]
fn counterless_hash_requires_a_child_to_start_and_finish_in_one_example() -> Result<()> {
    for (body, joined) in [
        (
            "it('joined') { Thread.new { 2.times { receipt(3) } }.value }",
            true,
        ),
        (
            r#"
        ready = Queue.new
        child = nil
        it("still running") do
          child = Thread.new { receipt(3); ready << true; sleep }
          ready.pop
        end
        after(:context) { child.kill.join }
        "#,
            false,
        ),
        (
            r#"
        work = Queue.new
        worker = Thread.new { work.pop; receipt(3) }
        it("pool") { work << true; worker.value }
        "#,
            false,
        ),
    ] {
        let dir = project(
            RECEIPT,
            "spec/receipt_spec.rb",
            &format!(
                r#"require "age"
RSpec.describe "receipt", order: :defined do
  it("unrelated") {{ expect(true).to be(true) }}
  {body}
end
"#
            ),
        )?;
        let root = dir.path();
        init_project(root)?;
        write_rspec_coverage(root)?;
        let cases = mutants(
            root,
            &[
                "--mutate",
                "lib/age.rb:4",
                "--coverage-file",
                "coverage/coverage.json",
            ],
        )?;
        for operator in ["ArithmeticOperator", "NumericLiteral"] {
            let edit = cases
                .iter()
                .find(|m| m["mutatorName"] == operator)
                .context(operator)?;
            if joined {
                assert_eq!(
                    edit["coveredBy"],
                    serde_json::json!(["rspec:spec/receipt_spec.rb[1:2]"]),
                    "{edit}"
                );
                assert_eq!(edit["testsCompleted"], 1, "{edit}");
            } else {
                assert!(edit.get("coveredBy").is_none(), "{body}: {edit}");
                assert_eq!(
                    edit["coverageReason"],
                    "Could not attribute every expression hit to a test"
                );
                assert_eq!(edit["testsCompleted"], 2, "{edit}");
            }
        }
    }
    Ok(())
}

#[test]
fn counterless_hash_reached_between_examples_keeps_the_full_suite() -> Result<()> {
    let dir = project(
        RECEIPT,
        "spec/receipt_spec.rb",
        r#"require "age"
RSpec.describe "receipt" do
  it("charges the fee") { expect(receipt(3)[:total]).to eq(5) }
  context "shared receipt" do
    before(:context) { @receipt = receipt(3) }
    it("includes the fee") { expect(@receipt[:total]).to eq(5) }
  end
end
"#,
    )?;
    let cases = mutants(dir.path(), &["--static", "ignore", "--no-bail"])?;
    for operator in ["ArithmeticOperator", "NumericLiteral"] {
        let edit = cases
            .iter()
            .find(|m| m["mutatorName"] == operator)
            .context(operator)?;
        assert_eq!(edit["testsCompleted"], 2, "{edit}");
        assert!(edit.get("coveredBy").is_none(), "{edit}");
    }
    Ok(())
}

#[test]
fn counterless_array_import_does_not_filter_out_a_group_hook() -> Result<()> {
    let dir = project(
        "def prices(v)\n  [\n    v + 1,\n    v + 2,\n  ]\nend\n",
        "spec/price_spec.rb",
        r#"require "age"
RSpec.describe "prices" do
  it("reads the first price") { expect(prices(3).first).to eq(4) }
  context "shared prices" do
    before(:context) { @last = prices(3).last }
    it("reads the last price") { expect(@last).to eq(5) }
  end
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    let progress = run(
        root,
        &[
            "run",
            "--dry-run-only",
            "--mutate",
            "lib/age.rb:4",
            "--exclude",
            "MethodBody,ArrayDeclaration",
            "--coverage-file",
            "coverage/coverage.json",
        ],
    )?;
    let log = String::from_utf8(progress.stderr)?;
    assert!(
        log.contains("original full suite (counterless expression)"),
        "{log}"
    );
    let cases = mutants(
        root,
        &[
            "--coverage-file",
            "coverage/coverage.json",
            "--mutate",
            "lib/age.rb:4",
            "--exclude",
            "MethodBody,ArrayDeclaration",
            "--no-bail",
        ],
    )?;
    let edit = cases
        .iter()
        .find(|m| m["replacement"] == "-")
        .context("second price")?;
    assert_eq!(edit["testsCompleted"], 2, "{edit}");
    assert_eq!(
        edit["killedBy"],
        serde_json::json!(["rspec:spec/price_spec.rb[1:2:1]"])
    );
    assert!(edit.get("coveredBy").is_none());
    Ok(())
}

#[test]
fn counterless_array_elements_use_the_expression_in_local_and_imported_coverage() -> Result<()> {
    let dir = project(
        "def prices(value)\n  [\n    value + 1,\n    value + 2,\n  ]\nend\n",
        "spec/price_spec.rb",
        r#"require "age"
RSpec.describe "prices" do
  it("computes prices") { expect(prices(3)).to eq([4, 5]) }
  it("is unrelated") { expect(2 + 2).to eq(4) }
end
"#,
    )?;
    // The bundle exclusion is relative to the app, even in a monorepo.
    let root = &dir.path().join("books");
    fs::create_dir(root)?;
    for path in ["lib", "spec"] {
        fs::rename(dir.path().join(path), root.join(path))?;
    }
    for args in [
        &["init", "-q", ".."][..],
        &["add", "."],
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "test: define a multiline array",
        ],
    ] {
        ensure!(command(root, "git")?.args(args).status()?.success());
    }
    write_rspec_coverage(root)?;
    let file = "coverage/coverage.json";
    let mut data: Value = serde_json::from_slice(&fs::read(root.join(file))?)?;
    let args = ["--mutate", "lib/age.rb:4:10-4:10", "--static", "ignore"];
    let import = ["--coverage-file", file];
    let gems = root.join("vendor/bundle/ruby/4.0.0/gems/example/lib");
    fs::create_dir_all(&gems)?;
    fs::write(gems.join("example.rb"), "# installed dependency")?;
    for extra in [&[][..], &import[..]] {
        let cases = mutants(root, &[&args[..], extra].concat())?;
        let edit = cases
            .iter()
            .find(|m| m["replacement"] == "-")
            .context("missing addition")?;
        assert_eq!(edit["status"], "Killed", "{edit}");
        assert_eq!(
            edit["coveredBy"],
            serde_json::json!(["rspec:spec/price_spec.rb[1:1]"])
        );
    }
    let verify = [&["run", "--dry-run-only"][..], &args, &import].concat();
    fs::write(root.join("lib/untracked.rb"), "# application code")?;
    rejects(root, &verify, "lib/untracked.rb")?;
    fs::remove_file(root.join("lib/untracked.rb"))?;

    // A valid candidate must not hide a stale imported array entry context.
    let mut stale = data.clone();
    stale["contexts"] = serde_json::json!(["spec/price_spec.rb:3", "spec/price_spec.rb:999"]);
    stale["coverage"][SOURCE]["contexts"] = serde_json::json!({"0":"4", "1":"4"});
    fs::write(root.join(file), stale.to_string())?;
    rejects(
        root,
        &[&verify[..], &["--exclude", "MethodBody,ArrayDeclaration"]].concat(),
        "Coverage contexts absent from baseline",
    )?;

    // No usable enclosing counter must widen selection, never borrow a nearby test.
    let mut wide = data.clone();
    wide["coverage"][SOURCE]["lines"][2] = Value::Null;
    wide["coverage"][SOURCE]["contexts"] = serde_json::json!({});
    fs::write(root.join(file), wide.to_string())?;
    // A synthetic report with no counters for the entire body cannot probe
    // the multiline array replacement itself. Select the arithmetic site.
    let cases = mutants(
        root,
        &[
            &args[..],
            &import,
            &["--exclude", "MethodBody,ArrayDeclaration"],
        ]
        .concat(),
    )?;
    assert!(
        cases
            .iter()
            .any(|m| m["replacement"] == "-" && m["status"] == "Killed")
    );

    for count in [serde_json::json!(0), serde_json::json!("ignored")] {
        data["coverage"][SOURCE]["lines"][3] = count.clone();
        fs::write(root.join(file), data.to_string())?;
        if count == 0 {
            let cases = mutants(root, &[&args[..], &import].concat())?;
            assert!(
                cases
                    .iter()
                    .any(|m| m["replacement"] == "-" && m["status"] == "NoCoverage")
            );
        } else {
            rejects(
                root,
                &[&["run"][..], &args, &import].concat(),
                "No executable coverage",
            )?;
        }
    }
    data["coverage"]["elsewhere.rb"] = data["coverage"]
        .as_object_mut()
        .unwrap()
        .remove(SOURCE)
        .unwrap();
    fs::write(root.join(file), data.to_string())?;
    rejects(
        root,
        &[&["run"][..], &args, &import].concat(),
        "No executable coverage",
    )?;
    Ok(())
}

#[test]
fn unprobeable_array_chains_run_fresh_without_weakening_sibling_selection() -> Result<()> {
    let dir = project(
        "def prices(value)\n  [\n    value + 1,\n    value + 2,\n  ].min\nend\n",
        "spec/price_spec.rb",
        r#"require "age"
RSpec.describe "prices" do
  it("computes prices") { expect(prices(3)).to eq(4) }
  it("is unrelated") { expect(1).to eq(1) }
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    let args = ["--static", "ignore", "--no-bail"];
    run(
        root,
        &[
            &["run", "--dry-run-only", "--ignored-coverage", "fallback"][..],
            &args,
        ]
        .concat(),
    )?;
    write_rspec_coverage(root)?;
    for extra in [
        &[][..],
        &[
            "--coverage-file",
            "coverage/coverage.json",
            "--shard",
            "1/1",
        ],
    ] {
        let cases = mutants(root, &[&args[..], extra].concat())?;
        let chain = cases
            .iter()
            .find(|m| m["replacement"] == "max")
            .context("min call")?;
        assert_eq!(chain["status"], "Killed", "{chain}");
        assert_eq!(chain["testsCompleted"], 2);
        assert!(chain.get("coveredBy").is_none(), "{chain}");
        let sibling = cases
            .iter()
            .find(|m| m["replacement"] == "-" && m["location"]["start"]["line"] == 3)
            .context("element")?;
        assert_eq!(
            sibling["coveredBy"],
            serde_json::json!(["rspec:spec/price_spec.rb[1:1]"])
        );
        assert_eq!(sibling["testsCompleted"], 1);
    }
    run(root, &["merge", REPORT])?;
    Ok(())
}

#[test]
fn adjacent_strings_do_not_disable_unrelated_expression_probes() -> Result<()> {
    let dir = project(
        r#"def labels(value)
  [
    "first #{value}" \
      "second #{value}",
    "other #{value}"
  ]
end
"#,
        "spec/labels_spec.rb",
        r#"require "age"
RSpec.describe "labels" do
  it("reads the labels") { labels(2) }
  it("is unrelated") { expect(1).to eq(1) }
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    // Exclude edits spanning the entire concatenation or array.
    let cases = mutants(
        root,
        &[
            "--mutate",
            "lib/age.rb:4-5,!lib/age.rb:3",
            "--coverage-file",
            "coverage/coverage.json",
        ],
    )?;
    let [part, other] = cases.as_slice() else {
        panic!("{cases:?}")
    };
    assert_eq!(part["status"], "Survived", "{part}");
    assert_eq!(other["status"], "Survived", "{other}");
    assert_eq!(
        other["coveredBy"],
        serde_json::json!(["rspec:spec/labels_spec.rb[1:1]"]),
        "{other}"
    );
    assert_eq!(other["testsCompleted"], 1);
    assert!(other.get("coverageReason").is_none());
    assert_eq!(part["coveredBy"], other["coveredBy"], "{part}");
    assert_eq!(part["testsCompleted"], 1);
    assert!(part.get("coverageReason").is_none());
    Ok(())
}

#[test]
fn continued_string_probes_require_every_visit_to_finish_in_a_test() -> Result<()> {
    let dir = project(
        r#"def label(value)
  "first #{value}#{2 + 1}" \
    "second #{__LINE__}" \
    "third #{value}"
end
"#,
        "spec/label_spec.rb",
        r#"require "age"
RSpec.describe "label" do
  it("checks the result") { expect(label(2)).to eq("first 23second 3third 2") }
  it("is unrelated") { expect(1).to eq(1) }
end
"#,
    )?;
    let root = dir.path();
    let cases = mutants(root, &[])?;
    let strings: Vec<_> = cases
        .iter()
        .filter(|m| m["mutatorName"] == "StringLiteral")
        .collect();
    assert_eq!(strings.len(), 4);
    for part in strings {
        assert_eq!(part["status"], "Killed", "{part}");
        assert_eq!(
            part["coveredBy"],
            serde_json::json!(["rspec:spec/label_spec.rb[1:1]"]),
            "{part}"
        );
    }

    for setup in [
        r#"before(:all) { label(1) }"#,
        r#"before { value = Object.new; def value.to_s = raise("stop"); expect { label(value) }.to raise_error("stop") }"#,
    ] {
        fs::write(
            root.join("spec/label_spec.rb"),
            format!(
                r#"require "age"
RSpec.describe "label" do
  it("reads") {{ label(2) }}
  context "additional visits" do
    {setup}
    it("is unrelated") {{ expect(1).to eq(1) }}
  end
end
"#
            ),
        )?;
        let cases = mutants(root, &["--mutate", "lib/age.rb:3-4,!lib/age.rb:2"])?;
        assert_eq!(cases.len(), 2);
        for part in cases {
            assert_eq!(part["status"], "Survived", "{part}");
            assert_eq!(part["testsCompleted"], 2, "{part}");
            assert!(
                part.get("coveredBy").is_none() && part["coverageReason"].is_string(),
                "{part}"
            );
        }
    }
    Ok(())
}

#[test]
fn multiline_keyword_values_require_example_scoped_visits() -> Result<()> {
    let spec = r#"require "age"
RSpec.describe Event do
  it("saves") { Event.new.save(status: :done, data: {ok: 1, errors: []}) }
  it("logs") { Event.new.log(status: :done, data: {}) }
  it("checks later locations") do
    expect(Event.instance_method(:later).source_location.last).to eq(26)
    expect(Event.new.later).to eq(26)
  end
end
"#;
    let dir = project(
        r#"class Event
  def emit(**values)
    values
  end

  def save(status:, data:)
    emit(
      status:,
      results: {
        ok: data[:ok],
        errors: data[:errors],
      },
    )
  end

  def log(status:, data:)
    emit(
      message: "done",
      payload: emit(
        status:,
        data:,
      ),
    )
  end

  def later = __LINE__
end
"#,
        "spec/event_spec.rb",
        spec,
    )?;
    let root = dir.path();
    for suite_visit in [false, true] {
        if suite_visit {
            fs::write(
                root.join("spec/event_spec.rb"),
                format!(
                    r#"{spec}
RSpec.configure do |config|
  config.before(:suite) do
    Event.new.save(status: :done, data: {{}})
    Event.new.log(status: :done, data: {{}})
  end
end
"#
                ),
            )?;
        }
        let cases = mutants(
            root,
            &[
                "--static",
                if suite_visit { "run" } else { "ignore" },
                "--mutate",
                "lib/age.rb:9-12,lib/age.rb:19-22",
            ],
        )?;
        for (operator, line, example) in [("ObjectLiteral", 9, 1), ("CallExpression", 19, 2)] {
            let edit = cases
                .iter()
                .find(|m| m["mutatorName"] == operator && m["location"]["start"]["line"] == line)
                .context(operator)?;
            assert_eq!(edit["status"], "Survived", "{edit}");
            if suite_visit {
                assert_eq!(edit["testsCompleted"], 3, "{edit}");
                assert!(edit.get("coveredBy").is_none(), "{edit}");
            } else {
                assert_eq!(edit["testsCompleted"], 1, "{edit}");
                assert_eq!(
                    edit["coveredBy"],
                    serde_json::json!([format!("rspec:spec/event_spec.rb[1:{example}]")]),
                    "{edit}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn removing_a_binding_can_affect_tests_that_skip_the_keyword_value() -> Result<()> {
    let dir = project(
        "def emit(**args) = args\ndef save(arg = emit(payload: emit(x: (value = 1),\n y: 2)))\n value unless arg\nend\n",
        "spec/save_spec.rb",
        r#"require "age"
RSpec.describe "save" do
  it("uses the default") { save }
  it("reads the local") { expect(save(false)).to be_nil }
end
"#,
    )?;
    let cases = mutants(
        dir.path(),
        &["--mutate", "lib/age.rb:2:30-2:30", "--static", "run"],
    )?;
    let edit = cases
        .iter()
        .find(|m| m["mutatorName"] == "CallExpression" && m["location"]["start"]["column"] == 30)
        .context("nested default call")?;
    assert_eq!(edit["status"], "Killed", "{edit}");
    assert!(edit.get("coveredBy").is_none(), "{edit}");
    Ok(())
}

#[test]
fn unprobeable_nested_call_keeps_the_full_imported_selection() -> Result<()> {
    let dir = project(
        "def prices(v)\n  [\n    v + 0,\n    [\n      v + 1,\n      v + 2,\n    ].min,\n  ]\nend\n",
        "spec/price_spec.rb",
        r#"require "age"
RSpec.describe "prices" do
  it("reads the first element") { expect(prices(1).first).to eq(1) }
  it("is unrelated") { expect(1).to eq(1) }
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    let output = run(
        root,
        &[
            "run",
            "--coverage-file",
            "coverage/coverage.json",
            "--mutate",
            "lib/age.rb:7:7-7:7",
            "--exclude",
            "MethodBody,ArrayDeclaration,CallExpression",
            "--reporters",
            "json",
            "--verbose",
        ],
    )?;
    let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    let call = report["files"][SOURCE]["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["replacement"] == "max")
        .context("nested min call")?;
    assert_eq!(call["status"], "Survived", "{call}");
    assert_eq!(call["testsCompleted"], 2, "{call}");
    assert!(call.get("coveredBy").is_none());
    assert_eq!(
        call["coverageReason"],
        "No safe expression probe could be installed"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(stderr.contains("0 preloaded, 1 fresh"), "{stderr}");
    Ok(())
}

#[test]
fn counterless_array_elements_still_require_branch_hits() -> Result<()> {
    let dir = project(
        "def prices(value)\n  [\n    value + 1,\n    value + 2,\n  ]\nend\n",
        "test/age_test.rb",
        &MINI.replace(
            "assert adult?(true, 18)",
            "assert_raises(NoMethodError) { prices(nil) }",
        ),
    )?;
    let cases = mutants(
        dir.path(),
        &["--mutate", "lib/age.rb:4:10-4:10", "--static", "ignore"],
    )?;
    let edit = cases
        .iter()
        .find(|m| m["replacement"] == "-")
        .context("missing addition")?;
    assert_eq!(edit["status"], "NoCoverage", "{edit}");
    assert_eq!(edit["coveredBy"], serde_json::json!([]));
    assert!(
        edit["statusReason"]
            .as_str()
            .unwrap()
            .contains("expression")
    );
    rejects(
        dir.path(),
        &["run", "--mutate", "lib/age.rb:4:10-4:10", "--in-place"],
        "Cannot verify expression coverage",
    )?;
    Ok(())
}

#[test]
fn counterless_nested_array_does_not_use_a_deferred_lambda_as_its_entry() -> Result<()> {
    let dir = project(
        "def prices(v)\n  Array([\n    -> { 2 },\n    v + 2,\n  ])\nend\n",
        "spec/age_spec.rb",
        r#"require "age"
RSpec.describe "prices" do
  it("calls the lambda") { expect(prices(1).first.call).to eq(2) }
  it("checks the price") { expect(prices(1).last).to eq(3) }
end
"#,
    )?;
    let cases = mutants(
        dir.path(),
        &["--mutate", "lib/age.rb:4:6-4:6", "--static", "ignore"],
    )?;
    let edit = cases
        .iter()
        .find(|m| m["replacement"] == "-")
        .context("missing addition")?;
    assert_eq!(
        edit["killedBy"],
        serde_json::json!(["rspec:spec/age_spec.rb[1:2]"])
    );
    Ok(())
}

#[test]
fn static_policy_and_invalid_input_are_explicit() -> Result<()> {
    let dir = project(
        "ADULT = true\n",
        "test/age_test.rb",
        &MINI.replace("adult?(true, 18)", "ADULT"),
    )?;
    let root = dir.path();
    rejects(root, &["run"], "--static")?;
    let ignored = mutants(root, &["--static", "ignore"])?;
    assert!(!ignored.is_empty() && ignored.iter().all(|m| m["status"] == "Ignored"));
    assert!(
        mutants(root, &["--static", "run"])?
            .iter()
            .any(|m| m["status"] == "Killed")
    );
    rejects(root, &["run", "--concurrency", "0"], "invalid worker count")?;
    fs::write(root.join("coverage.json"), "{")?;
    rejects(
        root,
        &["run", "--static", "run", "--coverage-file", "coverage.json"],
        "Invalid SimpleCov",
    )?;
    Ok(())
}

#[test]
fn incremental_run_reuses_exact_results_and_invalidates_edited_tests() -> Result<()> {
    let dir = project(DUPLICATE_EDITS, "test/age_test.rb", MINI)?;
    let root = dir.path();
    let first = mutants(root, &["--incremental"])?;
    let cached = mutants(root, &["--incremental"])?;
    assert_canonical_edits(&first);
    assert_eq!(cached.len(), first.len());
    for (a, b) in first.iter().zip(&cached) {
        assert_eq!(a["id"], b["id"]);
        assert_eq!(a["status"], b["status"]);
        assert_eq!(b["reused"], true, "{b}");
    }
    fs::write(
        root.join("test/age_test.rb"),
        MINI.replace("true, 18", "true, 19"),
    )?;
    let changed = mutants(root, &["--incremental"])?;
    assert!(changed.iter().all(|m| m["reused"] != true));
    assert!(
        changed
            .iter()
            .any(|m| m["replacement"] == ">" && m["status"] == "Survived")
    );
    Ok(())
}

#[test]
fn pr_selects_changed_lines_or_files_from_merge_base() -> Result<()> {
    let source = format!("{CODE}\ndef unrelated = true\n");
    let dir = project(&source, "test/age_test.rb", MINI)?;
    let root = dir.path();
    init_project(root)?;
    let git = |args: &[&str]| git(root, args);
    fs::write(root.join(SOURCE), source.replace("18", "19"))?;
    git(&["commit", "-qam", "feat: raise age boundary"])?;
    let result = cli(root)?
        .env("GIT_DIFF_OPTS", "--unified=10")
        .args(["discover", "--pr", "HEAD^"])
        .output()?;
    assert!(result.status.success());
    let report: Value = serde_json::from_slice(&result.stdout)?;
    let sites = report["files"][SOURCE]["mutants"]
        .as_array()
        .context("Expected PR edits")?;
    assert!(!sites.is_empty() && sites.iter().all(|m| m["location"]["start"]["line"] == 2));
    let out = run(
        root,
        &["discover", "--pr", "HEAD^", "--diff-scope", "files"],
    )?;
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert!(
        report["files"][SOURCE]["mutants"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["location"]["start"]["line"] == 5)
    );
    fs::write(root.join(SOURCE), &source)?;
    rejects(root, &["discover", "--pr", "HEAD^"], "clean tracked")?;
    write_coverage(root)?;
    rejects(
        root,
        &["run", "--coverage-file", "coverage.json"],
        "clean tracked",
    )?;

    // A pure rename has no changed lines. Subsequent edits are compared with
    // the original blob even when the path contains spaces.
    let moved = "lib/renamed age.rb";
    fs::write(root.join(SOURCE), source.replace("18", "19"))?;
    git(&["mv", SOURCE, moved])?;
    git(&["commit", "-qm", "refactor: rename boundary file"])?;
    for base in ["HEAD", "HEAD^"] {
        let out = run(root, &["discover", "--pr", base])?;
        let report: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(report["files"], serde_json::json!({}));
    }
    let out = run(
        root,
        &["discover", "--pr", "HEAD^", "--diff-scope", "files"],
    )?;
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert!(report["files"][moved].is_object());
    fs::write(root.join(moved), source.replace("18", "17"))?;
    fs::write(
        root.join("test/age_test.rb"),
        MINI.replace("require \"age\"", "require \"renamed age\""),
    )?;
    git(&["commit", "-qam", "feat: lower boundary"])?;
    let args = ["run", "--pr", "HEAD^^", "--reporters", "json"];
    run(root, &args)?;
    let out = cli(root)?
        .args(args)
        .args(["--threshold", "100"])
        .output()?;
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    let sites = report["files"][moved]["mutants"]
        .as_array()
        .context("missing moved edits")?;
    assert!(!sites.is_empty() && sites.iter().all(|m| m["location"]["start"]["line"] == 2));

    git(&["config", "diff.interHunkContext", "50"])?;
    fs::write(
        root.join(moved),
        format!("# age rules\n{}# end\n", source.replace("18", "17")),
    )?;
    git(&["commit", "-qam", "docs: surround age rules with comments"])?;
    let out = run(root, &["discover", "--pr", "HEAD^"])?;
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(report["files"], serde_json::json!({}));

    fs::write(
        root.join("scope.json"),
        r#"{"pr":"HEAD^","diff_scope":"files","mutate":["lib/**/*.rb","!lib/excluded.rb"]}"#,
    )?;
    fs::write(root.join("lib/new.rb"), CODE)?;
    fs::write(root.join("lib/excluded.rb"), "def (")?;
    fs::write(root.join("outside.rb"), CODE)?;
    git(&["add", "lib", "outside.rb"])?;
    git(&["commit", "-qm", "feat: add sources"])?;
    let out = run(root, &["discover", "--config", "scope.json"])?;
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(report["files"].as_object().unwrap().len(), 1);
    assert!(report["files"]["lib/new.rb"].is_object());
    fs::create_dir(root.join("spec"))?;
    fs::write(root.join("spec/age_spec.rb"), SPEC)?;
    rejects(
        root,
        &["discover", "--config", "scope.json"],
        "Both Minitest and RSpec",
    )?;
    git(&["rm", "lib/new.rb"])?;
    git(&["commit", "-qm", "chore: remove source"])?;
    run(
        root,
        &["run", "--config", "scope.json", "--threshold", "100"],
    )?;
    Ok(())
}

fn wait_for_start(child: &mut std::process::Child, root: &Path) -> Result<()> {
    let start = Instant::now();
    while !root.join("started").exists() {
        if child.try_wait()?.is_some() || start.elapsed() > Duration::from_secs(15) {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("Ruby test never started");
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn terminate(child: &mut std::process::Child) -> Result<()> {
    // SAFETY: this PID is our own unreaped CLI child, not the Ruby process group.
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    assert!(!child.wait()?.success());
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn native_threads(child: &std::process::Child) -> std::io::Result<usize> {
    #[cfg(target_os = "linux")]
    let threads = fs::read_dir(format!("/proc/{}/task", child.id())).map(|tasks| tasks.count());
    #[cfg(target_os = "macos")]
    let threads = Command::new("ps")
        .args(["-M", "-p", &child.id().to_string()])
        .output()
        .map(|ps| String::from_utf8_lossy(&ps.stdout).lines().skip(1).count());
    threads
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn parallel_runtime_threads_follow_concurrency_and_tokio_override() -> Result<()> {
    let cpus = thread::available_parallelism().map_or(1, usize::from);
    for (override_threads, expected) in [(None, cpus.min(2)), (Some("3"), 3)] {
        let marker = tempfile::tempdir()?;
        let tests = format!(
            "File.write(File.join(ENV.fetch('MARKER_DIR'), 'started'), '1'); sleep 15\n{MINI}"
        );
        let dir = project(CODE, "test/age_test.rb", &tests)?;
        let mut cmd = cli(dir.path())?;
        cmd.env_remove("DATABASE_URL")
            .env_remove("TOKIO_WORKER_THREADS")
            .env("MARKER_DIR", marker.path());
        if let Some(value) = override_threads {
            cmd.env("TOKIO_WORKER_THREADS", value);
        }
        let mut child = cmd
            .args(["run", "--concurrency", "2", "--coverage", "off"])
            .stdout(Stdio::null())
            .spawn()?;
        wait_for_start(&mut child, marker.path())?;
        let threads = native_threads(&child);
        terminate(&mut child)?;
        assert_eq!(threads?, 1 + expected, "main thread plus Tokio workers");
    }
    Ok(())
}

#[test]
fn interrupted_in_place_run_restores_source_and_recovery_preserves_new_edits() -> Result<()> {
    let tests = MINI.replace(
        "require \"age\"",
        "require \"age\"\nif ENV['RMT_ACTIVE']; File.write('started', '1'); sleep 15; end",
    );
    let dir = project(CODE, "test/age_test.rb", &tests)?;
    let root = dir.path();
    let mut child = cli(root)?
        .args([
            "run",
            "--in-place",
            "--coverage",
            "off",
            "--timeout-ms",
            "20000",
        ])
        .stdout(Stdio::null())
        .spawn()?;
    wait_for_start(&mut child, root)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let threads = native_threads(&child);
    let journal = fs::read(root.join(JOURNAL))?;
    let changed = fs::read_to_string(root.join(SOURCE))?;
    terminate(&mut child)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert_eq!(threads?, 1);
    assert_eq!(fs::read_to_string(root.join(SOURCE))?, CODE);
    assert!(!root.join(JOURNAL).exists());

    fs::write(root.join(JOURNAL), journal)?;
    fs::write(root.join(SOURCE), "# user edit\n")?;
    rejects(root, &["recover"], "preserving both")?;
    assert_eq!(fs::read_to_string(root.join(SOURCE))?, "# user edit\n");
    fs::write(root.join(SOURCE), changed)?;
    run(root, &["recover"])?;
    assert_eq!(fs::read_to_string(root.join(SOURCE))?, CODE);
    assert!(!root.join(JOURNAL).exists());
    Ok(())
}

#[test]
fn a_definition_hit_does_not_cover_an_unexecuted_method_body() -> Result<()> {
    let tests = MINI.replace("assert adult?(true, 18)", "refute adult?(false, 18)");
    let dir = project(
        "def adult?(enabled, age) = enabled && age >= 18\n",
        "test/age_test.rb",
        &tests,
    )?;
    let results = mutants(dir.path(), &["--static", "ignore"])?;
    let rhs = results
        .iter()
        .find(|m| m["replacement"] == ">")
        .context("comparison")?;
    assert_eq!(rhs["status"], "NoCoverage", "{rhs}");
    Ok(())
}

#[test]
fn explicit_full_suite_mode_never_invents_test_coverage() -> Result<()> {
    let dir = project(CODE, "test/age_test.rb", MINI)?;
    let results = mutants(dir.path(), &["--coverage", "off"])?;
    assert!(
        results
            .iter()
            .all(|m| m.get("coveredBy").is_none() && m["testsCompleted"] == 1)
    );
    assert!(results.iter().any(|m| m["status"] == "Killed"));
    Ok(())
}

#[test]
fn config_validation_and_list_overrides_do_not_expand_scope() -> Result<()> {
    let dir = project(CODE, "test/age_test.rb", MINI)?;
    let root = dir.path();
    run(root, &["init"])?;
    let path = root.join(".ruby-mutation.json");
    let text = fs::read(&path)?;
    rejects(root, &["init"], "overwriting")?;
    assert_eq!(fs::read(&path)?, text);
    fs::write(
        &path,
        r#"{"version":1,"dashboard":{"module":"lib","project":"example"},"mutate":[],"reporters":[]}"#,
    )?;
    let json: Value = serde_json::from_slice(&run(root, &["discover"])?.stdout)?;
    assert_eq!(json["files"], serde_json::json!({}));
    let output = run(
        root,
        &[
            "run",
            "--mutate",
            SOURCE,
            "--coverage",
            "off",
            "--quiet",
            "--file-log-level",
            "trace",
            "--log-file",
            "audit.log",
        ],
    )?;
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert!(fs::read_to_string(root.join("audit.log"))?.contains("Killed"));
    fs::write(&path, r#"{"version":2}"#)?;
    rejects(root, &["discover"], "configuration version")?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn runner_log_rejects_inherited_read_access() -> Result<()> {
    let dir = project(CODE, "spec/age_spec.rb", SPEC)?;
    let logs = tempfile::tempdir()?;
    let path = logs.path().join("runner.log");
    ensure!(
        Command::new("/bin/chmod")
            .args(["+a", "everyone allow read,file_inherit"])
            .arg(logs.path())
            .status()?
            .success()
    );
    rejects(
        dir.path(),
        &["run", "--runner-log", path.to_str().unwrap()],
        "inherited ACLs",
    )?;
    assert!(!path.exists());
    Ok(())
}

#[test]
fn runner_log_rejects_aliased_outputs() -> Result<()> {
    use std::os::unix::fs::symlink;
    let dir = project(CODE, "spec/age_spec.rb", SPEC)?;
    let logs = tempfile::tempdir()?;
    let path = logs.path().join("runner.log");
    let alias = dir.path().join("alias");
    symlink(logs.path(), &alias)?;
    for (option, destination) in [
        ("--json-file", "alias/runner.log"),
        ("--html-file", "alias/runner.log"),
        ("--log-file", "alias/runner.log"),
        ("--event-dir", "alias"),
        ("--incremental-file", "alias/runner.log"),
        ("--json-file", "alias/new/../runner.log"),
        ("--event-dir", "alias/new/.."),
        ("--output", "alias/runner.log"),
        ("--temp-dir", "alias/runner.log"),
        ("--html-file", "alias/runner.log/sub/report.html"),
    ] {
        rejects(
            dir.path(),
            &[
                "run",
                "--runner-log",
                path.to_str().unwrap(),
                "--reporters",
                "json,html,event-recorder",
                "--incremental",
                option,
                destination,
            ],
            "distinct from other outputs",
        )?;
        assert!(!path.exists());
    }
    Ok(())
}

#[test]
fn baseline_progress_reports_safe_timeout_context() -> Result<()> {
    for (file, suite, expected, reporters) in [
        (
            "spec/age_spec.rb",
            "RSpec.describe 'secret' do\n it('secret') { puts 'private'; sleep 30 }\nend",
            "selected=2 completed=1 last=rspec:spec/age_spec.rb[1:1]",
            "json",
        ),
        (
            "test/age_test.rb",
            "require 'minitest/autorun'\nclass AgeTest < Minitest::Test\n def test_secret = sleep(30)\nend",
            "selected=1 completed=0 last=minitest:test/age_test.rb:3",
            "progress,json",
        ),
        (
            "test/age_test.rb",
            "require 'minitest/autorun'\nclass AgeTest < Minitest::Test\n def test_secret = sleep(30)\nend",
            "selected=1 completed=0 last=minitest:test/age_test.rb:3",
            "progress-compact,json",
        ),
    ] {
        let dir = project(CODE, file, suite)?;
        let files = if file.starts_with("spec") {
            // The shorter second snapshot splits the first filename's UTF-8 character.
            fs::write(
                dir.path().join("spec/aaaaaaaaaaaaaaaaé_spec.rb"),
                "RSpec.describe 'first' do\n it('first') {}\nend",
            )?;
            2
        } else {
            1
        };
        let output = cli(dir.path())?
            .args([
                "run",
                "--shard",
                "1/1",
                "--coverage",
                "off",
                "--baseline-timeout",
                "2",
                "--reporters",
                reporters,
                "--progress-interval",
                "1",
            ])
            .args(if file.starts_with("spec") {
                &["--log-level", "trace"][..]
            } else {
                &[]
            })
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        if reporters.starts_with("progress-compact") {
            ensure!(
                stderr.contains(
                    "shard 1/1 phase=baseline original full suite files=1 pass=1/1 tests="
                ) && stderr.contains("phase=summary outcome=failed")
                    && !stderr.contains("files=1 started"),
                "{stderr}"
            );
        }
        assert!(
            stderr.contains(&format!(
                "shard 1/1 baseline original full suite files={files} timed out elapsed="
            )) && stderr.contains(expected),
            "{stderr}"
        );
        assert!(
            !stderr.contains("secret") && !stderr.contains("private"),
            "{stderr}"
        );
    }
    Ok(())
}

#[test]
fn baseline_progress_reports_signaled_workers() -> Result<()> {
    for (file, suite, last) in [
        (
            "spec/age_spec.rb",
            "RSpec.describe 'secret' do\n it('secret') { Process.kill('KILL', $$) }\nend",
            "last=rspec:spec/age_spec.rb[1:1]",
        ),
        (
            "test/age_test.rb",
            "require 'minitest/autorun'\nclass AgeTest < Minitest::Test\n def test_secret = Process.kill('KILL', $$)\nend",
            "last=minitest:test/age_test.rb:3",
        ),
    ] {
        let dir = project(CODE, file, suite)?;
        let output = cli(dir.path())?
            .args(["run", "--coverage", "off", "--verbose"])
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("retrying")
                && stderr.contains(last)
                && stderr.contains("terminated before writing results")
                && stderr.contains("SIGKILL")
                && stderr.contains("resource limits or external cancellation")
                && !stderr.contains("Check bundle")
                && !stderr.contains("secret"),
            "{stderr}"
        );
    }
    Ok(())
}

#[test]
fn baseline_progress_clears_the_previous_attempt_before_retry() -> Result<()> {
    let dir = project(
        CODE,
        "spec/age_spec.rb",
        "RSpec.describe 'retry' do\n it('crashes') { File.write('crashed', ''); exit! 1 }\nend",
    )?;
    fs::write(
        dir.path().join("boot.rb"),
        "sleep 30 if File.exist?('crashed')",
    )?;
    let output = cli(dir.path())?
        .args([
            "run",
            "--ruby-arg=-r./boot",
            "--baseline-timeout",
            "2",
            "--verbose",
        ])
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;
    ensure!(
        output.status.code() == Some(2)
            && stderr.contains("retrying")
            && stderr
                .lines()
                .any(|line| line.contains("timed out elapsed=")
                    && line.ends_with("selected=? completed=0")),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn runner_log_preserves_output_before_timeout() -> Result<()> {
    let dir = project(CODE, "spec/age_spec.rb", "print 'before timeout'; sleep 30")?;
    let logs = tempfile::tempdir()?;
    let path = logs.path().join("timeout.log");
    rejects(
        dir.path(),
        &[
            "run",
            "--baseline-timeout",
            "2",
            "--runner-log",
            path.to_str().unwrap(),
        ],
        "timed out",
    )?;
    assert!(fs::read_to_string(path)?.contains("before timeout"));
    Ok(())
}

#[test]
fn rspec_suite_failures_and_private_runner_output() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = project(CODE, "spec/age_spec.rb", SPEC)?;
    let root = dir.path();
    fs::write(root.join(".rspec"), "--require spec_helper\n")?;
    let logs = tempfile::tempdir()?;
    let path = logs.path().join("runner.log");
    let args = ["run", "--runner-log", path.to_str().unwrap()];
    rejects(
        root,
        &["run", "--runner-log", "local.log"],
        "outside the project",
    )?;
    fs::create_dir_all(root.join("vendor/bundle"))?;
    fs::write(
        root.join("vendor/bundle/gem.rb"),
        "raise ArgumentError, 'missing setup'",
    )?;
    for helper in [
        "abort 'missing setup'",
        "RSpec.configure { |c| c.before(:suite) { abort 'missing setup' } }",
        "RSpec.configure { |c| c.after(:suite) { abort 'missing setup' } }",
    ] {
        fs::write(root.join("spec/spec_helper.rb"), helper)?;
        rejects(
            root,
            &["run"],
            "spec/spec_helper.rb:1: SystemExit: missing setup",
        )?;
    }
    for (failure, options) in [
        (
            "Dir.chdir('lib'); require_relative '../vendor/bundle/gem'",
            &["run", "--in-place"][..],
        ),
        (
            "RSpec.configure { |c| c.before(:suite) { raise ArgumentError, 'missing setup' }; c.after(:suite) { abort 'cleanup' } }",
            &["run"][..],
        ),
        (
            "RSpec.configure { |c| c.before(:suite) { raise ArgumentError, 'missing setup' } }",
            &args[..],
        ),
    ] {
        fs::write(
            root.join("spec/spec_helper.rb"),
            format!("puts 'private stdout'\nwarn 'private stderr'\n{failure}\n"),
        )?;
        let output = cli(root)?.args(options).output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(
            output.status.code() == Some(2)
                && stderr.contains("ArgumentError: missing setup")
                && stderr.contains("spec/spec_helper.rb:3")
                && !stderr.contains("private "),
            "{stderr}"
        );
    }
    let log = fs::read_to_string(&path)?;
    assert!(log.contains("private stdout") && log.contains("private stderr"));
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    rejects(root, &args, "Cannot create private runner log")?;
    fs::write(root.join("spec/spec_helper.rb"), "puts 'private output'")?;
    let success_log = logs.path().join("success.log");
    mutants(root, &["--runner-log", success_log.to_str().unwrap()])?;
    assert!(fs::read_to_string(success_log)?.contains("private output"));
    assert!(!fs::read_to_string(root.join(REPORT))?.contains("private output"));
    Ok(())
}

#[test]
fn rspec_diagnostic_escapes_controls_only_on_the_cli() -> Result<()> {
    let dir = project(CODE, "spec/age_spec.rb", r#"require_relative "bad\tfile""#)?;
    fs::write(
        dir.path().join("spec/bad\tfile.rb"),
        r#"message = "café\r\n\e[31m\u2028終"
warn message
raise ArgumentError, message
"#,
    )?;
    let logs = tempfile::tempdir()?;
    let path = logs.path().join("runner.log");
    rejects(
        dir.path(),
        &["run", "--runner-log", path.to_str().unwrap()],
        r#"spec/bad\tfile.rb:3: ArgumentError: café\r\n\e[31m\u2028終"#,
    )?;
    assert!(fs::read_to_string(path)?.contains("café\r\n\x1b[31m\u{2028}終"));
    Ok(())
}

#[test]
fn rspec_mutation_suite_failure_stays_out_of_reports() -> Result<()> {
    check_private_suite_failure(r#""private exception \xff""#)?;
    check_private_suite_failure(r#""private exception \xff".b"#)
}

fn check_private_suite_failure(message: &str) -> Result<()> {
    check_formatter_failure(message, "raise")?;
    check_formatter_failure(message, "abort")
}

fn check_formatter_failure(message: &str, action: &str) -> Result<()> {
    let dir = project(CODE, "spec/age_spec.rb", SPEC)?;
    let root = dir.path();
    fs::write(
        root.join("spec/age_spec.rb"),
        format!(
            r#"{SPEC}
RSpec.configure do |config|
  config.before(:suite) do
    next unless ENV["RMT_ACTIVE"]
    exit! 1 if ENV["RMT_ACTIVE"] == "0"
    puts "private stdout"
    raise ArgumentError, {message}
  end
end
if ENV["RMT_ACTIVE"]
  formatter = Object.new
  def formatter.message(*)
    {action} "private formatter error" if RSpec.world.non_example_failure
  end
  RSpec.configuration.reporter.register_listener(formatter, :message)
end
"#
        ),
    )?;
    let result = cli(root)?
        .args([
            "run",
            "--preload",
            "off",
            "--retries",
            "0",
            "--reporters",
            "json,html,event-recorder",
        ])
        .output()?;
    let stderr = String::from_utf8_lossy(&result.stderr);
    ensure!(
        result.status.code() == Some(2)
            && stderr.contains("ArgumentError: private exception �")
            && stderr.contains("spec/age_spec.rb:11")
            && !stderr.contains("private stdout"),
        "{stderr}"
    );
    let reports = root.join("reports/mutation");
    assert!(fs::read_to_string(root.join(REPORT))?.contains("RuntimeError"));
    let mut paths = vec![root.join(REPORT), reports.join("mutation.html")];
    for event in fs::read_dir(reports.join("events"))? {
        paths.push(event?.path());
    }
    for path in paths {
        ensure!(
            !fs::read_to_string(&path)?.contains("private "),
            "leaked suite data in {path:?}"
        );
    }
    Ok(())
}

#[test]
fn rspec_mutation_error_survives_a_report_error() -> Result<()> {
    let suite = format!(
        r#"{SPEC}
RSpec.configure do |config|
  config.before(:suite) {{ raise "private setup failure" if ENV["RMT_ACTIVE"] }}
end"#
    );
    let dir = project(CODE, "spec/age_spec.rb", &suite)?;
    let output = cli(dir.path())?
        .args([
            "run",
            "--preload",
            "off",
            "--checker",
            "grep -Fq 'age >= 18' lib/age.rb || { echo mutation; exit 1; }",
            "--reporters",
            "progress-compact,json",
        ])
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        output.status.code() == Some(2)
            && stderr.contains("phase=failure status=CompileError current=lib/age.rb:")
            && stderr.contains("phase=failure status=RuntimeError current=lib/age.rb:")
            && stderr.contains("phase=summary outcome=failed")
            && stderr.contains("RuntimeError: private setup failure")
            && stderr.contains("No valid mutations"),
        "{stderr}"
    );
    let report = fs::read_to_string(dir.path().join(REPORT))?;
    assert!(report.contains("CompileError") && report.contains("RuntimeError"));
    assert!(!report.contains("private setup failure"));
    Ok(())
}

#[test]
fn checker_differences_are_distinct_from_broken_checkers() -> Result<()> {
    let dir = project(CODE, "test/age_test.rb", MINI)?;
    let check = "echo existing; if grep -q 'age > 18' lib/age.rb; then echo new; fi; exit 1";
    let results = mutants(dir.path(), &["--checker", check, "--coverage", "off"])?;
    let changed = results
        .iter()
        .find(|m| m["replacement"] == ">")
        .context("comparison")?;
    assert_eq!(changed["status"], "CompileError");
    assert_eq!(changed["statusReason"], "new");
    assert!(results.iter().any(|m| m["status"] == "Killed"));
    let rejects_changes =
        "grep -Fq 'enabled && age >= 18' lib/age.rb || { echo mutation; exit 1; }";
    rejects(
        dir.path(),
        &["run", "--checker", rejects_changes, "--reporters", "json"],
        "No valid mutations",
    )?;
    let report: Value = serde_json::from_slice(&fs::read(dir.path().join(REPORT))?)?;
    let edits = report["files"][SOURCE]["mutants"].as_array().unwrap();
    assert!(!edits.is_empty() && edits.iter().all(|m| m["status"] == "CompileError"));
    run(
        dir.path(),
        &[
            "run",
            "--shard",
            "1/1",
            "--checker",
            rejects_changes,
            "--reporters",
            "json",
        ],
    )?;
    rejects(dir.path(), &["merge", REPORT], "No valid mutations")?;
    rejects(
        dir.path(),
        &["run", "--checker", "exit 2"],
        "Project checker failed",
    )?;
    Ok(())
}

#[test]
fn attached_short_arguments_replace_config_and_outputs_do_not_invalidate_cache() -> Result<()> {
    let dir = project(CODE, "test/age_test.rb", MINI)?;
    let root = dir.path();
    fs::write(root.join("lib/other.rb"), "def unrelated = 42\n")?;
    fs::write(
        root.join(".ruby-mutation.json"),
        r#"{"mutate":["lib/other.rb"],"concurrency":2}"#,
    )?;
    let args = [
        "run",
        "-mlib/age.rb",
        "-c1",
        "--coverage",
        "off",
        "--incremental",
        "--output",
        "out",
        "--reporters",
        "json,html,event-recorder",
    ];
    for reused in [false, true] {
        run(root, &args)?;
        let doc: Value = serde_json::from_slice(&fs::read(root.join("out/mutation.json"))?)?;
        assert_eq!(doc["files"].as_object().unwrap().len(), 1);
        let sites = doc["files"][SOURCE]["mutants"]
            .as_array()
            .context("missing results")?;
        assert!(!sites.is_empty() && sites.iter().all(|s| (s["reused"] == true) == reused));
        assert_eq!(doc["thresholds"]["high"].as_u64(), Some(80));
    }
    rejects(root, &["discover", "--high", "80.5"], "invalid value")?;
    run(root, &["discover", "--threshold", "92.5"])?;
    Ok(())
}

#[test]
fn compact_progress_tracks_examples_without_example_deadlines() -> Result<()> {
    let dir = project(
        CODE,
        "spec/age_spec.rb",
        r#"require "age"
RSpec.describe "age", order: :defined do
  2.times { it("private value") { sleep 1.3 if ENV["RMT_ACTIVE"] } }
end
"#,
    )?;
    let root = dir.path();
    let doc: Value = serde_json::from_slice(&run(root, &["discover"])?.stdout)?;
    fs::write(
        root.join("ids"),
        doc["files"][SOURCE]["mutants"][0]["id"].as_str().unwrap(),
    )?;
    let output = run(
        root,
        &[
            "run",
            "--coverage",
            "off",
            "--ids-file",
            "ids",
            "--timeout-ms",
            "10000",
            "--reporters",
            "progress-compact,json",
            "--progress-interval",
            "1",
        ],
    )?;
    let log = String::from_utf8(output.stderr)?;
    for n in 0..2 {
        let prefix = format!(
            "examples={n}/2 example=rspec:spec/age_spec.rb[1:{}] example_elapsed=",
            n + 1
        );
        let (_, remaining) = log.split_once(&prefix).with_context(|| log.clone())?;
        let (seconds, _) = remaining
            .split_once('s')
            .context("Missing example duration")?;
        ensure!((0.0..=1.4).contains(&seconds.parse::<f64>()?), "{log}");
    }
    assert!(!log.contains("private value"));
    let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    let mutant = &report["files"][SOURCE]["mutants"][0];
    assert_eq!(mutant["status"], "Survived");
    assert_eq!(mutant["testsCompleted"], 2);
    Ok(())
}

#[test]
fn compact_progress_recognizes_fail_fast_teardown() -> Result<()> {
    let dir = project(
        "def adult? = true\n",
        "spec/age_spec.rb",
        r#"require "age"
RSpec.describe "age", order: :defined do
  it("first") { expect(adult?).to be(true) }
  it("second") { adult? }
  after(:context) { sleep 1.3 if ENV["RMT_ACTIVE"] }
end
"#,
    )?;
    let output = run(
        dir.path(),
        &[
            "run",
            "--coverage",
            "off",
            "--exclude",
            "MethodBody",
            "--reporters",
            "progress-compact",
            "--progress-interval",
            "1",
        ],
    )?;
    let log = String::from_utf8(output.stderr)?;
    ensure!(log.contains("examples=1/2 example=teardown"), "{log}");
    Ok(())
}

#[test]
fn compact_progress_drops_failed_workers_while_siblings_finish() -> Result<()> {
    let dir = project(
        "LIMIT = 18\ndef adult?(enabled, age)\n  age >= LIMIT\nend\n",
        "test/age_test.rb",
        MINI,
    )?;
    let output = cli(dir.path())?
        .env_remove("DATABASE_URL")
        .args([
            "run",
            "--concurrency",
            "2",
            "--coverage",
            "off",
            "--mutate",
            "lib/age.rb:3",
            "--exclude",
            "MethodBody,ConditionalExpression",
            "--checker",
            r#"case "$RMT_WORKER" in 1) exit 2 ;; 2) sleep 1.5 ;; esac"#,
            "--reporters",
            "progress-compact",
            "--progress-interval",
            "1",
        ])
        .output()?;
    let log = String::from_utf8(output.stderr)?;
    ensure!(
        output.status.code() == Some(2) && log.contains("Project checker failed"),
        "{log}"
    );
    let (_, remaining) = log
        .split_once("phase=failure worker=1 current=lib/age.rb:3")
        .with_context(|| log.clone())?;
    ensure!(
        remaining.contains("phase=mutation worker=2")
            && !remaining.contains("phase=mutation worker=1")
            && remaining.contains("phase=summary outcome=failed"),
        "{log}"
    );
    Ok(())
}

#[test]
fn verbose_counts_mutations_by_execution_mode() -> Result<()> {
    let dir = project(
        "LIMIT = 18\ndef adult?(enabled, age)\n  age >= LIMIT\nend\n",
        "test/age_test.rb",
        MINI,
    )?;
    for mode in ["off", "auto"] {
        let output = run(
            dir.path(),
            &[
                "run",
                "--verbose",
                "--preload",
                mode,
                "--reporters",
                "json",
                "--mutate",
                "lib/age.rb:3",
                "--exclude",
                "MethodBody,ConditionalExpression",
            ],
        )?;
        let expected = if cfg!(target_os = "linux") && mode == "auto" {
            "Mutations executed: 2 preloaded, 0 fresh"
        } else {
            "Mutations executed: 0 preloaded, 2 fresh"
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{stderr}");
    }
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn verbose_preload_fallback_identifies_the_blocker_and_counts_fresh_runs() -> Result<()> {
    let dir = project(CODE, "test/age_test.rb", MINI)?;
    fs::create_dir(dir.path().join("config"))?;
    fs::write(
        dir.path().join("config/environment.rb"),
        "thread = Thread.new { sleep }\nthread.name = 'SL Appenders'\n",
    )?;
    let out = run(
        dir.path(),
        &[
            "run",
            "--verbose",
            "--concurrency",
            "1",
            "--reporters",
            "json",
            "--mutate",
            "lib/age.rb:2:17-2:17",
            "--exclude",
            "MethodBody,LogicalOperator,ConditionalExpression",
        ],
    )?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("SL Appenders"), "{stderr}");
    assert!(
        stderr.contains("Mutations executed: 0 preloaded, 2 fresh"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn boot_and_runtime_calls_use_fresh_processes_and_all_tests() -> Result<()> {
    let source = "def adult?(age)\n  age >= 18\nend\nAT_BOOT = adult?(18)\n";
    let mini = r#"require "minitest/autorun"
require "age"
class AgeTest < Minitest::Test
  def test_call = assert adult?(19)
  def test_boot = assert AT_BOOT
end
"#;
    let spec = r#"require "age"
RSpec.describe "age" do
  it("calls") { expect(adult?(19)).to be(true) }
  it("boot") { expect(AT_BOOT).to be(true) }
end
"#;
    for (file, tests, killer) in [
        ("test/age_test.rb", mini, "minitest:AgeTest#test_boot"),
        ("spec/age_spec.rb", spec, "rspec:spec/age_spec.rb[1:2]"),
    ] {
        let dir = project(source, file, tests)?;
        let root = dir.path();
        rejects(root, &["run", "--mutate", "lib/age.rb:2"], "--static")?;
        let results = mutants(root, &["--mutate", "lib/age.rb:2", "--static", "run"])?;
        let boundary = results
            .iter()
            .find(|m| m["replacement"] == ">")
            .context("comparison")?;
        assert_eq!(boundary["static"], true, "{file} {boundary}");
        assert_eq!(boundary["status"], "Killed", "{file} {boundary}");
        assert_eq!(boundary["killedBy"], serde_json::json!([killer]));
    }
    Ok(())
}

#[test]
fn both_runners_match_fresh_verdicts_after_incremental_edits() -> Result<()> {
    for (file, tests) in [("test/age_test.rb", MINI), ("spec/age_spec.rb", SPEC)] {
        let log = tempfile::NamedTempFile::new()?;
        let source = "require 'limit'\ndef adult?(_, age)\n  age >= LIMIT\nend\n";
        let tests = format!(
            "require_relative 'helper'\n{}",
            tests.replace("true, 18", "true, sample_age")
        );
        let dir = project(source, file, &tests)?;
        let root = dir.path();
        let helper = Path::new(file).with_file_name("helper.rb");
        let sample = |age| {
            format!(
                "def sample_age\n  File.write({:?}, 'x', mode: 'a') if ENV['RMT_ACTIVE']\n  {age}\nend\n",
                log.path()
            )
        };
        fs::write(root.join(&helper), sample(18))?;
        let dependency = "lib/limit.rb";
        let args = [
            "--mutate",
            "lib/age.rb:3",
            "--exclude",
            "MethodBody,ConditionalExpression",
        ];
        let comparisons = |flags: &[&str]| -> Result<Vec<Value>> {
            let mut records = mutants(root, &[&args[..], flags].concat())?;
            records.retain(|m| m["status"] != "Ignored");
            assert_eq!(records.len(), 2);
            Ok(records)
        };
        let mut last = Vec::new();
        for (path, contents, expected) in [
            (dependency, "LIMIT = 18\n".into(), "Killed"),
            (helper.to_str().unwrap(), sample(19), "Survived"),
            (
                file,
                tests.replace("sample_age", "sample_age - 1"),
                "Killed",
            ),
            (dependency, "LIMIT = 17\nOTHER = 18\n".into(), "Survived"),
            (SOURCE, source.replace(">= LIMIT", ">= OTHER"), "Killed"),
        ] {
            fs::write(root.join(path), contents)?;
            let actual = comparisons(&["--incremental"])?;
            let fresh = comparisons(&["--preload", "off"])?;
            assert!(actual.iter().all(|m| m["reused"] != true));
            for (a, b) in actual.iter().zip(&fresh) {
                assert_eq!(a["id"], b["id"]);
                assert_eq!(a["status"], b["status"], "{file} after {path}");
            }
            assert!(
                actual
                    .iter()
                    .any(|m| m["replacement"] == ">" && m["status"] == expected),
                "{file} after {path}: {actual:?}"
            );
            last = fresh;
        }
        let count = log.as_file().metadata()?.len();
        assert!(count > 0);
        let repeat = comparisons(&["--incremental"])?;
        assert_eq!(repeat.len(), last.len());
        for (cached, fresh) in repeat.iter().zip(last) {
            assert_eq!(cached["reused"], true);
            assert_eq!(cached["id"], fresh["id"]);
            assert_eq!(cached["status"], fresh["status"]);
        }
        assert_eq!(log.as_file().metadata()?.len(), count);
    }
    Ok(())
}

#[test]
fn rails_named_worker_databases() -> Result<()> {
    let dir = project(
        CODE,
        "test/age_test.rb",
        &format!("require_relative '../config/environment'\n{MINI}"),
    )?;
    let root = dir.path();
    fs::create_dir(root.join("config"))?;
    for name in ["log", "tmp"] {
        fs::create_dir(root.join(name))?;
        fs::write(root.join(name).join("sentinel"), "private")?;
    }
    let yaml = root.join("config/database.yml");
    fs::write(
        &yaml,
        r#"test:
  primary:
    adapter: sqlite3
  catalog:
    adapter: sqlite3
  catalog_replica:
    adapter: sqlite3
    replica: true
"#,
    )?;
    fs::write(
        root.join("config/environment.rb"),
        r##"
require "rails"
require "active_record/railtie"
class Shop < Rails::Application
  config.root = Dir.pwd
  config.eager_load = false
  config.active_record.maintain_test_schema = false
  initializer "shop.runtime", before: :initialize_logger do
    %w[log tmp].each do |name|
      dir = Rails.root.join(name)
      raise "copied runtime files" if dir.join("sentinel").exist?
      File.write(dir.join("boot"), "ready")
    end
  end
end
Shop.initialize!
class Catalog < ActiveRecord::Base
  self.abstract_class = true
  connects_to database: { writing: :catalog, reading: :catalog_replica }
end
worker = ENV.fetch("RMT_WORKER")
def check(model, name, worker)
  model.connection_pool.with_connection do |db|
    file = db.select_rows("PRAGMA database_list").first.last
    raise file unless File.basename(file) == "#{name}_test_#{worker}.sqlite3"
  end
end
check(ActiveRecord::Base, "shop", worker)
check(Catalog, "catalog", worker)
Catalog.connected_to(role: :reading) { check(Catalog, "replica", worker) }
"##,
    )?;
    let mut cmd = cli(root)?;
    cmd.args(["run", "--coverage", "off", "--concurrency", "2"]);
    for (key, name) in [
        ("RMT_DATABASE_URL", "shop"),
        ("RMT_PRIMARY_REPLICA_DATABASE_URL", "shop"),
        ("RMT_CATALOG_DATABASE_URL", "catalog"),
        ("RMT_CATALOG_REPLICA_DATABASE_URL", "replica"),
    ] {
        cmd.env(
            key,
            format!(
                "sqlite3://{}/{name}_test_{{worker}}.sqlite3",
                root.display()
            ),
        );
    }
    let output = cmd.output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for name in ["log", "tmp"] {
        assert_eq!(
            fs::read_to_string(root.join(name).join("sentinel"))?,
            "private"
        );
        assert!(!root.join(name).join("boot").exists());
    }
    for id in 0..=2 {
        for name in ["shop", "catalog", "replica"] {
            ensure!(
                root.join(format!("{name}_test_{id}.sqlite3")).exists(),
                "missing {name} {id}"
            );
        }
    }
    fs::write(
        &yaml,
        format!(
            "{}    url: sqlite3://{}/catalog_test_0.sqlite3\n",
            fs::read_to_string(&yaml)?,
            root.display()
        ),
    )?;
    let output = cmd.output()?;
    ensure!(
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("worker database")
    );
    cmd.env("RMT_CATALOG_DATABASE_URL", "sqlite3:///shared_test.sqlite3");
    let output = cmd.output()?;
    ensure!(
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("Invalid RMT_CATALOG_DATABASE_URL")
    );
    Ok(())
}

#[test]
fn rejects_overlapping_worker_databases() -> Result<()> {
    let dir = project(CODE, "test/age_test.rb", MINI)?;
    for first in [0, 1] {
        let output = cli(dir.path())?
            .args(["run", "--concurrency", "2"])
            .env(
                "RMT_DATABASE_URL",
                "postgresql://user:secret@host/shop_test_{worker}2?pool=2",
            )
            .env(
                "RMT_CATALOG_DATABASE_URL",
                format!("postgresql://other@host/shop_test_{first}{{worker}}?pool=3"),
            )
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(
            !output.status.success() && stderr.contains("overlap") && !stderr.contains("secret")
        );
    }
    Ok(())
}

#[test]
fn a_conflicting_minitest_probe_only_widens_its_own_file_scope() -> Result<()> {
    let dir = project(
        &format!(
            "{CODE}LIMIT = 18\ndef fee(flag)\n  flag ? 42 : nil\nend\ndef enabled?\n  true\nend\n"
        ),
        "test/age_test.rb",
        r#"require "minitest/autorun"
require "age"
class AgeTest < Minitest::Test
  def test_adult = assert adult?(true, $age || 19)
  def test_first = assert_nil fee(false)
  def test_second = assert_nil fee(false)
  def test_third = (assert_equal(42, fee(true)) if enabled?)
end
"#,
    )?;
    let root = dir.path();
    fs::write(root.join("test/setup_test.rb"), "$age = 18\n")?;
    init_project(root)?;
    write_coverage(root)?;
    let path = root.join("coverage.json");
    let mut map: Value = serde_json::from_slice(&fs::read(&path)?)?;
    map["contexts"] = serde_json::json!([
        "test/age_test.rb:4",
        "test/age_test.rb:5",
        "test/age_test.rb:6",
        "test/age_test.rb:7"
    ]);
    // The fourth test also hits line 6, but only line 9 names it.
    map["coverage"][SOURCE] = serde_json::json!({
        "lines":[1,1,null,1,1,3,null,1,1,null],
        "contexts":{"0":"2","1":"20","2":"20","3":"100"}
    });
    fs::write(&path, map.to_string())?;
    let run_scope = |scope: &str| {
        mutants(
            root,
            &[
                "--mutate",
                scope,
                "--incremental",
                "--static",
                "run",
                "--coverage-file",
                "coverage.json",
            ],
        )
    };
    let initial = run_scope("lib/age.rb:2,lib/age.rb:6,lib/age.rb:9")?;
    assert!(
        initial
            .iter()
            .any(|m| m["coverageReason"]
                == "Expression reached by a test missing from line coverage"),
        "{initial:?}"
    );
    let age = initial
        .iter()
        .find(|m| m["replacement"] == ">")
        .context("comparison")?;
    assert_eq!(age["status"], "Survived", "{age}");
    let expanded = run_scope("lib/age.rb:2,lib/age.rb:4")?;
    let changed = expanded
        .iter()
        .find(|m| m["id"] == age["id"])
        .context("same comparison")?;
    assert_eq!(age["coveredBy"], changed["coveredBy"]);
    assert_ne!(changed["reused"], true, "{changed}");
    assert_eq!(changed["status"], "Killed", "{changed}");
    Ok(())
}

#[test]
fn imported_incremental_selection_invalidates_when_scope_adds_suite_setup() -> Result<()> {
    let dir = project(
        &format!("{CODE}LIMIT = 18\n"),
        "spec/age_spec.rb",
        &SPEC.replace("true, 18", "true, $age || 19"),
    )?;
    let root = dir.path();
    fs::write(
        root.join("spec/setup_spec.rb"),
        "RSpec.configure { |c| c.before(:suite) { $age = 18 } }\n",
    )?;
    init_project(root)?;
    write_rspec_coverage(root)?;
    let boundary = |scope: &str| -> Result<Value> {
        mutants(
            root,
            &[
                "--incremental",
                "--coverage-file",
                "coverage/coverage.json",
                "--static",
                "run",
                "--mutate",
                scope,
            ],
        )?
        .into_iter()
        .find(|m| m["replacement"] == ">")
        .context("comparison")
    };
    let narrow = boundary("lib/age.rb:2")?;
    assert_eq!(narrow["status"], "Survived", "{narrow}");
    // The static constant forces a full baseline, including the setup-only file.
    let expanded = boundary("lib/age.rb:2,lib/age.rb:4")?;
    assert_eq!(expanded["coveredBy"], narrow["coveredBy"]);
    assert_ne!(expanded["reused"], true, "{expanded}");
    assert_eq!(expanded["status"], "Killed", "{expanded}");
    Ok(())
}

#[test]
fn imported_shared_definition_runs_each_consumer_only() -> Result<()> {
    let spec = r#"require_relative "support/shared"
RSpec.describe "age" do
  include_examples "boundary"
end
"#;
    let dir = project(CODE, "spec/a_spec.rb", spec)?;
    let root = dir.path();
    fs::write(root.join("spec/b_spec.rb"), spec)?;
    fs::create_dir(root.join("spec/support"))?;
    fs::write(
        root.join("spec/support/shared.rb"),
        SPEC.replace(
            "RSpec.describe \"adult?\"",
            "RSpec.shared_examples \"boundary\"",
        ),
    )?;
    fs::write(
        root.join("spec/unrelated_spec.rb"),
        r#"RSpec.configure { |c| c.before(:suite) { raise "unexpected execution of unrelated hook" } }
RSpec.describe("unrelated") { it("must skip") { raise "unexpected execution" } }"#,
    )?;
    for args in [
        vec!["init", "-q"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "test: add consumers",
        ],
    ] {
        ensure!(command(root, "git")?.args(args).status()?.success());
    }
    let rev = command(root, "git")?.args(["rev-parse", "HEAD"]).output()?;
    let coverage = serde_json::json!({
        "meta":{"schema_version":"1.3","command_name":"RSpec","commit":String::from_utf8(rev.stdout)?.trim(),"line_coverage":true},
        "coverage":{"lib/age.rb":{"lines":[1,2,null],"contexts":{"0":"2"}}},
        "contexts":["spec/support/shared.rb:3"]
    });
    fs::write(root.join("coverage.json"), coverage.to_string())?;
    let progress = run(
        root,
        &[
            "run",
            "--dry-run-only",
            "--mutate",
            "lib/age.rb:2",
            "--coverage-file",
            "coverage.json",
        ],
    )?;
    let log = String::from_utf8(progress.stderr)?;
    assert!(
        log.contains("baseline discovery")
            && log.contains("baseline original (discovered examples)")
            && log.lines().any(
                |line| line.contains("baseline instrumented files=2 started")
                    && line.contains("selected=2")
            ),
        "{log}"
    );
    let results = mutants(
        root,
        &[
            "--mutate",
            "lib/age.rb:2",
            "--coverage-file",
            "coverage.json",
        ],
    )?;
    let boundary = results
        .iter()
        .find(|m| m["replacement"] == ">")
        .context("comparison")?;
    assert_eq!(
        boundary["coveredBy"],
        serde_json::json!(["rspec:spec/a_spec.rb[1:1]", "rspec:spec/b_spec.rb[1:1]"])
    );
    assert_eq!(boundary["status"], "Killed");
    assert!(results.iter().any(|m| m["testsCompleted"] == 2));

    let selected = mutants(
        root,
        &[
            "--mutate",
            "lib/age.rb:2",
            "--coverage-file",
            "coverage.json",
            "--exclude-test",
            "rspec:spec/a_spec.rb[1:1]",
        ],
    )?;
    let boundary = selected
        .iter()
        .find(|m| m["replacement"] == ">")
        .context("comparison")?;
    assert_eq!(
        boundary["coveredBy"],
        serde_json::json!(["rspec:spec/b_spec.rb[1:1]"])
    );
    assert_eq!(boundary["testsCompleted"], 1);

    // The unrelated hook fails if a missing context forces a full baseline.
    fs::write(
        root.join("coverage.json"),
        coverage.to_string().replace("shared.rb:3", "shared.rb:99"),
    )?;
    rejects(
        root,
        &[
            "run",
            "--mutate",
            "lib/age.rb:2",
            "--coverage-file",
            "coverage.json",
        ],
        "unexpected execution",
    )?;
    Ok(())
}

#[test]
fn ignored_coverage_expands_only_ignored_sites_to_verified_test_files() -> Result<()> {
    let dir = project(
        "def prices(value)\n  # simplecov:disable\n  cost = value + 1\n  # simplecov:enable\n  cost * 2\nend\n",
        "spec/price_spec.rb",
        r#"require "age"
RSpec.describe "prices" do
  it("computes prices") { expect(prices(3)).to eq(8) }
  it("is unrelated") { expect(2 + 2).to eq(4) }
end
"#,
    )?;
    let root = dir.path();
    fs::write(
        root.join("spec/other_spec.rb"),
        "RSpec.describe('other') { it('passes') { expect(true).to be(true) } }",
    )?;
    let args = ["--mutate", "lib/age.rb:3-5", "--static", "ignore"];
    rejects(
        root,
        &[&["run"][..], &args].concat(),
        "No executable coverage",
    )?;
    fs::write(
        root.join(".ruby-mutation.json"),
        r#"{"version":1,"ignored_coverage":"fallback"}"#,
    )?;
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "test: cover ignored code",
        ],
    ] {
        ensure!(command(root, "git")?.args(args).status()?.success());
    }
    write_rspec_coverage(root)?;
    let file = "coverage/coverage.json";
    let import = ["--coverage-file", file];
    for extra in [&[][..], &import[..]] {
        let cases = mutants(root, &[&args[..], extra].concat())?;
        for (replacement, count) in [("-", 2), ("/", 1)] {
            let edit = cases
                .iter()
                .find(|m| m["replacement"] == replacement)
                .with_context(|| format!("{cases:?}"))?;
            assert_eq!(edit["status"], "Killed", "{edit}");
            assert_eq!(edit["coveredBy"].as_array().unwrap().len(), count, "{edit}");
        }
    }
    let output = run(
        root,
        &[&["run", "--dry-run-only"][..], &args, &import].concat(),
    )?;
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Ignored coverage fallback used for ")
    );
    // Isolate the ignored line. The enclosing method has a real counter and
    // must still reject an unresolved context.
    let mut data: Value = serde_json::from_slice(&fs::read(root.join(file))?)?;
    for key in data["contexts"].as_array_mut().unwrap() {
        *key = serde_json::json!("spec/missing_spec.rb:3");
    }
    fs::write(root.join(file), data.to_string())?;
    rejects(
        root,
        &[&["run"][..], &args, &import].concat(),
        "Coverage contexts absent",
    )?;
    let cases = mutants(
        root,
        &[
            "--mutate",
            "lib/age.rb:3",
            "--exclude",
            "MethodBody",
            "--static",
            "ignore",
            "--coverage-file",
            file,
            "--ignored-coverage",
            "fallback",
        ],
    )?;
    assert!(
        cases.iter().any(|m| m["replacement"] == "-"
            && m["status"] == "Killed"
            && m["coveredBy"].is_null()),
        "{cases:?}"
    );
    Ok(())
}

#[test]
fn fallback_order_dependence_is_a_warning_only() -> Result<()> {
    let source = "def unused(n)\n  # simplecov:disable\n  n + 1\n  # simplecov:enable\nend\n";
    let dir = project(
        source,
        "spec/order_spec.rb",
        r#"RSpec.describe "shared state" do
  prepared = false
  it("prepares state") { sleep 0.08; prepared = true }
  it("relies on order") { raise "<missing state>" unless prepared }
end
"#,
    )?;
    let root = dir.path();
    fs::write(root.join("lib/other.rb"), source.replace("unused", "other"))?;
    // Only this file covers the code. It passes before the full-suite retry.
    fs::write(
        root.join("spec/smoke_spec.rb"),
        r#"require "age"
require "other"
RSpec.describe("smoke") { it("calls both") { unused(1); other(2) } }
"#,
    )?;
    let args = [
        "run",
        "--ignored-coverage",
        "fallback",
        "--exclude",
        "MethodBody,NumericLiteral",
        "--reporters",
        "json,html,clear-text",
    ];
    let output = run(
        root,
        &[&args[..], &["--fast-first", "--threshold", "100"]].concat(),
    )?;
    assert!(String::from_utf8(output.stdout)?.contains("scores unchanged"));
    let html = fs::read_to_string(root.join("reports/mutation/mutation.html"))?;
    assert!(html.contains("&lt;missing state&gt;") && !html.contains("<missing state>"));
    let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    let cluster = &report["fallbackFailureClusters"][0];
    assert_eq!(cluster["testId"], "rspec:spec/order_spec.rb[1:2]");
    assert_eq!(cluster["mutationIds"].as_array().unwrap().len(), 2);
    run(root, &args)?;
    let normal: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    assert!(normal.get("fallbackFailureClusters").is_none());
    for path in [SOURCE, "lib/other.rb"] {
        assert!(
            normal["files"][path]["mutants"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["status"] == "Survived")
        );
    }
    Ok(())
}

#[test]
fn merged_fallback_failure_cluster_replays_across_files() -> Result<()> {
    let source = "def age(value)\n  # simplecov:disable\n  value + 1\n  # simplecov:enable\nend\n";
    let dir = project(
        source,
        "spec/age_spec.rb",
        r#"require "age"
require "next_age"
RSpec.describe "increments" do
  it("adds twice") { expect(next_age(age(2))).to eq(4) }
  it("checks only the first edit") { expect(age(5)).to eq(6) }
end
"#,
    )?;
    let root = dir.path();
    let other = "lib/next_age.rb";
    fs::write(root.join(other), source.replace("age", "next_age"))?;
    fs::create_dir(root.join("test"))?;
    fs::write(
        root.join("test/age_test.rb"),
        r#"require "minitest/autorun"
require "age"
require "next_age"
class AgeTest < Minitest::Test
  def test_increments = assert_equal 4, next_age(age(2))
end
"#,
    )?;
    init_project(root)?;
    let discovered: Value =
        serde_json::from_slice(&run(root, &["discover", "--runner", "rspec"])?.stdout)?;
    let execute = |ids: &str, output: &str| -> Result<()> {
        fs::write(root.join("ids"), ids)?;
        run(
            root,
            &[
                "run",
                "--runner",
                "rspec",
                "--ids-file",
                "ids",
                "--exclude",
                "MethodBody,NumericLiteral",
                "--ignored-coverage",
                "fallback",
                "--no-bail",
                "--reporters",
                "json",
                "--output",
                output,
                "--threshold",
                "100",
            ],
        )?;
        Ok(())
    };
    let mut ids = Vec::new();
    for (file, output) in [(SOURCE, "reports/one"), (other, "reports/two")] {
        let edits = discovered["files"][file]["mutants"].as_array().unwrap();
        let all: Vec<_> = edits.iter().map(|m| m["id"].as_str().unwrap()).collect();
        execute(&all.join("\n"), output)?;
        let edit = edits
            .iter()
            .find(|m| m["replacement"] == "-")
            .context("missing addition")?;
        ids.push(edit["id"].as_str().unwrap());
    }
    ids.sort_unstable();
    let merged = run(
        root,
        &[
            "merge",
            "reports/one/mutation.json",
            "reports/two/mutation.json",
            "--reporters",
            "clear-text,json",
        ],
    )?;
    let text = String::from_utf8(merged.stdout)?;
    assert!(text.contains("Mutation score 100.00%"));
    assert!(text.contains("killed 2 mutations across 2 files"));
    let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    let cluster = &report["fallbackFailureClusters"][0];
    assert_eq!(cluster["testId"], "rspec:spec/age_spec.rb[1:1]");
    let message = cluster["message"].as_str().unwrap();
    assert!(message.contains("expected: 4") && !message.contains("expected: 6"));
    assert_eq!(cluster["files"], serde_json::json!([SOURCE, other]));
    let replay: Vec<String> = serde_json::from_value(cluster["mutationIds"].clone())?;
    assert_eq!(replay, ids);

    // Minitest kills both edits with recorded candidates. Combining drops
    // coveredBy, but must preserve only the original RSpec cluster.
    run(
        root,
        &[
            "run",
            "--runner",
            "minitest",
            "--shard",
            "1/1",
            "--exclude",
            "MethodBody,NumericLiteral",
            "--ignored-coverage",
            "fallback",
            "--output",
            "reports/mini",
        ],
    )?;
    let mini = "reports/mini/mutation.json";
    let part: Value = serde_json::from_slice(&fs::read(root.join(mini))?)?;
    for path in [SOURCE, other] {
        assert!(
            part["files"][path]["mutants"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["status"] == "Killed"
                    && m["coveredBy"].as_array().is_some_and(|ids| !ids.is_empty()))
        );
    }
    run(
        root,
        &[
            "combine",
            mini,
            "reports/one/mutation.json",
            "reports/two/mutation.json",
            "--reporters",
            "json",
            "--threshold",
            "100",
        ],
    )?;
    let combined: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    assert_eq!(
        combined["fallbackFailureClusters"],
        serde_json::json!([cluster])
    );

    execute(&replay.join("\n"), "reports/replay")?;
    let rerun: Value =
        serde_json::from_slice(&fs::read(root.join("reports/replay/mutation.json"))?)?;
    for path in [SOURCE, other] {
        let edits = rerun["files"][path]["mutants"].as_array().unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0]["status"], "Killed");
    }
    Ok(())
}

#[test]
fn ignored_coverage_rechecks_survivors_when_rspec_attributes_setup_to_the_previous_file()
-> Result<()> {
    let dir = project(
        "def age(value)\n  # simplecov:disable\n  value + 1\n  # simplecov:enable\nend\ndef other = 2\n",
        "spec/a_spec.rb",
        "require 'age'\nRSpec.describe('other') { it('passes') { expect(other).to eq(2) } }",
    )?;
    let root = dir.path();
    fs::write(
        root.join("spec/b_spec.rb"),
        r#"require "age"
RSpec.describe "age" do
  before(:context) do
    @age = age(3)
    sleep 1.3 if @age == 2
  end
  it("computes age") { expect(@age).to eq(4) }
end
"#,
    )?;
    let args = [
        "--mutate",
        "lib/age.rb:3",
        "--exclude",
        "MethodBody",
        "--static",
        "run",
        "--ignored-coverage",
        "fallback",
        "--incremental",
    ];
    let output = run(
        root,
        &[
            &[
                "run",
                "--concurrency",
                "1",
                "--reporters",
                "progress-compact,json",
                "--progress-interval",
                "1",
            ][..],
            &args,
        ]
        .concat(),
    )?;
    let log = String::from_utf8(output.stderr)?;
    ensure!(
        log.lines().any(|line| line.contains("phase=mutation")
            && line.contains("current=lib/age.rb:3")
            && line.contains("confirmation=full-suite")),
        "{log}"
    );
    let first: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    assert!(
        first["files"][SOURCE]["mutants"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m.get("reused").is_none())
    );
    let cases = mutants(root, &args)?;
    assert!(
        cases
            .iter()
            .filter(|m| m["status"] != "Ignored")
            .all(|m| m["reused"] == true && m.get("coveredBy").is_none()),
        "{cases:?}"
    );
    let edit = cases
        .iter()
        .find(|m| m["replacement"] == "-")
        .context("missing addition")?;
    assert_eq!(edit["status"], "Killed", "{edit}");
    assert_eq!(
        edit["killedBy"],
        serde_json::json!(["rspec:spec/b_spec.rb[1:1]"])
    );
    Ok(())
}

#[test]
fn shared_read_only_databases_require_explicit_isolation() -> Result<()> {
    let dir = project(CODE, "test/age_test.rb", MINI)?;
    let fixed = "postgresql://reader:secret@host/catalog_test";
    let mut cmd = cli(dir.path())?;
    cmd.args(["init", "--concurrency", "2"])
        .env("RMT_DATABASE_URL", "postgresql://host/shop_test_{worker}")
        .env("RMT_CATALOG_DATABASE_URL", fixed);
    let reject = |cmd: &mut Command, expected: &str| -> Result<()> {
        let output = cmd.output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(
            !output.status.success() && stderr.contains(expected) && !stderr.contains("secret"),
            "{stderr}"
        );
        Ok(())
    };
    reject(&mut cmd, "Invalid RMT_CATALOG_DATABASE_URL")?;
    cmd.args(["--shared-read-only", "catalog"]);
    reject(&mut cmd, "requires Rails")?;
    cmd.arg("--rails");
    for url in [
        "mysql://reader@host/catalog_test",
        "postgres://host/catalog_test",
        "postgres://:secret@host/catalog_test",
        "postgres://reader@host/catalog_test_{worker}",
        "postgres://reader@host/live",
    ] {
        reject(
            cmd.env("RMT_CATALOG_DATABASE_URL", url),
            "RMT_CATALOG_DATABASE_URL",
        )?;
    }
    for worker in [0, 2] {
        reject(
            cmd.env(
                "RMT_CATALOG_DATABASE_URL",
                format!("postgres://reader:secret@host/shop_test_{worker}"),
            ),
            "overlap",
        )?;
    }
    cmd.env("RMT_CATALOG_DATABASE_URL", fixed)
        .env("RMT_ALIAS_DATABASE_URL", fixed)
        .env("RMT_OTHER_DATABASE_URL", fixed)
        .args(["--shared-read-only", "alias,other"]);
    ensure!(cmd.output()?.status.success());
    reject(cmd.args(["--shared-read-only", "catalog"]), "Duplicate")?;
    Ok(())
}

#[test]
fn shared_read_only_database_config_checks_names() -> Result<()> {
    let dir = project(CODE, "test/age_test.rb", MINI)?;
    let mut cmd = cli(dir.path())?;
    cmd.args(["init", "--rails", "--config", "db.json"])
        .env("RMT_DATABASE_URL", "postgresql://host/shop_test_{worker}");
    for (name, error) in [
        ("primary", "non-primary"),
        ("bad-name", "non-primary"),
        ("unknown", "Missing RMT_UNKNOWN_DATABASE_URL"),
    ] {
        fs::write(
            dir.path().join("db.json"),
            format!(r#"{{"shared_read_only":["{name}"]}}"#),
        )?;
        let output = cmd.output()?;
        ensure!(
            !output.status.success() && String::from_utf8_lossy(&output.stderr).contains(error)
        );
    }
    Ok(())
}

#[test]
fn shared_baseline_allows_for_a_slower_consumer_pass() -> Result<()> {
    let dir = project(
        "def fee(n)\n  n + 1\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "fee" do
  it "accepts either arithmetic result" do
    sleep 1.3 if File.file?(ENV.fetch("SAVED_ORIGINAL", ""))
    expect(fee(3)).to be_a(Integer)
  end
end"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    let saved = "reports/original.json";
    for flag in ["--prepare-baseline", "--baseline-file"] {
        let output = cli(root)?
            .env("RMT_RUN_ID", "123")
            .env("RMT_RUN_ATTEMPT", "1")
            .env("SAVED_ORIGINAL", root.join(saved))
            .args([
                "run",
                "--shard",
                "1/1",
                "--coverage-file",
                "coverage/coverage.json",
                "--exclude",
                "MethodBody,NumericLiteral",
                "--timeout-ms",
                "300",
                "--example-timeout-ms",
                "auto",
                "--reporters",
                "progress-compact,json",
                flag,
                saved,
            ])
            .output()?;
        let log = String::from_utf8(output.stderr)?;
        assert!(output.status.success(), "{log}");
        if flag == "--baseline-file" {
            assert!(
                log.contains("reuse=shared") && log.contains("Survived=1"),
                "{log}"
            );
        }
    }
    Ok(())
}

#[test]
fn selected_timeout_accounts_for_slow_covering_tests() -> Result<()> {
    for (file, tests, status) in [
        (
            "spec/age_spec.rb",
            r#"require "age"
RSpec.describe "age" do
  it("covers") { sleep 2 if adult?(true, 18).nil? }
  it("unrelated") { sleep 2 }
end
"#,
            "Timeout",
        ),
        (
            "test/age_test.rb",
            r#"require "minitest/autorun"
require "age"
class AgeTest < Minitest::Test
  def test_cover
    adult?(true, 18)
    sleep 1.5
  end
  def test_unrelated = sleep 0.1
end
"#,
            "Survived",
        ),
    ] {
        let dir = project(CODE, file, tests)?;
        let root = dir.path();
        let doc: Value = serde_json::from_slice(&run(root, &["discover"])?.stdout)?;
        fs::write(
            root.join("ids"),
            doc["files"][SOURCE]["mutants"][0]["id"].as_str().unwrap(),
        )?;
        let results = mutants(
            root,
            &[
                "--ids-file",
                "ids",
                "--timeout-ms",
                "250",
                "--selected-timeout-floor-ms",
                "800",
            ],
        )?;
        assert_eq!(results[0]["coveredBy"].as_array().unwrap().len(), 1);
        assert_eq!(results[0]["status"], status, "{results:?}");
    }
    Ok(())
}

#[test]
fn example_timeout_resets_and_names_the_hanging_example() -> Result<()> {
    for (file, tests, id) in [
        (
            "spec/age_spec.rb",
            r#"require "age"
RSpec.describe "age", order: :defined do
  3.times { it("healthy") { sleep 0.22 } }
  after(:context) { sleep 0.6 }
end
"#,
            "",
        ),
        (
            "spec/age_spec.rb",
            r#"require "age"
RSpec.describe "age", order: :defined do
  it("first") { adult?(true, 18); sleep 0.22 }
  it("second") { sleep 5 if adult?(true, 18).nil? }
  it("third") { adult?(true, 18) }
end
"#,
            "rspec:spec/age_spec.rb[1:2]",
        ),
        (
            "test/age_test.rb",
            r#"require "minitest/autorun"
require "age"
class AgeTest < Minitest::Test
  def test_hang
    sleep 5 if adult?(true, 18).nil?
  end
end
"#,
            "minitest:AgeTest#test_hang",
        ),
    ] {
        let dir = project(CODE, file, tests)?;
        let root = dir.path();
        let doc: Value = serde_json::from_slice(&run(root, &["discover"])?.stdout)?;
        fs::write(
            root.join("ids"),
            doc["files"][SOURCE]["mutants"][0]["id"].as_str().unwrap(),
        )?;
        let execute = |limits: &[&str]| -> Result<(Value, String)> {
            let mut args = vec![
                "run",
                "--reporters",
                "progress-compact,json",
                "--concurrency",
                "1",
                "--coverage",
                if id.is_empty() { "off" } else { "per-test" },
                "--ids-file",
                "ids",
                "--example-timeout-ms",
            ];
            args.extend_from_slice(limits);
            let output = run(root, &args)?;
            let mut report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
            Ok((
                report["files"][SOURCE]["mutants"][0].take(),
                String::from_utf8(output.stderr)?,
            ))
        };
        let (m, log) = execute(&["450"])?;
        if id.is_empty() {
            assert_eq!(m["status"], "Survived", "{m}");
            assert!(m.get("elapsed").is_none());
        } else {
            assert_eq!(m["status"], "Timeout", "{m}");
            assert_eq!(m["statusReason"], format!("Example {id} exceeded 450 ms"));
            if id.starts_with("rspec:") {
                assert_eq!(m["testsCompleted"], 1, "{m}");
                assert!(m["duration"].as_u64().unwrap() >= 200, "{m}");
            } else {
                assert_eq!(m["testsCompleted"], 0, "{m}");
                assert_eq!(m["duration"], 0, "{m}");
            }
            assert!(
                m["elapsed"].as_u64().unwrap() >= m["duration"].as_u64().unwrap() + 450,
                "{m}"
            );
            let check_failure = |log: &str, deadline: &str, elapsed: &Value| {
                let details = format!("deadline={deadline} attempt_elapsed_ms={elapsed}");
                assert!(
                    log.lines()
                        .any(|line| line.contains("phase=failure status=Timeout")
                            && line.contains(&format!("example={id}"))
                            && line.contains(&details)),
                    "{log}"
                );
            };
            check_failure(&log, "example limit_ms=450", &m["elapsed"]);
            if id.starts_with("rspec:") {
                let (m, log) = execute(&["5000", "--timeout-factor", "0", "--timeout-ms", "2250"])?;
                assert_eq!(m["status"], "Timeout", "{m}");
                assert_eq!(
                    m["statusReason"],
                    format!("Mutation exceeded time limit during {id}")
                );
                check_failure(&log, "mutation limit_ms=2250", &m["elapsed"]);
            }
        }
    }
    Ok(())
}

#[test]
fn score_preserves_explicit_rails_mode_and_source_selection() -> Result<()> {
    let dir = project(CODE, "test/age_test.rb", MINI)?;
    let root = dir.path();
    init_project(root)?;
    fs::write(
        root.join("age.rb"),
        "class Age < ActiveRecord::Base\n  def self.active\n    where(active: true)\n  end\nend\n",
    )?;
    git(root, &["add", "age.rb"])?;
    git(root, &["commit", "-qm", "feat: select active ages"])?;
    let mut report: Value =
        serde_json::from_slice(&run(root, &["discover", "--rails", "--mutate", "age.rb"])?.stdout)?;
    let fields = report.as_object_mut().unwrap();
    fields.remove("testPaths");
    fields.remove("runtime");
    for edit in report["files"]["age.rb"]["mutants"].as_array_mut().unwrap() {
        edit["status"] = if edit["mutatorName"] == "RailsWhere" {
            "Survived"
        } else {
            "Killed"
        }
        .into();
    }
    fs::write(root.join("saved.json"), serde_json::to_vec(&report)?)?;
    let output = cli(root)?
        .args([
            "score",
            "saved.json",
            "--changed-base",
            "HEAD^",
            "--changed-threshold",
            "100",
        ])
        .output()?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    Ok(())
}

#[test]
fn score_rejects_stale_source_even_when_head_has_no_edits() -> Result<()> {
    let dir = project("# original\n", "test/age_test.rb", MINI)?;
    let root = dir.path();
    init_project(root)?;
    fs::write(root.join(SOURCE), "# updated\n")?;
    git(root, &["commit", "-qam", "docs: update comment"])?;
    fs::write(root.join(SOURCE), "def adult?(enabled, age) = enabled\n")?;
    assert!(!mutants(root, &[])?.is_empty());
    fs::write(root.join(SOURCE), "# updated\n")?;
    rejects(
        root,
        &["score", REPORT, "--pr", "HEAD^", "--changed-threshold", "0"],
        "Stale changed source",
    )
}

#[test]
fn score_checks_changed_results_without_rewriting_the_report() -> Result<()> {
    let methods = |count| {
        (0..count)
            .map(|i| format!("def item{i}(v)\n  v\nend\n"))
            .collect::<String>()
    };
    let dir = project(
        &methods(8),
        "test/age_test.rb",
        r#"require "minitest/autorun"
require "age"
class AgeTest < Minitest::Test
  def test_items
    9.times { |i| assert send("item#{i}", true) }
    refute item9(false)
  end
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    fs::write(root.join(SOURCE), methods(11) + "BOOT = item10(true)\n")?;
    git(root, &["commit", "-qam", "feat: add items"])?;
    let results = mutants(
        root,
        &[
            "--static",
            "ignore",
            "--pr",
            "HEAD^",
            "--diff-scope",
            "files",
            "--changed-threshold",
            "50",
        ],
    )?;
    let count = |status: &str| results.iter().filter(|m| m["status"] == status).count();
    assert_eq!(results.len(), 13);
    assert_eq!(count("Killed"), 9);
    assert_eq!(count("Survived"), 1);
    // The boot call and its literal are static, as is the method invoked at boot.
    assert_eq!(count("Ignored"), 3);
    assert!(results.iter().any(|m| {
        m["mutatorName"] == "MethodBody" && m["static"] == true && m["status"] == "Ignored"
    }));
    let path = root.join(REPORT);
    let original = fs::read(&path)?;
    let score = |base: &str, overall: &str, changed: &str, code| -> Result<()> {
        let output = cli(root)?
            .args([
                "score",
                REPORT,
                "--changed-base",
                base,
                "--threshold",
                overall,
                "--changed-threshold",
                changed,
            ])
            .output()?;
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        Ok(())
    };
    rejects(
        root,
        &["score", REPORT, "--changed-threshold", "75"],
        "--changed-base",
    )?;
    rejects(
        root,
        &[
            "score",
            REPORT,
            "--pr",
            "HEAD^",
            "--changed-threshold",
            "NaN",
        ],
        "percentages",
    )?;
    score("HEAD^", "75", "75", 1)?;
    score("HEAD^", "90", "50", 0)?;
    score("HEAD", "90", "100", 0)?;
    score("HEAD", "91", "100", 1)?;
    assert_eq!(fs::read(&path)?, original);

    let mut report: Value = serde_json::from_slice(&original)?;
    let mut stale = report.clone();
    stale["config"]["commit"] = "different".into();
    fs::write(&path, serde_json::to_vec(&stale)?)?;
    score("HEAD", "0", "0", 2)?;
    for invalid in ["Pending", "RuntimeError"] {
        let mut bad = report.clone();
        bad["files"][SOURCE]["mutants"][0]["status"] = invalid.into();
        fs::write(&path, serde_json::to_vec(&bad)?)?;
        score("HEAD^", "0", "0", 2)?;
    }
    report["files"][SOURCE]["mutants"]
        .as_array_mut()
        .unwrap()
        .retain(|m| m["status"] != "Survived");
    fs::write(path, serde_json::to_vec(&report)?)?;
    score("HEAD^", "75", "75", 2)
}

#[test]
fn combine_scores_shared_sites_once_and_keeps_runner_specific_files() -> Result<()> {
    // Each method has one MethodBody mutant. Only RSpec detects the shared change.
    let dir = project(
        "def adult?(enabled, age)\n  age\nend\n",
        "test/age_test.rb",
        &format!(
            "require \"mini\"\n{}",
            MINI.replace("assert adult?(true, 18)", "refute adult?(mini(false), 18)")
        ),
    )?;
    let root = dir.path();
    fs::create_dir(root.join("spec"))?;
    fs::write(
        root.join("spec/age_spec.rb"),
        SPEC.replace("require \"age\"", "require \"age\"\nrequire \"extra\"")
            .replace("adult?(true, 18)", "extra(adult?(true, 18))"),
    )?;
    for name in ["mini", "extra"] {
        fs::write(
            root.join(format!("lib/{name}.rb")),
            format!("def {name}(value)\n  value\nend\n"),
        )?;
    }
    init_project(root)?;
    fs::write(
        root.join(SOURCE),
        "def adult?(enabled, age)\n  enabled\nend\n",
    )?;
    git(root, &["commit", "-qam", "feat: return enabled"])?;
    let shard = |runner, extra, output| -> Result<_> {
        let coverage = if runner == "rspec" {
            write_rspec_coverage(root)?;
            "coverage/coverage.json"
        } else {
            let result = command(root, "ruby")?.args([
                "-Ilib", "-rminitest/autorun", "-rsimplecov", "-e",
                "SimpleCov.start { coverage_dir 'coverage/mini'; track_tests; formats :json; merging false }; require_relative 'test/age_test'"
            ]).output()?;
            ensure!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            "coverage/mini/coverage.json"
        };
        run(
            root,
            &[
                "run",
                "--runner",
                runner,
                "--shard",
                "1/1",
                "--mutate",
                SOURCE,
                "--mutate",
                extra,
                "--coverage-file",
                coverage,
                "--output",
                output,
            ],
        )
    };
    shard("minitest", "lib/mini.rb", "reports/mini")?;
    shard("rspec", "lib/extra.rb", "reports/spec")?;
    let mini = "reports/mini/mutation.json";
    let spec = "reports/spec/mutation.json";
    for (path, status) in [(mini, "Survived"), (spec, "Killed")] {
        let part: Value = serde_json::from_slice(&fs::read(root.join(path))?)?;
        assert_eq!(part["files"][SOURCE]["mutants"][0]["status"], status);
        assert_eq!(part["files"].as_object().unwrap().len(), 2);
    }
    rejects(root, &["merge", mini, spec], "")?;
    rejects(root, &["combine", mini], "requires both")?;
    rejects(root, &["score", mini], "merge or combine")?;
    rejects(root, &["combine", spec, mini, spec], "Duplicate")?;
    let combine = ["combine", mini, spec, "--reporters", "json,clear-text"];
    let output = run(root, &combine)?;
    run(
        root,
        &[
            &combine[..],
            &["--changed-base", "HEAD^", "--changed-threshold", "100"],
        ]
        .concat(),
    )?;
    assert_eq!(
        cli(root)?
            .args(combine)
            .args(["--threshold", "67"])
            .output()?
            .status
            .code(),
        Some(1)
    );
    assert!(String::from_utf8(output.stdout)?.contains("Mutation score 66.67% · 3 mutants"));
    let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    assert_eq!(report["config"]["runners"]["rspec"]["runner"], "rspec");
    let shared = &report["files"][SOURCE]["mutants"][0];
    assert_eq!(shared["testsCompleted"], 2);
    assert_eq!(shared["status"], "Killed");
    assert_eq!(
        report["files"]["lib/mini.rb"]["mutants"][0]["status"],
        "Survived"
    );
    assert_eq!(
        report["files"]["lib/extra.rb"]["mutants"][0]["status"],
        "Killed"
    );
    for file in ["test/age_test.rb", "spec/age_spec.rb"] {
        let id = &report["testFiles"][file]["tests"][0]["id"];
        assert!(shared["coveredBy"].as_array().unwrap().contains(id));
        assert_eq!(
            shared["killedBy"].as_array().unwrap().contains(id),
            file.starts_with("spec/")
        );
    }
    git(
        root,
        &["commit", "--allow-empty", "-qm", "test: change only HEAD"],
    )?;
    shard("rspec", "lib/extra.rb", "reports/spec")?;
    rejects(root, &combine, "same Git commit")
}

#[test]
fn shared_switches_report_only_the_specific_database_fallback() -> Result<()> {
    let dir = project(
        "def amounts(n)\n  [\n    n + 1,\n    n + 2,\n  ]\nend\n",
        "spec/amounts_spec.rb",
        "require 'age'\nRSpec.describe('amounts') { it { expect(amounts(2)).to eq([3,4]) } }",
    )?;
    let root = dir.path();
    fs::create_dir(root.join("config"))?;
    fs::write(
        root.join("config/database.yml"),
        r#"test:
  primary:
    adapter: sqlite3
    database: shop_test<%= ENV['TEST_ENV_NUMBER'] %>.sqlite3
  "<%= ENV.fetch('POOL') %>":
    url: postgresql://private_login:private_password@private-host.invalid/private_data
    replica: true
"#,
    )?;
    init_project(root)?;
    write_rspec_coverage(root)?;
    for (action, pool, file) in [
        ("--prepare-baseline", "catalog", "reports/original.json"),
        ("--baseline-file", "catalog", "reports/original.json"),
        ("--prepare-baseline", "private@host", "reports/unsafe.json"),
    ] {
        let mut command = cli(root)?;
        command.arg("run");
        if action == "--prepare-baseline" {
            command.args(["--baseline-workers", "2"]);
        }
        let output = command
            .env("POOL", pool)
            .env_remove("DATABASE_URL")
            .env("TEST_ENV_NUMBER", "")
            .env("RMT_RUN_ID", "123")
            .env("RMT_RUN_ATTEMPT", "1")
            .args([
                "--rails",
                "--share-instrumentation",
                "--shard",
                "1/2",
                "--baseline-resource",
                "TEST_ENV_NUMBER={parallel_tests}",
                "--coverage-file",
                "coverage/coverage.json",
                "--reporters",
                "progress-compact,json",
                action,
                file,
            ])
            .output()?;
        let log = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "{log}");
        assert_eq!(log.matches("instrumentation=local").count(), 1, "{log}");
        assert!(
            log.contains("instrumentation=local reason=database-configuration"),
            "{log}"
        );
        if pool == "catalog" {
            assert!(log.contains("catalog expected a test database"), "{log}");
        }
        assert!(
            !log.contains("private") && !log.contains("postgresql://"),
            "{log}"
        );
        if action == "--baseline-file" {
            assert!(log.contains("reuse=shared"), "{log}");
        }
    }
    Ok(())
}

#[test]
fn shared_switches_check_database_slots_beyond_preparation_workers() -> Result<()> {
    let dir = project(
        "def amounts(n)\n  [\n    n + 1,\n    n + 2,\n  ]\nend\n",
        "spec/amounts_spec.rb",
        "require 'age'\nRSpec.describe('amounts') { it { expect(amounts(2)).to eq([3,4]) } }",
    )?;
    let root = dir.path();
    fs::create_dir(root.join("config"))?;
    fs::write(
        root.join("config/database.yml"),
        r#"test:
  adapter: sqlite3
  database: shop_test<%= ENV['TEST_ENV_NUMBER'] == '3' ? '' : ENV['TEST_ENV_NUMBER'] %>.sqlite3
"#,
    )?;
    init_project(root)?;
    write_rspec_coverage(root)?;
    let output = cli(root)?
        .env_remove("DATABASE_URL")
        .env("TEST_ENV_NUMBER", "")
        .env("RMT_RUN_ID", "123")
        .env("RMT_RUN_ATTEMPT", "1")
        .args([
            "run",
            "--rails",
            "--share-instrumentation",
            "--shard",
            "1/3",
            "--prepare-baseline",
            "reports/original.json",
            "--baseline-workers",
            "2",
            "--baseline-resource",
            "TEST_ENV_NUMBER={parallel_tests}",
            "--coverage-file",
            "coverage/coverage.json",
            "--reporters",
            "progress-compact,json",
        ])
        .output()?;
    let log = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{log}");
    assert!(
        log.contains("instrumentation=local reason=database-overlap"),
        "{log}"
    );
    let saved: Value = serde_json::from_slice(&fs::read(root.join("reports/original.json"))?)?;
    assert!(saved["original"]["instrumented"].is_null());
    Ok(())
}

#[test]
fn shared_switches_reject_broken_or_changed_inputs() -> Result<()> {
    use sha2::{Digest, Sha256};
    let source = "def amounts(n)\n  [\n    n + 1,\n    n + 2,\n  ]\nend\n";
    let dir = project(
        source,
        "spec/amounts_spec.rb",
        r#"require "age"
RSpec.describe "amounts" do
  it "checks results even with all switches disabled" do
    if File.read("lib/age.rb").include?("record_probe?")
      raise "broken disabled switch" if File.exist?(ENV.fetch("BREAK_SWITCH"))
    end
    expect(amounts(2)).to eq([3, 4])
  end
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    let flags = tempfile::tempdir()?;
    let marker = flags.path().join("broken");
    let file = "reports/verified.json";
    let invoke = |action: &str, attempt: &str| -> Result<Output> {
        Ok(cli(root)?
            .env("RMT_RUN_ID", "22")
            .env("RMT_RUN_ATTEMPT", attempt)
            .env("BREAK_SWITCH", &marker)
            .args([
                "run",
                "--share-instrumentation",
                "--shard",
                "1/2",
                action,
                file,
                "--coverage-file",
                "coverage/coverage.json",
                "--exclude",
                "MethodBody,ArrayDeclaration",
                "--reporters",
                "progress-compact,json",
            ])
            .output()?)
    };
    fs::write(&marker, "")?;
    let broken = invoke("--prepare-baseline", "1")?;
    assert_eq!(broken.status.code(), Some(2));
    assert!(String::from_utf8(broken.stderr)?.contains("broken disabled switch"));
    assert!(!root.join(file).exists());
    fs::remove_file(marker.as_path())?;
    let clean = invoke("--prepare-baseline", "1")?;
    assert!(
        clean.status.success(),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let mut data: Value = serde_json::from_slice(&fs::read(root.join(file))?)?;
    let verified = &mut data["original"]["instrumented"];
    assert!(
        verified["observation"]["hits"]
            .as_array()
            .is_some_and(|hits| hits.iter().any(|h| h == 1))
    );
    assert!(
        verified["observation"]["probes"]
            .as_object()
            .is_some_and(|p| !p.is_empty())
    );
    assert!(verified["observation"]["startup"]["lines"].is_object());
    assert_ne!(
        verified["observation"]["elapsed"],
        serde_json::json!({"secs":0,"nanos":0})
    );
    assert_eq!(invoke("--baseline-file", "2")?.status.code(), Some(2));
    fs::write(root.join(SOURCE), format!("{source}# changed input\n"))?;
    let stale = invoke("--baseline-file", "1")?;
    assert_eq!(stale.status.code(), Some(2));
    assert!(String::from_utf8(stale.stderr)?.contains("Stale baseline"));
    fs::write(root.join(SOURCE), source)?;
    // Simulate a producer with different generated bytes but a valid envelope.
    verified["probe_dir"] = serde_json::json!("/different/worker");
    data["sha256"] = serde_json::json!(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&data["original"])?)
    ));
    fs::write(root.join(file), data.to_string())?;
    fs::write(&marker, "")?;
    let changed = invoke("--baseline-file", "1")?;
    let log = String::from_utf8(changed.stderr)?;
    assert_eq!(changed.status.code(), Some(2), "{log}");
    assert_eq!(log.matches("instrumentation=local").count(), 1, "{log}");
    assert!(
        log.contains("instrumentation=local reason=plan") && log.contains("broken disabled switch"),
        "{log}"
    );
    Ok(())
}

#[test]
fn ci_shards_reuse_parallel_counterless_verification() -> Result<()> {
    check_shared_verification(false)?;
    check_shared_verification(true)
}

fn check_shared_verification(minitest: bool) -> Result<()> {
    let source = "def prices(v)\n  [\n    v + 1,\n    v + 2,\n    v + 3,\n    v + 4,\n  ]\nend\ndef prices_at_boot(v)\n  v + 1\nend\nprices_at_boot(0)\n";
    let (price_file, tax_file, header, price_check, tax_check, pending) = if minitest {
        (
            "test/price_test.rb",
            "test/tax_test.rb",
            r#"require "minitest/autorun"
class PricesTest < Minitest::Test
  def test_fees"#,
            "assert_equal [4, 5, 6, 7], prices(3)",
            "assert_includes tax(3), 4",
            "def test_pending = skip",
        )
    } else {
        (
            "spec/price_spec.rb",
            "spec/tax_spec.rb",
            r#"# A discovery-only subprocess must not widen the real measurement.
Process.wait(fork { prices(1); exit! }) if RSpec.configuration.dry_run
RSpec.describe "prices" do
  it "adds fees" do"#,
            "expect(prices(3)).to eq([4, 5, 6, 7])",
            "expect(tax(3)).to include(4)",
            "xit('pending') {}",
        )
    };
    let spec = format!(
        r#"require "age"
{header}
    if ENV["PASSES"] && Dir["lib/*.rb"].any? {{ |path| File.read(path).include?("record_probe?") }}
      File.open(ENV.fetch("PASSES"), "a") {{ |f| f.write("prices #{{Process.pid}}\n") }}
    end
    {price_check}
  end
end
"#
    );
    let dir = project(source, price_file, &spec)?;
    let root = dir.path();
    fs::write(root.join("lib/tax.rb"), source.replace("prices", "tax"))?;
    fs::write(
        root.join(tax_file),
        spec.replace("age", "tax")
            .replace(price_check, tax_check)
            .replace("PricesTest", "TaxTest")
            .replace("prices", "tax")
            .replace("end\nend", &format!("end\n  {pending}\nend")),
    )?;
    init_project(root)?;
    if minitest {
        let output = command(root, "ruby")?.args([
            "-Ilib", "-rminitest/autorun", "-rsimplecov", "-e",
            "SimpleCov.start { track_tests; formats :json; merging false }; Dir['test/*_test.rb'].each { |file| require_relative file }"
        ]).output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    } else {
        write_rspec_coverage(root)?;
    }
    let passes = tempfile::NamedTempFile::new()?;
    let baseline = "reports/base.json";
    let invoke = |args: &[&str], shared: bool| -> Result<Output> {
        let mut cmd = cli(root)?;
        cmd.env("RMT_RUN_ID", "123")
            .env("RMT_RUN_ATTEMPT", "1")
            .env("PASSES", passes.path())
            .args([
                "run",
                "--coverage-file",
                "coverage/coverage.json",
                "--exclude",
                "MethodBody,ArrayDeclaration",
                "--static",
                "ignore",
                "--reporters",
                "progress-compact,clear-text,json",
                "--concurrency",
                "1",
            ])
            .args(args);
        if shared {
            cmd.arg("--share-instrumentation");
        }
        let output = cmd.output()?;
        let log = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "{args:?}: {log}");
        Ok(output)
    };
    invoke(
        &[
            "--shard",
            "1/2",
            "--prepare-baseline",
            baseline,
            "--baseline-workers",
            "2",
        ],
        true,
    )?;
    let data: Value = serde_json::from_slice(&fs::read(root.join(baseline))?)?;
    assert_eq!(
        data["original"]["instrumented"]["outside"],
        serde_json::json!([])
    );
    let recorded = fs::read_to_string(passes.path())?;
    let mut runs = recorded
        .lines()
        .map(|line| line.split_once(' ').unwrap())
        .collect::<Vec<_>>();
    runs.sort();
    assert_eq!(runs.len(), 2);
    assert_eq!((runs[0].0, runs[1].0), ("prices", "tax"));
    assert_ne!(runs[0].1, runs[1].1);
    let mut boot_ignored = false;
    for shard in ["1/2", "2/2"] {
        let consume = |shared| -> Result<_> {
            let output = invoke(&["--shard", shard, "--baseline-file", baseline], shared)?;
            let log = String::from_utf8_lossy(&output.stderr);
            assert_eq!(log.contains("instrumentation=shared"), shared, "{log}");
            assert!(
                log.contains("Killed=") && log.contains("Survived="),
                "{log}"
            );
            let mut report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
            for (path, file) in report["files"].as_object_mut().unwrap() {
                for mutant in file["mutants"].as_array_mut().unwrap() {
                    if minitest
                        && mutant["mutatorName"] == "ArithmeticOperator"
                        && mutant["static"] != true
                    {
                        let suite = if path == SOURCE {
                            "PricesTest"
                        } else {
                            "TaxTest"
                        };
                        assert_eq!(
                            mutant["coveredBy"],
                            serde_json::json!([format!("minitest:{suite}#test_fees")])
                        );
                    }
                    mutant.as_object_mut().unwrap().remove("duration");
                    mutant.as_object_mut().unwrap().remove("elapsed");
                }
            }
            let stdout = String::from_utf8(output.stdout)?;
            let score = stdout
                .lines()
                .find(|l| l.contains("Mutation score"))
                .context("missing score")?;
            Ok((report, score.to_owned()))
        };
        fs::write(passes.path(), "")?;
        let actual = consume(true)?;
        boot_ignored |= actual.0["files"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|f| f["mutants"].as_array().unwrap())
            .any(|m| {
                m["static"] == true
                    && m["status"] == "Ignored"
                    && m["mutatorName"] == "ArithmeticOperator"
            });
        assert_eq!(fs::read_to_string(passes.path())?, "");
        assert_eq!(actual, consume(false)?);
        assert_eq!(fs::read_to_string(passes.path())?.lines().count(), 2);
    }
    assert!(boot_ignored);
    fs::write(passes.path(), "")?;
    let cost = invoke(
        &[
            "--shard",
            "1/2",
            "--shard-strategy",
            "cost",
            "--baseline-file",
            baseline,
            "--dry-run-only",
        ],
        true,
    )?;
    assert!(String::from_utf8_lossy(&cost.stderr).contains("instrumentation=shared"));
    assert_eq!(fs::read_to_string(passes.path())?, "");
    Ok(())
}

#[test]
fn ci_shards_share_only_the_original_counterless_baseline() -> Result<()> {
    let dir = project(
        "def prices(v)\n  [\n    v + 1,\n    v + 2,\n    v + 3,\n    v + 4,\n  ]\nend\ndef tax(v)\n  v + 2\nend\n",
        "spec/price_spec.rb",
        r#"require "age"
RSpec.configure do |config|
  config.before(:suite) do
    if ENV["RMT_WORKER"] == "0"
      original = File.binread("lib/age.rb") == File.binread(ENV.fetch("ORIGINAL_SOURCE"))
      File.open(ENV.fetch("PASSES"), "a") { |f| f.puts(original ? "original" : "instrumented") }
    end
  end
end
RSpec.describe "prices" do
  it("adds fees") { expect(prices(3)).to eq([4, 5, 6, 7]) }
  it("adds tax") do
    skip if ENV["PASSES"] && File.exist?(ENV["PASSES"] + ".skip")
    expect(tax(2)).to eq(4)
  end
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    let passes = tempfile::NamedTempFile::new()?;
    let baseline = "reports/base.json";
    let invoke = |args: &[&str],
                  attempt: &str,
                  rack_env: &str,
                  resources: Option<(u8, &str)>,
                  expected: i32|
     -> Result<()> {
        let mut cmd = cli(root)?;
        if let Some((slot, host)) = resources {
            cmd.env("TEST_ENV_NUMBER", if slot == 1 { "" } else { "2" })
                .env("SIDEKIQ_URL", format!("redis://{host}:6379/{}", slot + 1))
                .env(
                    "CACHE_REDIS_URL",
                    format!("redis://127.0.0.1:6379/{}", slot + 65),
                )
                .env("AWS_BUCKET", format!("local-test-{slot}"))
                .env("CACHE_NAMESPACE", format!("test_{slot}"));
        }
        let output = cmd
            .env_remove("GITHUB_RUN_ID")
            .env_remove("GITHUB_RUN_ATTEMPT")
            .env("RMT_RUN_ID", "123")
            .env("RMT_RUN_ATTEMPT", attempt)
            .env("RACK_ENV", rack_env)
            .env("PASSES", passes.path())
            .env("ORIGINAL_SOURCE", root.join(SOURCE))
            .args([
                "run",
                "--coverage-file",
                "coverage/coverage.json",
                "--exclude",
                "MethodBody,ArrayDeclaration",
                "--reporters",
                "progress-compact,json",
                "--concurrency",
                "1",
            ])
            .args(if resources.is_some() {
                &[
                    "--baseline-resource",
                    "TEST_ENV_NUMBER={parallel_tests}",
                    "--baseline-resource",
                    "SIDEKIQ_URL=redis://127.0.0.1:6379/{shard+1}",
                    "--baseline-resource",
                    "CACHE_REDIS_URL=redis://127.0.0.1:6379/{shard+65}",
                    "--baseline-resource",
                    "AWS_BUCKET=local-test-{shard}",
                    "--baseline-resource",
                    "CACHE_NAMESPACE=test_{shard}",
                ][..]
            } else {
                &[]
            })
            .args(args)
            .output()?;
        ensure!(
            output.status.code() == Some(expected),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let log = String::from_utf8_lossy(&output.stderr);
        if expected == 0 && args.contains(&"--prepare-baseline") {
            let summary = log.lines().last().context("Missing preparation summary")?;
            assert!(
                summary.contains("phase=prepare-baseline outcome=passed tests=2/2 ")
                    && summary.ends_with("mutations=not-run")
                    && !log.contains("phase=summary"),
                "{log}"
            );
        }
        if expected == 0 && args.contains(&"--baseline-file") {
            let summary = log.lines().last().context("Missing consumer summary")?;
            assert!(
                summary.contains("phase=summary outcome=passed")
                    && !summary.contains("mutations=not-run"),
                "{log}"
            );
            let diagnostic = if rack_env != "test" {
                "reuse=local reason=environment"
            } else if args.contains(&"--ids-file")
                || (args.contains(&"cost") && log.contains("reuse=local"))
            {
                "reuse=local reason=selection"
            } else {
                "reuse=shared"
            };
            assert!(log.contains(diagnostic), "{log}");
        }
        Ok(())
    };
    let local = |slot| Some((slot, "127.0.0.1"));
    let prepare = ["--prepare-baseline", baseline, "--shard", "1/2"];
    invoke(&prepare, "", "test", local(1), 2)?;
    invoke(&prepare, "1", "test", local(1), 0)?;
    let saved: Value = serde_json::from_slice(&fs::read(root.join(baseline))?)?;
    assert!(saved["original"]["startup"]["lines"].is_object());
    assert!(saved["original"]["tests"][0]["duration_ms"].is_number());
    assert_eq!(fs::read_to_string(passes.path())?, "original\n");
    let shard = |number, output| {
        [
            "--baseline-file",
            baseline,
            "--shard",
            number,
            "--output",
            output,
        ]
    };
    for (slot, number, output) in [(1, "1/2", "reports/one"), (2, "2/2", "reports/two")] {
        invoke(&shard(number, output), "1", "test", local(slot), 0)?;
        let report: Value =
            serde_json::from_slice(&fs::read(root.join(output).join("mutation.json"))?)?;
        let edits = report["files"][SOURCE]["mutants"]
            .as_array()
            .context("Missing shard mutations")?;
        assert!(
            edits.iter().any(|edit| (4..=6)
                .contains(&edit["location"]["start"]["line"].as_u64().unwrap())
                && edit["status"] == "Killed")
                && edits
                    .iter()
                    .all(|edit| edit["status"] == "Killed" || edit["status"] == "Ignored"),
            "{edits:?}"
        );
    }
    run(
        root,
        &[
            "merge",
            "reports/one/mutation.json",
            "reports/two/mutation.json",
            "--reporters",
            "json",
        ],
    )?;
    assert_eq!(
        fs::read_to_string(passes.path())?,
        "original\ninstrumented\ninstrumented\n"
    );
    let retry = shard("1/2", "reports/retry");
    invoke(&shard("1/3", "reports/retry"), "1", "test", local(1), 2)?;
    invoke(&retry, "1", "test", local(2), 2)?;
    invoke(&retry, "1", "test", Some((1, "127.0.0.2")), 2)?;
    invoke(&retry, "1", "development", local(1), 0)?;
    assert_eq!(
        fs::read_to_string(passes.path())?,
        "original\ninstrumented\ninstrumented\noriginal\ninstrumented\n"
    );
    // A shard covering only tax narrows to one test and must run its own original.
    let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    let tax = report["files"][SOURCE]["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["location"]["start"]["line"] == 10 && m["mutatorName"] == "NumericLiteral")
        .context("Missing tax edit")?;
    let cost = |number, output| {
        [
            shard(number, output).as_slice(),
            &["--shard-strategy", "cost"],
        ]
        .concat()
    };
    let first = cost("1/2", "reports/cost1");
    invoke(&first, "1", "test", local(2), 2)?;
    invoke(&first, "1", "test", local(1), 0)?;
    invoke(&cost("2/2", "reports/cost2"), "1", "test", local(2), 0)?;
    let one = "reports/cost1/mutation.json";
    let two = "reports/cost2/mutation.json";
    let read =
        |path: &str| -> Result<Value> { Ok(serde_json::from_slice(&fs::read(root.join(path))?)?) };
    let outcomes = |doc: &Value| {
        let mut edits = doc["files"][SOURCE]["mutants"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["id"].to_string(), m["status"].to_string()))
            .collect::<Vec<_>>();
        edits.sort();
        edits
    };
    let mut a = read(one)?;
    let mut b = read(two)?;
    invoke(&cost("1/2", "reports/repeat"), "1", "test", local(1), 0)?;
    assert_eq!(
        outcomes(&a),
        outcomes(&read("reports/repeat/mutation.json")?)
    );
    let merged = run(root, &["merge", one, two, "--reporters", "clear-text,json"])?;
    assert!(String::from_utf8(merged.stdout)?.contains("Mutation score 100.00%"));
    assert_eq!(outcomes(&report), outcomes(&read(REPORT)?));
    rejects(
        root,
        &["merge", one, "reports/two/mutation.json"],
        "Mixed shard inputs",
    )?;
    rejects(root, &["merge", one], "Incomplete shard set")?;
    rejects(root, &["merge", one, one], "Duplicate or invalid shard")?;
    // Preserve every mutation exactly once while changing its owner.
    std::mem::swap(&mut a["files"], &mut b["files"]);
    fs::write(root.join(one), a.to_string())?;
    fs::write(root.join(two), b.to_string())?;
    rejects(
        root,
        &["merge", one, two],
        "inconsistent mutation selection",
    )?;

    // Keep the list in the checkout so preparation fingerprints it.
    fs::write(root.join("tax.ids"), tax["id"].as_str().unwrap())?;
    let plain = "reports/plain.json";
    invoke(&["--prepare-baseline", plain], "1", "test", None, 0)?;
    fs::write(passes.path(), "")?;
    invoke(
        &["--baseline-file", plain, "--ids-file", "tax.ids"],
        "1",
        "test",
        None,
        0,
    )?;
    assert_eq!(
        fs::read_to_string(passes.path())?,
        "original\ninstrumented\n"
    );

    fs::write(
        root.join("tax.ids"),
        format!("{}\n", tax["id"].as_str().unwrap()),
    )?;
    invoke(
        &["--baseline-file", plain, "--ids-file", "tax.ids"],
        "1",
        "test",
        None,
        2,
    )?;
    fs::remove_file(root.join("tax.ids"))?;
    // The local, disabled switches must still confirm the saved outcomes.
    let skip = passes.path().with_added_extension("skip");
    fs::write(&skip, "")?;
    invoke(&retry, "1", "test", local(1), 2)?;
    fs::remove_file(skip)?;
    invoke(&retry, "2", "test", local(1), 2)?;
    invoke(
        &[&retry[..], &["--exclude-tag", "slow"]].concat(),
        "1",
        "test",
        local(1),
        2,
    )?;
    let coverage = root.join("coverage/coverage.json");
    let bytes = fs::read_to_string(&coverage)?;
    fs::write(&coverage, format!("{bytes} "))?;
    invoke(&retry, "1", "test", local(1), 2)?;
    fs::write(coverage, bytes)?;
    let mut corrupt = saved;
    corrupt["original"]["tests"][0]["duration_ms"] = 999999.into();
    fs::write(root.join(baseline), corrupt.to_string())?;
    invoke(&retry, "1", "test", local(1), 2)
}

#[test]
fn a_mutation_cannot_survive_by_skipping_a_selected_test() -> Result<()> {
    let dir = project(
        "def fee(n)\n  n + 1\nend\n",
        "spec/fee_spec.rb",
        r#"require "age"
RSpec.describe "fee" do
  it("checks a type") { expect(fee(3)).to be_a(Integer) }
  it("normally checks the amount") do
    skip if fee(3) == 2
    expect(fee(3)).to eq(4)
  end
end
"#,
    )?;
    for flags in [&[][..], &["--fast-first"]] {
        rejects(
            dir.path(),
            &[
                &[
                    "run",
                    "--static",
                    "ignore",
                    "--exclude",
                    "MethodBody,NumericLiteral",
                ][..],
                flags,
            ]
            .concat(),
            "Selected test skipped during mutation",
        )?;
    }
    Ok(())
}

#[test]
fn minitest_fast_first_only_orders_standard_bailing_mutations() -> Result<()> {
    let dir = project("def fee(n)\n  n + 1\nend\n", "test/fee_test.rb", "")?;
    let fast = &["--fast-first"][..];
    let check = "assert_equal 4,";
    for (order, flags, assertion, status, completed) in [
        ("", &[][..], check, "Killed", 2),
        ("", fast, check, "Killed", 1),
        ("", &["--fast-first", "--no-bail"], check, "Killed", 2),
        ("", fast, "assert", "Survived", 2),
        ("def self.run_order = :alpha", fast, check, "Killed", 2),
        (
            "def self.runnable_methods = super.sort",
            fast,
            check,
            "Killed",
            2,
        ),
        ("def self.run(...) = super", fast, check, "Killed", 2),
        ("def time = 0.001", fast, check, "Killed", 2),
    ] {
        fs::write(
            dir.path().join("test/fee_test.rb"),
            format!(
                r#"require "minitest/autorun"
require "age"
ENV["SEED"] = "1"
class FeeTest < Minitest::Test
  def time = name == "test_a" ? 0.005 : 0.001
  {order}
  def test_a = assert_kind_of Integer, fee(3)
  def test_b = {assertion} fee(3)
end
class SpareTest < Minitest::Test
  def test_excluded = flunk
end
"#
            ),
        )?;
        let args = [
            "--mutate",
            "lib/age.rb:2",
            "--exclude",
            "MethodBody,NumericLiteral",
        ];
        let excluded = ["--exclude-test", "minitest:SpareTest#test_excluded"];
        let edits = mutants(dir.path(), &[&args[..], flags, &excluded].concat())?;
        let edit = edits
            .iter()
            .find(|m| m["mutatorName"] == "ArithmeticOperator")
            .context("fee addition")?;
        assert_eq!(edit["status"], status, "{edit}");
        assert_eq!(edit["testsCompleted"], completed, "{edit}");
        assert_eq!(edit["coveredBy"].as_array().unwrap().len(), 2);
    }
    Ok(())
}

#[test]
fn rspec_fast_first_only_reorders_bailing_mutations() -> Result<()> {
    let dir = project(
        "def fee(n)\n  n + 1\nend\n",
        "spec/m_broad_spec.rb",
        r#"require "age"
RSpec.describe "broad checks" do
  before(:context) { @seen = [] }
  3.times do |i|
    it("checks result #{i}") do
      @seen << i
      expect(fee(i)).to be_a(Integer)
      sleep 0.08
    end
  end
  after(:context) { raise "split group" unless @seen.sort == [0, 1, 2] }
end
"#,
    )?;
    let root = dir.path();
    for (mode, flags, matcher, status, completed) in [
        ("off", &[][..], "eq(4)", "Killed", 4),
        ("off", &["--fast-first"], "eq(4)", "Killed", 1),
        ("auto", &["--fast-first"], "eq(4)", "Killed", 1),
        ("auto", &["--fast-first", "--no-bail"], "eq(4)", "Killed", 4),
        ("auto", &["--fast-first"], "be_positive", "Survived", 4),
    ] {
        fs::write(
            root.join("spec/z_fast_spec.rb"),
            format!(
                r#"require "age"
RSpec.describe "fast check" do
  before(:context) {{ @input = 3 }}
  it("checks fee") {{ expect(fee(@input)).to {matcher} }}
end
"#
            ),
        )?;
        let args = [
            "run",
            "--reporters",
            "json",
            "--verbose",
            "--preload",
            mode,
            "--static",
            "ignore",
            "--mutate",
            "lib/age.rb:2",
            "--exclude",
            "MethodBody,NumericLiteral",
        ];
        let output = run(root, &[&args[..], flags].concat())?;
        let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
        let edit = report["files"][SOURCE]["mutants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["mutatorName"] == "ArithmeticOperator")
            .context("fee addition")?;
        assert_eq!(edit["status"], status, "{edit}");
        assert_eq!(edit["testsCompleted"], completed, "{edit}");
        assert_eq!(edit["coveredBy"].as_array().unwrap().len(), 4);
        if cfg!(target_os = "linux") && mode == "auto" {
            let stderr = String::from_utf8_lossy(&output.stderr);
            ensure!(stderr.contains("1 preloaded, 0 fresh"), "{stderr}");
        }
    }
    Ok(())
}

#[test]
fn heredoc_argument_preserves_the_next_method() -> Result<()> {
    let dir = project(
        r#"class Check
  def self.query
    String(<<~SQL.strip)
      SELECT 1
    SQL
  end

  def self.other
    sql = <<~SQL
      SELECT 2
    SQL
    sql
  end
end
"#,
        "spec/check_spec.rb",
        r#"require "age"
RSpec.describe Check do
  it("strips") { expect(Check.query).to eq("SELECT 1") }
  it("keeps the newline") { expect(Check.other).to eq("SELECT 2\n") }
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    let cases = mutants(
        root,
        &[
            "--coverage-file",
            "coverage/coverage.json",
            "--static",
            "ignore",
        ],
    )?;
    let edit = cases
        .iter()
        .find(|m| m["mutatorName"] == "MethodExpression" && m["replacement"] == "<<~SQL")
        .context("remove strip")?;
    assert_eq!(edit["status"], "Killed", "{edit}");
    assert_eq!(
        edit["killedBy"],
        serde_json::json!(["rspec:spec/check_spec.rb[1:1]"])
    );
    assert!(
        edit["statusReason"]
            .as_str()
            .unwrap()
            .contains(r#""SELECT 1\n""#),
        "{edit}"
    );
    Ok(())
}

#[test]
fn heredoc_body_uses_verified_opener_visits() -> Result<()> {
    let dir = project(
        "def label\n  result = <<~TEXT.strip\n    abc\n    def\n  TEXT\n  result\nend\n",
        "spec/label_spec.rb",
        r#"require "age"
RSpec.describe "label" do
  it("reads") { label }
  it("unrelated") { expect(1).to eq(1) }
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    let cases = mutants(root, &["--coverage-file", "coverage/coverage.json"])?;
    let body = cases
        .iter()
        .find(|m| m["mutatorName"] == "StringLiteral")
        .context("body")?;
    assert_eq!(body["location"]["start"]["line"], 3);
    assert_eq!(body["status"], "Survived");
    assert_eq!(body["testsCompleted"], 1, "{body}");
    assert_eq!(
        body["coveredBy"],
        serde_json::json!(["rspec:spec/label_spec.rb[1:1]"])
    );
    let path = root.join("spec/label_spec.rb");
    let spec = fs::read_to_string(&path)?;
    fs::write(
        &path,
        spec.replace("{ label }", r#"{ expect(label).to eq("abc\ndef") }"#),
    )?;
    let args = ["--mutate", "lib/age.rb:3,!lib/age.rb:2", "--static", "run"];
    let cases = mutants(root, &args)?;
    assert_eq!(cases.len(), 1);
    assert_eq!(cases[0]["status"], "Killed");
    fs::write(
        &path,
        spec.replace("  it(\"reads", "  before(:all) { label }\n  it(\"reads"),
    )?;
    let cases = mutants(root, &args)?;
    assert_eq!(cases[0]["testsCompleted"], 2);
    assert!(cases[0].get("coveredBy").is_none());
    fs::write(path, spec)?;
    let file = root.join(SOURCE);
    fs::write(&file, format!("{}label\n", fs::read_to_string(&file)?))?;
    let cases = mutants(root, &args)?;
    assert_eq!(cases[0]["static"], true, "{cases:?}");
    assert_eq!(cases[0]["testsCompleted"], 2);
    assert!(cases[0].get("coveredBy").is_none());
    Ok(())
}

fn configure_rspec_ci(root: &Path, passes: &Path, mut cmd: Command, attempt: &str) -> Command {
    cmd.env_remove("GITHUB_RUN_ID")
        .env_remove("GITHUB_RUN_ATTEMPT")
        .env("RMT_RUN_ID", "123")
        .env("RMT_RUN_ATTEMPT", attempt)
        .env("PASSES", passes)
        .env("ORIGINAL_SOURCE", root.join(SOURCE));
    cmd
}

fn run_rspec_ci(mut cmd: Command, args: &[&str]) -> Result<()> {
    let output = cmd
        .args(["-Ilib", "-I", concat!(env!("CARGO_MANIFEST_DIR"), "/lib")])
        .args(args)
        .output()?;
    ensure!(
        output.status.success()
            && !String::from_utf8_lossy(&output.stderr).contains("Skipping RSpec baseline"),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn export_rspec_ci(ruby: &impl Fn(&[&str]) -> Result<()>, files: &[&str]) -> Result<()> {
    for (index, file) in files.iter().enumerate() {
        let name = format!("spec-{}", index + 1);
        ruby(&[
            "-rrspec/core",
            "-e",
            r#"require "simplecov"
name = ARGV.shift
SimpleCov.start do
  command_name name
  coverage_dir "coverage/#{name}"
  merging true
  parallel_tests false
  track_tests
  enable_coverage :branch
  formats :json
end
require "ruby_mutation_testing/rspec_baseline"
RubyMutationTesting::RSpecBaseline.install(exclude_tag: ["slow"])
exit RSpec::Core::Runner.run(ARGV)"#,
            &name,
            &format!("spec/{file}_spec.rb"),
        ])?;
    }
    ruby(&[
        "-rsimplecov",
        "-rruby_mutation_testing/rspec_baseline",
        "-e",
        r#"
names = (1..ARGV.shift.to_i).map { |i| "spec-#{i}" }
paths = names.map { |name| "coverage/#{name}/.resultset.json" }
RubyMutationTesting::RSpecBaseline.collate(paths, expected: names) do
  coverage_dir "coverage"
  track_tests
  enable_coverage :branch
  formats :json
end"#,
        &files.len().to_string(),
    ])
}

// Compare the selected tests, mutations and timeout evidence across executions.
// Only wall time and the duration of individual assertions may vary.
fn baseline_results(root: &Path) -> Result<Value> {
    let mut report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
    for m in report["files"][SOURCE]["mutants"].as_array_mut().unwrap() {
        m.as_object_mut().unwrap().remove("duration");
        m.as_object_mut().unwrap().remove("elapsed");
    }
    Ok(serde_json::json!([report["files"], report["testFiles"]]))
}

#[test]
fn rspec_ci_reuses_only_a_selected_worker_prefix() -> Result<()> {
    for (setup, reason) in [
        ("dependent", "order"),
        ("RSpec.configure { |c| c.before(:suite) {} }", "suite-hooks"),
        (
            "RSpec.configure { |c| c.after(:context) {} }",
            "context-hooks",
        ),
        ("RSpec.configure { |c| c.order = :random }", "order"),
        ("", ""),
    ] {
        let dependent = setup == "dependent";
        let setup = if dependent { "" } else { setup };
        let first = if dependent {
            "$ready = true"
        } else {
            "expect(age(1)).to eq(2)"
        };
        let second = if dependent {
            "expect(age(1)).to eq(2); raise 'missing setup' unless $ready"
        } else {
            "expect(true).to be(true)"
        };
        let dir = project(
            "def age(v)\n  v + 1\nend\n",
            "spec/one_spec.rb",
            &format!(
                r#"require "age"
def record(name)
  return unless ENV["RMT_WORKER"] == "0"
  original = File.binread("lib/age.rb") == File.binread(ENV.fetch("ORIGINAL_SOURCE"))
  File.open(ENV.fetch("PASSES"), "a") {{ |f| f.puts [name, original ? "original" : "instrumented"].join(" ") }}
end
{setup}
RSpec.describe "age", order: :defined do
  it("first") do
    record("first")
    skip if File.exist?(ENV.fetch("PASSES") + ".skip")
    {first}
  end
  it("second") {{ record("second"); {second} }}
end
"#
            ),
        )?;
        let root = dir.path();
        init_project(root)?;
        let passes = tempfile::NamedTempFile::new()?;
        let configure = |cmd| configure_rspec_ci(root, passes.path(), cmd, "1");
        export_rspec_ci(
            &|args| run_rspec_ci(configure(command(root, "ruby")?), args),
            &["one"],
        )?;
        let invoke = |args: &[&str], status, reuse: &str| -> Result<()> {
            let output = configure(cli(root)?)
                .args([
                    "run",
                    "--mutate",
                    "lib/age.rb:2",
                    "--coverage-file",
                    "coverage/coverage.json",
                    "--coverage-manifest",
                    "coverage/coverage-manifest.json",
                    "--exclude-tag",
                    "slow",
                    "--reporters",
                    "progress-compact,json",
                    "--concurrency",
                    "1",
                    "--shard",
                    "1/1",
                ])
                .args(args)
                .output()?;
            let log = String::from_utf8_lossy(&output.stderr);
            ensure!(
                output.status.code() == Some(status) && log.contains(reuse),
                "{log}"
            );
            Ok(())
        };
        let baseline = "reports/original.json";
        let prepare = [
            "--prepare-baseline",
            baseline,
            "--ci-baseline",
            "coverage/rspec-baseline.json",
        ];
        let direct = &prepare[2..];
        if dependent {
            invoke(&prepare, 2, "reuse=local reason=order")?;
            assert_eq!(fs::read_to_string(passes.path())?, "second original\n");
            assert!(!root.join(baseline).exists());
        } else if !reason.is_empty() {
            invoke(&prepare, 0, &format!("reuse=local reason={reason}"))?;
            assert_eq!(fs::read_to_string(passes.path())?, "first original\n");
            if reason == "suite-hooks" {
                invoke(&["--baseline-file", baseline], 0, "reuse=shared")?;
                let shared = baseline_results(root)?;
                fs::write(passes.path(), "")?;
                invoke(direct, 0, "reuse=local reason=suite-hooks")?;
                assert_eq!(
                    fs::read_to_string(passes.path())?,
                    "first original\nfirst instrumented\n"
                );
                assert_eq!(baseline_results(root)?, shared);
            }
        } else {
            invoke(&prepare, 0, "reuse=ci")?;
            assert_eq!(fs::read_to_string(passes.path())?, "");
            invoke(&["--baseline-file", baseline], 0, "reuse=shared")?;
            assert_eq!(fs::read_to_string(passes.path())?, "first instrumented\n");
            let shared = baseline_results(root)?;
            assert_eq!(shared[0][SOURCE]["mutants"][0]["status"], "Killed");
            fs::write(passes.path(), "")?;
            invoke(direct, 0, "reuse=ci")?;
            assert_eq!(fs::read_to_string(passes.path())?, "first instrumented\n");
            assert_eq!(baseline_results(root)?, shared);
            // A changed result in the selected pass must trigger a fresh original.
            fs::write(passes.path(), "")?;
            fs::write(format!("{}.skip", passes.path().display()), "")?;
            invoke(
                &["--baseline-file", baseline],
                0,
                "reuse=local reason=selected-outcomes",
            )?;
            assert_eq!(
                fs::read_to_string(passes.path())?,
                "first instrumented\nfirst original\n"
            );
            fs::write(passes.path(), "")?;
            invoke(direct, 0, "reuse=local reason=selected-outcomes")?;
            assert_eq!(
                fs::read_to_string(passes.path())?,
                "first instrumented\nfirst original\n"
            );
        }
    }
    Ok(())
}

#[test]
fn uncovered_mutations_are_classified_without_running_the_suite() -> Result<()> {
    let dir = project(
        "def total(v)\n  v + 1\nend\ndef unused(v)\n  v + 2\nend\ndef fees(v = 3)\n  v\nend\n",
        "spec/total_spec.rb",
        r#"require "age"
RSpec.describe "total" do
  it("adds") { expect(total(1)).to eq(2) }
  it("charges") { expect(fees(1)).to eq(1) }
end
"#,
    )?;
    let root = dir.path();
    init_project(root)?;
    write_rspec_coverage(root)?;
    let run = |args: &[&str]| -> Result<Output> {
        let output = cli(root)?
            .env("RMT_RUN_ID", "123")
            .env("RMT_RUN_ATTEMPT", "1")
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    };
    let report = |target: &str, args: &[&str]| -> Result<(String, Value)> {
        let output = run(&[
            &[
                "run",
                "--reporters",
                "progress-compact,json",
                "--coverage-file",
                "coverage/coverage.json",
                "--mutate",
                target,
            ][..],
            args,
        ]
        .concat())?;
        let report = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
        Ok((String::from_utf8(output.stderr)?, report))
    };
    let statuses = |report: &Value, line: u64| -> Vec<String> {
        report["files"][SOURCE]["mutants"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["location"]["start"]["line"] == line)
            .map(|m| m["status"].as_str().unwrap_or_default().to_owned())
            .collect()
    };

    let (log, uncovered) = report("lib/age.rb:5", &[])?;
    assert!(log.contains("skipped reason=no-covered-mutations"), "{log}");
    assert_eq!(uncovered["testFiles"], serde_json::json!({}), "{uncovered}");
    let found = statuses(&uncovered, 5);
    assert!(
        !found.is_empty() && found.iter().all(|s| s == "NoCoverage"),
        "{uncovered}"
    );

    // Covered neighbours and parameter defaults still need a baseline.
    let (_, mixed) = report("lib/age.rb:2,lib/age.rb:5", &[])?;
    assert_eq!(statuses(&mixed, 5), found);
    assert!(
        statuses(&mixed, 2).contains(&"Killed".to_owned()),
        "{mixed}"
    );
    let (_, defaults) = report("lib/age.rb:5,lib/age.rb:7", &["--static", "ignore"])?;
    assert_ne!(defaults["testFiles"], serde_json::json!({}), "{defaults}");

    // One more shard than covered edits leaves a shard with only uncovered ones.
    let count = statuses(&mixed, 2).len() + 1;
    let baseline = "reports/original.json";
    let target = "lib/age.rb:2,lib/age.rb:5";
    run(&[
        "run",
        "--coverage-file",
        "coverage/coverage.json",
        "--mutate",
        target,
        "--shard",
        &format!("1/{count}"),
        "--prepare-baseline",
        baseline,
    ])?;
    let mut parts = vec![];
    let mut skipped = 0;
    for n in 1..=count {
        let shard = format!("{n}/{count}");
        let output = format!("reports/{n}");
        let log = run(&[
            "run",
            "--reporters",
            "progress-compact,json",
            "--coverage-file",
            "coverage/coverage.json",
            "--mutate",
            target,
            "--shard",
            &shard,
            "--shard-strategy",
            "cost",
            "--baseline-file",
            baseline,
            "--output",
            &output,
        ])?;
        let log = String::from_utf8(log.stderr)?;
        skipped += usize::from(log.contains("skipped reason=no-covered-mutations"));
        parts.push(format!("{output}/mutation.json"));
    }
    assert!(skipped > 0);
    let mut args = vec!["merge"];
    args.extend(parts.iter().map(String::as_str));
    args.extend(["--reporters", "json", "--output", "reports/merged"]);
    run(&args)?;
    let merged: Value =
        serde_json::from_slice(&fs::read(root.join("reports/merged/mutation.json"))?)?;
    assert_eq!(statuses(&merged, 5), found);
    assert_eq!(statuses(&merged, 2), statuses(&mixed, 2));
    Ok(())
}

#[test]
fn enclosing_statement_selects_tests_for_counterless_lines() -> Result<()> {
    let dir = project(
        "def total(own, shared)\n  own ||\n    shared + 1\nend\ndef fees(v)\n  audit = v\n  [\n    1,\n    audit + 2,\n  ]\nend\ndef unused(v)\n  v ||\n    v + 3\nend\n",
        "spec/one_spec.rb",
        r#"require "age"
RSpec.describe "one" do
  it("skips shared fees") { expect(total(5, 2)).to eq(5) }
  it("adds shared fees") { expect(total(nil, 2)).to eq(3) }
end
"#,
    )?;
    let root = dir.path();
    fs::write(
        root.join("spec/two_spec.rb"),
        r#"require "age"
RSpec.describe "two" do
  it("lists fees") { expect(fees(1)).to include(3) }
  5.times { |n| it("is unrelated #{n}") { expect(n).to be >= 0 } }
end
"#,
    )?;
    init_project(root)?;
    write_rspec_coverage(root)?;
    let shared = [
        "--exclude",
        "MethodBody,ArrayDeclaration",
        "--static",
        "ignore",
        "--coverage-file",
        "coverage/coverage.json",
    ];
    let enclosing = ["--counterless-coverage", "enclosing"];
    for (line, args, selected) in [
        ("3", &[][..], "original full suite (counterless expression)"),
        ("3", &enclosing, "original (imported locations)"),
        ("9", &enclosing, "original (imported locations)"),
    ] {
        let target = format!("lib/age.rb:{line}");
        let output = run(
            root,
            &[
                &["run", "--dry-run-only", "--mutate", &target][..],
                &shared,
                args,
            ]
            .concat(),
        )?;
        let log = String::from_utf8(output.stderr)?;
        assert!(log.contains(selected), "{line} {args:?}: {log}");
    }
    // An uncovered statement must not widen the selection of covered sites.
    let cases = mutants(
        root,
        &[
            &["--mutate", "lib/age.rb:3,lib/age.rb:9,lib/age.rb:14"][..],
            &shared,
            &enclosing,
        ]
        .concat(),
    )?;
    for (line, status, tests) in [
        (
            3,
            "Killed",
            serde_json::json!(["rspec:spec/one_spec.rb[1:2]"]),
        ),
        (
            9,
            "Killed",
            serde_json::json!(["rspec:spec/two_spec.rb[1:1]"]),
        ),
        (14, "NoCoverage", serde_json::json!([])),
    ] {
        let edit = cases
            .iter()
            .find(|m| m["location"]["start"]["line"] == line && m["replacement"] == "-")
            .context("missing addition")?;
        assert_eq!(edit["status"], status, "{edit}");
        assert_eq!(edit["coveredBy"], tests, "{edit}");
        assert_eq!(
            edit["coverageReason"], "Tests selected from the enclosing statement",
            "{edit}"
        );
    }
    // Without any counter in the method there is no safe candidate.
    let file = "coverage/coverage.json";
    let mut data: Value = serde_json::from_slice(&fs::read(root.join(file))?)?;
    data["coverage"][SOURCE]["lines"][1] = Value::Null;
    fs::write(root.join(file), data.to_string())?;
    let output = run(
        root,
        &[
            &["run", "--dry-run-only", "--mutate", "lib/age.rb:3"][..],
            &shared,
            &enclosing,
        ]
        .concat(),
    )?;
    let log = String::from_utf8(output.stderr)?;
    assert!(
        log.contains("original full suite (counterless expression)"),
        "{log}"
    );
    Ok(())
}

#[test]
fn rspec_ci_reuse_ignores_descriptions_that_change_between_runs() -> Result<()> {
    let dir = project(
        "def total(own, shared)\n  own ||\n    shared + 1\nend\n",
        "spec/one_spec.rb",
        r#"require "age"
RSpec.describe "one" do
  it("adds shared fees") { expect(total(nil, 2)).to eq(3) }
end
"#,
    )?;
    let root = dir.path();
    // RSpec names a one-liner only after running it. A random name differs in
    // discovery, CI and the disabled pass.
    fs::write(
        root.join("spec/two_spec.rb"),
        r#"require "age"
RSpec.describe "two" do
  subject { total(1, 2) }
  it { is_expected.to eq(1) }
  it("runs as #{Random.new_seed}") { expect(total(nil, 1)).to eq(2) }
end
"#,
    )?;
    init_project(root)?;
    let passes = tempfile::NamedTempFile::new()?;
    let configure = |cmd| configure_rspec_ci(root, passes.path(), cmd, "1");
    export_rspec_ci(
        &|args| run_rspec_ci(configure(command(root, "ruby")?), args),
        &["one", "two"],
    )?;
    let baseline = "reports/original.json";
    let import = ["--ci-baseline", "coverage/rspec-baseline.json"];
    for (args, reuse) in [
        (&import[..], "reuse=ci"),
        (
            &[&["--prepare-baseline", baseline][..], &import].concat(),
            "reuse=ci",
        ),
        (&["--baseline-file", baseline], "reuse=shared"),
        // Sharing also compares the disabled pass with the original examples.
        (
            &[
                &[
                    "--share-instrumentation",
                    "--prepare-baseline",
                    "reports/common.json",
                ][..],
                &import,
            ]
            .concat(),
            "instrumentation=verified",
        ),
        (
            &[
                "--share-instrumentation",
                "--baseline-file",
                "reports/common.json",
            ],
            "instrumentation=shared",
        ),
    ] {
        let output = configure(cli(root)?)
            .args([
                "run",
                "--mutate",
                "lib/age.rb:3",
                "--exclude",
                "MethodBody",
                "--coverage-file",
                "coverage/coverage.json",
                "--coverage-manifest",
                "coverage/coverage-manifest.json",
                "--exclude-tag",
                "slow",
                "--reporters",
                "progress-compact,json",
                "--concurrency",
                "1",
                "--shard",
                "1/1",
            ])
            .args(args)
            .output()?;
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && log.contains(reuse), "{log}");
        assert!(!log.contains("reuse=local"), "{log}");
    }
    Ok(())
}

#[test]
fn rspec_workers_supply_only_the_original_baseline() -> Result<()> {
    let dir = project(
        "def boot(v)\n  v + 1 if v.positive?\nend\ndef prices(v)\n  [\n    v + 1,\n    v + 2,\n    v + 3,\n  ]\nend\ndef late_boot(v)\n  v + 2\nend\n",
        "spec/one_spec.rb",
        r#"require_relative "setup"
RSpec.describe "one" do
  include_examples "fees"
  it("slow", :slow) { expect(prices(1)).to eq([2, 3, 4]) }
end
"#,
    )?;
    let root = dir.path();
    fs::write(
        root.join("spec/two_spec.rb"),
        r#"require_relative "setup"
RSpec.describe "two" do
  it("adds fees") { expect(prices(2)).to eq([3, 4, 5]) }
  it("pending") { skip }
end
"#,
    )?;
    fs::write(
        root.join("spec/setup.rb"),
        r#"require "age"
boot(1) unless File.exist?(ENV.fetch("PASSES") + ".boot")
late_boot(2) if File.exist?(ENV.fetch("PASSES") + ".late")
RSpec.configure do |config|
  config.before(:suite) do
    if ENV["RMT_WORKER"] == "0"
      original = File.binread("lib/age.rb") == File.binread(ENV.fetch("ORIGINAL_SOURCE"))
      File.open(ENV.fetch("PASSES"), "a") { |f| f.puts(original ? "original" : "instrumented") }
    end
  end
end
RSpec.shared_examples "fees" do
  it("adds fees") do
    skip if File.exist?(ENV.fetch("PASSES") + ".skip")
    expect(prices(3)).to eq([4, 5, 6])
  end
end
"#,
    )?;
    fs::create_dir(root.join("config"))?;
    fs::write(root.join("config/application.rb"), "")?;
    init_project(root)?;
    let passes = tempfile::NamedTempFile::new()?;
    fs::create_dir(root.join(".bundle"))?;
    fs::write(root.join(".bundle/config"), "BUNDLE_PATH: vendor/bundle\n")?;
    let configure = |cmd, attempt: &str| configure_rspec_ci(root, passes.path(), cmd, attempt);
    let ruby = |args: &[&str]| run_rspec_ci(configure(command(root, "ruby")?, "1"), args);
    export_rspec_ci(&ruby, &["one", "two"])?;
    let baseline = "reports/original.json";
    let evidence = "coverage/rspec-baseline.json";
    let invoke =
        |args: &[&str], attempt: &str, tag: &str, expected: i32, reuse: &str| -> Result<()> {
            if args[0] == "--prepare-baseline" && root.join(baseline).exists() {
                fs::remove_file(root.join(baseline))?;
            }
            let output = configure(cli(root)?, attempt)
                .args([
                    "run",
                    "--coverage-file",
                    "coverage/coverage.json",
                    "--coverage-manifest",
                    "coverage/coverage-manifest.json",
                    "--exclude-tag",
                    tag,
                    "--exclude",
                    "MethodBody,ArrayDeclaration",
                    "--static",
                    "ignore",
                    "--reporters",
                    "progress-compact,json",
                    "--concurrency",
                    "1",
                    "--shard",
                    "1/1",
                ])
                .args(args)
                .output()?;
            let log = String::from_utf8_lossy(&output.stderr);
            ensure!(
                output.status.code() == Some(expected) && log.contains(reuse),
                "{args:?} {log}"
            );
            Ok(())
        };
    let prepare = ["--prepare-baseline", baseline, "--ci-baseline", evidence];
    let consume = ["--baseline-file", baseline];
    let read =
        |file: &str| -> Result<Value> { Ok(serde_json::from_slice(&fs::read(root.join(file))?)?) };
    let outcomes = || -> Result<Vec<Value>> {
        let report = read(REPORT)?;
        let edits = report["files"][SOURCE]["mutants"]
            .as_array()
            .context("missing mutations")?;
        assert!(
            edits
                .iter()
                .any(|m| m["static"] == true && m["status"] == "Ignored")
        );
        assert!(edits.iter().any(|m| m["status"] == "Killed"));
        Ok(edits
            .iter()
            .map(|m| serde_json::json!([m["id"], m["status"], m["static"]]))
            .collect())
    };
    invoke(&prepare, "1", "slow", 0, "reuse=ci")?;
    assert_eq!(fs::read_to_string(passes.path())?, "");
    let ci = read(baseline)?;
    let tests = ci["original"]["tests"]
        .as_array()
        .context("missing timings")?;
    let worker_data: Value = serde_json::from_str(read(evidence)?["payload"].as_str().unwrap())?;
    assert_eq!(worker_data["workers"][0]["view_coverage"], false);
    let branch = &worker_data["workers"][0]["startup"]["branches"][SOURCE][0];
    assert_eq!(branch["line"], 2);
    assert_eq!(branch["hits"], 1);
    let recorded = worker_data["workers"]
        .as_array()
        .context("missing workers")?
        .iter()
        .flat_map(|w| w["tests"].as_array().unwrap())
        .map(|t| {
            (
                t["id"].as_str().unwrap(),
                t["duration_ms"].as_u64().unwrap(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let elapsed = &ci["original"]["elapsed"];
    let ms =
        elapsed["secs"].as_u64().unwrap() * 1000 + elapsed["nanos"].as_u64().unwrap() / 1_000_000;
    let worker_ms = worker_data["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["elapsed_ms"].as_u64().unwrap())
        .sum::<u64>();
    assert!(ms >= worker_ms);
    assert_eq!(recorded.len(), 4);
    assert_eq!(tests.len(), recorded.len());
    for test in tests {
        assert_eq!(test["duration_ms"], recorded[test["id"].as_str().unwrap()]);
    }
    invoke(&consume, "1", "slow", 0, "reuse=shared")?;
    assert_eq!(fs::read_to_string(passes.path())?, "instrumented\n");
    let imported = outcomes()?;
    let changed = passes.path().with_added_extension("boot");
    fs::write(&changed, "")?;
    invoke(&consume, "1", "slow", 0, "reuse=local reason=startup")?;
    let fallback = baseline_results(root)?;
    fs::write(passes.path(), "")?;
    invoke(&prepare[2..], "1", "slow", 0, "reuse=local reason=startup")?;
    assert_eq!(
        fs::read_to_string(passes.path())?,
        "instrumented\noriginal\ninstrumented\n"
    );
    assert_eq!(baseline_results(root)?, fallback);
    fs::remove_file(changed)?;
    // A previously uncovered line now executes before the first test.
    let late = passes.path().with_added_extension("late");
    fs::write(&late, "")?;
    invoke(&consume, "1", "slow", 0, "reuse=local reason=startup")?;
    invoke(
        &[&prepare[..], &["--share-instrumentation"]].concat(),
        "1",
        "slow",
        0,
        "instrumentation=local reason=startup",
    )?;
    assert!(read(baseline)?["original"]["instrumented"].is_null());
    fs::remove_file(late)?;
    let skip = passes.path().with_added_extension("skip");
    fs::write(&skip, "")?;
    invoke(
        &consume,
        "1",
        "slow",
        2,
        "Instrumented baseline ran different tests",
    )?;
    fs::remove_file(skip)?;
    fs::write(passes.path(), "")?;
    invoke(&prepare[..2], "1", "slow", 0, "")?;
    assert_eq!(fs::read_to_string(passes.path())?, "original\n");
    let startup = |saved: &Value| -> Result<std::collections::BTreeSet<u64>> {
        saved["original"]["startup"]["lines"][SOURCE]
            .as_array()
            .context("missing startup lines")?
            .iter()
            .map(|line| line.as_u64().context("invalid startup line"))
            .collect()
    };
    let boot = startup(&ci)?;
    assert!(boot.contains(&2));
    assert_eq!(boot, startup(&read(baseline)?)?);
    invoke(&consume, "1", "slow", 0, "reuse=shared")?;
    assert_eq!(imported, outcomes()?);
    invoke(&prepare, "2", "slow", 0, "reuse=local")?;
    invoke(&prepare, "1", "other", 0, "reuse=local reason=exclusions")?;
    for fault in [
        "missing totals",
        "wrong column",
        "zero hits",
        "excess hits",
        "workers",
        "files",
        "startup",
        "runtime",
        "selection",
        "artifacts",
    ] {
        use sha2::{Digest, Sha256};
        let mut altered = worker_data.clone();
        let reason = match fault {
            "missing totals" | "wrong column" | "zero hits" | "excess hits" => "branches",
            other => other,
        };
        let producer = &mut altered["workers"][0];
        match fault {
            "missing totals" => producer["branches"] = serde_json::json!({}),
            "wrong column" => producer["branches"][SOURCE][0]["column"] = 999.into(),
            "zero hits" => producer["startup"]["branches"][SOURCE][0]["hits"] = 0.into(),
            "excess hits" => producer["startup"]["branches"][SOURCE][0]["hits"] = 2.into(),
            "workers" => {
                altered["workers"].as_array_mut().unwrap().pop();
            }
            "files" => altered["workers"][0]["files"] = serde_json::json!([]),
            "startup" => altered["workers"][1]["startup"]["lines"][SOURCE] = serde_json::json!([]),
            "runtime" => altered["workers"][0]["runtime"] = "incompatible".into(),
            "selection" => altered["workers"][0]["tests"][0]["id"] = "rspec:missing".into(),
            _ => altered["coverage_sha256"] = "different".into(),
        }
        let payload = altered.to_string();
        let sha256 = format!("{:x}", Sha256::digest(payload.as_bytes()));
        fs::write(
            root.join(evidence),
            serde_json::json!({"payload":payload,"sha256":sha256}).to_string(),
        )?;
        invoke(
            &prepare,
            "1",
            "slow",
            0,
            &format!("reuse=local reason={reason}"),
        )?;
    }
    fs::write(root.join(evidence), "{}")?;
    invoke(&prepare, "1", "slow", 0, "reuse=local")?;
    fs::remove_file(root.join(evidence))?;
    invoke(&prepare, "1", "slow", 0, "reuse=local")?;
    ruby(&[
        "-rsimplecov",
        "-rruby_mutation_testing/rspec_baseline",
        "-e",
        r#"
dir = "coverage/spec-1"
files = %w[.resultset.json rspec-baseline.json].map { |file| File.join(dir, file) }
before = files.map { |file| File.binread(file) }
begin
  RubyMutationTesting::RSpecBaseline.collate([files.first], expected: ["spec-1"]) { coverage_dir dir }
  abort "accepted a worker output directory"
rescue ArgumentError => error
  raise unless error.message.include?("separate collation directory")
end
abort "changed worker evidence" unless before == files.map { |file| File.binread(file) }
"#,
    ])?;
    fs::remove_file(root.join("coverage/spec-2/rspec-worker.json"))?;
    ruby(&[
        "-rsimplecov",
        "-rruby_mutation_testing/rspec_baseline",
        "-e",
        r#"
names = %w[spec-1 spec-2]
begin
  RubyMutationTesting::RSpecBaseline.collate(names.map { |name| "coverage/#{name}/.resultset.json" }, expected: names) do
    coverage_dir "coverage/retry"
    track_tests
    enable_coverage :branch
    formats :json
  end
  abort "missing receipt was accepted"
rescue ArgumentError => error
  raise unless error.message.include?("receipt")
end
"#,
    ])?;
    assert!(!root.join("coverage/retry/coverage-manifest.json").exists());
    fs::write(root.join("spec/untracked_helper.rb"), "")?;
    ruby(&[
        "-rruby_mutation_testing/rspec_baseline",
        "-e",
        r#"
begin
  RubyMutationTesting::RSpecBaseline.identity
  abort "accepted untracked source"
rescue RuntimeError => error
  raise unless error.message.include?("clean HEAD")
end
"#,
    ])?;
    Ok(())
}

#[test]
fn parallel_preparation_runs_original_tests_in_distinct_workers() -> Result<()> {
    for rspec in [false, true] {
        let (first, second, fixture, exclude, excluded, ids) = if rspec {
            (
                "spec/age_spec.rb",
                "spec/other_spec.rb",
                r#"require "age"
require_relative "../worker_sync"
RSpec.describe "Age" do
  it("checks prices") { rendezvous; expect(prices(3)).to eq([4, 5]) }
end
"#,
                "--exclude-tag",
                "slow",
                [
                    "rspec:spec/age_spec.rb[1:1]",
                    "rspec:spec/other_spec.rb[1:1]",
                    "rspec:spec/age_spec.rb[1:2]",
                ],
            )
        } else {
            (
                "test/age_test.rb",
                "test/other_test.rb",
                r#"require "minitest/autorun"
require "age"
require_relative "../worker_sync"
class AgeTest < Minitest::Test
  def test_prices
    rendezvous
    assert_equal [4, 5], prices(3)
  end
end
"#,
                "--exclude-test",
                "minitest:AgeTest#test_slow",
                [
                    "minitest:AgeTest#test_prices",
                    "minitest:OtherTest#test_prices",
                    "minitest:AgeTest#test_slow",
                ],
            )
        };
        let slow = if rspec {
            r#"  it("slow", :slow) { raise if ENV["RMT_WORKER"] }"#
        } else {
            r#"  def test_slow = (raise if ENV["RMT_WORKER"])"#
        };
        let dir = project(
            "def prices(v)\n  [\n    v + 1,\n    v + 2,\n  ]\nend\n",
            first,
            &fixture.replace("\nend\n", &format!("\n{slow}\nend\n")),
        )?;
        let root = dir.path();
        fs::write(root.join(second), fixture.replace("Age", "Other"))?;
        fs::write(
            root.join("worker_sync.rb"),
            r#"def rendezvous
  return unless ENV["SYNC_DIR"]
  worker = ENV.fetch("RMT_WORKER")
  peer = {"1" => "2", "2" => "1"}.fetch(worker)
  raise unless ENV["TEST_ENV_NUMBER"] == (worker == "1" ? "" : worker)
  raise unless ENV["PARALLEL_TEST_GROUPS"] == "2"
  raise unless ENV["CACHE_NAMESPACE"] == "spec-#{worker}"
  raise unless ENV["DATABASE_URL"] == "postgresql://localhost/shop_test#{ENV.fetch("TEST_ENV_NUMBER")}"
  dir = ENV.fetch("SYNC_DIR")
  File.write(File.join(dir, worker), Process.pid, mode: "wx")
  500.times do
    return if File.exist?(File.join(dir, peer))
    sleep 0.01
  end
  raise "missing peer"
end
"#,
        )?;
        init_project(root)?;
        if rspec {
            write_rspec_coverage(root)?;
        } else {
            let output = command(root, "ruby")?.args(["-Ilib", "-rminitest/autorun", "-rsimplecov", "-e",
                "SimpleCov.start { track_tests; formats :json; merging false }; Dir['test/*_test.rb'].each { |f| require_relative f }"
            ]).output()?;
            ensure!(output.status.success(), "{output:?}");
        }
        let sync = tempfile::tempdir()?;
        let baseline = "reports/original.json";
        let mut prepare = cli(root)?;
        prepare
            .env("SYNC_DIR", sync.path())
            .env("TEST_ENV_NUMBER", "")
            .env("CACHE_NAMESPACE", "spec-1")
            .env("DATABASE_URL", "postgresql://localhost/shop_test")
            .env("RMT_RUN_ID", "123")
            .env("RMT_RUN_ATTEMPT", "1")
            .args([
                "run",
                "--prepare-baseline",
                baseline,
                "--baseline-workers",
                "2",
                "--shard",
                "1/2",
                "--baseline-resource",
                "TEST_ENV_NUMBER={parallel_tests}",
                "--baseline-resource",
                "CACHE_NAMESPACE=spec-{shard}",
                "--baseline-resource",
                "DATABASE_URL=postgresql://localhost/shop_test{parallel_tests}",
                "--reporters",
                "progress-compact,json",
                "--concurrency",
                "1",
                "--coverage-file",
                "coverage/coverage.json",
                "--exclude",
                "MethodBody,ArrayDeclaration",
                exclude,
                excluded,
            ]);
        let output = prepare.output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_ne!(
            fs::read(sync.path().join("1"))?,
            fs::read(sync.path().join("2"))?
        );
        let saved: Value = serde_json::from_slice(&fs::read(root.join(baseline))?)?;
        let tests = saved["original"]["tests"]
            .as_array()
            .context("original tests")?;
        assert_eq!(tests.len(), 3);
        for (id, status) in ids.into_iter().zip(["passed", "passed", "excluded"]) {
            assert!(
                tests.iter().any(|t| t["id"] == id && t["status"] == status),
                "{tests:?}"
            );
        }
        if rspec {
            // Reusing the exclusive marker files makes the examples fail.
            fs::remove_file(root.join(baseline))?;
            assert!(!prepare.output()?.status.success());
            assert!(!root.join(baseline).exists());
        }
    }
    Ok(())
}

#[test]
fn parallel_preparation_checks_hidden_rails_databases_across_workers() -> Result<()> {
    let spec = SPEC
        .replace(
            "require \"age\"",
            "require \"age\"\nrequire_relative \"../config/environment\"",
        )
        .replace("expect(", r#"record_worker if ENV["WORKERS"]; expect("#);
    let dir = project(CODE, "spec/age_spec.rb", &spec)?;
    let root = dir.path();
    fs::write(root.join("spec/other_spec.rb"), spec)?;
    fs::create_dir(root.join("config"))?;
    fs::write(
        root.join("config/database.yml"),
        r#"test:
  primary:
    adapter: postgresql
    database: shop_test<%= ENV["TEST_ENV_NUMBER"] %>
  primary_replica:
    adapter: postgresql
    database: shop_test<%= ENV["TEST_ENV_NUMBER"] %>
    replica: true
  archive:
    adapter: postgresql
    database: <%= ENV["OVERLAP"] && ENV["TEST_ENV_NUMBER"] == "2" ? "shop_test" : "archive_test#{ENV['TEST_ENV_NUMBER']}" %>
    database_tasks: false
  events:
    adapter: sqlite3
    database: "<%= ENV["MEMORY_EVENTS"] ? ":memory:" : "events_test#{ENV['TEST_ENV_NUMBER']}.sqlite3" %>"
    database_tasks: false
<% if ENV["CATALOG"] %>
  catalog:
    adapter: postgresql
    database: catalog_test
    username: reader
<% end %>
"#,
    )?;
    fs::write(
        root.join("config/environment.rb"),
        r#"require "active_record"
require "erb"
require "yaml"
ActiveRecord::Base.configurations = YAML.safe_load(ERB.new(File.read("config/database.yml")).result)
if ENV["WORKERS"]
  class Events < ActiveRecord::Base
    self.abstract_class = true
    establish_connection(:events)
  end
  Events.connection_pool.with_connection { |db| raise unless db.select_value("SELECT 1") == 1 }
end
def record_worker
  worker = ENV.fetch("RMT_WORKER")
  primary = ActiveRecord::Base.configurations.configs_for(env_name: "test", name: "primary")
  raise unless primary.database == (worker == "2" ? "shop_test2" : "shop_test")
  File.write(File.join(ENV.fetch("WORKERS"), worker), Process.pid)
end
"#,
    )?;
    init_project(root)?;
    write_rspec_coverage(root)?;
    for (catalog, url, fallback) in [
        (false, false, None),
        (false, true, None),
        (true, true, None),
        (true, false, Some(("OVERLAP", "database-overlap"))),
        (
            true,
            true,
            Some(("MEMORY_EVENTS", "database-configuration")),
        ),
    ] {
        let workers = tempfile::tempdir()?;
        let mut cmd = cli(root)?;
        cmd.env_remove("DATABASE_URL")
            .env("TEST_ENV_NUMBER", "")
            .env("WORKERS", workers.path())
            .env("RMT_RUN_ID", "123")
            .env("RMT_RUN_ATTEMPT", "1")
            .env_remove("OVERLAP")
            .env_remove("MEMORY_EVENTS")
            .env_remove("CATALOG")
            .args([
                "run",
                "--rails",
                "--prepare-baseline",
                "reports/original.json",
                "--baseline-workers",
                "2",
                "--shard",
                "1/2",
                "--baseline-resource",
                "TEST_ENV_NUMBER={parallel_tests}",
                "--reporters",
                "progress-compact,json",
                "--concurrency",
                "1",
                "--coverage-file",
                "coverage/coverage.json",
            ]);
        if catalog {
            cmd.env("CATALOG", "1")
                .args(["--shared-read-only", "catalog"]);
        }
        if url {
            cmd.env("DATABASE_URL", "postgresql://localhost/shop_test")
                .args([
                    "--baseline-resource",
                    "DATABASE_URL=postgresql://localhost/shop_test{parallel_tests}",
                ]);
        }
        if let Some((variable, _)) = fallback {
            cmd.env(variable, "1");
        }
        let output = cmd.output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "{stderr}");
        let ran = |id: &str| workers.path().join(id).exists();
        if let Some((_, reason)) = fallback {
            assert!(
                stderr.contains(&format!("workers=1 reason={reason}")),
                "{stderr}"
            );
            assert!(ran("0") && !ran("1") && !ran("2"));
        } else {
            assert!(!ran("0") && ran("1") && ran("2"), "{stderr}");
        }
        fs::remove_file(root.join("reports/original.json"))?;
    }
    Ok(())
}

#[test]
fn minitest_workers_supply_only_the_original_baseline() -> Result<()> {
    let dir = project(
        concat!(
            "def adult?(enabled, age)\n  [\n    enabled,\n    age >= 18,\n  ].all?\nend\n",
            "def fee(n)\n  n + 1\nend\n",
            "def partial(n)\n  n - 1\nend\n",
        ),
        "test/age_test.rb",
        r#"require "minitest/autorun"
require "age"
require "erb"
class AgeTest < Minitest::Test
  def self.run_order = :alpha
  [17, 18].each do |age|
    define_method("test_age_#{age}") do
      File.open(ENV.fetch("PASSES"), "a") { |f| f.puts age }
      view = ERB.new(File.read("age.html.erb"))
      view.filename = File.expand_path("age.html.erb")
      assert_equal (age >= 18).to_s, view.result_with_hash(age:)
      assert_equal age, partial(fee(age))
      assert_equal age == 18, adult?(true, age)
    end
  end
  def test_slow = assert adult?(true, fee(18))
end
if defined?(SimpleCov) && ENV["RMT_WORKER"]
  raise "unexpected template discovery" unless SimpleCov.view_coverage? == (ENV["EXPECT_VIEWS"] == "1")
end
"#,
    )?;
    let root = dir.path();
    fs::create_dir(root.join("config"))?;
    fs::write(root.join("config/environment.rb"), "")?;
    fs::write(root.join("age.html.erb"), "<%= age >= 18 %>")?;
    init_project(root)?;
    let passes = tempfile::NamedTempFile::new()?;
    let configure = |mut cmd: Command, attempt: &str| {
        cmd.env_remove("GITHUB_RUN_ID")
            .env_remove("GITHUB_RUN_ATTEMPT")
            .env("RMT_RUN_ID", "123")
            .env("RMT_RUN_ATTEMPT", attempt)
            .env("PASSES", passes.path());
        cmd
    };
    for script in [
        r#"require "minitest/autorun"
require "simplecov"
SimpleCov.start do
  command_name "mini-1"
  coverage_dir "coverage/mini-1"
  enable_coverage :eval
  merging true
  parallel_tests false
  track_tests
  enable_coverage :branch
  formats :json
end
require "ruby_mutation_testing/minitest_baseline"
files = %w[test/age_test.rb]
RubyMutationTesting::MinitestBaseline.install(files: files, exclude_test: ["minitest:AgeTest#test_slow"])
files.each { |file| require File.expand_path(file) }"#,
        r#"require "simplecov"
require "ruby_mutation_testing/minitest_baseline"
RubyMutationTesting::MinitestBaseline.collate(["coverage/mini-1/.resultset.json"], expected: ["mini-1"]) do
  coverage_dir "coverage"
  track_tests
  enable_coverage :branch
  formats :json
end"#,
    ] {
        let output = configure(command(root, "ruby")?, "1")
            .args([
                "-Ilib",
                "-I",
                concat!(env!("CARGO_MANIFEST_DIR"), "/lib"),
                "-e",
                script,
            ])
            .output()?;
        ensure!(
            output.status.success(),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let baseline = "reports/original.json";
    let invoke = |args: &[&str], attempt: &str, reuse: &str| -> Result<()> {
        let mut cmd = configure(cli(root)?, attempt);
        cmd.env(
            "EXPECT_VIEWS",
            if args.contains(&"age.html.erb") {
                "1"
            } else {
                "0"
            },
        );
        let direct = args.starts_with(&["--ci-baseline"]);
        if !direct {
            cmd.args(["run", "--shard", "1/1"]);
        }
        let output = cmd
            .args([
                "--coverage-file",
                "coverage/coverage.json",
                "--coverage-manifest",
                "coverage/coverage-manifest.json",
                "--exclude-test",
                "minitest:AgeTest#test_slow",
                "--reporters",
                "progress-compact,json",
                "--concurrency",
                "1",
            ])
            .args(args)
            .output()?;
        let log = String::from_utf8_lossy(&output.stderr);
        ensure!(
            output.status.success() && log.contains(reuse),
            "{args:?} {log}"
        );
        if direct {
            for key in [
                "project_discovery_ms=",
                "setup_ms=",
                "ci_validation_ms=",
                "verification_ms=",
            ] {
                assert_eq!(log.matches(key).count(), 1, "{log}");
            }
            assert_eq!(log.contains("ci_discovery_ms="), attempt == "1", "{log}");
            assert_eq!(log.contains("original_ms="), attempt != "1", "{log}");
        }
        Ok(())
    };
    let prepare = [
        "--prepare-baseline",
        baseline,
        "--ci-baseline",
        "coverage/minitest-baseline.json",
    ];
    let outcomes = |attempt| -> Result<Vec<Value>> {
        invoke(&["--baseline-file", baseline], attempt, "reuse=shared")?;
        let report: Value = serde_json::from_slice(&fs::read(root.join(REPORT))?)?;
        let edits = report["files"][SOURCE]["mutants"]
            .as_array()
            .context("missing mutations")?;
        assert!(edits.iter().any(|m| m["status"] == "Killed"));
        Ok(edits
            .iter()
            .map(|m| serde_json::json!([m["id"], m["status"]]))
            .collect())
    };
    fs::write(passes.path(), "")?;
    invoke(&prepare, "1", "reuse=ci")?;
    assert_eq!(fs::read_to_string(passes.path())?, "");
    let saved: Value = serde_json::from_slice(&fs::read(root.join(baseline))?)?;
    let mut ids = saved["original"]["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    ids.sort_unstable();
    assert_eq!(
        ids,
        [
            "minitest:AgeTest#test_age_17",
            "minitest:AgeTest#test_age_18",
            "minitest:AgeTest#test_slow"
        ]
    );
    let imported = outcomes("1")?;
    let expected = baseline_results(root)?;
    fs::remove_file(root.join(baseline))?;
    invoke(&prepare[2..], "1", "reuse=ci")?;
    assert!(!root.join(baseline).exists());
    assert_eq!(baseline_results(root)?, expected);
    invoke(&prepare[2..], "2", "reuse=local reason=run")?;
    assert_eq!(baseline_results(root)?, expected);
    // Both generated tests share a definition line. Only fee also covers test_slow.
    for (line, reuse, count) in [
        ("lib/age.rb:8", "reuse=ci", 0),
        ("lib/age.rb:11", "reuse=local reason=selection", 2),
        ("age.html.erb", "reuse=local reason=view-coverage", 2),
    ] {
        fs::write(passes.path(), "")?;
        invoke(&[&prepare[..], &["--mutate", line]].concat(), "1", reuse)?;
        assert_eq!(fs::read_to_string(passes.path())?.lines().count(), count);
        fs::remove_file(root.join(baseline))?;
    }
    fs::write(passes.path(), "")?;
    invoke(&prepare, "2", "reuse=local")?;
    assert_eq!(fs::read_to_string(passes.path())?.lines().count(), 2);
    assert_eq!(imported, outcomes("2")?);
    Ok(())
}
