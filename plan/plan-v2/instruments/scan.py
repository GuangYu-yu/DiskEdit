#!/usr/bin/env python3
"""全仓逃逸普查扫描器。

只读扫描，不修改源码。输出 tmp/plan-v2/inventory/inventory.tsv。
"""
from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
OUT = ROOT / "tmp" / "plan-v2" / "inventory"
LEDGER = ROOT / "tmp" / "plan-v2" / "ledger"

SKIP_PARTS = {"target", ".git", "tmp", "node_modules", ".trae", ".workbuddy", "rebuild"}


def is_test_path(rel: str) -> bool:
    return (
        rel.startswith("tests/")
        or "/tests/" in rel
        or rel.endswith("/tests.rs")
        or rel.endswith("/tests/mod.rs")
        or rel.endswith("_test.rs")
    )


def scope_ok(scope: str, rel: str, text: str) -> bool:
    if scope == "all":
        return True
    if scope == "decide":
        return rel.startswith("src/app/decide/") or rel == "src/app/lvm.rs"
    if scope == "execute":
        return rel.startswith("src/app/execute/")
    if scope == "record":
        return "record/" in rel or rel.endswith("transaction.rs") or rel.endswith("write.rs")
    if scope == "observe":
        return rel.startswith("src/app/observe/") or "occupancy" in rel
    if scope == "platform":
        return rel.startswith("src/platform/")
    if scope == "not_platform":
        return not rel.startswith("src/platform/")
    if scope == "write_outside_channel":
        return (
            not rel.startswith("src/platform/")
            and rel != "src/app/execute/write.rs"
            and not is_test_path(rel)
        )
    if scope == "tests":
        return is_test_path(rel)
    if scope == "cli_report":
        return rel.startswith("src/app/cli/") or rel.startswith("src/app/report/")
    if scope == "cargo":
        return rel == "Cargo.toml"
    if scope == "credentials":
        return rel in {
            "src/app/execute/token.rs",
            "src/app/decide/confirmed.rs",
        }
    return False


# (class, rule, regex, scope, confidence, comment_only)
RULES: list[tuple[str, str, re.Pattern[str], str, str, bool]] = [
    ("E1", "caller-guarantee", re.compile(r"调用方(必须|需|保证|先)|先证明|假定(上游|调用方)|前提(是|为)|caller must|must be guaranteed"), "all", "high", True),
    ("E3", "sector-fallback", re.compile(r"unwrap_or\(\s*512\s*\)"), "all", "high", False),
    ("E3", "default-fallback", re.compile(r"unwrap_or_default\(\)"), "all", "medium", False),
    ("E3", "let-ok-else", re.compile(r"let\s+Ok\([^)]*\)\s*=\s*.+\s+else\b"), "all", "medium", False),
    ("E3", "err-to-empty", re.compile(r"Err\([^)]*\)\s*=>\s*(None|Vec::new\(\)|Default::default\(\)|false)\b"), "all", "high", False),
    ("E4", "saturating", re.compile(r"\bsaturating_(add|sub|mul|div)\b"), "decide", "high", False),
    ("E4", "as-narrowing", re.compile(r"\bas\s+(u8|u16|u32|u64|usize|i8|i16|i32|i64|isize)\b"), "decide", "medium", False),
    ("E4", "expect", re.compile(r"\.expect\("), "decide", "medium", False),
    ("E4", "raw-mul", re.compile(r"\*\s*(sector|sector_size|extent|block|bytes)\b"), "decide", "medium", False),
    ("E4", "raw-offset-add", re.compile(r"\b(offset|start|position)\s*\+\s*(len|bytes|filled|size)\b"), "execute", "medium", False),
    ("E5", "credential-copy", re.compile(r"derive\([^)]*(Copy|Clone)[^)]*\)"), "credentials", "high", False),
    ("E6", "frame-header", re.compile(r"append_state_file|payload_len|payload_crc|CommittedUnsynced|Checkpoint|checkpoint"), "record", "medium", False),
    ("E6", "completed-flag", re.compile(r"completed\s*[:=]"), "record", "medium", False),
    ("E7", "plan-execute-window", re.compile(r"plan_digest|geometry_generation|stamp|Revalidated|revalidat"), "decide", "low", False),
    ("E8", "surface-source", re.compile(r"exit_of|ExitCode|command-surface|docsgen|generated_docs"), "cli_report", "low", False),
    ("E9", "absent-fold", re.compile(r"Absent|bytes\.is_none\(\)|\.ok\(\)|unwrap_or\("), "observe", "medium", False),
    ("E9", "record-read-fold", re.compile(r"bytes\.is_none\(\)|unavailable|Absent"), "record", "medium", False),
    ("E10", "tool-outcome", re.compile(r"ToolOutcome|Indeterminate|NotStarted|timeout|timed_out"), "execute", "low", False),
    ("E11", "always-true", re.compile(r"assert!\(\s*true\s*\)|assert_eq!\(\s*([^,]+),\s*\1\s*\)"), "tests", "high", False),
    ("E11", "discard-result", re.compile(r"let\s+_\s*=\s*[^;]+;"), "tests", "medium", False),
    ("E11", "ignored-test", re.compile(r"#\[ignore\]"), "tests", "high", False),
    ("E12", "write-at-outside-platform", re.compile(r"\bwrite_at\("), "write_outside_channel", "high", False),
    ("E12", "fileext-outside-platform", re.compile(r"\bFileExt\b"), "write_outside_channel", "high", False),
    ("E13", "exit-construction", re.compile(r"ExitCode::from\(|process::exit\(|ExitCode::(FAILURE|SUCCESS)"), "all", "low", False),
    ("E14", "forbidden-phrase", re.compile(r"理论上|应该不会|一般不会|暂时|先这样|后续补|TODO|旧版也是|不会失败|不会溢出|未覆盖也可以"), "all", "high", True),
    ("E15", "persistence-order", re.compile(r"\bfsync\b|sync_all\(|sync_data\(|rename\(|remove_file\(|set_permissions\("), "execute", "low", False),
    ("E16", "lock-surface", re.compile(r"StateLock|Mutex|RwLock|flock|lock\(\)"), "execute", "low", False),
    ("E17", "platform-stub", re.compile(r"cfg\(target_os|NotSupported|unsupported|unimplemented!|todo!"), "all", "low", False),
    ("E18", "fixture-divergence", re.compile(r"0o755|0o777|set_permissions|PermissionsExt|mock|#\[ignore\]"), "tests", "medium", False),
    ("E19", "doc-drift", re.compile(r"docsgen|generate.*doc|help_text|参考手册"), "all", "low", False),
    ("E20", "panic-profile", re.compile(r"panic\s*=\s*\"(abort|unwind)\""), "cargo", "high", False),
    ("E20", "panic-boundary", re.compile(r"catch_unwind|worker_entry|process::exit"), "all", "low", False),
]

E2_SYMBOLS = re.compile(r"\b(uuid_support|uuid_program|online_grow|exit_of|command-surface)\b")


def read_lines(path: Path) -> list[str]:
    try:
        return path.read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return []


def collect_files() -> list[Path]:
    files: list[Path] = []
    for root_name in ("src", "crates", "tests", "docs"):
        root = ROOT / root_name
        if not root.is_dir():
            continue
        for path in root.rglob("*"):
            if not path.is_file():
                continue
            rel = path.relative_to(ROOT).as_posix()
            if any(part in SKIP_PARTS for part in path.parts):
                continue
            if path.suffix == ".rs" or (root_name == "docs" and path.suffix == ".md"):
                files.append(path)
    cargo = ROOT / "Cargo.toml"
    if cargo.is_file():
        files.append(cargo)
    return sorted(set(files))


def snippet(line: str) -> str:
    text = line.strip().replace("\t", " ")
    return text[:180]


def scan(only: set[str] | None = None) -> list[dict]:
    rows: list[dict] = []
    seen: set[tuple[str, int, str, str]] = set()
    for path in collect_files():
        rel = path.relative_to(ROOT).as_posix()
        lines = read_lines(path)
        for lineno, line in enumerate(lines, 1):
            for cls, rule, pattern, scope, confidence, comment_only in RULES:
                if only and cls not in only:
                    continue
                if not scope_ok(scope, rel, line):
                    continue
                if comment_only and "//" not in line and "/*" not in line and not line.lstrip().startswith("*"):
                    continue
                if not pattern.search(line):
                    continue
                key = (rel, lineno, cls, rule)
                if key in seen:
                    continue
                seen.add(key)
                rows.append({
                    "class": cls,
                    "rule": rule,
                    "path": rel,
                    "line": lineno,
                    "confidence": confidence,
                    "snippet": snippet(line),
                })
            if (not only or "E2" in only) and E2_SYMBOLS.search(line):
                key = (rel, lineno, "E2", "duplicate-symbol")
                if key not in seen:
                    seen.add(key)
                    rows.append({
                        "class": "E2",
                        "rule": "duplicate-symbol",
                        "path": rel,
                        "line": lineno,
                        "confidence": "low",
                        "snippet": snippet(line),
                    })
    rows.sort(key=lambda r: (r["path"], r["line"], r["class"], r["rule"]))
    for index, row in enumerate(rows, 1):
        row["id"] = f"X-{index:04d}"
        row["disposition"] = "未裁定"
        row["owner"] = ""
        row["status"] = "未裁定"
    return rows


def write_outputs(rows: list[dict], files_scanned: int) -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    LEDGER.mkdir(parents=True, exist_ok=True)
    header = ["id", "class", "rule", "path", "line", "confidence", "disposition", "owner", "status", "snippet"]
    with (OUT / "inventory.tsv").open("w", encoding="utf-8", newline="") as handle:
        handle.write("\t".join(header) + "\n")
        for row in rows:
            handle.write("\t".join(str(row.get(key, "")) for key in header) + "\n")
    by_class: dict[str, int] = {}
    by_confidence: dict[str, int] = {}
    for row in rows:
        by_class[row["class"]] = by_class.get(row["class"], 0) + 1
        by_confidence[row["confidence"]] = by_confidence.get(row["confidence"], 0) + 1
    summary = {
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "files_scanned": files_scanned,
        "hits": len(rows),
        "by_class": dict(sorted(by_class.items())),
        "by_confidence": dict(sorted(by_confidence.items())),
        "rules": len(RULES) + 1,
        "note": "所有命中初始为未裁定；必须逐条处置后才能关闭归档。",
    }
    (OUT / "summary.json").write_text(json.dumps(summary, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    log = OUT / "scan-log.txt"
    log.write_text(
        f"files={files_scanned}\nhits={len(rows)}\n"
        + "\n".join(f"{key}={value}" for key, value in sorted(by_class.items()))
        + "\n",
        encoding="utf-8",
    )


def selftest() -> int:
    sample = "let size = reported.unwrap_or(512); // 调用方必须先证明\n"
    hits = [rule for cls, rule, pattern, scope, _, _ in RULES if pattern.search(sample)]
    if not hits:
        print("selftest: no rule matched sample", file=sys.stderr)
        return 1
    if len({rule for _, rule, _, _, _, _ in RULES}) != len(RULES):
        print("selftest: duplicate rule names", file=sys.stderr)
        return 1
    print(f"selftest: ok, rules={len(RULES)}, matched={len(hits)}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--only", default="", help="逗号分隔的类，如 E1,E3")
    parser.add_argument("--summary", action="store_true")
    parser.add_argument("--strict", action="store_true", help="存在未裁定命中即失败")
    parser.add_argument("--selftest", action="store_true")
    args = parser.parse_args()

    if args.selftest:
        return selftest()

    only = {item.strip() for item in args.only.split(",") if item.strip()} or None
    files = collect_files()
    rows = scan(only)
    write_outputs(rows, len(files))

    summary_path = OUT / "summary.json"
    if args.summary and summary_path.exists():
        print(summary_path.read_text(encoding="utf-8"))
    pending = [row for row in rows if row["disposition"] == "未裁定"]
    print(f"scan: files={len(files)} hits={len(rows)} pending={len(pending)}")
    if args.strict and pending:
        print("strict: unclassified hits remain", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
