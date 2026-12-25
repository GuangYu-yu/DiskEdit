# AGENTS.md

Guidance for contributors and coding agents working on DiskEdit. Keep this file short;
the authoritative behaviour lives in the code, the tests, and `docs/`.

## What this project is

DiskEdit is a Rust command-line tool that treats disk images and block devices as the same
byte-addressable target. It reads and edits GPT/MBR partition tables in-process, runs
official filesystem tools through loop devices, and keeps resumable recovery records for
long operations such as partition relocation. Writing is supported on Linux; read-only
operations have platform backends where available.

The design principles behind most of the code are in [docs/policy.md](docs/policy.md).

## Rules

- **Never guess a fact.** If sector size, geometry, identity, occupancy, or whether an
  external step completed cannot be established, stop or report unknown. Do not fold
  missing facts into "free", "success", "no record", or a default value.
- **Only recover what DiskEdit created.** Damaged or foreign partition tables, records
  from other tools, and unknown schemas are preserved and refused. Reading them to decide
  whether an operation is safe is fine; repairing, adopting, or deleting them is not.
- **One authority per fact.** Capabilities, tool identities, and filesystem behaviour come
  from the catalog in `crates/core/src/fs/`. Table, geometry, and record rules live in
  `crates/core/src/`. Do not add a second capability check, predicate, constant, write
  path, or program-identity mapping in the application layer.
- **Push invariants into types and constructors.** Prefer making invalid states
  unrepresentable over runtime checks in every caller. The order of preference is: a shape
  the type system cannot construct, a single constructor or write point, a value derived by
  a generator, then a static gate or test that can fail. "A reviewer will check" is not an
  enforcement mechanism; do not present review-only conventions as a control, and do not
  restate in prose the mechanical facts already enforced by code or gates.
- **Fix the class, not the example.** When a bug reveals a broken rule, find every entry
  point and representation of that rule before editing, then remove the cause or make the
  invalid shape unconstructable. Do not leave one patched call site and a second old path.
  Before adding behaviour, identify which module, invariant, or contract owns it; if none
  does, stop and resolve that first rather than adding code and assigning ownership later.
  Before starting work on a goal, name the check that fails now, the gate that will hold
  it green, and the path that will be replaced or deleted.
- **Repeated symptoms point at the model.** When the same class of failure returns, or
  each fix needs another guard, replace the mistaken mechanism, representation, or
  authority rather than adding conditions. A class-level fix sweeps every entry point and
  representation of the same rule across the repository before closing, and records the
  root: what allowed the bad state, the enforcement that now prevents it (a type, a
  constructor, a single write point, or a gate), a negative case that fails if the old
  shape returns, and an independent verifier. If the root cannot be closed, record the gap
  and what would reopen it; do not present the symptom as fixed.
- **Remove what is replaced.** Do not keep dead branches, superseded implementations,
  compatibility shims, or unused fields as leftovers. A replaced path is deleted, and its
  callers, tests, declarations, and docs move to the single surviving path. Add no
  speculative abstraction, flag, ledger, or table without a current consumer or check.
- **Do not change a promise silently.** User-visible output, exit codes, accepted forms,
  and recovery promises are part of the contract. Changes that alter what the tool
  accepts, refuses, writes, or reports need an explicit decision before implementation.
  When requirements are ambiguous or conflicting, surface the conflict and take the most
  conservative refusal until it is resolved; do not silently narrow, widen, or redefine
  the capability.
- **Defaults fail closed.** A platform method, dispatch arm, or fallback used for a new
  host or capability returns explicit unsupported or unknown. It must not default to
  success, idle, zero, or a best-effort value.
- **Checked arithmetic in decisions.** The decision layer rejects overflow and division
  errors explicitly; `saturating_*` and `unwrap_or_default` are not allowed to hide them.
- **Raw writes and `unsafe` stay in the platform layer.** Application code goes through the
  write channel and preflight checks; persistence and OS calls belong under
  `src/platform/`.
- **Comments describe current behaviour.** Comments are part of the code, not a history
  layer: write what the current code does and why, in plain present tense. Do not add
  planning, review, or round numbers, "old/new" comparisons, migration notes, or
  change-history narration. Test names describe behaviour, not the change that introduced
  them. User-visible strings must not contain internal identifiers.
- **Do not weaken the evidence.** Do not relax an existing gate, delete or skip a failing
  assertion, or introduce a blanket exception to make a change pass. Exemptions are
  registered with reasons and checked mechanically; do not add mocks, permissive defaults,
  or relaxed allowlists merely to make a gate pass. If an exception is genuinely required,
  register it with its reason next to the existing exemptions.
- **Trust raw sources over summaries.** Make decisions from the current source, raw diffs,
  and fresh command output rather than from recollection, a prose summary, or an earlier
  report. When a summary and the raw material disagree, resolve the discrepancy against the
  raw material and the actual tree.
- **Avoid new dependencies** unless they are clearly necessary and fit the existing
  dependency and licence policy (`tests/dependency_licenses.rs`).

## Code layout

| Path | Responsibility |
|---|---|
| `crates/core/src/` | Platform-independent core: partition tables (`table/`), filesystem catalog and geometry (`fs/`), recovery records (`record/`), regions, fingerprints, evidence |
| `src/app/cli/` | Argument parsing, command declarations (`declare.rs`), help and usage errors |
| `src/app/observe/` | Target inspection: tables, filesystems, occupancy, snapshots |
| `src/app/decide/` | Admission checks and turning a request into a preview or an executable plan |
| `src/app/execute/` | Write channel, transactions and recovery records, relocation, filesystem steps, undo/replay/release |
| `src/app/report/` | Exit codes, text and JSON reports |
| `src/platform/` | Platform boundary and `linux/`, `windows/`, `macos/`, `unix/` implementations |
| `src/bin/docsgen.rs` | Generator for the reference, capability matrix, exit-code table, and bilingual catalogue |
| `tests/` | Behaviour tests and static gates that pin architectural rules |
| `docs/en/`, `docs/zh/` | Generated references and hand-maintained bilingual documents |
| `docs/policy.md` | Fallback and refusal policy |

Useful entry points: start with `src/app/cli/declare.rs` for command surface changes,
`crates/core/src/fs/catalog.rs` for capabilities, `src/app/execute/preflight.rs` for write
authorization, and `docs/en/internals.md` for behaviour boundaries and known limits.
Each static gate under `tests/` documents the rule it enforces and usually includes a
synthetic failing case; read the relevant gate before changing the code it covers. When a
rule is added or changed, extend the owning gate rather than only editing the immediate
call site.

## Docs

- Docs describe the current system, not how it was reached. Write contracts in present
  tense; keep change history out of reference and behaviour documents (if release notes
  exist, put version-anchored changes there). Do not add progress, completion, review, or
  audit-ledger prose to docs.
- Each fact has one owner page. Other pages link to it instead of restating a second copy;
  user guides summarise and point to generated references for exhaustive detail.
- Generated files under `docs/` must not be edited by hand. Change the declarations or the
  generator, then run:

  ```sh
  cargo run --bin docsgen -- --write
  ```

- `docs/en/internals.md` and `docs/zh/internals.md`, and `docs/en/interop.md` and
  `docs/zh/interop.md`, are hand-maintained bilingual pairs. Keep the English and Chinese
  sides in sync with the same sections and paragraph count.
- Comments that mention a `--flag` must use a declared option or a registered external
  example; public documentation must not link to private items.
- Known limitations and reporting contracts are stated as current facts, not as items in a
  review ledger. Keep the matching markers on the implementation side and in both language
  docs (`accepted-residual: <ID>`, `report-contract: <ID>`), as checked by
  `tests/declarations.rs`. An accepted residual also states why it is accepted and what
  would reopen it.
- Decision records state the choice, scope, and reason; implementation details and line
  references belong in code and tests, not copied into decision prose. Do not create
  checklists, tables, or status ledgers that no test, generator, or consumer reads; a
  durable list needs an owner and a mechanical check.
- Docs and comments explain design rationale where the code is not self-evident; they do
  not duplicate facts already enforced mechanically or serve as a parallel source of truth.

## Build and test

CI in [.github/workflows/tests.yml](.github/workflows/tests.yml) is the source of truth.
For local work, these are the standard checks:

```sh
cargo build --release

# Default suite: no root, no QEMU, no historical baseline binary.
cargo test --workspace --all-targets --all-features

# Static checks.
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links -D rustdoc::private_intra_doc_links" \
  cargo doc --no-deps --workspace
```

CI also runs clippy across the Linux musl, Windows MSVC, and macOS targets so that
platform-specific `cfg` branches are compiled. Use the targets installed on your machine or
follow the toolchain steps in the workflow. A passing Linux-only check does not establish
cross-platform correctness; pull the target matrix from CI and report only the targets and
commands that actually ran.

Environment-gated suites are opt-in:

- **Root / real kernel:** `DISKEDIT_ROOT=1` enables the loop-device, mount, and filesystem
  tests in `tests/real_kernel.rs`; CI also sets `DISKEDIT_REQUIRE_ROOT=1` so a missing
  environment fails instead of skipping.
- **Equivalence against a baseline binary:** set `DISKEDIT_BASELINE` to an older DiskEdit
  binary and run `cargo test --test equivalence`; CI also sets
  `DISKEDIT_REQUIRE_EQUIVALENCE=1`.
- **VM carrier:** set `DISKEDIT_VM_BUNDLE` to a prepared bundle with
  `qemu-system-x86_64` and `mke2fs` available, then run `cargo test --test carrier`.
- **Evidence gate:** CI runs `cargo test --test evidence_gate` with `DISKEDIT_RUN_ID` and
  `DISKEDIT_EXPECT`; exit codes must be checked directly, not swallowed by a pipeline.

The default test suite must stay safe on an ordinary developer machine: no root, no real
block devices, no QEMU, no baseline binary, and no dependence on the user's real state
directory. If you run the full suite from a filesystem that does not support Unix
permission bits (such as a 9p mount), permission-related tests will fail spuriously; run
from a local tmpfs directory instead. Always check the actual exit status and the
`test result:` lines. Clean up only temporary resources proven to belong to this run; never
remove a shared state directory or unknown process.

## Testing expectations

- Test observable behaviour: exit codes, output, and on-disk bytes. Prefer independent
  expected values, fixtures, generated artefacts, or external tool output. A test that
  computes its expectation with the code under test proves only self-consistency, not
  correctness, and does not count as evidence. Prefer assertions of a required property
  over a lucky sample.
- Do not write assertions that hold regardless of the behaviour, and do not turn a missing
  dependency into a silent pass where the test is supposed to prove a guarantee. A test
  that cannot run in its environment must say why, and a skipped check must not be reported
  as a pass. An empty or zero-hit case must fail where absence is not a valid outcome.
- A gate must be shown to fail before it can be trusted: exercise a synthetic negative case
  or mutation that reintroduces the forbidden shape, observe red on the broken tree and
  green after restoring it. Scanning gates must derive their scope from directory traversal
  and assert a hit floor so a renamed path or dead check cannot silently match zero items.
  A standing gate is recorded in the versioned tree with its command, its minimum passing
  count, and the negative case it rejects; raising the count is routine, lowering it is a
  decision that must be stated.
- A wrapper around a check must forward the real exit status and report a countable number
  of passed cases; an announcement of success, or a status taken from the last stage of a
  pipeline, is not evidence.
- Every fix names the check that fails before it and passes after it, and asks why the
  existing tests, gates, or review missed the defect; repair the owning check or invariant
  as part of the fix. Evidence records the revision and tree state, command, exit status,
  test counts, and any artifact hash needed to recompute it. A red produced by a compile
  error, a missing script, or a filtered run is not evidence about the behaviour under
  test, and a green check proves only the property it measures.
- Use the shared constructors in `tests/support/` for child processes, isolated
  directories, and environment setup instead of ad-hoc process or temporary-path code.
- For fixes involving writes, recovery, or table editing, add a regression test that fails
  before the fix. Update both language docs and regenerated documentation when behaviour
  changes, especially declarations, options, refusals, and exit codes.
- Delete tests for deleted paths; do not leave ignored or superseded tests behind.
- Do not add mocks or test-only bypasses that hide the real call path; if a test double is
  required, keep it behind the existing platform boundary and prove the real path remains
  covered by another test or static check.

## Reviewing changes

- Work in coherent, buildable batches; each batch or commit addresses one root cause or
  class of change and leaves no half-finished draft behind. Before handing off a batch,
  review the complete diff against the target branch as one whole, not as a summary of what
  the implementer intended.
- The reviewer should be independent of the implementation and read the raw diff first,
  opening surrounding source only to verify context. Each finding needs a concrete code
  location, trigger, observable impact, and its strongest counterexample; vague style
  preferences do not block a change. Review structural causes as well as local behaviour:
  whether the change adds a guard to an unsound model, duplicates an existing authority,
  leaves another entry point of the same rule, or makes an invalid state easier to
  construct. Give the reviewer the raw change, locations, claim, and criteria rather than
  the implementer's reasoning; a reader who sees only the artifacts and the object under
  review receives no process notes or summary of the author's intent.
- Before a substantive review, freeze the revision, files, and exclusions. Every in-scope
  item ends as judged, explicitly undecidable, or excluded with a reason. A completed
  review record certifies only that the in-scope questions were answered, not that the
  change is correct.
- State whether a review was self-review or independent; that label is a declaration, not
  something a tool or gate verifies.
- Fix substantive findings and re-review the resulting diff until the reviewer has no
  unresolved correctness, data-safety, root-cause, or clean-documentation concerns. Record
  reasoned refusals with evidence rather than looping on disagreement. If an issue remains
  unresolved after two rounds without new evidence, take the most conservative refusal and
  record the open question instead of endlessly debating.
- Safety-critical paths — device writes, partition tables and geometry, occupancy, external
  tools, transactions, records, recovery, and identity — deserve a dedicated static review
  independent of test results. Static analysis can show a path exists; it cannot claim
  runtime success.
- Keep evidence and handoffs honest and tied to one tree state: identify the revision and
  command, distinguish "actually executed here" from "static reading" and "not verified in
  this environment", and draw untested boundaries explicitly (real block devices, QEMU
  guests, power loss, other operating systems). Separate direct observation, execution, or
  reproduction from inference and from second-hand reports. Any new commit, including an
  empty or record-only one, makes earlier evidence stale until the check is rerun against
  the current tree. Never upgrade a static conclusion to a reproduction, never describe an
  unrun, skipped, or filtered check as passing, and state the exact scope that passed:
  unqualified "passing" is reserved for the full claimed scope.
- Keep scratch review notes and logs out of the versioned tree.