#!/usr/bin/env python3
"""从冻结基线 56bf4f7 机读生成测试契约清单。

契约的粒度是"一个可观测断言"，不是文件：一个 #[test] 一行，shell 脚本一行，
快照/夹具一文件一行。行只由脚本生成，人不写；`check_test_contract.py` 会重新
生成一遍并逐行比对，防止手改或漂移。
"""

import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BASE = "56bf4f7"
STAGE0 = os.path.join(ROOT, "tmp/plan/stage0-ledger.tsv")
OUT = os.path.join(ROOT, "tmp/plan/test-contract.tsv")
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

TEST_RE = re.compile(r"#\[test\]\s*(?:#\[[^\]]*\]\s*)*fn\s+([A-Za-z0-9_]+)")
DOC_RE = re.compile(r"^\s*///\s*(.*)$")


def baseline(path):
    run = subprocess.run(
        ["git", "show", f"{BASE}:{path}"],
        cwd=ROOT,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if run.returncode != 0:
        raise SystemExit(f"无法读取基线文件 {path}: {run.stderr.decode()}")
    return run.stdout.decode("utf-8", errors="replace")


def rust_contracts(text):
    """返回 [(test_name, intent)]，intent 取函数上方最近的 /// 首行。"""
    lines = text.splitlines()
    out = []
    for index, line in enumerate(lines):
        if "#[test]" not in line:
            continue
        window = "\n".join(lines[index : index + 6])
        match = TEST_RE.search(window)
        if not match:
            continue
        name = match.group(1)
        intent = ""
        cursor = index - 1
        while cursor >= 0:
            doc = DOC_RE.match(lines[cursor])
            if doc:
                intent = doc.group(1).strip()
                break
            stripped = lines[cursor].strip()
            if not stripped or stripped.startswith("#["):
                cursor -= 1
                continue
            break
        out.append((name, intent))
    return out


def shell_intent(text):
    for line in text.splitlines()[:12]:
        stripped = line.strip()
        if stripped.startswith("#") and len(stripped) > 2:
            comment = stripped.lstrip("#").strip()
            if comment:
                return comment
    return ""


def rows():
    with open(STAGE0, encoding="utf-8") as handle:
        stage = [line.rstrip("\n").split("\t") for line in handle]
    body = stage[1:]
    out = []
    for record in body:
        if len(record) < 2 or not record[0]:
            continue
        path, category = record[0], record[1]
        text = baseline(path)
        if path.endswith(".rs"):
            for name, intent in rust_contracts(text):
                out.append(
                    {
                        "category": category,
                        "kind": "rust",
                        "old_file": path,
                        "old_test": name,
                        "intent": intent,
                    }
                )
        elif path.endswith(".sh"):
            out.append(
                {
                    "category": category,
                    "kind": "shell",
                    "old_file": path,
                    "old_test": os.path.basename(path),
                    "intent": shell_intent(text),
                }
            )
        else:
            out.append(
                {
                    "category": category,
                    "kind": "asset",
                    "old_file": path,
                    "old_test": os.path.basename(path),
                    "intent": shell_intent(text),
                }
            )
    for number, row in enumerate(out, start=1):
        row["id"] = f"T{number:04d}"
        row["verdict"] = "unadjudicated"
        row["oracle"] = ""
        row["killer"] = ""
        row["notes"] = ""
    return out


def main():
    out_path = OUT
    if len(sys.argv) == 3 and sys.argv[1] == "--out":
        out_path = sys.argv[2]
    data = rows()
    with open(out_path, "w", encoding="utf-8", newline="") as handle:
        handle.write("\t".join(HEADER) + "\n")
        for row in data:
            handle.write("\t".join(row[column] for column in HEADER) + "\n")
    rust = sum(1 for row in data if row["kind"] == "rust")
    print(f"生成 {len(data)} 行：rust 断言 {rust}，shell/asset {len(data) - rust}；输出 {out_path}")


if __name__ == "__main__":
    sys.exit(main())
