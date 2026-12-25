# Reuse a SimpleCov baseline

Start SimpleCov 1.3.2 in the normal CI job before loading application code. With RSpec, load RSpec Core first so SimpleCov can install its example hook. Configure the existing SimpleCov block with `track_tests` and `formats :json` (or `formats :html, :json`). For Ruby-only Rails runs, keep your existing coverage scope. Rails detection uses `config/application.rb` or `config/environment.rb`. Add `cover_views` to each worker when mutating ERB. It also compiles unrendered templates and can increase the number of measurable lines. Without it, ERB selections cannot reuse CI baseline results (`view-coverage`). Imported coverage still needs executable counters for selected templates. Use separate processes for parallel tests. Threaded suites share counters and cannot attribute hits to individual tests.

Pass the [public JSON report](https://github.com/simplecov-ruby/simplecov/blob/v1.3.2/docs/Formatters.md#json-schema-for-coveragejson) with `--coverage-file coverage/coverage.json`. Use a clean checkout of the exact tested commit, including the synthetic merge if CI used one. The command checks the report's Git commit against HEAD. A report alone cannot establish whether a single test job ran every intended test or had uncommitted changes. Publish artifacts only from successful jobs on clean checkouts. Untracked gems under the app’s `vendor/bundle/` are excluded from the import check. Tracked edits anywhere and untracked application code still invalidate the report.

## Minitest reporters

If you use [minitest-reporters](https://github.com/minitest-reporters/minitest-reporters), install it before `SimpleCov.start` in ordinary test runs. The mutation runner starts coverage before loading your helper. Skip the extra reporter inside its workers.

```ruby
unless ENV.key?("RMT_WORKER")
  require "minitest/reporters"
  Minitest::Reporters.use! # Keep your usual reporter arguments here.
end
```

Installing the reporter after SimpleCov has wrapped `Minitest::Test#run` can make the two hooks call each other recursively, copying coverage counters before any test completes. The runner rejects this cycle before running tests.

## Exclude slow tests

Keep the normal test job and its full SimpleCov report. In the mutation job, keep the same test files and declare exclusions to the runner. For example, to omit examples tagged `:slow` and one specific example, run the following.

```sh
bundle exec ruby-mutation-testing run --coverage-file coverage/coverage.json \
  --exclude-tag slow --exclude-test 'rspec:spec/orders_spec.rb[1:2]' --reporters json,html
```

Repeat either option as needed. RSpec tags match truthy metadata, including inherited tags. Use the exact IDs from the report, such as `minitest:AgeTest#test_slow`. In configuration, use the `exclude_tag` and `exclude_test` arrays. An exclusion only applies to a test the framework actually selects. Keep application filters and `--tests` consistent with the coverage job. Unexpected missing contexts still fail validation.

The test index distinguishes explicit exclusions (`excluded`) from framework skips (`skipped`). Neither counts toward completed mutation tests or appears in `coveredBy`. Edits left without eligible coverage remain visible as `NoCoverage` and count against the score. Run all shards with the same exclusions.

## Parallel CI

Give every shard a unique SimpleCov command name and an empty output directory. Collect each shard's `.resultset.json`, run `SimpleCov.collate` with JSON formatting on the same revision and keep the [test contexts](https://github.com/simplecov-ruby/simplecov/blob/v1.3.2/docs/Configuration.md#tracking-which-test-covers-each-line) enabled everywhere. Collating tracked and untracked results drops the map.

Supply `--coverage-manifest manifest.json` for merged reports. Derive `expected` from the CI matrix before tests run. Record each shard's actual command name, status, Git HEAD, runner and workflow run including retry attempt in its own job. Have the collector assemble those records and compute the lowercase SHA-256 of the final coverage.json bytes. For example, replace the placeholders in this two-shard manifest with your CI values.

```json
{
  "sha256": "<64 hex digits>",
  "run_id": "7219-1",
  "runner": "rspec",
  "expected": ["spec-1", "spec-2"],
  "shards": [
    {"command_name":"spec-1","status":"passed","commit":"<full SHA>","run_id":"7219-1","runner":"rspec"},
    {"command_name":"spec-2","status":"passed","commit":"<full SHA>","run_id":"7219-1","runner":"rspec"}
  ]
}
```

Use `minitest` for Minitest jobs. The manifest is required when SimpleCov lists multiple command names. Always pass it for sharded jobs, including when a missing shard could leave only one command in the report. A single remaining command is indistinguishable from a single-job run.

## Skip the original RSpec replay

A successful RSpec job can supply the original examples for a mutation run or a shared baseline. This is opt-in. Ordinary SimpleCov and JUnit files lack the startup counters. Use a clean checkout, equivalent fixtures, independent examples and the same run ID and attempt throughout, as described below. Set `RMT_BASELINE_CONFIG` to the same fingerprint of any additional application settings that affect behavior. Change it whenever those settings change.

Load this before application code in the test job only. Give each worker a unique SimpleCov command name and a new empty directory. The exporter observes the normal suite, including slow examples. Pass the same exclusions you will give the mutation command.

```ruby
require "rspec/core"
require "simplecov"
name = ENV.fetch("SPEC_WORKER")
SimpleCov.start do
  command_name name
  coverage_dir "coverage/#{name}"
  merging true
  parallel_tests false
  track_tests
  enable_coverage :branch
  formats :json
  # Add cover_views only when testing ERB mutations.
end
require "ruby_mutation_testing/rspec_baseline"
RubyMutationTesting::RSpecBaseline.install(exclude_tag: ["slow"])
```

Collect each worker's `.resultset.json`, `rspec-worker.json` receipt and `rspec-baseline.json` together. Include hidden files when uploading. Only collect successful jobs for this exact commit and attempt. Use a separate output directory from every worker. In a fresh process, pass every resultset and the expected command names from your CI matrix. For a single job use a one-element list.

```ruby
require "simplecov"
require "ruby_mutation_testing/rspec_baseline"
expected = %w[spec-1 spec-2]
paths = expected.map { |name| "coverage/#{name}/.resultset.json" }
RubyMutationTesting::RSpecBaseline.collate(paths, expected:) do
  coverage_dir "coverage"
  track_tests
  enable_coverage :branch
  formats :json
end
```

Transfer the three output files under `coverage/` to the mutation job. For one run, pass `--ci-baseline` directly. Include `--shard 1/1` when combining RSpec and Minitest reports. Omit it for standalone scoring and threshold enforcement.

```sh
bundle exec ruby-mutation-testing run --runner rspec --static ignore --exclude-tag slow \
  --coverage-file coverage/coverage.json --coverage-manifest coverage/coverage-manifest.json \
  --ci-baseline coverage/rspec-baseline.json --shard 1/1
```

The direct command uses one baseline workspace for CI discovery, local replay of that selection and the disabled switches. If startup activity or conflicting coverage requires widening the selection, the full suite reruns in a clean workspace. Mutations still run in isolated workers. For multiple shards, use `--prepare-baseline reports/original.json` in place of `--shard 1/1` above, then use `--baseline-file` as described below.

The baseline log reports project discovery and partitioning (`project_discovery_ms`), coverage import (`coverage_import_ms`), workspace and worker creation (`setup_ms`) and CI validation (`ci_validation_ms`). Validation includes `ci_discovery_ms` when Ruby enumerates tests. Local originals and disabled passes report `original_ms` and `verification_ms` separately when run. An expanded full-suite check adds `full_setup_ms` and `full_original_ms`.

The collector verifies worker membership, revision, attempt and resultset digests. A missing optional baseline leaves the normal coverage import available. A missing or invalid worker receipt stops collation. The runner checks the artifact digests, Ruby build, gem versions, configuration, exclusions and startup counters on mutation sources. RSpec dry-run discovery loads the suite without running examples and checks scoped IDs, locations and exclusions. Descriptions may differ because RSpec can generate them while an example runs. The serial deadline estimate includes each worker’s setup and group hooks. This can overestimate a shared boot.

`reuse=ci` skips the original execution. Custom runner plugins, Ruby arguments, a build command, a missing or incompatible export, or disagreeing startup counters produce `reuse=local` with a reason. Invalid coverage still fails. Use the normal shared-baseline command below for consumers. By default, they run the disabled switches and check every outcome. A change to startup line coverage on a mutation causes a fresh local pass. Use a local original if tests depend on execution order, the number of workers or side effects of excluded examples.

### Changed-line RSpec selections

With `--ci-baseline`, a selection can reuse the first examples from one CI worker in their original order. The file list must match that worker exactly. If CI ran A, B, C in order, A and B qualify. B and C must run locally because B might depend on A. The runner checks the selected IDs, locations and startup counters. The consumer still executes the disabled switches and falls back to a fresh original if the selected outcomes change.

The fallback reason identifies missing worker files (`worker-files`), an omitted earlier example or custom order (`order`), suite or group setup (`suite-hooks`, `context-hooks`), shared definitions (`shared-examples`) or missing hook and order information in older exports (`selection-metadata`). Reuse requires independent examples. Keep local baselines when helpers change behavior based on the filter or the total number of examples.

## Skip the original Minitest replay

Use the same clean checkout, SimpleCov settings, unique directories and run identity as above. Require `minitest/autorun` before starting SimpleCov and install the observer before loading any tests. Supply the exact files for this job. For example, after starting SimpleCov in a single job, run

```ruby
require "ruby_mutation_testing/minitest_baseline"
files = Dir["test/**/*_test.rb", "test/**/test_*.rb"].uniq.sort
RubyMutationTesting::MinitestBaseline.install(files:, exclude_test: ["minitest:AgeTest#test_slow"])
files.each { |file| require File.expand_path(file) }
```

For `bin/rails test`, put the installation call in `test_helper.rb` after the SimpleCov block. Let Rails require the files and omit the `files.each` line. Match the list to the job’s actual files and to the mutation command’s `--tests` patterns. The default patterns above include `test/test_helper.rb`. Run with `PARALLEL_WORKERS=1` in each job. Rails line filters disable export.

Collect each worker’s `.resultset.json`, `minitest-worker.json` and `minitest-baseline.json` together. Collate in a fresh process using the same require and `RubyMutationTesting::MinitestBaseline.collate` in the example above. Prepare with `--runner minitest --exclude-test 'minitest:AgeTest#test_slow' --ci-baseline coverage/minitest-baseline.json` alongside the same coverage and manifest paths. Use the same direct or shared workflow as RSpec. Omit the exclusion in both places if there are none.

Use one successful unfiltered serial run per job, with standard Minitest 6 method discovery and independent tests. Each listed file must be required. Parallel suites (including Rails process workers) cannot supply receipts. Excluded tests still execute in CI, so their side effects must not affect other tests. A changed-line filter can still reuse CI when it selects every configured file and every recorded test, including tests sharing a definition line. A missing file, omitted test or excluded first test requires a local original run. Use CI evidence only for jobs that completed successfully, including all exit hooks.

## Share the original baseline across mutation shards

If multiple shards run the same original tests, prepare that pass once on the unmodified checkout. Use the same runner, source and test selection, exclusions, settings, Ruby environment and imported per-test coverage in every job. In GitHub Actions the CLI uses `GITHUB_RUN_ID` and `GITHUB_RUN_ATTEMPT`. Elsewhere, export a unique `RMT_RUN_ID` and `RMT_RUN_ATTEMPT` for the pipeline and change the attempt on every retry.

```sh
bundle exec ruby-mutation-testing run --runner rspec --static ignore \
  --coverage-file coverage/coverage.json --prepare-baseline reports/original.json
```

Transfer that file as a trusted artifact to each shard in the same attempt. For `--ids-file` shards, keep generated lists under `reports/` or outside the checkout. Lists in the project inputs must be present and unchanged from preparation through consumption. Use a new file under `reports/`, `tmp/` or outside the checkout. By default, preparation runs only the original selection. It saves test identities, outcomes and timings plus startup coverage. Treat it like the test report. The checksum detects accidental changes and cannot establish who produced the file.

```sh
bundle exec ruby-mutation-testing run --runner rspec --static ignore \
  --coverage-file coverage/coverage.json --baseline-file reports/original.json \
  --shard "$INDEX/8" --output "reports/shard-$INDEX"
```

By default, each shard validates coverage, prepares its own workspace, verifies its own disabled switches and compares test outcomes. For a mutation running the entire shared selection, the shard applies `--timeout-factor` and `--timeout-ms` to the slower of the shared original and its own successful instrumented pass. This gives busy shards a fixed deadline that reflects local load. Subsets and `--example-timeout-ms auto` still use the original timings. If coverage selects different tests or the process environment differs, the shard runs its own original pass. This includes per-job variables such as temporary paths or database URLs. For reproducible jobs, pass the same explicit environment to the CLI in isolated containers. Keep separate databases and caches for all concurrent jobs and workers.

### Run a fresh original pass in parallel

Give preparation `--baseline-workers 8` to use up to eight isolated Ruby processes when a verified CI export is unavailable. This works for RSpec and Minitest. The default is one. This option belongs on `--prepare-baseline` only. It is independent of `--concurrency`, so mutation shards can still use one worker each.

The runner discovers the selected tests without running their bodies. It balances rerun files by eligible example count. Each worker loads the same setup files and runs only its assigned IDs. A failed worker stops preparation. Inconsistent startup counters, plugins, a fixed database without a verified slot, or fewer than two eligible files keep the serial path. By default, consuming shards run their own disabled-switch checks. Use this with independent tests, equivalent fixtures and suite hooks that are safe to run in each process.

For [parallel_tests](https://github.com/grosser/parallel_tests), name each CI worker in the SimpleCov example above with `name = "spec-#{ENV.fetch("TEST_ENV_NUMBER").then { it.empty? ? 1 : it }}"`. Set SimpleCov's `parallel_tests false` to keep each process's own resultset and let the separate collection step merge them. Run the existing `parallel_rspec` job as usual.

For local preparation, the following example uses the gem's default numbering. Provision `shop_test`, `shop_test2` through `shop_test8` before running it. Supply the first slot's actual values to the CLI. Each child gets its own slot and the actual worker count in `PARALLEL_TEST_GROUPS`.

```sh
TEST_ENV_NUMBER='' DATABASE_URL=postgresql://localhost/shop_test \
  bundle exec ruby-mutation-testing run --runner rspec --static ignore --exclude-tag slow \
    --coverage-file coverage/coverage.json --coverage-manifest coverage/coverage-manifest.json \
    --ci-baseline coverage/rspec-baseline.json --prepare-baseline reports/original.json \
    --shard 1/8 --baseline-workers 8 --concurrency 1 \
    --baseline-resource 'TEST_ENV_NUMBER={parallel_tests}' \
    --baseline-resource 'DATABASE_URL=postgresql://localhost/shop_test{parallel_tests}'
```

If the test primary in `config/database.yml` uses `shop_test<%= ENV["TEST_ENV_NUMBER"] %>`, omit both `DATABASE_URL` entries above and keep `--baseline-resource 'TEST_ENV_NUMBER={parallel_tests}'`. No RMT database URLs are required. Preparation checks the resolved Rails connections for every worker slot, including replicas and connections marked `database_tasks: false`. The first two suffixes are `''` and `2`, giving `shop_test` and `shop_test2`.

If the named connection `catalog` points to a separate PostgreSQL test fixture shared across workers, add `--shared-read-only catalog`. The usual read-only safeguards still apply. Preparation falls back to one worker if writable databases overlap or the configuration cannot establish isolation. A failed read-only check or a connection that differs from the verified configuration at runtime aborts preparation.

For `--first-is-1`, use `TEST_ENV_NUMBER={shard}` and a database template such as `shop_test_{shard}` with numbered slots starting at 1. Keep the same templates on the consumers. Each numbered resource limits preparation to the shard count. Keep queues and caches isolated as described below. When using `RMT_DATABASE_URL` and named connections, provision the preparation slot's worker databases for IDs 0 through the chosen limit. The usual `{worker}` substitution and read-only guards still apply.

### Share the disabled switch check

For numbered shards, add `--share-instrumentation` to preparation and every consumer. Preparation checks the disabled switches for the entire mutation plan once. Each shard regenerates that plan locally, verifies its fingerprint and runs only its assigned mutations. Trust the producer and artifact as you would the original baseline. The fingerprint verifies compatibility. It cannot identify the producer.

Use this only when the full configured suite runs and test outcomes and coverage are independent of worker IDs, resource values and execution order. Give each worker equivalent fixtures and isolated resources. For a suite without external resources, run preparation first, then distribute the file to both jobs in the same attempt.

```sh
run_shared() {
  bundle exec ruby-mutation-testing run --runner rspec --static ignore \
    --coverage-file coverage/coverage.json --share-instrumentation "$@"
}
run_shared --shard 1/2 --baseline-workers 2 --prepare-baseline reports/shared.json
run_shared --shard 1/2 --baseline-file reports/shared.json --output reports/shard-1
run_shared --shard 2/2 --baseline-file reports/shared.json --output reports/shard-2
```

`--baseline-workers` limits each preparation pass. Look for `instrumentation=verified` during preparation and `instrumentation=shared` on consumers. A narrowed selection, PR filtering, plugins, extra Ruby arguments, checkers, build commands or unverified database isolation prevent sharing. A syntax or startup mismatch during preparation or a different switch plan on a shard also leaves the disabled check local. Look for `instrumentation=local` and its reason. Failed tests and invalid artifacts still stop the run.

Full-suite deadlines use the slower of the original and disabled passes, summing worker times for parallel passes. Shared timings cannot account for contention on a busy shard. Omit `--share-instrumentation` to measure the disabled pass locally if full-suite mutations time out under load.

### Isolate resources on one machine

For numbered shards, declare the same resource templates on preparation and consumption. The CLI checks the parent environment. Parallel preparation sets the corresponding slots in child processes. By default, preparation uses slot `0` and shard `I/N` uses slot `I`. For example, provision the corresponding Redis databases before running the following commands.

```sh
run_slot() {
  slot=$1
  shift
  TEST_ENV_NUMBER="$slot" REDIS_URL="redis://127.0.0.1:6379/$slot" CACHE_NAMESPACE="test_$slot" \
    bundle exec ruby-mutation-testing run --runner rspec --static ignore \
      --coverage-file coverage/coverage.json --reporters progress-compact,json \
      --baseline-resource 'TEST_ENV_NUMBER={shard}' \
      --baseline-resource 'REDIS_URL=redis://127.0.0.1:6379/{shard}' \
      --baseline-resource 'CACHE_NAMESPACE=test_{shard}' "$@"
}
run_slot 0 --prepare-baseline reports/original.json
run_slot "$INDEX" --baseline-file reports/original.json --shard "$INDEX/8" --output "reports/shard-$INDEX"
```

The basic templates use one `{shard}`. Supported names include `TEST_ENV_NUMBER`, `REDIS_DB`, `VALKEY_DB`, Redis and Valkey URLs with a numeric database path, `TMPDIR`, and names ending in `_NAMESPACE`, `_TMPDIR`, `_TMP_DIR`, `_CACHE_DIR` or `_STORAGE_ROOT`. For database URLs, put the shard number last in every database name, preceded by `_`, `-` or `.`. For example, use `RMT_DATABASE_URL=postgresql://localhost/store_test_{worker}_{shard}`. A trailing `.sqlite3` extension is allowed. This keeps shard and worker numbers distinct across named connections. Retain the normal worker isolation and read-only database requirements. Templates verify the assigned resource names. Ensure every slot has equivalent fixtures.

Wrong slots, changed endpoints and altered templates fail. Other environment differences trigger a local run. Compact output prints `reuse=shared`, `reuse=local reason=selection` or `reuse=local reason=environment`.

For `parallel_tests`, prepare with `--shard 1/N` **before** starting any workers. Preparation uses the first resource slot, covers the entire mutation plan and records the shard count. Reuse that slot only if the original pass leaves equivalent fixtures. For example, with 64 shards and two Redis services on one server, use the following function with the same run ID and attempt throughout.

```sh
run_numbered() {
  slot=$1
  shift
  number=$slot
  if [ "$slot" = 1 ]; then number=''; fi
  TEST_ENV_NUMBER="$number" S3_BUCKET="local-test-$slot" \
    QUEUE_REDIS_URL="redis://127.0.0.1:6379/$((slot + 1))" \
    CACHE_REDIS_URL="redis://127.0.0.1:6379/$((slot + 65))" \
    bundle exec ruby-mutation-testing run --runner rspec --static ignore \
      --coverage-file coverage/coverage.json --shard "$slot/64" \
      --baseline-resource 'TEST_ENV_NUMBER={parallel_tests}' \
      --baseline-resource 'QUEUE_REDIS_URL=redis://127.0.0.1:6379/{shard+1}' \
      --baseline-resource 'CACHE_REDIS_URL=redis://127.0.0.1:6379/{shard+65}' \
      --baseline-resource 'S3_BUCKET=local-test-{shard}' "$@"
}
run_numbered 1 --prepare-baseline reports/original.json
# Run once in each job with INDEX from 1 to 64.
run_numbered "$INDEX" --baseline-file reports/original.json --output "reports/shard-$INDEX"
```

Set `TEST_ENV_NUMBER` to the empty string for slot 1 and to the slot number thereafter. The Redis ranges here are 2–65 and 66–129. Use nonnegative offsets and provision enough databases. Numbered preparation is required for offsets or multiple Redis resources. The CLI rejects overlaps across all declared Redis and Valkey ranges because endpoints can alias the same server.

For Rails apps that use `SIDEKIQ_URL` and `AWS_BUCKET`, substitute those names for `QUEUE_REDIS_URL` and `S3_BUCKET` in both the environment and the templates. The same validation applies.

Use dedicated disposable buckets on your local test object store. Bucket templates must include a `test` component separated by hyphens, use lowercase letters, digits and hyphens, and end in `-{shard}`. The CLI verifies names only. It does not create resources or verify the object store endpoint.

### Keep the CI environment consistent

GitHub Actions gives each job and step distinct variables, including `GITHUB_JOB` and `GITHUB_ENV`. A project that only needs Ruby and the basic shell environment can use this wrapper for both preparation and consumption. Include all other variables required by your application and toolchain, especially database isolation settings.

```sh
run_mutation_job() {
  env -i PATH="$PATH" HOME="$HOME" CI=true \
    GITHUB_RUN_ID="$GITHUB_RUN_ID" GITHUB_RUN_ATTEMPT="$GITHUB_RUN_ATTEMPT" \
    bundle exec ruby-mutation-testing run "$@"
}
```

To [balance numbered jobs by estimated test cost](reporting.md#split-one-run-across-ci-jobs), add `--shard-strategy cost` to each `--baseline-file` command. Preparation and slot validation stay the same.

A different commit, run, attempt, runtime, source or test inputs, exclusions, mutation plan, coverage file or manifest invalidates the artifact. Use a separate preparation for each runner and repeat it after any such change. Only imported per-test runs in temporary workspaces support sharing. ID-list shards also accept `--baseline-file`. Independent runs and [merging](reporting.md#split-one-run-across-ci-jobs) require no changes.

## Selection semantics

The runner includes all tests sharing a definition location. A positive line count with no attributed test may come from application boot or suite setup. A missing file, ignored line or non-executable line does not establish zero hits. MRI can execute a multiline array element without assigning it a line counter. When a selected Ruby expression has only `null` counters, both baselines run the full configured suite so imported locations cannot hide a group hook. In `per-test` mode with a temporary copy, the same check applies to positional and keyword defaults on the `def` line. MRI counts the declaration even when every caller supplies the argument. The disabled baseline counts visits to each of these switches. The runner uses the exact test IDs only when their counts account for every hit in SimpleCov’s branch report. A child thread can contribute hits to an example when it inherits the example's probe context, starts during the example and finishes before the example ends. Overlapping examples, visits from pre-existing workers or threads still running at the end of an example, and visits outside a test such as a suite hook keep the full configured selection and omit `coveredBy`. A visit in a forked or separately launched Ruby process also requires the full selection, using a fresh edit. For these fallbacks the JSON mutation's `coverageReason` distinguishes visits outside the runner process from incomplete test attribution. A measured zero with no such visit remains uncovered.

If a temporary copy cannot fit a switch around a Ruby expression such as a multiline array ending in `].min`, the runner tests just that mutation in a fresh process against the full configured suite. In per-test mode its report omits `coveredBy` and sets `coverageReason` to `No safe expression probe could be installed`. Other mutations in the same file keep their selections. A missing result from an installed probe still fails, as does an unverified counter in `--in-place` mode. By default, missing files and explicitly ignored lines still fail when no executable data covers the mutation.

In a string continued across lines with a backslash, a fragment may lack its own counter. The disabled baseline measures the whole string once for all such fragments. It narrows the selection only when every entry belongs to a known test and each test completed the same number of evaluations it started. An exception, early return or unattributed visit keeps the full suite. The runner still edits each fragment separately in a fresh process.

On a large suite, set `--counterless-coverage enclosing` (or `"counterless_coverage": "enclosing"` in configuration) to avoid running every test when one changed expression has only `null` counters. With imported per-test coverage, the runner then uses the tests that reached the start of the enclosing statement, or an earlier statement in the same method or block. Any test that evaluates the expression must have reached that line first. The disabled baseline still measures which of those tests evaluate it. The full suite still runs when no such line has a counter, when its hits came from boot or suite setup, or when the runner cannot tell which line Ruby evaluates first.

The default is `full` because SimpleCov can credit a `before(:context)` or `before(:suite)` visit to an unrelated example. The enclosing selection can then miss a test, so a mutation reported as `Survived` or `NoCoverage` may be caught by the full suite. A kill is always conclusive. The JSON mutation's `coverageReason` is `Tests selected from the enclosing statement` unless a more specific reason applies.

Use `--ignored-coverage fallback` (or `"ignored_coverage": "fallback"` in configuration) to test sites for which SimpleCov reports `"ignored"` and no numeric counter, for example inside a `# simplecov:disable` block. The default is `strict`. For local and imported reports the runner verifies file contexts against the full configured baseline. It runs every test in the covering test files for those mutations, widening to the configured suite if the file has no usable contexts or any identity cannot be verified. If the candidate tests pass, the runner checks the full suite before reporting a survivor. With `--no-bail` it uses the full suite immediately for these sites. Other mutations retain their usual selection. The info log reports the number of sites that needed fallback. Report validation and zero-hit checks still apply.

In a temporary copy, the runner can narrow a shared Ruby line such as `flag ? 42 : 17` to the tests that evaluated a particular arm. This also applies to single-line short-circuit expressions. Local and imported per-test maps use the disabled switches and a SimpleCov formatter that records branch columns. Every visit must match a known test before narrowing. An unavailable switch or incomplete count keeps the line selection. Conflicting test identities or an observed visit outside the runner require the full suite. The runner loads the original candidate spec files for suite hooks, keeps groups with context hooks, and confirms apparent survivors against the original line selection to catch assertions on cached values. `--no-bail` retains the line selection to find all failures. As with per-test selection generally, examples must set up their own state.

### Try faster tests first

Add `--fast-first` or set `"fast_first": true` in the configuration. For fail-fast mutations with verified timings, RSpec orders sibling groups by their fastest selected example and sibling examples by baseline duration. Ties keep their original order. The same selection and group hooks apply in fresh and preloaded workers. A survivor still requires the entire selection to pass.

Minitest 6 sorts the selected methods inside each standard serial test class using its default random order to break ties. It preserves class order, explicit alphabetical order, custom selection or dispatch, and parallel execution. Minitest 5 keeps its usual order.

The default leaves suite order unchanged. Baselines, `--no-bail` and RSpec random or custom orders retain their normal ordering. Use fast-first with independent tests.

## Linux preload workers

The CLI starts each preloader in a private process group as a Linux child subreaper. It needs access to its own `/proc/self/task/<pid>/children`. Applications with pre-existing child processes or unexpected background threads use fresh processes in automatic mode. After each job, the worker terminates and waits for any descendants left behind before accepting the next mutation. The supervisor kills the entire worker process group on timeout or cancellation. Keep spawned processes in the worker group so cancellation reaches them.

## Boot-time coverage

Immediately before the first Minitest test or RSpec example, the runner snapshots SimpleCov's active counters without resetting them. The local `startup.json` records positive line numbers and entered branches by source path. This lets the engine distinguish a method called during boot and again by tests from one called only by tests. With `--coverage-file`, the original and instrumented baselines reuse the imported test map. Both runs still collect startup and branch counters and must agree on test IDs and outcomes. Neither takes per-example coverage snapshots. Without an import, the runner collects the test map locally.

## Shared RSpec examples

When an imported definition location falls outside the configured spec files, the runner uses RSpec dry-run discovery to find every matching scoped example ID. Discovery loads all configured spec files, including their top-level code, but skips example bodies. The baseline runs the matching IDs from each consuming file. If discovery fails, a location is missing or a rerun file is outside the configured set, the runner uses the full baseline. The usual coverage checks still reject unresolved contexts.
