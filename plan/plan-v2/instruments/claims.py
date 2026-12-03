#!/usr/bin/env python3
"""证据账本校验器。

claims.tsv 每行一条可重放证据。缺字段、自签、未知提交、状态词非法均失败。
"""
from __future__ import annotations

import argparse
import csv
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
LEDGER = ROOT / "tmp" / "plan-v2" / "ledger"
CLAIMS = LEDGER / "claims.tsv"
STATIC_SELF = LEDGER / "static-selfcheck.tsv"

HEADER = [
    "claim", "matrix_row", "invariant", "mechanism", "static_evidence",
    "test", "red_first", "runtime_status", "runtime_evidence",
    "commit", "tree", "implementer", "verifier", "status",
]
STATUS = {"机制已落地", "用例已红过", "静态通过", "运行通过", "未执行", "未复核"}
RUNTIME = {"未执行", "运行通过", "不适用"}
COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")


def read_rows(path: Path) -> list[dict]:
    if not path.exists():
        return []
    with path.open(encoding="utf-8", newline="") as handle:
        return list(csv.DictReader(handle, delimiter="\t"))


def validate(rows: list[dict]) -> list[str]:
    errors: list[str] = []
    for index, row in enumerate(rows, 2):
        ident = row.get("claim") or f"row{index}"
        missing = [key for key in HEADER if key not in row]
        if missing:
            errors.append(f"{ident}: missing columns {missing}")
            continue
        if row["status"] not in STATUS:
            errors.append(f"{ident}: invalid status {row['status']!r}")
        if row["runtime_status"] not in RUNTIME:
            errors.append(f"{ident}: invalid runtime_status {row['runtime_status']!r}")
        if row["commit"] and not COMMIT_RE.match(row["commit"]):
            errors.append(f"{ident}: commit is not a 40-hex hash")
        if row["status"] == "运行通过":
            if not row["commit"]:
                errors.append(f"{ident}: runtime pass without commit")
            if not row["runtime_evidence"]:
                errors.append(f"{ident}: runtime pass without evidence")
            if not row["verifier"]:
                errors.append(f"{ident}: runtime pass without verifier")
            if row["verifier"] and row["verifier"] == row["implementer"]:
                errors.append(f"{ident}: verifier must differ from implementer")
        if row["status"] == "静态通过":
            if not row["static_evidence"]:
                errors.append(f"{ident}: static pass without evidence")
            if not row["mechanism"]:
                errors.append(f"{ident}: static pass without mechanism")
        if row["status"] == "未执行":
            if row["runtime_evidence"]:
                errors.append(f"{ident}: unexecuted row carries runtime evidence")
    return errors


def selftest() -> int:
    good = {key: "x" for key in HEADER}
    good.update({
        "claim": "C-0001", "status": "运行通过", "runtime_status": "运行通过",
        "commit": "a" * 40, "implementer": "alice", "verifier": "bob",
        "runtime_evidence": "cmd: exit 0", "mechanism": "write_bound",
        "static_evidence": "src/x.rs:1", "test": "t", "red_first": "r",
        "matrix_row": "F3", "invariant": "I11", "tree": "b" * 40,
    })
    if validate([good]):
        print("selftest: good row rejected", file=sys.stderr)
        return 1
    bad = dict(good)
    bad["verifier"] = "alice"
    if not validate([bad]):
        print("selftest: self-signed row accepted", file=sys.stderr)
        return 1
    bad2 = dict(good)
    bad2["commit"] = "unknown"
    if not validate([bad2]):
        print("selftest: unknown commit accepted", file=sys.stderr)
        return 1
    print("selftest: ok")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--strict", action="store_true")
    parser.add_argument("--summary", action="store_true")
    parser.add_argument("--selftest", action="store_true")
    args = parser.parse_args()

    if args.selftest:
        return selftest()

    rows = read_rows(CLAIMS)
    errors = validate(rows)
    summary = {
        "claims": len(rows),
        "by_status": {},
        "errors": errors,
        "static_selfcheck": str(STATIC_SELF.relative_to(ROOT)),
    }
    for row in rows:
        key = row.get("status", "")
        summary["by_status"][key] = summary["by_status"].get(key, 0) + 1
    print(json.dumps(summary, ensure_ascii=False, indent=2))

    if errors:
        return 1
    if args.strict and not rows:
        print("strict: no claims recorded", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
