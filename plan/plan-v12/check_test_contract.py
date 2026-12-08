#!/usr/bin/env python3
"""测试契约账本校验器。

账本（test-contract.tsv）的每一行都来自冻结基线 56bf4f7 的机读清单，人不增删。
本脚本重新生成一遍清单并逐行比对，然后检查每行的裁决是否有硬依据：

- mapped：oracle 指向的测试/符号必须在当前树里真实存在。
- gap：覆盖缺口，必须为零；存在即红。
- obsolete：必须写明为什么当前不需要该形状，以及当前等价闸（若有）。
- residual：必须给出已在 docs/en/internals.md 登记的 accepted-residual 编号。

退出码 0 只代表“没有缺口、没有未裁决行”，不代表实现完成。
"""

import csv
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import importlib.util
from pathlib import Path

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CAMPAIGN_PATH = os.path.join(ROOT, "tmp/plan/mutation_campaign.py")
SPEC = importlib.util.spec_from_file_location("mutation_campaign", CAMPAIGN_PATH)
campaign = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(campaign)
LEDGER = os.path.join(ROOT, "tmp/plan/test-contract.tsv")
GENERATOR = os.path.join(ROOT, "tmp/plan/gen_test_contract.py")
MUTATION_JSONL = os.path.join(ROOT, "tmp/evidence/plan/mutation-campaign.jsonl")
MUTATION_SUMMARY = os.path.join(ROOT, "tmp/evidence/plan/mutation-campaign-summary.json")
MUTATION_MATRIX = os.path.join(ROOT, "tmp/plan/mutation-matrix.json")
MUTATION_RESTORES = os.path.join(ROOT, "tmp/evidence/plan/mutation-restores.jsonl")
CANDIDATE_TREE = os.environ.get("MUTANT_TREE", "/tmp/mutant-tree")
CANDIDATE_TARGET = os.environ.get("MUTANT_TARGET", "/tmp/mutant-tree/target-fresh")
HEADER = [
    "id",
    "category",
    "kind",
    "old_file",
    "old_test",
    "intent",
    "verdict",
    "oracle",
    "killer",
    "notes",
]
VERDICTS = {"mapped", "gap", "obsolete", "residual"}
RESIDUAL_RE = re.compile(r"D-[A-Z0-9-]+")
# 只有经逐项证明“不存在可变异行/等价替换不可达”的合同才能加入此白名单。
# 空集表示当前 205 条 mapped 合同全部必须有真实 killer；不得用理由文本自行豁免。
UNCOVERED_EXCEPTION_IDS: set[str] = set()


def regenerate():
    handle, path = tempfile.mkstemp(suffix=".tsv")
    os.close(handle)
    run = subprocess.run(
        [sys.executable, GENERATOR, "--out", path],
        cwd=ROOT,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if run.returncode != 0:
        raise SystemExit(f"清单再生成失败：{run.stderr.decode()}")
    with open(path, newline="", encoding="utf-8") as stream:
        rows = list(csv.DictReader(stream, delimiter="\t"))
    os.unlink(path)
    return rows


def read_ledger():
    with open(LEDGER, newline="", encoding="utf-8") as stream:
        rows = list(csv.DictReader(stream, delimiter="\t"))
    if not rows or list(rows[0].keys()) != HEADER:
        raise SystemExit(f"账本表头不符：期望 {HEADER}")
    return rows


def test_exists(reference):
    if "::" not in reference:
        return False
    path, symbol = reference.split("::", 1)
    full = os.path.join(ROOT, path)
    if not os.path.isfile(full):
        return False
    with open(full, encoding="utf-8", errors="replace") as stream:
        text = stream.read()
    # 嵌套模块写成 tests/x.rs::mod::test；只要求末段函数名在文件里存在。
    name = symbol.rsplit("::", 1)[-1]
    return re.search(rf"\bfn\s+{re.escape(name)}\b", text) is not None


def mutation_fingerprint(file, old, new):
    body = json.dumps([file, old, new], ensure_ascii=False, sort_keys=True).encode()
    return hashlib.sha256(body).hexdigest()


def load_killed_evidence(errors):
    """返回 {(contract_id, mutant_id): record}，只接受真实运行失败的记录。"""
    if not (os.path.isfile(MUTATION_JSONL) and os.path.isfile(MUTATION_MATRIX)):
        return {}
    try:
        with open(MUTATION_MATRIX, encoding="utf-8") as stream:
            matrix = json.load(stream)
        mutants = {mutant["id"]: mutant for mutant in matrix["mutants"]}
    except (OSError, ValueError, KeyError, TypeError) as error:
        errors.append(f"变异矩阵不可读：{error}")
        return {}

    if matrix.get("base_commit") != campaign.BASE_COMMIT:
        errors.append(f"矩阵 base_commit 不是 {campaign.BASE_COMMIT}")
    matrix_digest = campaign.matrix_digest(matrix)
    try:
        workspace_digest = campaign.candidate_digest(Path(ROOT))
        candidate_digest = campaign.candidate_digest(
            Path(CANDIDATE_TREE), {Path(CANDIDATE_TARGET)}
        )
    except (OSError, subprocess.CalledProcessError) as error:
        errors.append(f"无法计算 candidate_digest：{error}")
        return {}
    if workspace_digest != candidate_digest:
        errors.append(
            "工作树与候选树相关内容不一致："
            f"workspace={workspace_digest} candidate={candidate_digest}"
        )

    restores = {}
    try:
        with open(MUTATION_RESTORES, encoding="utf-8") as stream:
            for line_no, line in enumerate(stream, 1):
                if not line.strip():
                    continue
                try:
                    receipt = json.loads(line)
                except json.JSONDecodeError as error:
                    errors.append(f"恢复证据 JSONL:{line_no} 损坏：{error}")
                    continue
                if receipt.get("candidate_digest") == candidate_digest:
                    restores[(receipt.get("mutant"), receipt.get("mutation_fingerprint"))] = receipt
    except FileNotFoundError:
        errors.append("缺少 mutation-restores.jsonl")
    except OSError as error:
        errors.append(f"恢复证据不可读：{error}")

    latest = {}
    try:
        with open(MUTATION_JSONL, encoding="utf-8") as stream:
            for line_no, line in enumerate(stream, 1):
                if not line.strip():
                    continue
                try:
                    record = json.loads(line)
                except json.JSONDecodeError as error:
                    errors.append(f"变异证据 JSONL:{line_no} 损坏：{error}")
                    continue
                key = (record.get("mutant"), record.get("oracle"))
                if record.get("candidate_digest") == candidate_digest:
                    latest[key] = record
    except OSError as error:
        errors.append(f"变异证据不可读：{error}")
        return {}

    summary_killed = set()
    if os.path.isfile(MUTATION_SUMMARY):
        try:
            with open(MUTATION_SUMMARY, encoding="utf-8") as stream:
                summary = json.load(stream)
            if summary.get("candidate_digest") != candidate_digest:
                errors.append("summary candidate_digest 与当前候选树不一致")
            if summary.get("matrix_digest") != matrix_digest:
                errors.append("summary matrix_digest 与当前矩阵不一致")
            summary_killed = {
                item["mutant"] for item in summary.get("mutants", [])
                if item.get("state") == "killed"
            }
        except (OSError, ValueError, KeyError, TypeError) as error:
            errors.append(f"变异 summary 不可读：{error}")

    known_oracles = {
        row["oracle"] for row in read_ledger() if row["verdict"] == "mapped"
    }
    active_mutants = {mid: mutant for mid, mutant in mutants.items() if not mutant.get("retired")}
    for mid, mutant in mutants.items():
        if mutant.get("retired") and not mutant.get("removal_reason", "").strip():
            errors.append(f"{mid}：退役变异缺少 removal_reason")
    mutants = active_mutants
    unattributed = set()
    for mutant in mutants.values():
        for target in mutant.get("oracles", []):
            if isinstance(target, dict) and target.get("contracts", None) == []:
                unattributed.add((mutant["id"], target.get("oracle")))
        expanded = []
        for target in mutant.get("oracles", []):
            oracle = target if isinstance(target, str) else target.get("oracle")
            if oracle == "*":
                expanded.extend(sorted(known_oracles))
            else:
                expanded.append(oracle)
        mutant["oracles"] = expanded

    killed = {}
    valid_killed_mutants = set()
    for (mid, oracle), record in latest.items():
        if record.get("status") not in {"killed", "killed_by_timeout"}:
            continue
        mutant = mutants.get(mid)
        if mutant is None:
            errors.append(f" killed 证据 {mid} 不在当前矩阵")
            continue
        if mid not in summary_killed:
            errors.append(f"{mid} {oracle}：summary 未标记该 mutant 为 killed")
            continue
        if record.get("oracle") != oracle or oracle not in {
            target if isinstance(target, str) else target.get("oracle")
            for target in mutant.get("oracles", [])
        }:
            errors.append(f"{mid}：killed oracle {oracle} 未在矩阵中声明")
            continue
        replacement = record.get("replacement") or {}
        fp = mutation_fingerprint(
            mutant["file"], mutant["old"], mutant["new"]
        )
        recorded_fp = record.get("mutation_fingerprint") or mutation_fingerprint(
            record.get("file", ""),
            replacement.get("old", ""),
            replacement.get("new", ""),
        )
        if fp != recorded_fp:
            errors.append(f"{mid}：证据的 old/new 与矩阵不一致")
            continue
        if record.get("matrix_digest") != matrix_digest:
            errors.append(f"{mid} {oracle}：记录 matrix_digest 不是当前矩阵")
            continue
        if record.get("base_commit") != campaign.BASE_COMMIT:
            errors.append(f"{mid} {oracle}：记录 base_commit 不符")
            continue
        timeout_kill = record.get("status") == "killed_by_timeout"
        if timeout_kill:
            if not mutant.get("allow_killed_by_timeout", False):
                errors.append(f"{mid} {oracle}：矩阵未授权 killed_by_timeout")
                continue
            if (
                record.get("timed_out") is not True
                or record.get("exit") is not None
                or record.get("killed_by_timeout") is not True
                or record.get("process_group_sigkill") is not True
                or not record.get("expected_test_timeout_seconds")
            ):
                errors.append(f"{mid} {oracle}：timeout killer 缺少 SIGKILL/预期限时证据")
                continue
        elif record.get("timed_out") is not False or record.get("exit") in (None, 0):
            errors.append(f"{mid} {oracle}：killed 记录缺少非零 exit 或超时标记不符")
            continue
        receipt = restores.get((mid, fp))
        if receipt is None:
            errors.append(f"{mid} {oracle}：缺少当前 candidate 的逐字节恢复收据")
            continue
        if (
            receipt.get("mutant") != mid
            or receipt.get("file") != mutant["file"]
            or receipt.get("byte_exact") is not True
            or receipt.get("before_sha256") != receipt.get("restored_sha256")
            or receipt.get("candidate_digest_after") != candidate_digest
        ):
            errors.append(f"{mid} {oracle}：恢复收据不完整或 candidate_digest 未还原")
            continue
        workspace_file = os.path.join(ROOT, mutant["file"])
        try:
            workspace_sha = hashlib.sha256(Path(workspace_file).read_bytes()).hexdigest()
        except OSError as error:
            errors.append(f"{mid} {oracle}：无法读取变异前工作树文件：{error}")
            continue
        if receipt.get("before_sha256") != workspace_sha:
            errors.append(f"{mid} {oracle}：恢复基准不是当前 /workspace 候选文件内容")
            continue
        if not record.get("command") or not record.get("duration_ms"):
            errors.append(f"{mid} {oracle}：killed 记录缺少 command/duration_ms")
            continue
        if not record.get("failed_tests"):
            errors.append(f"{mid} {oracle}：killed 记录没有失败测试名")
            continue
        oracle_symbol = oracle.split("::", 1)[1]
        oracle_leaf = oracle_symbol.rsplit("::", 1)[-1]
        failed_names = {
            str(name) for name in record.get("failed_tests", [])
        }
        ui_compile_failure = oracle == "tests/ui.rs::compile_failures" and any(
            marker in str(record.get("failure_excerpt", "")) + str(record.get("log", ""))
            for marker in ("trybuild", "tests/ui/", "compile_fail")
        )
        if not timeout_kill and not ui_compile_failure and not any(
            name == oracle_symbol
            or name == oracle_leaf
            or name.rsplit("::", 1)[-1] == oracle_leaf
            for name in failed_names
        ):
            errors.append(
                f"{mid} {oracle}：失败测试 {sorted(failed_names)} 不含指定 oracle"
            )
            continue
        if not record.get("contract_ids") and (mid, oracle) not in unattributed:
            errors.append(f"{mid} {oracle}：killed 记录没有 contract_ids 归因")
            continue
        for cid in record.get("contract_ids", []):
            killed[(cid, mid)] = record
        valid_killed_mutants.add(mid)
    for mid in mutants:
        if mid not in valid_killed_mutants:
            errors.append(f"{mid}：当前矩阵没有通过恢复/digest/oracle 校验的 killed 记录")
    return killed


def main():
    expected = regenerate()
    actual = read_ledger()
    errors = []
    if len(expected) != len(actual):
        errors.append(f"行数不符：生成 {len(expected)}，账本 {len(actual)}")
    by_id = {row["id"]: row for row in actual}
    for row in expected:
        current = by_id.get(row["id"])
        if current is None:
            errors.append(f"{row['id']} 在账本中缺失")
            continue
        for field in ("category", "kind", "old_file", "old_test"):
            if current[field] != row[field]:
                errors.append(
                    f"{row['id']} 的 {field} 与基线不一致：{current[field]!r} != {row[field]!r}"
                )

    counts = {}
    gaps = []
    killed_evidence = load_killed_evidence(errors)
    try:
        with open(MUTATION_MATRIX, encoding="utf-8") as stream:
            matrix_for_exceptions = json.load(stream)
        uncovered_reasons = matrix_for_exceptions.get("uncovered_reasons", {})
    except (OSError, ValueError):
        uncovered_reasons = {}
    for row in actual:
        verdict = row["verdict"]
        counts[verdict] = counts.get(verdict, 0) + 1
        if verdict not in VERDICTS:
            errors.append(f"{row['id']}：未裁决（{verdict}）")
            continue
        if verdict == "mapped":
            if not row["oracle"].strip():
                errors.append(f"{row['id']}：mapped 但没有 oracle")
            elif not test_exists(row["oracle"]):
                errors.append(f"{row['id']}：oracle 不存在：{row['oracle']}")
            killers = [item.strip() for item in row["killer"].split(",") if item.strip()]
            if len(killers) != len(set(killers)):
                errors.append(f"{row['id']}：killer 重复：{row['killer']}")
            for killer in killers:
                evidence = killed_evidence.get((row["id"], killer))
                if evidence is None:
                    if row["id"] in UNCOVERED_EXCEPTION_IDS:
                        reason = uncovered_reasons.get(row["id"], "").strip()
                        if len(reason) < 30 or "没有绑定" in reason:
                            errors.append(f"{row['id']}：uncovered_reason 不具体")
                        elif killer:
                            errors.append(f"{row['id']}：声明例外但仍保留 killer {killer}")
                    else:
                        errors.append(
                            f"{row['id']}：killer {killer} 没有同 oracle 的有效 killed 证据，且不在显式例外白名单"
                        )
                elif row["oracle"] != evidence["oracle"]:
                    errors.append(f"{row['id']}：killer {killer} 的 oracle 不一致")
            if not killers and row["id"] not in UNCOVERED_EXCEPTION_IDS:
                errors.append(f"{row['id']}：mapped 行无 killer 且不在显式例外白名单")
            elif not killers:
                reason = uncovered_reasons.get(row["id"], "").strip()
                if len(reason) < 30 or "没有绑定" in reason:
                    errors.append(f"{row['id']}：uncovered_reason 不具体")
            if killers and row["id"] in uncovered_reasons:
                errors.append(f"{row['id']}：已有 killer 却仍在 uncovered_reasons 白名单")
        elif verdict == "gap":
            gaps.append(row)
        elif verdict == "obsolete":
            if len(row["notes"].strip()) < 8:
                errors.append(f"{row['id']}：obsolete 未写明理由")
        elif verdict == "residual":
            match = RESIDUAL_RE.search(row["notes"])
            if not match:
                errors.append(f"{row['id']}：residual 未给出 accepted-residual 编号")
            else:
                docs = os.path.join(ROOT, "docs/en/internals.md")
                with open(docs, encoding="utf-8") as stream:
                    if f"accepted-residual: {match.group(0)}" not in stream.read():
                        errors.append(
                            f"{row['id']}：{match.group(0)} 未在 docs/en/internals.md 登记"
                        )

    # 不只检查 killer：所有当前矩阵目标（含 gate 与幸存变异）都必须恢复到
    # /workspace 的变异前字节，防止一次未恢复的测试/Cargo 修改污染后续运行。
    try:
        with open(MUTATION_MATRIX, encoding="utf-8") as stream:
            all_mutants = json.load(stream)["mutants"]
        for mutant in all_mutants:
            if mutant.get("retired"):
                continue
            relative = mutant["file"]
            candidate_file = Path(CANDIDATE_TREE) / relative
            workspace_file = Path(ROOT) / relative
            if not candidate_file.is_file() or candidate_file.read_bytes() != workspace_file.read_bytes():
                errors.append(f"{mutant['id']}：候选目标未恢复到 /workspace 变异前内容：{relative}")
    except (OSError, ValueError, KeyError, TypeError) as error:
        errors.append(f"gate 恢复全量复核失败：{error}")

    mapped_ids = {row["id"] for row in actual if row["verdict"] == "mapped"}
    for cid in uncovered_reasons:
        if cid not in mapped_ids:
            errors.append(f"uncovered_reasons 含不存在的 mapped 合同：{cid}")
    if gaps:
        errors.append(f"{len(gaps)} 条覆盖缺口未闭合")
    for message in errors[:40]:
        print(f"  - {message}", file=sys.stderr)
    if len(errors) > 40:
        print(f"  ... 另有 {len(errors) - 40} 条", file=sys.stderr)
    summary = "，".join(f"{name} {count}" for name, count in sorted(counts.items()))
    if errors:
        print(f"测试契约校验失败：{summary}", file=sys.stderr)
        return 1
    print(f"测试契约校验通过：{summary}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
