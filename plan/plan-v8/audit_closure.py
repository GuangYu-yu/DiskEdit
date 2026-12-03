#!/usr/bin/env python3
"""closure.tsv 验收校验器：只查账本格式，不跨分支核实实物。

规则（与 06 分册口径一致）：

- 根条目（`root` 非空且不是 `ledger`）的状态只能是 `closed` 或
  `deferred(residual)`；`stale`、`open`、`pending` 在验收态一律判红。
- `deferred(residual)` 必须在机制或证据列挂一个 `D-*`，且证据非空。
- `closed` 必须有红用例、闸与证据三列。
- 闸为 `declarations` 的行，证据写成 `declarations:<名称>`。
- 非根台账行（`root` 为 `ledger` 或空）只要求说明列非空，不参与状态枚举。

实物存在性（测试名、四绿日志）由实现分支回执用 `git grep` 与日志证明，本脚本
不读其它分支，避免把"账本校验"变成"跨分支物证校验"。
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

HEADER = [
    "root",
    "item",
    "location",
    "mechanism",
    "red_case",
    "mutation",
    "gate",
    "evidence",
    "status",
]
ROOT_STATUSES = {"closed", "deferred(residual)"}
REJECTED_STATUSES = {"stale", "open", "pending"}
D_REF = re.compile(r"(?:\bD-\w+|\bD\d+\b)")
DECLARATIONS = re.compile(r"^declarations:\S+")


def validate_rows(rows: list[list[str]]) -> list[str]:
    errors: list[str] = []
    for number, fields in enumerate(rows, start=2):
        if len(fields) != len(HEADER):
            errors.append(f"第 {number} 行有 {len(fields)} 列，应为 {len(HEADER)} 列")
            continue
        root = fields[0].strip()
        mechanism = fields[3].strip()
        red_case = fields[4].strip()
        gate = fields[6].strip()
        evidence = fields[7].strip()
        status = fields[8].strip()

        if root == "" or root == "ledger":
            if not mechanism:
                errors.append(f"第 {number} 行是台账行，说明列不得为空")
            continue

        if status in REJECTED_STATUSES:
            errors.append(f"第 {number} 行（{root}）状态为 {status!r}，验收态不得存留")
            continue
        if status not in ROOT_STATUSES:
            errors.append(f"第 {number} 行（{root}）状态 {status!r} 不在允许枚举内")
            continue
        if not red_case:
            errors.append(f"第 {number} 行（{root}）缺少红用例名")
        if not gate:
            errors.append(f"第 {number} 行（{root}）缺少闸")
        if not evidence:
            errors.append(f"第 {number} 行（{root}）证据列为空")
        if gate == "declarations" and evidence and not DECLARATIONS.match(evidence):
            errors.append(
                f"第 {number} 行（{root}）闸为 declarations，证据须写成 `declarations:<名称>`"
            )
        if status == "deferred(residual)" and not (D_REF.search(mechanism) or D_REF.search(evidence)):
            errors.append(
                f"第 {number} 行（{root}）是 deferred(residual)，必须在机制或证据列挂 `D-*`"
            )
    return errors


def read_table(path: Path) -> list[list[str]]:
    rows: list[list[str]] = []
    header_seen = False
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        fields = line.split("\t")
        if not header_seen:
            if [field.strip() for field in fields] != HEADER:
                raise SystemExit(f"表头应为 {HEADER}，实际为 {[f.strip() for f in fields]}")
            header_seen = True
            continue
        rows.append([field.strip() for field in fields])
    if not header_seen:
        raise SystemExit("closure.tsv 缺少表头")
    return rows


def self_test() -> int:
    base = [
        "R-X",
        "L00/X-00",
        "src/example.rs:1",
        "示例机制",
        "example_test",
        "改回旧形状",
        "G1",
        "v8-R-X-*.log",
        "closed",
    ]
    cases = [
        ("合法 closed", [list(base)], 0),
        (
            "无证据行写成 closed",
            [[*base[:7], "", "closed"]],
            1,
        ),
        (
            "合法 deferred(residual) 带完整挂靠",
            [[*base[:3], "机制引用 D-DECIDABLE", *base[4:8], "deferred(residual)"]],
            0,
        ),
        (
            "deferred 未挂 D-*",
            [[*base[:8], "deferred(residual)"]],
            1,
        ),
        ("stale 不得存留", [[*base[:8], "stale"]], 1),
        ("open 不得存留", [[*base[:8], "open"]], 1),
        (
            "台账行只查说明列",
            [["ledger", "登记", "x", "说明", "", "", "", "", "whatever"]],
            0,
        ),
    ]
    failures = 0
    for name, rows, expected in cases:
        errors = validate_rows(rows)
        actual = 1 if errors else 0
        if actual != expected:
            failures += 1
            print(f"FAIL {name}: 期望退出 {expected}，实际 {actual}：{errors}")
        else:
            print(f"PASS {name}: {'红' if actual else '绿'}")
    return 1 if failures else 0


def main() -> int:
    args = sys.argv[1:]
    if "--self-test" in args:
        return self_test()
    script_dir = Path(__file__).resolve().parent
    path = Path(args[0]) if args else script_dir / "closure.tsv"
    rows = read_table(path)
    errors = validate_rows(rows)
    if errors:
        print("closure.tsv 校验红：")
        for error in errors:
            print(f"  - {error}")
        return 1
    print(f"closure.tsv 校验绿：{len(rows)} 行")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
