#!/usr/bin/env python3
"""闭合矩阵账本：解析 02 文档，生成 matrix.tsv，并检查闭合条件。"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
DOC = ROOT / "tmp" / "plan-v2" / "02-逃逸类与闭合矩阵.md"
LEDGER = ROOT / "tmp" / "plan-v2" / "ledger"

STATUS = {"未裁定", "已裁定-成立", "已裁定-不成立", "已闭合"}
HEADER = ["id", "kind", "class", "clause", "mechanism", "test", "gate", "status"]


def cells(line: str) -> list[str]:
    return [cell.strip() for cell in line.strip().strip("|").split("|")]


def parse() -> list[dict]:
    rows: list[dict] = []
    for line in DOC.read_text(encoding="utf-8").splitlines():
        if not line.startswith("|"):
            continue
        parts = cells(line)
        if not parts:
            continue
        ident = parts[0]
        if ident in {"ID", "---"} or not ident[:1] in {"F", "T", "H"}:
            continue
        if ident.startswith("F") and len(parts) >= 8:
            rows.append({
                "id": ident, "kind": "finding", "class": parts[2], "clause": parts[3],
                "mechanism": parts[4], "test": parts[5], "gate": parts[6], "status": parts[7],
            })
        elif ident.startswith("T") and len(parts) >= 8:
            rows.append({
                "id": ident, "kind": "undecided", "class": parts[2], "clause": parts[3],
                "mechanism": parts[4], "test": parts[5], "gate": parts[6], "status": parts[7],
            })
        elif ident.startswith("H") and len(parts) >= 5:
            rows.append({
                "id": ident, "kind": "historical", "class": parts[2], "clause": parts[3],
                "mechanism": "", "test": "", "gate": "", "status": parts[4],
            })
    return rows


def validate(rows: list[dict]) -> list[str]:
    errors: list[str] = []
    seen: set[str] = set()
    for row in rows:
        ident = row["id"]
        if ident in seen:
            errors.append(f"{ident}: duplicate id")
        seen.add(ident)
        if row["status"] not in STATUS:
            errors.append(f"{ident}: invalid status {row['status']!r}")
        if row["status"] == "已闭合":
            for key in ("mechanism", "test", "gate"):
                if not row[key] or row[key] in {"—", "-"}:
                    errors.append(f"{ident}: closed without {key}")
    return errors


def write_ledger(rows: list[dict]) -> Path:
    LEDGER.mkdir(parents=True, exist_ok=True)
    path = LEDGER / "matrix.tsv"
    with path.open("w", encoding="utf-8", newline="") as handle:
        handle.write("\t".join(HEADER) + "\n")
        for row in rows:
            handle.write("\t".join(row.get(key, "") for key in HEADER) + "\n")
    return path


def selftest() -> int:
    rows = parse()
    if not any(row["id"] == "F1" for row in rows):
        print("selftest: F1 missing", file=sys.stderr)
        return 1
    if not any(row["id"] == "T1" for row in rows):
        print("selftest: T1 missing", file=sys.stderr)
        return 1
    print(f"selftest: ok, rows={len(rows)}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--summary", action="store_true")
    parser.add_argument("--strict", action="store_true")
    parser.add_argument("--selftest", action="store_true")
    args = parser.parse_args()

    if args.selftest:
        return selftest()

    rows = parse()
    errors = validate(rows)
    path = write_ledger(rows)
    by_status: dict[str, int] = {}
    for row in rows:
        by_status[row["status"]] = by_status.get(row["status"], 0) + 1
    summary = {
        "rows": len(rows),
        "by_status": by_status,
        "unclosed": sum(1 for row in rows if row["status"] != "已闭合"),
        "errors": errors,
        "ledger": str(path.relative_to(ROOT)),
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2))

    if errors:
        return 1
    if args.strict and any(row["status"] != "已闭合" for row in rows):
        print("strict: unclosed rows remain", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
