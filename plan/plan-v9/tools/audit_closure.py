#!/usr/bin/env python3
"""Validate plan-v9 closure.tsv against the decision table.

Usage:
    python tools/audit_closure.py            # structural checks, pending allowed
    python tools/audit_closure.py --accept   # acceptance: no pending/open/stale
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CLOSURE = ROOT / "closure.tsv"
DECISIONS = ROOT / "01-裁决点表.md"

STATUSES = {"closed", "deferred(residual)", "open", "stale", "pending", "ledger"}
ACCEPTED_FINAL = {"closed", "deferred(residual)", "ledger"}
PLACEHOLDERS = {"", "—", "-", "T6 锚定填真实测试名", "锚定后填"}


def red_case_exists(name: str) -> bool:
    """`closed` 行的红用例必须真存在：要么 `cmd:` 命令，要么仓库里有 `fn name`。"""
    if name.startswith("cmd:"):
        return True
    pattern = re.compile(rf"\bfn\s+{re.escape(name)}\b")
    for base in ("src", "tests", "crates"):
        for path in (ROOT.parent.parent / base).rglob("*.rs"):
            if pattern.search(path.read_text(encoding="utf-8", errors="ignore")):
                return True
    return False


def decision_withdrawals() -> dict[str, str]:
    result: dict[str, str] = {}
    for line in DECISIONS.read_text(encoding="utf-8").splitlines():
        if not line.startswith("| D"):
            continue
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        if len(cells) < 7 or not re.fullmatch(r"D\d+", cells[0]):
            continue
        result[cells[0]] = cells[5]
    return result


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--accept", action="store_true")
    args = parser.parse_args()

    errors: list[str] = []
    withdrawals = decision_withdrawals()
    lines = CLOSURE.read_text(encoding="utf-8").splitlines()
    header = lines[0].split("\t")
    expected = [
        "root", "item", "anchor", "mechanism", "red_case", "mutation",
        "gate", "evidence", "status", "d_ref", "withdraw",
    ]
    if header != expected:
        errors.append(f"header mismatch: expected {expected}, got {header}")

    seen: set[tuple[str, str]] = set()
    for lineno, line in enumerate(lines[1:], start=2):
        if not line.strip():
            continue
        cells = line.split("\t")
        if len(cells) != len(expected):
            errors.append(f"L{lineno}: {len(cells)} columns, expected {len(expected)}")
            continue
        row = dict(zip(expected, cells))
        key = (row["root"], row["item"])
        if key in seen:
            errors.append(f"L{lineno}: duplicate root/item {key}")
        seen.add(key)

        status = row["status"]
        if status not in STATUSES:
            errors.append(f"L{lineno}: unknown status {status!r}")
            continue
        if status == "ledger":
            continue
        if not row["anchor"] or not row["mechanism"]:
            errors.append(f"L{lineno}: anchor/mechanism empty")

        if status == "deferred(residual)":
            d_ref = row["d_ref"]
            if d_ref not in withdrawals:
                errors.append(f"L{lineno}: deferred without valid D-* reference: {d_ref!r}")
            elif row["withdraw"] != withdrawals[d_ref]:
                errors.append(
                    f"L{lineno}: withdrawal text differs from {d_ref}:\n"
                    f"  closure:   {row['withdraw']!r}\n"
                    f"  decision:  {withdrawals[d_ref]!r}"
                )
        elif row["d_ref"] or row["withdraw"]:
            errors.append(f"L{lineno}: d_ref/withdraw only allowed on deferred rows")

        if status == "closed":
            if row["red_case"] in PLACEHOLDERS:
                errors.append(f"L{lineno}: closed without a real red test name")
            elif not red_case_exists(row["red_case"]):
                errors.append(
                    f"L{lineno}: closed red_case is neither a real `fn {row['red_case']}` "
                    "nor a `cmd:` command"
                )
            evidence = row["evidence"]
            if evidence in PLACEHOLDERS:
                errors.append(f"L{lineno}: closed without evidence path")
            elif not (ROOT / evidence).exists():
                errors.append(f"L{lineno}: evidence file missing: {evidence}")

        if args.accept and status not in ACCEPTED_FINAL:
            errors.append(f"L{lineno}: acceptance forbids status {status}")

    if errors:
        print(f"FAIL: {len(errors)} problem(s)", file=sys.stderr)
        for error in errors:
            print(f"- {error}", file=sys.stderr)
        return 1

    print(f"OK: {len(seen)} rows" + (" (accept)" if args.accept else ""))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
