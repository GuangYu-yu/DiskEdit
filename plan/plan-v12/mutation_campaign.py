#!/usr/bin/env python3
"""可复现的生产源码变异战役。

在 --tree 的候选副本中临时替换产品、测试或 Cargo 输入；/workspace 产品代码不由
本脚本改写。每个 mutant 的 old 片段必须在目标文件中恰好出现一次，运行后按变异前
逐文件字节快照恢复，并核对整个候选树的 candidate_digest。

证据：
  tmp/evidence/plan/mutation-campaign.jsonl
  tmp/evidence/plan/mutation-campaign-summary.json
  tmp/evidence/plan/mutation-logs/<mutant>-<oracle>.log

killer 的最小事实单位是“某 mutant 使某 oracle 测试实际运行并非零失败”。
矩阵中的 oracle 目标还可用 contracts 限定该次失败实际对应哪些旧契约；
contracts 为 {合同 ID: [失败输出中必须出现的片段]}，空列表表示不附加片段条件。
未列在 contracts 中的合同不会被该记录认领。
"""

from __future__ import annotations

import argparse
import csv
import datetime as dt
import hashlib
import json
import os
import re
import signal
import subprocess
import sys
import time
from pathlib import Path

WORKSPACE = Path(__file__).resolve().parents[2]
PLAN = WORKSPACE / "tmp/plan"
LEDGER = PLAN / "test-contract.tsv"
MATRIX = PLAN / "mutation-matrix.json"
EVIDENCE = WORKSPACE / "tmp/evidence/plan"
JSONL = EVIDENCE / "mutation-campaign.jsonl"
SUMMARY = EVIDENCE / "mutation-campaign-summary.json"
RESTORES = EVIDENCE / "mutation-restores.jsonl"
LOGS = EVIDENCE / "mutation-logs"
DEFAULT_TREE = Path("/tmp/mutant-tree")
DEFAULT_TARGET = Path("/tmp/mutant-tree/target")
BASE_COMMIT = "701b84e1862a19bf23e51a730668ce2b34cbb65b"


def utc_now() -> str:
    return dt.datetime.now(dt.timezone.utc).isoformat()


def load_ledger() -> list[dict[str, str]]:
    with LEDGER.open(newline="", encoding="utf-8") as stream:
        return list(csv.DictReader(stream, delimiter="\t"))


def load_matrix(path: Path) -> dict:
    with path.open(encoding="utf-8") as stream:
        matrix = json.load(stream)
    if matrix.get("schema_version") != 1:
        raise SystemExit("mutation matrix schema_version 必须为 1")
    ids = set()
    for mutant in matrix.get("mutants", []):
        mid = mutant["id"]
        if not re.fullmatch(r"M[0-9]{4}", mid) or mid in ids:
            raise SystemExit(f"mutant id 非法或重复：{mid}")
        ids.add(mid)
        if mutant.get("retired"):
            if not mutant.get("removal_reason", "").strip():
                raise SystemExit(f"{mid} 已退役但缺少 removal_reason")
            continue
        if not mutant.get("oracles"):
            raise SystemExit(f"{mid} 没有 oracle")
        if mutant["old"] == mutant["new"]:
            raise SystemExit(f"{mid} 的 old/new 相同")
    return matrix


def matrix_digest(matrix: dict) -> str:
    body = json.dumps(matrix, ensure_ascii=False, sort_keys=True).encode()
    return hashlib.sha256(body).hexdigest()


def mutation_fingerprint(file: str, old: str, new: str) -> str:
    body = json.dumps([file, old, new], ensure_ascii=False, sort_keys=True).encode()
    return hashlib.sha256(body).hexdigest()


CANDIDATE_PREFIXES = (
    "src/",
    "crates/",
    "tests/",
    "docs/",
    "Cargo.toml",
    "Cargo.lock",
    "build.rs",
)
CANDIDATE_ROOT_FILES = ("Cargo.toml", "Cargo.lock", "build.rs")


def candidate_digest(tree: Path, target_dirs: set[Path] | None = None) -> str:
    """哈希候选树中会影响测试的全部输入内容。

    逐文件枚举候选输入（已跟踪 + 未跟踪），把相对路径与文件字节一起哈希；构建目录
    与战役写回 /workspace 的账本/证据不属于候选输入。摘要只由内容决定，提交本身
    不改变摘要；工作树与候选树内容一致时摘要相等。
    """
    target_dirs = target_dirs or set()
    tracked = subprocess.check_output(
        ["git", "ls-files", "-z", "--", *CANDIDATE_PREFIXES], cwd=tree
    )
    untracked = subprocess.check_output(
        ["git", "ls-files", "--others", "--exclude-standard", "-z", "--", *CANDIDATE_PREFIXES],
        cwd=tree,
    )
    paths = {
        os.fsdecode(raw)
        for raw in (tracked + untracked).split(b"\0")
        if raw
    }
    digest = hashlib.sha256()
    for relative in sorted(paths):
        path = tree / relative
        if any(_is_relative_to(path, directory) for directory in target_dirs):
            continue
        if not path.is_file():
            # 删除文件由路径本身表达；不能读成空文件，否则与空文件混淆。
            digest.update(b"D\0" + relative.encode("utf-8") + b"\0")
            continue
        data = path.read_bytes()
        digest.update(b"F\0" + relative.encode("utf-8") + b"\0")
        digest.update(str(len(data)).encode("ascii") + b"\0" + data + b"\0")
    return digest.hexdigest()


def _is_relative_to(path: Path, directory: Path) -> bool:
    try:
        path.resolve().relative_to(directory.resolve())
        return True
    except ValueError:
        return False


def sync_workspace_candidate(workspace: Path, tree: Path) -> None:
    """把 /workspace 相对 BASE_COMMIT 的产品、测试、文档及新增测试夹具复制到副本。

    只同步会影响候选测试的输入；tmp/ 下的账本与证据留在 /workspace。先删除候选中
    对应的改动路径，再复制工作树版本，因此 /workspace 的删除也会被反映。
    """
    base = BASE_COMMIT
    diff = subprocess.check_output(
        ["git", "diff", "--name-status", "-z", base, "--", "src", "crates", "tests", "docs", "Cargo.toml", "Cargo.lock", "build.rs"],
        cwd=workspace,
    )
    changes: list[tuple[str, str | None]] = []
    fields = diff.split(b"\0")
    index = 0
    while index < len(fields):
        status = os.fsdecode(fields[index])
        index += 1
        if not status:
            continue
        if status.startswith(("R", "C")):
            old_path = os.fsdecode(fields[index])
            new_path = os.fsdecode(fields[index + 1])
            index += 2
            changes.append(("D", old_path))
            changes.append(("A", new_path))
        else:
            path = os.fsdecode(fields[index])
            index += 1
            changes.append((status[0], path))

    untracked = subprocess.check_output(
        ["git", "ls-files", "--others", "--exclude-standard", "-z", "--", "src", "crates", "tests", "docs"],
        cwd=workspace,
    )
    for raw in untracked.split(b"\0"):
        if raw:
            changes.append(("A", os.fsdecode(raw)))
    # Cargo.lock 在本仓库被 ignore，但它决定实际依赖版本；始终按工作树逐字节同步。
    changes.append(("A", "Cargo.lock"))

    for status, relative in changes:
        destination = tree / relative
        if status == "D":
            if destination.is_file() or destination.is_symlink():
                destination.unlink()
            elif destination.is_dir():
                raise RuntimeError(f"删除候选目录需要人工处理：{relative}")
            continue
        source = workspace / relative
        if not source.is_file():
            raise SystemExit(f"待同步候选文件不存在：{source}")
        destination.parent.mkdir(parents=True, exist_ok=True)
        data = source.read_bytes()
        if not destination.is_file() or destination.read_bytes() != data:
            destination.write_bytes(data)
    print(f"CANDIDATE_SYNC {len(changes)} path operations from {workspace}")


def record_fingerprint(record: dict) -> str:
    if record.get("mutation_fingerprint"):
        return record["mutation_fingerprint"]
    replacement = record.get("replacement", {})
    return mutation_fingerprint(
        record.get("file", ""), replacement.get("old", ""), replacement.get("new", "")
    )


def descendant_pids(pid: int) -> list[int]:
    """读取 /proc，返回 pid 的全部后代（不含 pid 自身）。"""
    children: dict[int, list[int]] = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            stat = (entry / "stat").read_text(encoding="utf-8", errors="replace")
            # comm 可能含空格/括号；ppid 是最后一个 ')' 后的第二个字段。
            rest = stat[stat.rfind(")") + 2 :].split()
            ppid = int(rest[1])
            children.setdefault(ppid, []).append(int(entry.name))
        except (OSError, ValueError, IndexError):
            continue
    found = []
    pending = list(children.get(pid, []))
    while pending:
        child = pending.pop()
        found.append(child)
        pending.extend(children.get(child, []))
    return found


def kill_process_tree(pid: int) -> None:
    pids = descendant_pids(pid) + [pid]
    for victim in pids:
        try:
            os.kill(victim, signal.SIGKILL)
        except ProcessLookupError:
            pass
    try:
        os.killpg(pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass


def run_command(
    command: list[str], cwd: Path, env: dict[str, str], timeout: float
) -> tuple[int | None, str, bool, float]:
    """返回 (exit, 合并输出, 是否超时, 耗时毫秒)。"""
    started = time.monotonic()
    proc = subprocess.Popen(
        command,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        errors="replace",
        start_new_session=True,
    )
    timed_out = False
    try:
        output, _ = proc.communicate(timeout=timeout)
        code = proc.returncode
    except subprocess.TimeoutExpired:
        timed_out = True
        kill_process_tree(proc.pid)
        try:
            output, _ = proc.communicate(timeout=10)
        except subprocess.TimeoutExpired:
            output = ""
        code = None
    elapsed = round((time.monotonic() - started) * 1000, 3)
    return code, output or "", timed_out, elapsed


def cargo_env(target_dir: Path) -> dict[str, str]:
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(target_dir)
    env["CARGO_BUILD_JOBS"] = env.get("MUTANT_BUILD_JOBS", "2")
    # 环境级 oracle 只有显式提供这些开关时才可运行；本战役不伪造 root/QEMU 证据。
    env.pop("DISKEDIT_ROOT", None)
    env.pop("DISKEDIT_REQUIRE_ROOT", None)
    env.pop("DISKEDIT_BASELINE", None)
    env.pop("DISKEDIT_VM_BUNDLE", None)
    return env


def split_oracle(reference: str) -> tuple[str, str]:
    path, symbol = reference.split("::", 1)
    return path, symbol


def cargo_test_command(reference: str, tree: Path, exact_name: str | None = None) -> list[str]:
    path, symbol = split_oracle(reference)
    name = exact_name or symbol.rsplit("::", 1)[-1]
    if path.startswith("tests/") and path.endswith(".rs"):
        target = Path(path).stem
        return [
            "cargo",
            "test",
            "--test",
            target,
            name,
            "--",
            "--exact" if exact_name else "--nocapture",
            "--test-threads=1",
        ]
    if path.startswith("src/") and path.endswith(".rs"):
        return [
            "cargo",
            "test",
            "--lib",
            name,
            "--",
            "--exact" if exact_name else "--nocapture",
            "--test-threads=1",
        ]
    raise ValueError(f"不支持的 oracle 路径：{reference}")


def list_tests(reference: str, tree: Path, env: dict[str, str]) -> tuple[list[str], str]:
    """列出目标测试 binary 中的完整测试名；不执行测试。"""
    path, _ = split_oracle(reference)
    if path.startswith("tests/"):
        base = cargo_test_command(reference, tree)[:-1]
        # cargo test --test <name> <filter> -- ...；换成空过滤与 --list。
        command = ["cargo", "test", "--test", Path(path).stem, "--", "--list"]
    else:
        command = ["cargo", "test", "--lib", "--", "--list"]
    code, output, timed_out, _ = run_command(command, tree, env, 300)
    if timed_out or code != 0:
        return [], output
    names = []
    for line in output.splitlines():
        match = re.match(r"^([A-Za-z0-9_:]+):\s+test\s*$", line.strip())
        if match:
            names.append(match.group(1))
    return names, output


def resolve_exact_name(reference: str, names: list[str]) -> str | None:
    _, symbol = split_oracle(reference)
    leaf = symbol.rsplit("::", 1)[-1]
    if symbol in names:
        return symbol
    leaf_matches = [name for name in names if name.rsplit("::", 1)[-1] == leaf]
    if len(leaf_matches) == 1:
        return leaf_matches[0]
    return None


def parse_failed_tests(output: str) -> list[str]:
    failed = set()
    for line in output.splitlines():
        match = re.match(r"^test\s+(.+?)\s+\.\.\.\s+FAILED\s*$", line.strip())
        if match:
            failed.add(match.group(1))
        match = re.match(r"^----\s+(.+?)\s+stdout\s+----$", line)
        if match:
            failed.add(match.group(1))
    return sorted(failed)


def test_binary_started(output: str) -> bool:
    return bool(
        re.search(r"^running\s+1\s+test", output, re.MULTILINE)
        or re.search(r"^test\s+\S+\s+\.\.\.", output, re.MULTILINE)
    )


def test_binary_ran(output: str) -> bool:
    return bool(
        test_binary_started(output)
        and re.search(r"^test\s+\S+\s+\.\.\.\s+(FAILED|ok)", output, re.MULTILINE)
    )


def classify(code: int | None, output: str, timed_out: bool) -> tuple[str, list[str]]:
    failed = parse_failed_tests(output)
    if timed_out:
        return "timeout", failed
    if code == 0:
        return "survived", failed
    if test_binary_ran(output) and (
        failed
        or "test result: FAILED" in output
        or "panicked at" in output
    ):
        return "killed", failed
    if "could not compile" in output or re.search(r"^error(?:\[E[0-9]+\])?:", output, re.M):
        return "compile_error", failed
    return "runtime_error", failed


def failure_excerpt(output: str, limit: int = 6000) -> str:
    lines = output.splitlines()
    indexes = [i for i, line in enumerate(lines) if "panicked at" in line or "FAILED" in line]
    if indexes:
        start = max(0, indexes[0] - 8)
        end = min(len(lines), max(indexes[-1] + 8, start + 80))
        text = "\n".join(lines[start:end])
    else:
        text = "\n".join(lines[-100:])
    return text[-limit:]


def target_spec(mutant: dict, oracle: str) -> dict:
    for target in mutant["oracles"]:
        if isinstance(target, str):
            if target == oracle:
                return {"oracle": target}
        elif target["oracle"] == oracle:
            return target
    raise KeyError(oracle)


def target_not_killed_reason(mutant: dict, oracle: str) -> str | None:
    for target in mutant["oracles"]:
        if isinstance(target, dict) and target["oracle"] == oracle:
            return target.get("not_killed_reason")
    return None


def contracts_for(
    mutant: dict, oracle: str, output: str, rows_by_oracle: dict[str, list[dict[str, str]]]
) -> list[str]:
    if mutant.get("evidence_only", False):
        return []
    target = target_spec(mutant, oracle)
    mapped = {row["id"]: row for row in rows_by_oracle.get(oracle, [])}
    if "contracts" not in target:
        return sorted(mapped)
    contracts = target["contracts"]
    if isinstance(contracts, list):
        selected = {cid: [] for cid in contracts}
    elif isinstance(contracts, dict):
        selected = contracts
    else:
        raise SystemExit(f"{mutant['id']} {oracle} contracts 必须是 list 或 object")
    killed = []
    for cid, needles in selected.items():
        if cid not in mapped:
            raise SystemExit(f"{mutant['id']} 引用的 {cid} 不属于 mapped oracle {oracle}")
        if isinstance(needles, str):
            needles = [needles]
        if not needles or all(needle in output for needle in needles):
            killed.append(cid)
    return sorted(killed)


def read_existing(path: Path) -> list[dict]:
    if not path.exists():
        return []
    records = []
    with path.open(encoding="utf-8") as stream:
        for line_no, line in enumerate(stream, 1):
            if not line.strip():
                continue
            try:
                records.append(json.loads(line))
            except json.JSONDecodeError as error:
                raise SystemExit(f"{path}:{line_no} JSON 损坏：{error}") from error
    return records


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def restore_file(tree: Path, relative: str, original: bytes) -> dict:
    path = tree / relative
    before = sha256_bytes(original)
    path.write_bytes(original)
    restored = path.read_bytes()
    after = sha256_bytes(restored)
    if restored != original:
        raise RuntimeError(f"恢复后逐字节不符：{relative}")
    return {
        "file": relative,
        "before_sha256": before,
        "restored_sha256": after,
        "byte_exact": True,
    }


def check_tree(tree: Path, target_dir: Path | None = None) -> str:
    if not (tree / ".git").exists() and not (tree.parent / ".git").exists():
        raise SystemExit(f"不是 git worktree：{tree}")
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=tree, text=True).strip()
    if head != BASE_COMMIT:
        raise SystemExit(f"worktree HEAD 必须为 {BASE_COMMIT}，实际 {head}")
    return candidate_digest(tree, {target_dir} if target_dir else None)


def reset_candidate_inputs(tree: Path) -> None:
    """把指定副本的受监控输入恢复到 HEAD，并清除这些目录中的未跟踪文件。"""
    tracked_root_files = [
        name
        for name in CANDIDATE_ROOT_FILES
        if subprocess.run(
            ["git", "cat-file", "-e", f"HEAD:{name}"],
            cwd=tree,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).returncode
        == 0
    ]
    subprocess.run(
        ["git", "checkout", "HEAD", "--", "src/", "crates/", "tests/", "docs/", *tracked_root_files],
        cwd=tree,
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    subprocess.run(
        ["git", "clean", "-fd", "--", "src", "crates", "tests", "docs"],
        cwd=tree,
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--matrix", type=Path, default=MATRIX)
    parser.add_argument("--tree", type=Path, default=DEFAULT_TREE)
    parser.add_argument(
        "--sync-workspace",
        action="store_true",
        help="先把 /workspace 当前候选输入同步到 --tree；仅修改副本，不提交",
    )
    parser.add_argument("--target-dir", type=Path, default=DEFAULT_TARGET)
    parser.add_argument("--timeout", type=float, default=240)
    parser.add_argument("--baseline-timeout", type=float, default=240)
    parser.add_argument("--only", help="逗号分隔的 mutant id 前缀或完整 id")
    parser.add_argument("--baseline-only", action="store_true")
    parser.add_argument("--baseline-all", action="store_true", help="对账本全部 mapped oracle 建基线")
    parser.add_argument("--oracle", help="只基线化指定 oracle，多个用逗号分隔")
    parser.add_argument("--fresh", action="store_true", help="清除本矩阵的旧运行记录")
    parser.add_argument("--write-killers", action="store_true")
    parser.add_argument("--no-resolve", action="store_true", help="跳过 --list 精确解析")
    args = parser.parse_args()

    tree = args.tree.resolve()
    target_dir = args.target_dir.resolve()
    if args.sync_workspace:
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=tree, text=True).strip()
        if head != BASE_COMMIT:
            raise SystemExit(f"同步前候选 HEAD 必须为 {BASE_COMMIT}，实际 {head}")
        reset_candidate_inputs(tree)
        sync_workspace_candidate(WORKSPACE, tree)
    candidate_digest_value = check_tree(tree, target_dir)
    workspace_digest = candidate_digest(WORKSPACE)
    if args.sync_workspace and candidate_digest_value != workspace_digest:
        raise SystemExit(
            "候选同步后 digest 与 /workspace 不一致："
            f"tree={candidate_digest_value} workspace={workspace_digest}"
        )
    matrix = load_matrix(args.matrix)
    digest = matrix_digest(matrix)
    matrix["mutants"] = [m for m in matrix["mutants"] if not m.get("retired")]
    rows = load_ledger()
    mapped_rows = [row for row in rows if row["verdict"] == "mapped"]
    rows_by_oracle: dict[str, list[dict[str, str]]] = {}
    for row in mapped_rows:
        rows_by_oracle.setdefault(row["oracle"], []).append(row)

    known_oracles = set(rows_by_oracle)
    for mutant in matrix["mutants"]:
        expanded = []
        for target in mutant["oracles"]:
            oracle = target if isinstance(target, str) else target["oracle"]
            if oracle == "*":
                expanded.extend(sorted(known_oracles))
            else:
                # 矩阵可以携带账本之外的新增守卫自测；只有带 contracts 的目标
                # 才用于归因旧契约，空 contracts 只要求该变异确实被杀死。
                contracts = target.get("contracts") if isinstance(target, dict) else None
                if oracle not in known_oracles and contracts:
                    raise SystemExit(f"{mutant['id']} 的 oracle 不在 mapped 账本：{oracle}")
                expanded.append(target)
        mutant["oracles"] = expanded

    EVIDENCE.mkdir(parents=True, exist_ok=True)
    LOGS.mkdir(parents=True, exist_ok=True)
    if args.fresh:
        JSONL.write_text("", encoding="utf-8")
        RESTORES.write_text("", encoding="utf-8")
        if LOGS.exists():
            for old_log in LOGS.glob("*.log"):
                old_log.unlink()
    existing = read_existing(JSONL)
    reusable = {}
    for record in existing:
        if record.get("candidate_digest") == candidate_digest_value:
            reusable[(record_fingerprint(record), record["oracle"])] = record

    selected = matrix["mutants"]
    if args.only:
        needles = [part.strip() for part in args.only.split(",") if part.strip()]
        selected = [
            mutant
            for mutant in selected
            if any(mutant["id"] == needle or mutant["id"].startswith(needle) for needle in needles)
        ]

    env = cargo_env(target_dir)
    baseline: dict[str, dict] = {}
    baseline_path = EVIDENCE / "mutation-baseline.json"
    if args.fresh and baseline_path.exists():
        baseline_path.unlink()
    if baseline_path.exists() and not args.fresh:
        baseline_document = json.loads(baseline_path.read_text(encoding="utf-8"))
        if baseline_document.get("candidate_digest") != candidate_digest_value:
            print("BASELINE_STALE candidate_digest 已变化，全部 mapped oracle 重新基线化")
            baseline = {}
        else:
            baseline = baseline_document.get("oracles", baseline_document)
            while set(baseline) == {"base_commit", "oracles"}:
                baseline = baseline["oracles"]

    # 每个测试 binary 只列一次；解析不到唯一完整测试名的 oracle 不允许进入杀死证据。
    list_cache: dict[str, list[str]] = {}

    def exact_for(oracle: str) -> tuple[str | None, str]:
        if args.no_resolve:
            return None, ""
        path, _ = split_oracle(oracle)
        cache_key = path.split("::", 1)[0]
        if cache_key not in list_cache:
            names, output = list_tests(oracle, tree, env)
            list_cache[cache_key] = names
            if not names:
                (LOGS / f"list-{Path(cache_key).stem}.log").write_text(output, encoding="utf-8")
        names = list_cache[cache_key]
        return resolve_exact_name(oracle, names), "" if names else "oracle test list 为空或编译失败"

    if args.baseline_only:
        check_tree(tree, target_dir)
        if args.oracle:
            wanted = {item.strip() for item in args.oracle.split(",") if item.strip()}
            missing = wanted - known_oracles
            if missing:
                raise SystemExit(f"未知 oracle：{sorted(missing)}")
            baseline_oracles = sorted(wanted)
        elif args.baseline_all:
            baseline_oracles = sorted(known_oracles)
        else:
            baseline_oracles = sorted({
                t if isinstance(t, str) else t["oracle"]
                for m in selected
                for t in m["oracles"]
            })
        for oracle in baseline_oracles:
            exact, problem = exact_for(oracle)
            if not exact:
                baseline[oracle] = {"status": "unresolved", "detail": problem}
                print(f"UNRESOLVED {oracle}: {problem}")
                continue
            command = cargo_test_command(oracle, tree, exact)
            code, output, timed_out, elapsed = run_command(command, tree, env, args.baseline_timeout)
            status, failed = classify(code, output, timed_out)
            # 基线必须是 survived（测试通过）；killed 表示基线本身红，不能作为变异杀死。
            ok = status == "survived"
            baseline[oracle] = {
                "status": "green" if ok else "bad_baseline",
                "exit": code,
                "timed_out": timed_out,
                "duration_ms": elapsed,
                "exact_name": exact,
                "failed_tests": failed,
                "recorded_at": utc_now(),
            }
            print(f"{'GREEN' if ok else 'BAD_BASELINE'} {oracle} ({elapsed:.0f} ms)")
        baseline_path.write_text(
            json.dumps(
                {
                    "base_commit": BASE_COMMIT,
                    "candidate_digest": candidate_digest_value,
                    "oracles": baseline,
                },
                ensure_ascii=False,
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        return 0

    # 正式运行要求所有将执行的 oracle 都有绿色基线；没有基线时现场执行一次。
    check_tree(tree, target_dir)
    records: list[dict] = list(existing)
    restore_receipts: dict[str, dict] = {}
    for line in read_existing(RESTORES):
        if line.get("candidate_digest") == candidate_digest_value:
            restore_receipts[(line["mutant"], line["mutation_fingerprint"])] = line
    if args.fresh and RESTORES.exists():
        RESTORES.write_text("", encoding="utf-8")
        restore_receipts = {}
    for mutant in selected:
        mid = mutant["id"]
        relative = mutant["file"]
        path = tree / relative
        if not path.is_file():
            raise SystemExit(f"{mid}: 生产源码不存在：{relative}")
        original_bytes = path.read_bytes()
        original = original_bytes.decode("utf-8")
        count = original.count(mutant["old"])
        if count != 1:
            raise SystemExit(f"{mid}: old 片段命中 {count} 次，要求恰好 1 次：{relative}")

        fingerprint = mutation_fingerprint(relative, mutant["old"], mutant["new"])
        oracles = [
            target if isinstance(target, str) else target["oracle"]
            for target in mutant["oracles"]
        ]
        pending: list[str] = []
        for oracle in oracles:
            key = (fingerprint, oracle)
            if key in reusable:
                print(f"REUSE {mid} {oracle} {reusable[key]['status']}")
                continue
            if baseline.get(oracle, {}).get("status") != "green":
                exact, problem = exact_for(oracle)
                if exact:
                    command = cargo_test_command(oracle, tree, exact)
                    code, output, timed_out, elapsed = run_command(
                        command, tree, env, args.baseline_timeout
                    )
                    status, failed = classify(code, output, timed_out)
                else:
                    code, output, timed_out, elapsed = None, problem, False, 0
                    status, failed = "unresolved", []
                    exact = None
                baseline[oracle] = {
                    "status": "green" if status == "survived" else "bad_baseline",
                    "exit": code,
                    "timed_out": timed_out,
                    "duration_ms": elapsed,
                    "exact_name": exact,
                    "failed_tests": failed,
                    "recorded_at": utc_now(),
                }
                baseline_path.write_text(
                    json.dumps(
                        {
                    "base_commit": BASE_COMMIT,
                    "candidate_digest": candidate_digest_value,
                    "oracles": baseline,
                },
                        ensure_ascii=False,
                        indent=2,
                    )
                    + "\n",
                    encoding="utf-8",
                )
            if baseline.get(oracle, {}).get("status") != "green":
                record = {
                    "schema": 1,
                    "matrix_digest": digest,
                    "candidate_digest": candidate_digest_value,
                    "base_commit": BASE_COMMIT,
                    "mutation_fingerprint": fingerprint,
                    "run_at": utc_now(),
                    "mutant": mid,
                    "file": relative,
                    "oracle": oracle,
                    "status": "baseline_error",
                    "exit": None,
                    "timed_out": False,
                    "duration_ms": 0,
                    "command": [],
                    "failed_tests": [],
                    "contract_ids": [],
                    "replacement": {"old": mutant["old"], "new": mutant["new"]},
                    "description": mutant.get("description", ""),
                }
                records.append(record)
                with JSONL.open("a", encoding="utf-8") as stream:
                    stream.write(json.dumps(record, ensure_ascii=False) + "\n")
                print(f"BASELINE_ERROR {mid} {oracle}")
                continue
            pending.append(oracle)

        if pending:
            path.write_bytes(original.replace(mutant["old"], mutant["new"], 1).encode("utf-8"))
        restored: dict | None = None
        try:
            for oracle in pending:
                exact = baseline[oracle]["exact_name"]
                command = cargo_test_command(oracle, tree, exact)
                started = utc_now()
                code, output, timed_out, elapsed = run_command(
                    command, tree, env, float(mutant.get("timeout", args.timeout))
                )

                status, failed = classify(code, output, timed_out)
                timeout_kill = False
                if (
                    status == "timeout"
                    and mutant.get("allow_killed_by_timeout", False)
                    and baseline.get(oracle, {}).get("status") == "green"
                    and test_binary_started(output)
                ):
                    status = "killed_by_timeout"
                    timeout_kill = True
                    failed = [baseline[oracle]["exact_name"]]
                log_name = f"{mid}-{re.sub(r'[^A-Za-z0-9_.-]+', '_', oracle)}.log"
                (LOGS / log_name).write_text(output, encoding="utf-8")
                cids = (
                    contracts_for(mutant, oracle, output, rows_by_oracle)
                    if status in {"killed", "killed_by_timeout"}
                    else []
                )
                record = {
                    "schema": 1,
                    "matrix_digest": digest,
                    "candidate_digest": candidate_digest_value,
                    "base_commit": BASE_COMMIT,
                    "mutation_fingerprint": fingerprint,
                    "run_at": started,
                    "mutant": mid,
                    "file": relative,
                    "oracle": oracle,
                    "status": status,
                    "exit": code,
                    "timed_out": timed_out,
                    "killed_by_timeout": timeout_kill,
                    "process_group_sigkill": timeout_kill,
                    "expected_test_timeout_seconds": (
                        mutant.get("expected_test_timeout_seconds") if timeout_kill else None
                    ),
                    "duration_ms": elapsed,
                    "command": command,
                    "failed_tests": failed,
                    "failure_excerpt": failure_excerpt(output),
                    "log": str((Path("tmp/evidence/plan/mutation-logs") / log_name)),
                    "contract_ids": cids,
                    "not_killed_reason": (
                        target_not_killed_reason(mutant, oracle) if status == "survived" else None
                    ),
                    "replacement": {"old": mutant["old"], "new": mutant["new"]},
                    "description": mutant.get("description", ""),
                }
                records.append(record)
                with JSONL.open("a", encoding="utf-8") as stream:
                    stream.write(json.dumps(record, ensure_ascii=False) + "\n")
                print(
                    f"{status.upper()} {mid} {oracle} exit={code} "
                    f"{elapsed:.0f} ms contracts={len(cids)}",
                    flush=True,
                )
        finally:
            if pending:
                restored = restore_file(tree, relative, original_bytes)
                after_digest = check_tree(tree, target_dir)
                if after_digest != candidate_digest_value:
                    raise RuntimeError(
                        f"{mid}: 恢复后 candidate_digest 不符：{after_digest} != {candidate_digest_value}"
                    )
                receipt = {
                    "schema": 1,
                    "base_commit": BASE_COMMIT,
                    "candidate_digest": candidate_digest_value,
                    "matrix_digest": digest,
                    "mutation_fingerprint": fingerprint,
                    "mutant": mid,
                    "run_at": utc_now(),
                    **restored,
                    "candidate_digest_after": after_digest,
                    "tree_clean_for_candidate": True,
                }
                restore_receipts[(mid, fingerprint)] = receipt
                with RESTORES.open("a", encoding="utf-8") as stream:
                    stream.write(json.dumps(receipt, ensure_ascii=False) + "\n")
                for record in records:
                    if record.get("mutant") == mid and record.get("candidate_digest") == candidate_digest_value:
                        record["restore"] = receipt

    # 汇总以同一 matrix digest 的最新记录为准；旧 digest 记录不参与 killer。
    current: dict[str, dict] = {}
    matrix_by_id = {mutant["id"]: mutant for mutant in matrix["mutants"]}
    for mutant in matrix["mutants"]:
        fp = mutation_fingerprint(mutant["file"], mutant["old"], mutant["new"])
        current[fp] = mutant
    latest: dict[tuple[str, str], dict] = {}
    for record in records:
        if record.get("candidate_digest") != candidate_digest_value:
            continue
        fp = record_fingerprint(record)
        if fp in current:
            latest[(record["mutant"], record["oracle"])] = record
    mutant_summaries = []
    for mid in sorted({m["id"] for m in matrix["mutants"]}):
        mutant = next(m for m in matrix["mutants"] if m["id"] == mid)
        fp = mutation_fingerprint(mutant["file"], mutant["old"], mutant["new"])
        runs = [r for (m, _), r in latest.items() if m == mid and record_fingerprint(r) == fp]
        if not runs:
            continue
        killed = [r for r in runs if r["status"] in {"killed", "killed_by_timeout"}]
        errors = [r for r in runs if r["status"] not in {"killed", "killed_by_timeout", "survived"}]
        if killed:
            state = "killed"
        elif errors:
            state = "error"
        else:
            state = "survived"
        mutant_summaries.append(
            {
                "mutant": mid,
                "state": state,
                "file": mutant["file"],
                "description": mutant.get("description", ""),
                "replacement": {"old": mutant["old"], "new": mutant["new"]},
                "killed_oracles": sorted(r["oracle"] for r in killed),
                "error_oracles": [
                    {"oracle": r["oracle"], "status": r["status"], "exit": r["exit"]}
                    for r in errors
                ],
                "run_count": len(runs),
                "runs": [
                    {
                        "oracle": r["oracle"],
                        "status": r["status"],
                        "exit": r["exit"],
                        "timed_out": r["timed_out"],
                        "killed_by_timeout": r.get("killed_by_timeout", False),
                        "restore": r.get("restore") or restore_receipts.get((mid, fp)),
                        "duration_ms": r["duration_ms"],
                        "command": r["command"],
                        "failed_tests": r["failed_tests"],
                        "contract_ids": r.get("contract_ids", []),
                        "log": r.get("log"),
                        "run_at": r["run_at"],
                    }
                    for r in sorted(runs, key=lambda item: item["oracle"])
                ],
                "duration_ms": round(sum(r.get("duration_ms", 0) for r in runs), 3),
            }
        )

    killer_map: dict[str, set[str]] = {row["id"]: set() for row in mapped_rows}
    for record in latest.values():
        if record["status"] not in {"killed", "killed_by_timeout"}:
            continue
        for cid in record.get("contract_ids", []):
            killer_map[cid].add(record["mutant"])

    uncovered = [row["id"] for row in mapped_rows if not killer_map[row["id"]]]
    counts = {"killed": 0, "survived": 0, "error": 0}
    error_detail: dict[str, int] = {}
    for item in mutant_summaries:
        counts[item["state"]] += 1
        if item["state"] == "error":
            for error in item["error_oracles"]:
                error_detail[error["status"]] = error_detail.get(error["status"], 0) + 1
    run_counts: dict[str, int] = {}
    for record in latest.values():
        run_counts[record["status"]] = run_counts.get(record["status"], 0) + 1
    summary = {
        "schema": 1,
        "generated_at": utc_now(),
        "base_commit": BASE_COMMIT,
        "candidate_digest": candidate_digest_value,
        "workspace_candidate_digest": workspace_digest,
        "matrix": str(args.matrix),
        "matrix_digest": digest,
        "worktree": str(tree),
        "cargo_target_dir": str(target_dir),
        "mutants_total": len(matrix["mutants"]),
        "mutants_with_current_evidence": len(mutant_summaries),
        "killed": counts["killed"],
        "survived": counts["survived"],
        "error": counts["error"],
        "error_detail": error_detail,
        "oracle_runs_total": len(latest),
        "oracle_run_counts": run_counts,
        "mapped_contracts": len(mapped_rows),
        "covered_mapped_rows": len(mapped_rows) - len(uncovered),
        "uncovered_mapped_rows": uncovered,
        "uncovered_reasons": {
            cid: matrix.get("uncovered_reasons", {}).get(
                cid, "没有绑定到该 oracle 的有效 killed 记录"
            )
            for cid in uncovered
        },
        "mutants": mutant_summaries,
    }
    SUMMARY.write_text(json.dumps(summary, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    if args.write_killers:
        raw_ledger = LEDGER.read_bytes()
        ledger_newline = "\r\n" if b"\r\n" in raw_ledger else "\n"
        with LEDGER.open(newline="", encoding="utf-8") as stream:
            reader = csv.DictReader(stream, delimiter="\t")
            fieldnames = reader.fieldnames
            ledger_rows = list(reader)
        for row in ledger_rows:
            if row["verdict"] == "mapped":
                row["killer"] = ",".join(sorted(killer_map.get(row["id"], set())))
        with LEDGER.open("w", newline="", encoding="utf-8") as stream:
            writer = csv.DictWriter(
                stream, fieldnames=fieldnames, delimiter="\t", lineterminator=ledger_newline
            )
            writer.writeheader()
            writer.writerows(ledger_rows)

    print(
        f"mutants {len(mutant_summaries)}/{len(matrix['mutants'])} with evidence; "
        f"killed={counts['killed']} survived={counts['survived']} "
        f"error={counts['error']}; oracle runs={len(latest)}; "
        f"mapped covered={len(mapped_rows) - len(uncovered)}/{len(mapped_rows)}; "
        f"uncovered={len(uncovered)}"
    )
    if uncovered:
        print("UNCOVERED " + ",".join(uncovered))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
