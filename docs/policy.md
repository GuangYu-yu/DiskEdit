# Fallbacks and refusals

<!-- Attribution: registered monolingual (tests/generated_docs.rs) — maintenance policy rationale, not a bilingual user guide. -->

A fallback is not a way to make a command succeed. It is a decision about whether to continue when a fact is missing. This tool is responsible for the records it creates, the changes it starts, and the recovery of its own interrupted work. It is not responsible for repairing disks, reconstructing foreign metadata, or rescuing data. When the facts are not available, the safe default is to refuse.

Recovery in this document means only resuming or rolling back an operation this tool started. It does not mean handling arbitrary disk, filesystem, platform, or third-party failures. An external tool invoked by this tool is part of the operation it started, not a failure outside that boundary. Everything outside the boundary is refused.

## Scope

This document answers one narrow question: when a fact is missing or an observation failed, does the tool continue, refuse, or recover? It does not define the product's command set. A capability counts as promised when it appears in the current command surface, in the README, in the generated reference or capability matrix, or in the observable behaviour of a released version. This policy cannot be used on its own to remove a promised capability. Removing one is a separate scope decision with its own review, tests, and recorded rationale.

## What this tool does not do

It does not repair or adopt an existing partition table it did not write, and it does not arbitrate between diverging copies. An unreadable primary header (missing signature, header CRC or geometry error, or unreadable entry array), a missing or corrupt backup header at its canonical position, a wrong CRC, overlapping existing entries, primary and backup copies that disagree in content (whether metadata, GUIDs, header size, or LBA extents), or a table of unknown origin is reported by read-only inspection and left byte-for-byte unchanged. Ordinary table writes refuse such tables; rebuilding a damaged header from a sibling copy, overwriting one copy with the other, or continuing a same-argv re-run over such damage is not allowed. Creating a fresh table with `new` under its own `--overwrite-data` and occupancy rules is creating a new table, not repairing the old one; position and protective-MBR maintenance on a structurally sound table is defined under the ownership rules below.

It does not reconstruct or adopt records from another tool, another product, or an unknown schema. A record whose ownership cannot be established is preserved and refused. Format identity and layout validity are separate checks. A record with at least four bytes whose format identifier (magic) is not `DREC` is foreign: it is preserved in place, never decoded for execution, resumed, or replayed, and an explicit `release` archives it out of the active slot as `record.<N>.abandoned` without requiring `--discard-replay`. A record carrying the `DREC` magic carries this tool's format identifier and must satisfy one strict whole-file layout: the declared `payload_len` must equal every payload byte after the 16-byte header, the payload CRC must cover that entire payload, and the payload must parse completely as a valid frame sequence. A record with `DREC` magic that fails length, CRC, or frame validation is damaged rather than foreign: it fails decoding, is listed with `state=damaged` by `records list`, is refused with `RecordDamaged` by `records verify` and `records show`, is refused by write admission without being adopted or overwritten, and is refused by `undo` and `replay` rather than continued from a prefix.

It does not rescue data. Bad sectors, deleted partitions, overwritten filesystems, failing drives, and forensic recovery are outside the command set. A read-only report is allowed; recovery of user data is not promised.

It does not implement filesystem internals. mkfs, check, resize, label, and UUID changes go through the official filesystem tools. If a tool is missing, fails, or cannot report a fact, the step fails; it is not emulated by writing filesystem metadata directly.

It does not guess facts. Sector size, partition geometry, device identity, probe results, mount state, and whether an external step completed are either known or the operation stops. A guessed value is not a degraded success.

It does not emulate an unsupported platform or capability, and it does not add a shell fallback that performs the same operation by other means. An unsupported platform is refused with an error.

It does not silently change semantics. A path that produces a different result from the promised one is a behavior change and must be visible to the user, not hidden inside a fallback.

It does not grow a repair mode under the name of recovery. Recovery resumes or rolls back this tool's own operation; it does not become a general disk repair or data-rescue feature.

## Exceptions

An operation can look like one of the exclusions above and still be allowed in these cases.

Recovering our own state is in scope. A record left by this tool, a table this tool wrote halfway, or an external step this tool started can be resumed, rolled back, quarantined, or released. This applies only to `DREC`-magic records that DiskEdit can authenticate and whose complete payload passes the layout rules in the internals document; a record with another magic is foreign and is preserved and released without being resumed, and a record with `DREC` magic that fails layout validation is damaged and is refused rather than resumed.

Read-only inspection is allowed. Reading a foreign record, an unknown table, or a damaged header to decide whether proceeding is safe does not violate the boundary, as long as nothing is written, adopted, deleted, or repaired.

Documented compatibility is allowed for CLI aliases and behaviours that appear in the README, reference, capability matrix, or a released version. Record layouts are not included: the reader accepts only records carrying the `DREC` magic and the exact single layout described in the internals document. A record with any magic other than `DREC` is foreign and release-only; a record with `DREC` magic whose declared payload length, payload CRC, or frame sequence fails validation is damaged and is never read as a different layout or continued from a valid-looking prefix. If another record layout is ever promised, it needs an explicit entry, tests, and an owner; this policy does not imply it.

Documented features that touch these areas remain product scope. Online resize, LVM handling, the VM carrier, and image formats are features when they appear in the command surface or capability matrix. They are not fallbacks, and this policy is not a reason to remove them.

These exclusions do not remove documented commands. `layout` and `records` are read-only. `check` reports filesystem state and does not repair it. `mkfs`, `resize`, label, and UUID steps run the official tools; a failure there is a failure of the operation this tool started, not a foreign failure. On an existing table whose headers and copy agreement are structurally sound, normalizing a protective MBR on pure protective or blank slots (`PmbrPlan::Write`) and relocating a backup header whose pointer is stale relative to the container end (`BackupLbaStale`) are position and metadata maintenance that belong to writing a table this tool owns, and are merged into the normal table write. Neither rebuilds an unreadable primary or canonical-position backup header, adopts one diverging copy over the other, nor rewrites a hybrid MBR with non-normalizable slots. Online resize, LVM, the VM carrier, and image interop remain product features.

A partial failure of our own operation may be finished, rolled back, or cleaned up. Only artifacts created by this tool are touched; foreign artifacts are preserved.

A retry after the kernel view lags is allowed once the write fact is recorded, the retry is bounded, and repeating it cannot duplicate a side effect.

A branch that only refuses is not an empty branch. It produces an observable error and needs a test that fails when the refusal is removed.

## Removing a fallback

Removing a fallback requires a test that proves the current behavior, a recorded decision that the case is outside the promised scope, and a check that normal paths are unchanged. The change is made one item at a time, with the behavior change recorded. A branch that looks unused is not enough reason to delete it; a refusal that looks like it does nothing is not an empty branch.

## Keeping a low-cost path

A path is not kept because it was cheap to write. It is kept when it belongs to a documented command or an existing promise, adds no durable state, no new format, platform, or dependency, and fails by refusing rather than continuing. Recognition without operation, a clearer refusal, and a display-time clamp can stay. A degraded path that guesses, a compatibility shim, or a second way to perform the same operation is a promise even when the code is short; it follows the same review as a feature. If keeping it means supporting it indefinitely, it is not low-cost.

## Deciding

The first question is whether the fact can be known. Sector size, partition geometry, device identity, probe results, and whether an external step completed are not values to guess. A wrong guess in a write, shrink, delete, or rebuild is not a failed command; it is damaged data.

The second question is whether a failure is visible. A record that cannot be read, a parse error, a permission problem, or an I/O error must travel upward as an error. It must not become "no record", an empty set, or a default value. The only exception is a failure that is explicitly modelled as unknown, with every later branch treating unknown as a reason not to continue.

The third question is who owns the state. A record left by an earlier run of this tool, a table this tool wrote halfway, or an external step this tool started is inside our responsibility. Recovery of this tool's own interrupted table writes is driven only by `DREC`-magic records that DiskEdit can authenticate under the strict layout rules: `undo` and `replay` roll back or replay recorded pre-image/post-image frames, and `release` handles abandonment or archiving, all keeping their occupancy gates with unknown occupancy failing closed. Another tool's record, a damaged primary or backup header, diverging copies, or a partition table of unknown origin is not ours. Such state is preserved and refused by table writes: it is not repaired, adopted from another copy, or overwritten, and the refusal directs the user to read-only evidence inspection and, when a record from this tool exists, `records show` followed by `undo` or `replay`. Content-only operations that never write table bytes (`mkfs`, `resize --fs-only`, `set label`, `set uuid`) do not trigger position or protective-MBR maintenance and are not refused by protective-MBR normalization refusal alone.

Before continuing, check whether continuing is safe under every interpretation. If the same observation can mean two things and one of them would destroy data, do not continue. A degraded path is allowed only when none of the possible meanings can cause an irreversible result, and it must leave something observable behind. Silent degradation is not allowed.

If a degraded step fails halfway, the state it leaves must be recognizable by the next run. A half-written, half-changed, or half-completed operation must not look successful. Retries are allowed only after the write fact is recorded and only when repeating the step cannot duplicate a side effect. Retry, compatibility, and repair are different things and cannot substitute for one another.

Every fallback that remains must justify itself. It needs a test that fails when the fallback is removed; an empty branch with no such test is either given one or deleted. Retrying after the kernel view lags and reporting an unsupported platform are legitimate categories, but each has a boundary: retries only after the write fact is set, and unsupported platforms only refused, never emulated. Record layouts with another magic or schema are not a compatibility category; they are foreign and release-only, preserved without being resumed until an explicit `release` archives them without requiring `--discard-replay`. A record carrying `DREC` magic is classified by what its verified structure proves, never by format history: when its header or fixed body cannot be authenticated or it names a different target, `release` refuses it without archiving; once the fixed body and target identity check out, missing payload bytes (`ShortPayload`), undeclared trailing bytes (`TrailingBytes`) and the other cases where replayable ranges cannot be enumerated require `--discard-replay` before `release` archives them, so potentially replayable evidence is never discarded implicitly.

Finally, a fallback must not expand the tool's responsibility. Supporting a format, platform, or repair scenario that was never promised, or bypassing permission, ownership, or identity checks to make progress, is not allowed. A fallback must not quietly change what the user sees. If it changes the result, the user has to know.

In one sentence: continue only when the fact is known; refuse when it is not; recover our own state, leave other state alone; and any continuation must be observable, recoverable, and testable.