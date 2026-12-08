#!/usr/bin/env python3
"""闭合矩阵校验器：口径见 remediation.md 第 3、6 节。

只做机器能判的事：
- 列数与表头一致；状态只用枚举词。
- closed 行：五列齐；证据文件存在；red_case 指向的 path::symbol 在树内可查；
  anchor_head 是可达的 git 对象，且与当前工作树的受跟踪内容一致（排除计划目录）。
- deferred(residual) 行：证据字段给出一个已在 docs/en/internals.md 登记的 residual 编号。
- stale 行：验收期不允许存在。
"""

import csv
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
LEDGER = os.path.join(ROOT, "tmp/plan/ledger.tsv")
HEADER = [
    "id", "root", "change_point", "mechanism", "red_case", "mutation",
    "gate", "evidence", "anchor_head", "status", "withdraw",
]
STATUSES = {"closed", "deferred(residual)", "open", "stale", "ledger"}
RESIDUAL_RE = re.compile(r"D-[A-Z0-9-]+")


def fail(errors, message):
    errors.append(message)


def read_rows(errors):
    with open(LEDGER, newline="", encoding="utf-8") as handle:
        reader = csv.reader(handle, delimiter="\t")
        rows = list(reader)
    if not rows or rows[0] != HEADER:
        fail(errors, f"表头不符：期望 {HEADER}")
        return []
    out = []
    seen = set()
    for number, row in enumerate(rows[1:], start=2):
        if len(row) != len(HEADER):
            fail(errors, f"第 {number} 行列数 {len(row)}，期望 {len(HEADER)}")
            continue
        record = dict(zip(HEADER, row))
        if record["id"] in seen:
            fail(errors, f"第 {number} 行 id 重复：{record['id']}")
        seen.add(record["id"])
        out.append(record)
    return out


def symbol_exists(relative, symbol, errors, what):
    path = os.path.join(ROOT, relative)
    if not os.path.isfile(path):
        fail(errors, f"{what} 的文件不存在：{relative}")
        return
    with open(path, encoding="utf-8", errors="replace") as handle:
        text = handle.read()
    if symbol not in text:
        fail(errors, f"{what} 的符号在 {relative} 中不存在：{symbol}")


def git(*args):
    return subprocess.run(
        ["git", *args], cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE
    )


def check_closed(record, errors):
    for field in ["mechanism", "red_case", "mutation", "gate", "evidence", "anchor_head"]:
        if not record[field].strip():
            fail(errors, f"{record['id']}：closed 行的 {field} 为空")

    for evidence in record["evidence"].split(","):
        evidence = evidence.strip()
        if not evidence:
            continue
        if not os.path.exists(os.path.join(ROOT, evidence)):
            fail(errors, f"{record['id']}：证据文件不存在：{evidence}")
        tracked = git("ls-files", "--", evidence).stdout.strip()
        if not tracked:
            fail(errors, f"{record['id']}：证据文件未被 git 跟踪：{evidence}")

    if "::" in record["red_case"]:
        relative, symbol = record["red_case"].split("::", 1)
        symbol_exists(relative, symbol, errors, f"{record['id']} red_case")
    if "::" in record["gate"]:
        relative, symbol = record["gate"].split("::", 1)
        symbol_exists(relative, symbol, errors, f"{record['id']} gate")

    anchor = record["anchor_head"].strip()
    if not re.fullmatch(r"[0-9a-f]{7,40}", anchor):
        fail(errors, f"{record['id']}：anchor_head 不是 git 对象标识：{anchor}")
        return
    if git("cat-file", "-e", f"{anchor}^{{commit}}").returncode != 0:
        fail(errors, f"{record['id']}：anchor_head 对象不可达：{anchor}")
        return
    # 锚定对象与当前工作树的受跟踪内容必须是同一棵；计划目录为未跟踪，排除。
    # 计划目录（工作副本 tmp 与归档 plan-v10/plan-v11/plan-v12）不属于产品代码，锚定只核对产品树。
    diff = git(
        "diff",
        "--quiet",
        anchor,
        "--",
        ".",
        ":(exclude)tmp",
        ":(exclude)plan-v10",
        ":(exclude)plan-v11",
        ":(exclude)plan-v12",
    )
    if diff.returncode != 0:
        fail(errors, f"{record['id']}：anchor_head 与当前工作树不是同一棵树（anchor={anchor}）")


def check_residual(record, errors):
    evidence = record["evidence"].strip()
    match = RESIDUAL_RE.search(evidence)
    if not match:
        fail(errors, f"{record['id']}：deferred(residual) 未给出 residual 编号")
        return
    docs = os.path.join(ROOT, "docs/en/internals.md")
    with open(docs, encoding="utf-8") as handle:
        if f"accepted-residual: {match.group(0)}" not in handle.read():
            fail(errors, f"{record['id']}：residual {match.group(0)} 未在 docs/en/internals.md 登记")


def main():
    errors = []
    rows = read_rows(errors)
    for record in rows:
        status = record["status"]
        if status not in STATUSES:
            fail(errors, f"{record['id']}：未知状态 {status!r}")
        elif status == "stale":
            fail(errors, f"{record['id']}：stale 是锚定中间态，验收时不得存在")
        elif status == "closed":
            check_closed(record, errors)
        elif status == "deferred(residual)":
            check_residual(record, errors)
        elif not record["mechanism"].strip():
            fail(errors, f"{record['id']}：{status} 行的 mechanism 为空")
        if status in {"closed", "deferred(residual)"} and not record["withdraw"].strip():
            fail(errors, f"{record['id']}：{status} 行的撤回条件为空")

    if errors:
        print("ledger 校验失败：", file=sys.stderr)
        for error in errors:
            print(f"  - {error}", file=sys.stderr)
        return 1
    print(f"ledger 校验通过：{len(rows)} 行")
    return 0


if __name__ == "__main__":
    sys.exit(main())
