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
  unrepresentable over runtime checks in every caller. Where a rule cannot be expressed in
  the type system, back it with a static gate or a test that fails when the rule is broken.
- **Fix the class, not the example.** When a bug reveals a broken rule, find every entry
  point and representation of that rule before editing, then remove the cause or make the
  invalid shape unconstructable. Do not leave one patched call site and a second old path.
- **Remove what is replaced.** Do not keep dead branches, superseded implementations,
  compatibility shims, or unused fields as leftovers. A replaced path is deleted, and its
  callers, tests, declarations, and docs move to the single surviving path.
- **Do not change a promise silently.** User-visible output, exit codes, accepted forms,
  and recovery promises are part of the contract. If a requirement is ambiguous or
  conflicting, surface the conflict or record the decision instead of choosing silently.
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
  assertion, or introduce a blanket exception to make a change pass. If an exception is
  genuinely required, register it with its reason next to the existing exemptions.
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
  `tests/declarations.rs`.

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

If you run the full suite from a filesystem that does not support Unix permission bits
(such as a 9p mount), permission-related tests will fail spuriously; run from a local
tmpfs directory instead. Always check the actual exit status and the `test result:` lines.

## Testing expectations

- Test observable behaviour: exit codes, output, and on-disk bytes. Prefer independent
  expected values or fixtures over recomputing the expectation with the code under test.
- Do not write assertions that hold regardless of the behaviour, and do not turn a missing
  dependency into a silent pass where the test is supposed to prove a guarantee. A test
  that cannot run in its environment must say why, and a skipped check must not be reported
  as a pass.
- A static gate must prove it can fail: include a synthetic negative case or mutation check
  for the forbidden shape. If the gate cannot go red when the old shape returns, it is not
  a gate.
- Use the shared constructors in `tests/support/` for child processes, isolated
  directories, and environment setup instead of ad-hoc process or temporary-path code.
- For fixes involving writes, recovery, or table editing, add a regression test that fails
  before the fix. Update both language docs and regenerated documentation when behaviour
  changes, especially declarations, options, refusals, and exit codes.
- Delete tests for deleted paths; do not leave ignored or superseded tests behind.

## Reviewing changes

- Work in coherent, buildable batches. Before handing off a batch, review the complete diff
  against the target branch as one whole, not as a summary of what the implementer intended.
- The reviewer should be independent of the implementation and read the raw diff first,
  opening surrounding source only to verify context. Each finding needs a concrete code
  location, trigger, observable impact, and its strongest counterexample; vague style
  preferences do not block a change.
- Fix substantive findings and re-review the resulting diff until the reviewer has no
  unresolved correctness, data-safety, root-cause, or clean-documentation concerns. Record
  reasoned refusals with evidence rather than looping on disagreement.
- Safety-critical paths — device writes, partition tables and geometry, occupancy, external
  tools, transactions, records, recovery, and identity — deserve a dedicated static review
  independent of test results. Static analysis can show a path exists; it cannot claim
  runtime success.
- Keep scratch review notes and logs out of the versioned tree. In handoffs, state which
  checks actually ran and which boundaries remain untested (real block devices, QEMU
  guests, power loss, other operating systems). Never describe an unrun check as passing.