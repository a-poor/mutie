# Languages and test runners

[Documentation index](README.md) · [Project overview](../README.md)

## At a glance

| Language / runner | Toolchain | Starting point |
| --- | --- | --- |
| Go / go test | Go 1.24+ | One module; multiple packages are supported. |
| Rust / Cargo | Rust/Cargo; see the [validated scope](../SUPPORT.md#rust--cargo) | Ordinary packages and workspaces with standard tests. |
| JS/TS / Vitest | Vitest 1.0 or later and the Node your project uses | Projects and monorepos with installed dependencies. |
| JS/TS / Node | Node 24.22.0 | One ESM package; the composed JavaScript scope below also admits owned dependencies. |
| JS/TS / Bun | Bun 1.3.11+af24e281e or 1.4.4+38afee6c8 | One package without runtime dependencies. |
| Python / pytest | CPython 3.14.7, pytest 9.0.2 | One flat or src package; narrowly audited dependencies and fixtures. |

`mutie init` can identify supported tooling and write an initial configuration.
Examples run from the project directory; use global `--path DIR` to work elsewhere.
Discovery and a passing isolated baseline are still required. See the sections
below for layout, dependency and test-runner restrictions.
The [real-project compatibility audit](../benchmarks/compatibility-audit.md)
shows current onboarding and admission results for one new project per runner.

## Vitest

Mutie runs your project's own Vitest with your own configuration, in copies of the
project. Install the project's dependencies first; Mutie never installs anything.
It needs Vitest 1.0 or later and the Node version your tests already use.

### Which tests run

Mutie reads the `test` script in `package.json` and keeps the arguments of its
`vitest` command. For example, `tsc --noEmit && vitest run unit --config x.ts` becomes
`vitest run unit --config x.ts`. If the script has no plain `vitest` command, as with
`turbo run test`, Mutie runs `vitest run`. Each run prints the command it uses.

To choose the arguments yourself:

```toml
[js]
runner = "vitest"
args = ["--project", "unit"]
```

Mutie stops each run at the first failure and turns coverage off. Other steps in the
`test` script, such as builds, linting and type checks, don't run. If your tests import
built files instead of source, mutations won't reach them and will all be missed.

### Which files are mutated

Mutie looks at JavaScript and TypeScript files, including JSX and TSX, in the project
and in every package of a monorepo. A package with a `src` directory is searched
there; otherwise the whole package is. Tests, declarations, configuration files,
build output, examples, docs and scripts are skipped. Set `include` to name files
yourself; it can also reach code outside `src`.

Mutie can't mutate code inside `.vue` or `.svelte` files. A file it can't parse is
listed as excluded, and the rest of the project still runs.

### What counts as caught

The original code must pass first. After that, a failed run means the mutation was
caught, whether a test, a setup or cleanup step, an import or an unhandled error
failed it. A run that crashes without reporting results, or runs no tests, is an
error and stops Mutie.

Installed packages are copied once per worker and kept between mutations, so a test
that changes files inside `node_modules` can affect later mutations in that worker.

### Limits

- Run Mutie from the directory whose `node_modules` contains Vitest. In a monorepo,
  that is usually the root. Links to files outside that directory aren't supported.
- Yarn Plug'n'Play isn't supported, because it has no `node_modules`.
- Vite+ (`vp test`) isn't supported.

## Scoped Node test runner

```sh
mutie init --lang js --runner node
mutie run --plain
mutie list
mutie rerun RUN_DIR --missed
```

The initial scope is one dependency-free ESM package using audited Node **24.22.0**
on PATH and `.js` files under `src/` and `test/`. The package test script may be
exactly `node --test` or `node --test test/*.test.js`. Declared development
installations may be present: their complete owned `node_modules` tree and manager
metadata are fingerprinted and copied into isolated runs. Imports must be
static literal relative paths within those directories or `node:` built-ins.
CommonJS, custom loaders/runner flags, workspaces and runtime dependencies are
unsupported. The supported operators are `boolean_flip`, `comparison_invert`,
`comparison_boundary`, `logical_swap`, `negation_remove`, `arithmetic_replace`,
`branch_force_true`, `branch_force_false`, `loop_skip`, and `call_remove`, with `--jobs 1`
and full-suite testing.

An additional JavaScript scope recognizes this complete recipe:

```json
{
  "test": "npm-run-all --node-run --continue-on-error lint \"test:*\"",
  "test:js": "node --test test/*.js test/unit/*.js",
  "lint": "run-p --continue-on-error \"lint:*\"",
  "lint:dogfooding": "eslint --config=./eslint.dogfooding.config.js",
  "lint:eslint-docs": "npm run fix:eslint-docs -- --check",
  "lint:js": "eslint",
  "lint:markdown": "markdownlint \"**/*.md\"",
  "lint:package-json": "npmPkgJsonLint .",
  "fix:eslint-docs": "eslint-doc-generator"
}
```

It requires the five audited lint tasks and pinned tools documented in the
[eslint-node-test evidence](../benchmarks/node-eslint.md). Mutie runs every task
directly and serially in an owned copy, with one time/output budget. Ordinary
lint failures are retained while runtime tests still run; lint and mixed failures
are errors. Extra wildcard tasks and npm lifecycle scripts are rejected.

This scope discovers application mutations in `index.js` and `rules/`, audits
the complete imported test/helper graph, and keeps the original two test globs.
Declared package imports resolve within the copied installation. A static
`package.json` JSON import and narrowly constrained, module-level `createRequire`
calls are supported. Tooling/configuration bytes and all installed dependencies
join rerun identity; new tests may be added for focused reruns. The original
`src/` recipes retain their dependency restrictions.

Worker completion binds imported test-body locations to exact body IDs. Separate
module-loader evidence rejects failed, caught, or unfinished dependency loads,
including late cleanup failures. Project dynamic imports, general CommonJS,
other command graphs, workspaces and parallel mutation workers require separate
support. The validation installation adds the upstream suite's missing Node type
declarations; original source, tests and configuration remain unchanged.

The validated native TypeScript extension also accepts erasable `.ts` files
under `src/` and `test/`, using `node --test` or exactly `node --test test/*.test.ts`.
JavaScript tests may import `.ts` sources, and TypeScript tests may import `.js`
helpers. Local imports must include the real file extension, including `import type`.
Runtime booleans, comparisons, logical expressions, negations and arithmetic are mutated; type-only syntax is excluded. Node strips types without type-checking or
applying `tsconfig.json`; type errors alone cannot kill mutations. An optional
plain-JSON NodeNext type-checking config is audited and fingerprinted, including
its absence. Config edits require a fresh scan. Enums, namespaces, parameter
properties, angle-bracket assertions, decorators, declarations (`.d.ts`/`declare`),
TSX, MTS/CTS, path aliases and build/loader transforms remain unsupported. See the
[scope and independent TypeScript evidence](../benchmarks/node-typescript-scope.md).

For `node --test`, Mutie audits the complete native default selection across the
project and checks it against the pinned Node implementation. All selected files
must be audited `.js`/`.ts` files under `test/`, including nested files and helpers.
Matching tests elsewhere cause rejection; they are never silently omitted. Every
selected file must complete real tests. Visible symlinks are unsupported, and
report-directory exclusions cannot remove tests. See [default discovery and
unchanged-project acceptance](../benchmarks/node-default-discovery.md).

Baseline and mutations run in fresh copies, with serial test files, owned temporary
directories and bounded captures. Saved reports, browser command export, reruns,
dismissal review and score policies use the shared workflow. Reruns accept improved
tests but require unchanged mutation source and package/runner identity.

Completed body exceptions count as kills only when worker evidence matches the
exact thrown/rejected value to the same file and test ID. This covers assertions,
synchronous exceptions, native Promise rejections and error-first callbacks.
Import/parse failures, plan failures, lifecycle failures (including mixed body/cleanup
and late-process failures), incomplete runs and ambiguous evidence remain errors.
Dynamic imports are rejected because their evaluation errors can escape through
the body; rejected non-native thenables remain conservatively unclassified. Expected-failure
and retry modes, todo tests, and empty/all-skipped files are unsupported. The hook
observer requires the exact audited Node implementation; no fallback is attempted.

The [Node acceptance record](../benchmarks/node-initial-scope.md) covers real-project
findings, stronger-test reruns, cleanup evidence and remaining attribution limits.
[Body-exception attribution](../benchmarks/node-body-attribution.md) extends the
initial assertion-only boundary. Its observer changes execution identity; start
a fresh scan instead of rerunning an old Node recipe. Existing reports are preserved.
The [remaining SRI findings review](../benchmarks/node-sri-final-review.md) explains the
pending-promise timeout and preserves the cleanup survivor without claiming equivalence.
[Second-project acceptance](../benchmarks/node-openclaw.md) records an unchanged
39-candidate `openclaw-cc` scan and three stronger-test kills.
The [storage/profile review and milestone audit](../benchmarks/node-storage-profiles.md)
adds five further kills and establishes Validated maturity within the same pinned scope.
That milestone is JavaScript-only. Native TypeScript's first audit required a
Bragkit script adaptation; [the follow-up](../benchmarks/node-default-discovery.md)
now runs the unchanged package and kills the same three HTML-list survivors with
stronger tests, establishing separate Validated acceptance. The
[remaining Bragkit review](../benchmarks/node-bragkit-survivors.md) kills all 18 other
survivors with tests for CLI defaults, collector behavior and browser fallback.

## Bun

The Bun runner’s [initial audit](../benchmarks/bun-initial-scope.md)
records JS/TS fixtures and real-project probes. A
[bounded observer prototype](../benchmarks/bun-body-attribution.md) now distinguishes
body failures from unsafe outcomes in paired probes. `mutie check` with `[js].runner = "bun"` now
checks a baseline in a fresh copy using exact Bun 1.3.11+af24e281e or
1.4.4+38afee6c8. The [runtime audit](../benchmarks/bun-runtime-compatibility.md)
validates both versions independently; changing runtimes requires a fresh run.
This diagnostic
accepts dependency-free ESM packages with `scripts.test: "bun test"`, `.js`/`.ts`
source under `src/`, and `.test.js`/`.test.ts` tests under `test/` or `tests/`.
A narrow plain-JSON NodeNext/ES2022 tsconfig is accepted; aliases, inherited config,
custom Bun configuration, runtime dependency imports, project symlinks and dynamic
imports remain unsupported. Declared development installations are retained and
fingerprinted, including owned links within `node_modules`. Examples/release scripts may be present but cannot be imported
by audited source/tests. The unchanged 272-test Composer baseline and stronger-test
finding now pass through this executor; see [acceptance](../benchmarks/bun-composer-execution.md).
`mutie list --json` previews runtime
supported expression mutations without launching Bun. `mutie check --json` emits baseline status and duration; see [discovery and identity](../benchmarks/bun-discovery-identity.md).
`mutie run` with the Bun runner configured now runs serial, full-suite expression mutations with saved
reports and focused reruns (`mutie rerun RUN_DIR --id ID` or `mutie rerun RUN_DIR --missed`).
JavaScript and TypeScript are independently Validated within this scope. Raw captures have a mandatory
4 MiB default budget; Unix per-file limits bound evidence, not total disk usage.
Reruns allow stronger tests but reject runtime bytes, package/config or observer
recipe changes. See [scored workflow evidence](../benchmarks/bun-shared-runs.md).
The [Composer findings review](../benchmarks/bun-composer-survivors.md) kills its four
remaining survivors and turns the queue timeout into a body-failure kill through
test-only changes; original full-run scores remain unchanged.
Independent JS/TS [review and policy checks](../benchmarks/bun-dismissals.md) pass;
[JavaScript project acceptance](../benchmarks/bun-javascript-pp-is.md) records seven
stronger-test kills on an explicitly adapted pp-is copy. Its source/tests are
unchanged. [Unchanged-layout acceptance](../benchmarks/bun-unchanged-layout.md) now
supports that original checkout too: absent `type` requires static JavaScript
import/export syntax; root/dist declarations and ancillary packaging files are
fingerprinted but cannot be imported by audited runtime files. Hidden packaging
tests and CommonJS runtime files remain rejected.

For real Bun mutation runs, prefer `cargo build --release` and
`target/release/mutie run`. The [execution profile](../benchmarks/bun-feedback-profile.md)
measured a 22-candidate run at 306.65s in fully unoptimized debug versus 19.76s
in release with matching outcomes. Development and test builds now optimize the
`sha2` dependency to reduce fingerprinting overhead while retaining every byte check.

## Python / pytest

Mutie's root `mutie.dismissals.toml` and `.mutie.dismissals.lock` are review metadata,
excluded from Python execution copies and application-data identity. Nested files
with those names remain ordinary tracked inputs. Reviewing findings therefore
does not invalidate a stronger-test rerun. Reports from before this fix still open,
but the changed execution recipe requires a fresh run before rerunning them.

Python/pytest is Validated within its pinned serial scope on macOS arm64.
[Scoped dependency acceptance](../benchmarks/python-dependencies-tinycss2.md) adds
one explicitly declared dependency: the byte-verified pure-Python `webencodings`
0.5.1 package and five audited imports. Unchanged Tinycss2 **1.2.1** runs 480 tests;
a separate 484-test copy kills four default-filtering and escaping survivors.
This does not establish support for arbitrary dependencies or current Tinycss2.
[Unchanged Tomli-W validation](../benchmarks/python-tomli-w.md) adds a non-numerical
271-case suite, copied fixture-data reads, confined temporary binary output and
explicit expected failures bound to a pristine executed baseline. Its 30 candidates
produce nine kills, two survivors and 19 errors across preserved runs; one extra
test in a separate copy kills a default newline-formatting survivor. Error reports
remain failed and unscored. Fixture data and directory changes require fresh runs;
general skip/xfail marks, plugins and unrestricted filesystem access remain excluded.
[Unchanged betting-math-kit validation](../benchmarks/python-betting-math.md) covers
198 original tests and six metric-boundary survivors killed by a separate
205-test stronger suite. Narrow inert tool metadata and direct independent
`random.Random(...)` construction are supported; global random-state APIs remain
excluded (apart from existing test-only `random.sample`).
The [complete 87-candidate review](../benchmarks/python-betting-math-full.md)
accounts for 19 kills, 59 survivors and nine errors; a separate 222-test copy
kills 24 survivors and two endpoint-error candidates. Original reports and
classification rules remain intact; combined accounting is not a full score.
The [Scrubify acceptance](../benchmarks/python-scrubify-findings.md) records a real
blank-query survivor killed by stronger tests, timings and preserved inputs/reports.
The [feedback profile](../benchmarks/python-feedback-profile.md) measures repeated
full and focused runs and optimizes runtime traversal while retaining content checks.
The [scope and baseline integration](../benchmarks/python-baseline-integration.md)
records the initial listing and baseline checks for one dependency-free package with
audited `test_*.py` files at the root or under `tests/`, and a pinned virtual environment configured with `[python].executable`.
Both flat `package/` and native `src/package/` layouts are supported. The
[native src acceptance](../benchmarks/python-src-layout.md) runs Scrubify with its
original layout, source, tests and manifest, then kills a survivor with stronger
tests in a separate copy. Narrow static setuptools metadata, a pytest-only test
extra, the matching import root and quiet output are admitted without installing
the project or executing its build backend.
The [unchanged Cycler validation](../benchmarks/python-cycler-unchanged.md) covers a
second, larger 28-test suite, root tests, literal version metadata and inert
documentation/CI files. Its original mixed-failure error stays unscored; one
additional test assertion in a separate copy makes that mutation a body-failure kill.
The `[python]` section with `executable = "/path/to/venv/bin/python"` also supports
[scored runs, saved reports, focused reruns and review](../benchmarks/python-shared-runs.md).
[Scoped unittest acceptance](../benchmarks/python-unittest-pluralizer.md) adds direct
synchronous `unittest.TestCase` classes through pytest, with separate setup,
body, teardown and cleanup evidence. Custom dispatch, subtests, skips, expected
failures, mock/runner APIs and asynchronous cases remain excluded.
Scoped root and `tests/conftest.py` fixture declarations are Validated within
the audited subset, including unchanged Binary Tree Library acceptance.
Function/class/module/session scopes, autouse fixtures, literal parametrization,
yield cleanup and registered finalizers have native lifecycle controls. Fixture
configuration changes require a fresh run. Root `pytest.ini` admits only full-scope
testpaths; a test-package initializer must contain only comments/docstrings. See the
[fixture audit](../benchmarks/python-conftest-fixtures.md).
[Unchanged Route Mini validation](../benchmarks/python-route-mini.md) adds 68-test
fixture-based acceptance, audited conftest helpers/imports and inert example/tool
metadata. All 38 mutations are accounted for across four runs; three selected
survivors are killed by stronger tests. Mixed errors/timeouts remain unscored.

[Unchanged Click acceptance](../benchmarks/python-click-installed.md) adds one
dependency-free package with explicit Flit module metadata and a pinned Flit Core
3.12.0 backend. Mutie builds and verifies its wheel in an owned virtual environment;
child Python commands see the same installation. Original marker selection,
skips and xfails are bound to the pristine suite. Joined threads and ordinary CLI
filesystem fixtures are supported in this installed scope, with independent
thread/fixture/cleanup evidence. The 16 MiB evidence and per-file limits remain
bounded; they are not a total disk quota.

The runtime is CPython 3.14.7 / pytest 9.0.2 with the audited dependency set.
Boolean flips, binary arithmetic, single-comparison inversion/boundaries, binary
`and`/`or` swaps and `not` removal are supported, with full tests and one worker. Chained comparisons and annotations
are excluded. See [comparison semantics and validation](../benchmarks/python-comparison-boundaries.md). Other application
dependencies, general conftest hooks/user plugins, async suites and
multi-package layouts remain excluded. Completed assertion bodies can be kills;
runtime exceptions and ambiguous/lifecycle failures remain errors. See
[support limits](../SUPPORT.md#python--pytest) before using an existing project.

Create a dedicated environment with CPython **3.14.7**, install only the pinned
[pytest requirements](../benchmarks/fixtures/pytest-audit/requirements.txt), and
pass that environment's launcher without resolving its symlink. For a project
that declares the supported `webencodings` requirement, use a separate environment
with the additional [hash-pinned wheel](../benchmarks/fixtures/python-dependency/requirements.txt).
For the installed Flit scope, use the [pytest plus backend requirements](../benchmarks/fixtures/python-click/requirements.txt).
Mutie never resolves or downloads dependencies; undeclared additions are rejected:

```sh
mutie init --lang python --python /path/to/venv/bin/python
mutie list
mutie check
mutie run
mutie rerun /path/to/saved/run --missed
```

## Rust support

Rust supports ordinary packages and workspaces whose members have a library,
one or more binaries, or both, with a usable root `Cargo.lock`, default
features, and standard unit/integration tests on Unix. The ordinary-library scope is validated through
fixtures and [Marathon findings and focused reruns](../benchmarks/rust-library-marathon.md);
Mutie remains the binary-only real-project control.
Try the [small fixture](../tests/fixtures/rust/README.md):

```sh
cargo run -- list tests/fixtures/rust
cargo run -- run tests/fixtures/rust --jobs 2 --timeout 30
cargo run -- report /path/to/saved/run
```

The fixture produces three `boolean_flip` mutations: two killed and one missed.
File/operator filters, live/plain status, saved diffs/logs, scores, failure
policies, operator totals, and report listing/retention use the shared workflow.
Rust supports focused reruns by saved ID, operator, or missed outcome, including
browser command export. Rust dismissal commands use the same review, reporting,
and policy workflow as Go.
The [focused rerun validation](../benchmarks/rust-focused-reruns.md) records the
fixture and Mutie self-test evidence, including strict matching and runtime costs.
The [dismissal validation](../benchmarks/rust-dismissals.md) covers review commands,
saved decisions, policies and source/artifact preservation.
The [comparison-boundary fixture](../tests/fixtures/rust-boundaries/README.md) adds
five ordering mutations: four killed and one missing an equality test. A stronger
integration test kills that survivor through a focused rerun.
See the [boundary validation record](../benchmarks/rust-comparison-boundaries.md)
for regression checks and the Mutie self-run.
The [logical-swap fixture](../tests/fixtures/rust-logical/README.md) covers grouping,
short-circuit effects and let-chains, including a saved survivor killed by a mixed-input
test. The [acceptance review](../benchmarks/rust-milestone-acceptance.md) collects the
verified workflow, scope limits and runtime evidence. The
[first feedback-time improvement](../benchmarks/rust-report-write-reruns.md) reduces
redundant report writes and preserves the saved-selection outcomes in a measured
Mutie self-run; tests still run in full. The [library fixture](../tests/fixtures/rust-library/README.md)
extends discovery to all production roots and exercises fresh/cached execution
and stronger-test reruns. [Workspace acceptance](../benchmarks/rust-workspaces.md)
adds virtual/root-package workspaces, inherited metadata and internal path dependencies.
Run from the workspace root; set `packages = ["core", "cli"]` under `[rust]`
in `mutie.toml` to select mutation members. Omit selection (or use `packages = []`)
to mutate all members. Both baseline and mutations run
all workspace members' unit/integration tests with `--workspace`, regardless of
`default-members`. Member selection produces a filtered score, and source globs
are workspace-relative. Saved reports and browser commands retain the selection.

Cargo metadata validates the package before the baseline. Mutie compiles tests
with `cargo test --locked --tests --message-format=json --no-run`, then runs the same
command without `--no-run`. Like `cargo test`, it stops at the first failing test
program. Both phases share one timeout; captured diagnostics survive failures, timeout and cancellation. Every build uses
owned target/build directories. The input `target/`,
caller-selected build directories and source files are preserved; the Cargo
registry/download cache remains available.

The original is built from scratch. After that Mutie works like someone editing the
project: it puts back only the files that changed, and Cargo rebuilds what depends on
them, with incremental compilation as your project configures it. The first worker
carries on from the original build. Each extra worker builds your dependencies once for
itself. Build output is never shared between workers or runs and is removed at the end. Set
`build_cache = "fresh"` under `[rust]` in `mutie.toml` to give every mutation empty
build directories instead. Saved settings and text summaries identify the mode; focused
reruns use the current mode.

One worker is the default, and usually the right choice for Rust. Cargo already uses
every core, and each extra worker has to build the project again. In eight projects timed
on an 8-core Mac, two workers took 12–18% less time on the three slowest (over 25 seconds
per mutation) and more time on the other five, in one case over twice as long. A busier machine also
makes unreliable tests fail more often, and a failing test counts as catching the mutation.

The [process reliability follow-up](../benchmarks/process-reliability.md) records
parallel capture and report-lock regressions discovered while testing Mutie
itself, including the fixes and unmutated reproduction checks. A subsequent
[parallel score rerun](../benchmarks/rust-parallel-score-reruns.md) kills all six
selected Mutie mutations with matching intended failures in fresh and cached
modes, including the strengthened saved-percentage tolerance test.

Package cleanup shares the mutation deadline with compilation and testing and
has its own output-capture budget. A failed cleanup stops the run as a tool error;
a cleanup timeout records `timeout` without starting compilation or tests.

Interrupting compilation or mutation tests with Ctrl-C or SIGTERM preserves
completed results and active diagnostics in a partial report. Active mutations
are marked interrupted; queued mutations stay pending, and score/finding policies remain
unevaluated. Serial and parallel real-Cargo regressions verify this behavior,
process cleanup and source/artifact preservation.

A baseline compilation timeout stops the run; a mutation compilation timeout
records `timeout`. Tests do not start after either compilation timeout, and time
spent compiling reduces the time remaining for tests.

Cargo startup failures, unexpected exits, missing build/test completion evidence,
and output-capture overflow stop the run as errors. Completed results and active
diagnostics survive, unfinished work keeps its interrupted/pending state, and
findings/score policies remain unevaluated.

Discovery follows ordinary Rust modules and mutates boolean literals, logical operators, arithmetic, and ordering
comparisons in function/method bodies, including closures and match guards.
`comparison_boundary` swaps `<` ↔ `<=` and `>` ↔ `>=` by editing only the operator
token. It leaves operand expressions intact and supports generic/overloaded
comparisons. It does not change `==`, `!=`, shifts, ranges, or generic brackets.
`comparison_invert` edits `== ↔ !=`, `< ↔ >=`, and `<= ↔ >` tokens, retaining
implicit comparison borrowing and native `PartialEq`/`PartialOrd` method dispatch.
Ordering inversions are not Boolean complements for unordered floating-point values.
`negation_remove` covers Boolean, integer bitwise and custom `Not` uses of `!`.
It replaces `!operand` with `(operand,).0`, preserving a single evaluation in value
context even beneath a borrow such as `&!x`. It removes the `Not` call and its
effects; output-type mismatches remain build failures. Nested `!!x` has two
independent candidates. Never types, macro bangs and unary minus are excluded.
See [semantic controls and unchanged-project findings](../benchmarks/rust-inversions.md).
`logical_swap` exchanges `&&` and `||`, preserving operand grouping and comments
with parentheses where required. Operands retain their order and appear once;
the changed operator intentionally changes short-circuit evaluation. Let-chain
connectors are excluded, while ordinary boolean expressions inside the chain
remain eligible. Bitwise operators, reference syntax and closure delimiters are
not logical-swap candidates.
`arithmetic_replace` edits binary `+ ↔ -`, `* ↔ /`, and `% → *` tokens. These
pairs share precedence/associativity, retaining grouping, evaluation order and
ownership without added borrows or clones. Native overloaded traits, integer
truncation, floating-point values and panics apply. Missing replacement traits or
compile-time arithmetic errors produce `build_failed`; runtime panics retain the
existing test-failure classification. Unary signs, dereferences and compound
assignments are excluded. See [semantic controls and real-project evidence](../benchmarks/rust-arithmetic.md).
Test-only code, `cfg`/`cfg_attr` subtrees (including active platform code),
macro tokens/expansions, generated files, constants/type-level code and array repeat lengths are
excluded. The run prints and saves discovery exclusions. Libraries use ordinary
`lib` or `rlib` crate types; doctests and ignored tests are not run. Proc-macro
packages, other library crate types, nested workspaces, path dependencies outside
the project, custom harnesses, feature selection, and custom
compiler/runner settings are outside this scope. Manifest profiles are used as
written: dev/test settings apply to the baseline and every mutation, and the saved
manifest fingerprint binds them to reruns. Git dependencies use the revisions in
`Cargo.lock`; Cargo may need network access to fetch them the first time. Non-test
examples/benchmarks are retained; they do not expand the test scope.
Artifact-location, network, terminal and alias Cargo config sections are accepted.
A module that Mutie's Rust grammar cannot parse is skipped, along with its child
modules, and listed as a discovery exclusion. An unparseable crate root is an error.
Explicit target-triple `rustflags` arrays are also accepted when the actual
`rustc` host differs; active target flags and `cfg(...)` target settings remain
unsupported. In-project artifact
directories must be under `target/`. A `rust-toolchain.toml` (or `rust-toolchain`)
in the project root is honored. Files elsewhere and custom toolchain paths are
rejected because isolated copies would not select them in the same way. An inherited
`RUSTUP_TOOLCHAIN` still takes precedence, and actual tool versions are recorded. See [the original binary contract](../DESIGN.md#initial-rust-support-contract)
and [library scope](../benchmarks/rust-library-scope.md) for detail.

Ordinary project build scripts run inside the owned copy and write generated
files to owned Cargo artifacts. Build scripts and generated code are not mutated.
Cargo reruns them by its usual rules. Saved identity covers script paths/bytes, snapshot input files,
ordered Cargo directives, declared inputs/environment and generated output hashes.
Integration tests under each package's `tests/` can change for a focused rerun;
the new pristine build must produce the same build identity. Other input-file
changes require a fresh scan. Checks are bounded to 256 MiB and 20,000 files
per identity pass, and reject missing/external declared inputs and linked outputs.

Cargo still executes trusted code; these checks are not an OS sandbox. `.git`
is omitted from copies, so scripts requiring Git metadata are outside this slice.
Undeclared host files, external tools and nondeterministic generation are not
portable inputs. Environment-sensitive scripts must retain the same output and
declared environment identity on reruns; environment values are stored as hashes.
See [build-script acceptance and limits](../benchmarks/rust-build-scripts.md).

The first self-testing sample uses two literals in Mutie's score code:

```toml
[rust]
include = ["src/score.rs"]
operators = ["boolean_flip"]
timeout = 600
baseline_timeout = 300
```

Run it with `cargo run -- run . --jobs 1`.

See [the validation record](../benchmarks/rust-first-slice.md) for measured costs and
results. Fresh builds and the full test suite make self-testing a minutes-long run.

Real Cargo workflow regression tests are opt-in to prevent recursive self-tests:

```sh
cargo test --test rust_workflow -- --ignored --test-threads=1
```
