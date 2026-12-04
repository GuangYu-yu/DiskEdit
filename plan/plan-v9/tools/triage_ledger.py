#!/usr/bin/env python3
"""Verify that every main-table row of review-input/ledger.md is triaged exactly once.

The ledger repeats a header for each of the 14 review tracks. A main table starts
at a header row containing 位置/Location and 保证/Guarantee; subsequent `|` rows
until a blank line are counted. Summary tables (保证表态 etc.) are not counted.
"""

from __future__ import annotations

import argparse
import csv
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LEDGER = ROOT / "review-input" / "ledger.md"
TRIAGE = ROOT / "ledger-triage.tsv"
DISPOSITIONS = {"covered", "excluded", "new-item", "contract", "runtime-only"}


def ledger_rows() -> list[int]:
    rows: list[int] = []
    in_main_table = False
    header_pending = False
    for lineno, line in enumerate(LEDGER.read_text(encoding="utf-8").splitlines(), start=1):
        if not line.startswith("|"):
            # 表头与首行数据之间允许空行（ledger.md 的 M 路就是这样排的）；
            # 只有已经出现数据行之后，非表格行才结束该表。
            if header_pending:
                continue
            in_main_table = False
            continue
        if ("位置" in line or "Location" in line) and ("保证" in line or "Guarantee" in line):
            in_main_table = True
            header_pending = True
            continue
        if not in_main_table:
            continue
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        if all(set(cell) <= {"-", ":"} and cell for cell in cells):
            continue
        if cells and cells[0]:
            header_pending = False
            rows.append(lineno)
    return rows


def path_like_rows() -> list[int]:
    """所有位于主表（表头含 位置+保证）内的源码位置行；这些行必须被解析器收下。"""
    rows: list[int] = []
    in_main_table = False
    for lineno, line in enumerate(LEDGER.read_text(encoding="utf-8").splitlines(), start=1):
        if not line.startswith("|"):
            in_main_table = False
            continue
        if ("位置" in line or "Location" in line) and ("保证" in line or "Guarantee" in line):
            in_main_table = True
            continue
        if not in_main_table:
            continue
        first = line.strip().strip("|").split("|")[0].strip().replace("\\", "/")
        if first.startswith("src/") or first.startswith("crates/"):
            rows.append(lineno)
    return rows


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--init", action="store_true", help="emit a skeleton triage TSV")
    args = parser.parse_args()

    expected = ledger_rows()
    # 自检：首列是源码位置的每一行都必须落在主表解析结果里；否则表头识别或
    # 空行处理漏行，后续“逐行分流”会静默少算。
    uncaptured = sorted(set(path_like_rows()) - set(expected))
    if uncaptured:
        print(
            f"FAIL: {len(uncaptured)} source-row(s) outside the parsed main tables: "
            + ", ".join(f"L{lineno}" for lineno in uncaptured),
            file=sys.stderr,
        )
        return 1
    if args.init:
        with TRIAGE.open("w", encoding="utf-8", newline="") as handle:
            writer = csv.writer(handle, delimiter="\t", lineterminator="\n")
            writer.writerow(["ledger_line", "disposition", "ref"])
            for lineno in expected:
                writer.writerow([lineno, "", ""])
        print(f"wrote {len(expected)} skeleton rows to {TRIAGE.name}")
        return 0

    if not TRIAGE.exists():
        print(f"FAIL: {TRIAGE.name} missing; run --init", file=sys.stderr)
        return 1

    errors: list[str] = []
    seen: list[int] = []
    with TRIAGE.open(encoding="utf-8", newline="") as handle:
        reader = csv.DictReader(handle, delimiter="\t")
        if reader.fieldnames != ["ledger_line", "disposition", "ref"]:
            errors.append(f"bad header: {reader.fieldnames}")
        for row in reader:
            try:
                lineno = int(row["ledger_line"])
            except (TypeError, ValueError):
                errors.append(f"bad ledger_line: {row['ledger_line']!r}")
                continue
            seen.append(lineno)
            if row["disposition"] not in DISPOSITIONS:
                errors.append(f"L{lineno}: invalid disposition {row['disposition']!r}")
            if row["disposition"] in {"covered", "new-item", "contract"} and not row["ref"]:
                errors.append(f"L{lineno}: {row['disposition']} requires a ref")

    missing = sorted(set(expected) - set(seen))
    extra = sorted(set(seen) - set(expected))
    duplicates = sorted({line for line in seen if seen.count(line) > 1})
    if missing:
        errors.append(f"missing ledger lines: {missing[:20]}{' ...' if len(missing) > 20 else ''}")
    if extra:
        errors.append(f"lines not in main ledger tables: {extra[:20]}")
    if duplicates:
        errors.append(f"duplicate lines: {duplicates[:20]}")

    if errors:
        print(f"FAIL: {len(errors)} problem(s); expected {len(expected)} ledger rows", file=sys.stderr)
        for error in errors[:40]:
            print(f"- {error}", file=sys.stderr)
        return 1

    print(f"OK: {len(expected)} ledger rows triaged")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
