# Ruby Mutation Testing

Would your tests notice if `age >= 18` became `age > 18`? Ruby Mutation Testing finds expressions with [Prism](https://docs.rs/ruby-prism/), changes one at a time, then runs your Minitest tests or RSpec examples. Rust and [Tokio](https://docs.rs/tokio/) manage the workers. The tool runs Ruby code in real Ruby processes.

Targets MRI 4.0+, Rails 8.1+ and ERB. Native gems cover Linux x86-64 and arm64 with glibc or musl, plus Apple Silicon macOS. No JavaScript runtime is required.

[Builds and gem artifacts](https://github.com/yknx4/ruby-mutation-testing/actions/workflows/publish.yml) · [Tracked work](https://github.com/yknx4/ruby-mutation-testing/milestones) · [Feature map](docs/parity.md)

## Get started

Add [ruby-mutation-testing](https://rubygems.org/gems/ruby-mutation-testing) to the test group in your Gemfile alongside your existing test framework.

```ruby
group :test do
  gem "ruby-mutation-testing", "0.2.24", require: false
  gem "simplecov", "~> 1.3", require: false
end
```

Run `bundle install` from the project root. Keep other platforms in your lockfile, including Intel macOS (`bundle lock --add-platform x86_64-darwin`). Bundler can select the portable `ruby` gem on those hosts. It includes the Ruby coverage collector. Running mutations requires a native gem on a supported host. Check `bundle config get force_ruby_platform` if a supported host installs the portable gem.

For offline installs, verify the downloaded artifacts with `shasum -a 256 -c *.sha256`. Install the matching native gem and the portable gem for mixed lockfiles with `gem install --local --no-document ruby-mutation-testing-*.gem` before `bundle install --local`.

Use a disposable test database and test-only credentials. Tests, Rails initializers, plugins, build commands and checkers execute project code with the caller's permissions. The working copy isolates source edits, not network or service access.

```sh
bundle exec ruby-mutation-testing init --runner minitest
bundle exec ruby-mutation-testing discover --mutate lib/age.rb
bundle exec ruby-mutation-testing run --mutate lib/age.rb --static ignore
```

Use `--runner rspec` for RSpec. With both test trees present, select one runner per invocation. Use [`combine`](docs/reporting.md#combine-rspec-and-minitest) to score both runners together, counting each mutation once. Initialization creates `.ruby-mutation.json` and refuses to overwrite it. Use `--config PATH` for a different JSON file. Explicit CLI values replace matching configuration entries.

An example with an RSpec suite and two workers follows.

```json
{
  "version": 1,
  "runner": "rspec",
  "mutate": ["app/**/*.rb", "app/views/**/*.erb", "!app/generated/**"],
  "tests": ["spec/**/*_spec.rb"],
  "static": "ignore",
  "coverage": "per-test",
  "concurrency": 2,
  "reporters": ["clear-text", "progress", "html", "json"]
}
```

Look at `reports/mutation/mutation.html`. **Killed** means a test failed after the edit. **Survived** means the relevant tests still passed. **NoCoverage** means the baseline found no execution. In the example above, add a test at exactly 18 if the boundary change survives. See [all reporters and scoring](docs/reporting.md).

## Pull requests and CI

Run the normal tests on the exact commit being evaluated. Enable SimpleCov's `track_tests` and JSON output before loading application files. Preserve the merged report and shard manifest when the job runs in parallel. [Coverage setup](docs/coverage.md) explains the required fields and examples.

```sh
bundle exec ruby-mutation-testing run --runner rspec --pr origin/main \
  --coverage-file coverage/coverage.json --static ignore \
  --incremental --reporters clear-text,json,html
```

- Fetch the comparison base and sufficient history for a merge base. The CLI checks tracked changes between the merge base and HEAD. It rejects dirty tracked files. For a push, use the previous commit SHA as the base, for example `--pr "$BEFORE_SHA"`.
- By default, `--diff-scope lines` selects mutations overlapping changed lines. Add `--diff-scope files` to `--pr BASE` (or set `"diff_scope": "files"` in JSON) to include untouched methods in changed files. Added files and rename destinations count, including pure renames. Deleted files do not. Source globs, exclusions and ranges still apply. If file mode selects no mutations, a normal run writes local reports and exits successfully without running tests, enforcing a threshold or uploading to the dashboard.
- Imported coverage narrows the unmodified baseline to relevant test definitions when possible. A missing report, stale commit, unresolved test map or inconsistent shard evidence stops the run. Without an import the tool captures SimpleCov itself. Avoid a second unconditional `SimpleCov.start` in your test helper.
- The default is **report only**. Add `--threshold 80` to require 80% on the selected mutations. Add [a changed-line minimum](docs/reporting.md#check-changed-lines-separately) with `--changed-threshold 75` on a `--pr` run, or use `--changed-base origin/main --changed-threshold 75` on a full run. An unmet threshold returns 1. Invalid input, failing original tests and broken workers return 2. A normal report returns 0.
- `--incremental` journals completed results under `reports/mutation`. Persist the snapshot and journal across jobs in a trusted cache. A repeat still checks the baseline. Edits to code, helpers, test dependencies or run settings invalidate affected evidence conservatively. Scoped runs write a separate partial `project.json`. Only the selected mutations count toward the threshold. Use `--force` to rerun the selection.
- Avoid publishing source-bearing reports or dashboard credentials from untrusted checkouts. The [reporting guide](docs/reporting.md) explains score-only uploads.

When shards need the same original test selection, [prepare a shared baseline](docs/coverage.md#share-the-original-baseline-across-mutation-shards) once per CI attempt. To distribute mutations across CI jobs, use [numbered shards or ID lists](docs/reporting.md#split-one-run-across-ci-jobs) and apply thresholds with `merge`.

## Control scope and execution

| Need | Option or behavior |
| --- | --- |
| Inspect the run | `discover` emits JSON. `run --dry-run-only` validates the baseline without a score. |
| Pick sources | Defaults include Ruby under lib and app, routes, initializers and ERB under app/views. Repeat `--mutate` for ordered globs, directories or ranges. `lib/age.rb:4:2-6:8` uses one-based lines and inclusive zero-based UTF-16 columns. Reports use one-based, end-exclusive positions. |
| Pick tests | Set `--tests` independently. Defaults include `test/**/*_test.rb`, `test/**/test_*.rb` or `spec/**/*_spec.rb`. |
| Omit tests | Repeat `--exclude-tag slow` for RSpec metadata or `--exclude-test 'minitest:AgeTest#test_slow'` for an exact Minitest or RSpec ID. [Exclusions and coverage](docs/coverage.md#exclude-slow-tests) |
| Suppress changes | `--exclude` filters operator IDs. `--ignore` removes files from the working copy. Use [Ruby comment directives](docs/catalog.md) to keep local suppression reasons. |
| Handle load-time changes | Explicitly set `--static run` for fresh processes or `--static ignore` to report them as ignored. No default decision is made when these sites occur. |
| Change coverage | `per-test` requires attribution. Explicit `all` skips proven uncovered sites and uses the suite elsewhere. Explicit `off` runs selected tests without SimpleCov evidence. |
| Bound execution | Use `--concurrency 4` or `--concurrency 50%`. A single worker runs on the CLI main thread. Parallel runs default to at most one Tokio thread per worker or available CPU, whichever is fewer. `TOKIO_WORKER_THREADS` overrides this parallel default. Set `--baseline-timeout` in seconds. Mutant limits use `--timeout-ms` plus `--timeout-factor` times the original duration. `--no-bail` collects all killers. For fail-fast mutations, `--fast-first` uses baseline timings to try faster RSpec groups and examples or Minitest 6 methods first. |
| Debug | Use `--verbose`, `--log-file FILE --file-log-level trace`, `--keep-temp`, or `--preload off`. For raw stdout and stderr from all Ruby test workers, pass `--runner-log /tmp/my-run.log` on the command line. Choose a new file in an existing directory outside the project. This owner-only log can contain secrets. Keep it out of uploaded artifacts and delete it after debugging. |
| Check code | `--build-command` prepares the copy. Repeat `--checker` with project commands. Exit 0 is clean, 1 emits stable line diagnostics, other failures abort. New diagnostics become CompileError. |
| Extend | [Ruby plugins](docs/plugins.md) support ignore, checker, runner and reporter hooks. |

With per-test coverage, `--selected-timeout-floor-ms 2000` lets a subset of tests use a shorter timeout. The runner applies the usual factor and grace to the selected tests’ baseline time plus measured process and setup overhead. It keeps unmeasured time and rounding uncertainty in that overhead. The result is at least 2000 ms, capped at the original suite timeout. Full-suite confirmations, unknown selections and inconsistent timings keep the suite timeout. Omit the flag to give subsets the original suite timeout. When reusing a shared baseline, only attempts running all eligible tests can use a [longer deadline based on the shard’s instrumented pass](docs/coverage.md#share-the-original-baseline-across-mutation-shards).

Independently, `--example-timeout-ms 450` gives each mutation example its own 450 ms limit. Use `--example-timeout-ms auto` for 1.5 times the duration of the slowest example in the successful baseline plus 5000 ms. The native worker supervisor checks the active example about every 5 ms, resets at each start and disarms between examples. It stops the process group on expiry and reports `Timeout` with the example ID in `statusReason`. The outer mutation timeout still covers startup, teardown and the whole batch. This guard is off by default.

With `progress`, `progress-append-only` or `--verbose`, stderr shows each baseline phase, shard, elapsed time and completed tests every 10 seconds. Numbered shards write one line per mutation, such as `shard 2/4 [3/10] Killed lib/age.rb`, so each counter belongs to a specific shard even in a shared CI log. The selected count stays `?` until known. Full-suite fallbacks explain why imported coverage could not narrow the run. On timeout, look for the last RSpec scoped ID or Minitest source location when available. Generated test names can contain arguments, so progress omits them.

For many shards, use `--reporters progress-compact,json --progress-interval 60`. Each shard writes one heartbeat per interval (default 60 seconds) with elapsed time, counts by status and baseline or worker activity. The oldest active mutation shows its location and whether the full suite is confirming a survivor. Timeouts, compile errors and runner errors print immediately. The final summary includes ignored and uncovered totals, and JSON retains every result.

Use `--verbose` to see up to eight blocking thread names or Ruby source basenames for unnamed threads. The execution summary counts each mutation once by its final attempt, including fresh retries. Baseline runs, cached results and mutations rejected before the runner starts are excluded.

The Linux fast path verifies disabled switches in the original suite before activating one in each fork. Static edits, unsupported expressions, macOS and unsafe preload conditions use fresh processes. Use `--max-worker-reuse` to recycle the preloader. The baseline uses worker 0. Each mutation worker has its own `RMT_WORKER`. With a database configuration the default is serial. To enable parallel databases, provision disposable test databases and set a URL such as `RMT_DATABASE_URL='postgresql://localhost/store_test_{worker}'`. Isolate queues, caches and other external resources in the test setup too.

For Rails apps with multiple databases, set a template for each `test` configuration in `database.yml`, including replicas. Use `RMT_DATABASE_URL` for `primary` and uppercase the other configuration names. Use lowercase names starting with a letter and containing only letters, digits and underscores. Names equal to `rmt` or starting with `rmt_` are reserved. For example, with `connects_to database: { writing: :catalog, reading: :catalog_replica }`, set

```sh
export RMT_DATABASE_URL='postgresql://localhost/store_test_{worker}'
export RMT_CATALOG_DATABASE_URL='postgresql://localhost/catalog_test_{worker}'
export RMT_CATALOG_REPLICA_DATABASE_URL='postgresql://localhost/catalog_replica_test_{worker}'
```

The CLI sets Rails' `DATABASE_URL`, `CATALOG_DATABASE_URL` and `CATALOG_REPLICA_DATABASE_URL` before boot. Provision disjoint databases for worker 0 and each mutation worker. Replicas may share their own worker’s database. The CLI rejects overlapping database names (SQLite filenames) across workers, ignoring case, hosts, directories, credentials and query options. When named templates are present, the runner rejects unrecognized configurations and checks each resolved endpoint against its own template before creating the pool. An explicit `url:` in `database.yml` must resolve to the same endpoint.

To share a large, immutable PostgreSQL test fixture across workers, opt in by Rails configuration name. One run then performs the baseline checks once for all workers. List every shared alias, including replicas.

```sh
export RMT_DATABASE_URL='postgresql://localhost/store_test_{worker}'
export RMT_CATALOG_DATABASE_URL='postgresql://reader@localhost/catalog_test'
export RMT_CATALOG_REPLICA_DATABASE_URL="$RMT_CATALOG_DATABASE_URL"
bundle exec ruby-mutation-testing run --concurrency 2 --shared-read-only catalog,catalog_replica
```

Keep the primary and every writable connection on separate worker databases. Give each shared URL an explicit login and a fixed test database name disjoint from every worker. Use a dedicated PostgreSQL login with only CONNECT, schema USAGE and SELECT on the fixture tables. Set `default_transaction_read_only = on` for that login in the test database. Remove schema CREATE grants to PUBLIC. Give the login no role memberships, ownership, elevated role attributes, sequence or large-object write privileges or access to security-definer functions.

The runner checks the resolved Rails endpoint and username before creating the pool. On each Active Record connection and reconnect, it checks the server's database and login, read-only transaction mode and [effective privileges](https://www.postgresql.org/docs/current/functions-info.html#FUNCTIONS-INFO-ACCESS-TABLE). A failed check blocks that connection. Discovery only validates configuration. Keep grants and pool routing stable during a run. This check covers Active Record connections to the fixture tables, leaving direct database clients and external services under your test setup's control.

Prefer the default temporary copy. An explicit `--in-place` run uses one worker and journals source before each edit. After a hard crash run `ruby-mutation-testing recover` from the same project. Concurrent edits stop automatic recovery. Compare the original stored in `.ruby-mutation-recovery.json` with the live file before resolving such a conflict.

## Other entry points

```ruby
require "ruby_mutation_testing"
exit RubyMutationTesting.run("run", "--runner", "rspec", "--static", "ignore")
```

In a Rakefile, `require "ruby_mutation_testing/tasks"` adds `mutation:init`, `mutation:discover` and `mutation:run`. Run `bundle exec rake 'mutation:run[--runner,rspec,--static,ignore]'`. Editors can launch `ruby-mutation-testing serve stdio` or `serve socket --port 0` for the loopback Mutation Server Protocol. The socket port goes to stderr. Supply default run settings after `--`.

## Build, verify and recover

From this repository use Ruby 4, current stable Rust, Cargo and a C toolchain. Install the test gems listed in [script/ci.sh](script/ci.sh). Build the native binary and package for the host.

```sh
cargo build --release --locked
ruby script/package.rb
ruby test/package.rb
RMT_CROSS_TARGET=ruby ruby script/package.rb
ruby test/portable_package.rb
RMT_CLI="$PWD/target/release/ruby-mutation-testing" ruby script/dogfood.rb
```

Rust unit tests live alongside the code in [src/](src/). [tests/cli.rs](tests/cli.rs) and [tests/editor.rs](tests/editor.rs) exercise the native executable. Ruby tests live in [test/](test/). To run just the numbered-worker regression, use

```sh
cargo test --locked --test cli numbered_workers_keep_local_and_imported_coverage
```

PRs run Rust and Ruby tests on Linux, plus strict RuboCop, rustfmt and Clippy. Pushes to `main` also run the tests on Apple Silicon. Linux reuses the test executable to mutation-test the project’s Ruby code. CI caches Cargo dependencies and installed gems.

Only pushes to `main` time the [Rails PR workload](script/benchmark.rb). If either runner’s median reaches 120 seconds, CI opens a [benchmark issue](https://github.com/yknx4/ruby-mutation-testing/labels/benchmark) or adds the measurements to the open one. Close the issue after verifying the fix. Open issues labeled `benchmark` block RubyGems publication. Tags and release dispatches skip the benchmark.

For the first release, register `.github/workflows/publish.yml` as `publish.yml` with [RubyGems Trusted Publishing](https://guides.rubygems.org/trusted-publishing/). Set the repository Actions variable `RUBYGEMS_OWNER` to the numeric account ID shown on the pending publisher page. The publish job uses the `rubygems.org` environment.

### Publish a release

On an Apple Silicon Mac, check out the clean release tag and authenticate the GitHub CLI. Use Ruby 4 with the package test dependencies from `script/ci.sh`, including `json_schemer`.

```sh
TAG=v0.2.24
gh workflow run darwin-trial.yml --ref "$TAG" -f builder=ubuntu-24.04-arm
# Once the run succeeds, use its numeric run ID.
script/verify-darwin.sh "$RUN_ID"
```

The candidate workflow builds the arm64 gem with Zig on Linux ARM64. Intel macOS is an optional builder. The local script checks the candidate against the tag, verifies its checksum and runs the installation and CLI tests on this Mac. After success, run the printed publication command. It passes the verified run ID and SHA-256 to `publish.yml`.

The release workflow imports the exact verified gem and builds the four Linux gems and the portable Ruby gem. It checks all six checksums, the Ruby self-test and the open benchmark issue gate before requesting RubyGems credentials. If a release fails, verify that no platform was published before retrying. Reconcile any partial publication first.

To roll back, pin the last working gem version and restore its lockfile. Remove the mutation job if this is your first trial.

## License

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE), identified by `LicenseRef-MITNC-1.0`. Read the exclusion and redistribution terms before using or redistributing the gem.
