#!/usr/bin/env python3
"""变异验证：应用补丁后，指定用例必须变红。"""
from __future__ import annotations

import argparse
import csv
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
LEDGER = ROOT / "tmp" / "plan-v2" / "ledger"
TABLE = LEDGER / "mutations.tsv"
HEADER = ["id", "matrix_row", "test_command", "mutation_patch", "expected_red", "last_run", "status"]


def rows() -> list[dict]:
    if not TABLE.exists():
        return []
    with TABLE.open(encoding="utf-8", newline="") as handle:
        return list(csv.DictReader(handle, delimiter="\t"))


def validate(items: list[dict]) -> list[str]:
    errors: list[str] = []
    for index, row in enumerate(items, 2):
        ident = row.get("id") or f"row{index}"
        for key in HEADER:
            if key not in row:
                errors.append(f"{ident}: missing {key}")
        if row.get("expected_red") not in {"red", "green"}:
            errors.append(f"{ident}: expected_red must be red or green")
        patch = ROOT / row.get("mutation_patch", "")
        if row.get("mutation_patch") and not patch.is_file():
            errors.append(f"{ident}: patch not found {row['mutation_patch']}")
        if not row.get("test_command"):
            errors.append(f"{ident}: empty test_command")
    return errors


def run_one(row: dict) -> dict:
    patch = ROOT / row["mutation_patch"]
    with tempfile.TemporaryDirectory(prefix="diskedit-mutate-") as tmp:
        worktree = Path(tmp) / "tree"
        add = subprocess.run(
            ["git", "worktree", "add", "--detach", str(worktree), "HEAD"],
            cwd=ROOT, capture_output=True, text=True,
        )
        if add.returncode != 0:
            return {"id": row["id"], "status": "error", "reason": add.stderr[-2000:]}
        try:
            apply = subprocess.run(
                ["git", "apply", str(patch)], cwd=worktree, capture_output=True, text=True,
            )
            if apply.returncode != 0:
                return {"id": row["id"], "status": "error", "reason": apply.stderr[-2000:]}
            tested = subprocess.run(row["test_command"], cwd=worktree, shell=True, capture_output=True, text=True)
            expected = row["expected_red"]
            observed = "red" if tested.returncode != 0 else "green"
            ok = observed == expected
            return {
                "id": row["id"],
                "status": "ok" if ok else "unexpected",
                "expected": expected,
                "observed": observed,
                "exit": tested.returncode,
                "stderr_tail": tested.stderr[-1000:],
            }
        finally:
            subprocess.run(["git", "worktree", "remove", "--force", str(worktree)], cwd=ROOT, capture_output=True, text=True)


def selftest() -> int:
    good = {key: "x" for key in HEADER}
    good.update({"id": "M-1", "expected_red": "red", "test_command": "true", "mutation_patch": ""})
    if validate([good]):
        print("selftest: empty patch row rejected", file=sys.stderr)
        return 1
    bad = dict(good)
    bad["expected_red"] = "maybe"
    if not validate([bad]):
        print("selftest: bad expected_red accepted", file=sys.stderr)
        return 1
    print("selftest: ok")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--run", action="store_true")
    parser.add_argument("--selftest", action="store_true")
    args = parser.parse_args()

    if args.selftest:
        return selftest()

    items = rows()
    errors = validate(items)
    if args.check or not args.run:
        print(json.dumps({"mutations": len(items), "errors": errors}, ensure_ascii=False, indent=2))
        return 1 if errors else 0

    results = [run_one(row) for row in items]
    LEDGER.mkdir(parents=True, exist_ok=True)
    (LEDGER / "mutations-last.json").write_text(json.dumps(results, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    bad = [item for item in results if item["status"] != "ok"]
    for item in results:
        print(json.dumps(item, ensure_ascii=False))
    return 1 if bad else 0


if __name__ == "__main__":
    raise SystemExit(main())
