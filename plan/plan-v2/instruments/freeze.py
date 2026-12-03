#!/usr/bin/env python3
"""冻结当前对外面：命令面、测试清单、文档清单、提交与工作树。"""
from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
OUT = ROOT / "tmp" / "plan-v2" / "baseline"
SURFACE = ROOT / "target" / "command-surface.json"


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def git(*args: str) -> str:
    result = subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True)
    if result.returncode != 0:
        return ""
    return result.stdout.strip()


def tracked_files() -> list[Path]:
    files: list[Path] = []
    for pattern in ("tests/*.rs", "docs/**/*.md", "Cargo.toml", "Cargo.lock"):
        files.extend(path for path in ROOT.glob(pattern) if path.is_file())
    return sorted(set(files))


def exit_codes() -> list[dict]:
    path = ROOT / "src" / "app" / "report" / "exit.rs"
    if not path.is_file():
        return []
    text = path.read_text(encoding="utf-8", errors="replace")
    found: dict[int, str] = {}
    for match in re.finditer(r"(\d+)\s*=>", text):
        code = int(match.group(1))
        found.setdefault(code, "match-arm")
    for match in re.finditer(r"ExitCode::from\((\d+)\)", text):
        found.setdefault(int(match.group(1)), "from")
    for match in re.finditer(r"const\s+([A-Z_]+)[^=]*=\s*(\d+)\s*;", text):
        found.setdefault(int(match.group(2)), match.group(1))
    return [{"code": code, "source": source} for code, source in sorted(found.items())]


def build() -> int:
    if not SURFACE.is_file():
        print(f"missing {SURFACE}; run: cargo test --test contract_surface", file=sys.stderr)
        return 1
    OUT.mkdir(parents=True, exist_ok=True)
    frozen = OUT / "command-surface.json"
    frozen.write_bytes(SURFACE.read_bytes())

    documents = []
    for path in tracked_files():
        documents.append({
            "path": path.relative_to(ROOT).as_posix(),
            "sha256": sha256(path),
            "bytes": path.stat().st_size,
        })

    codes = exit_codes()
    with (OUT / "exit-codes.tsv").open("w", encoding="utf-8", newline="") as handle:
        handle.write("code\tsource\n")
        for row in codes:
            handle.write(f"{row['code']}\t{row['source']}\n")

    freeze = {
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "commit": git("rev-parse", "HEAD"),
        "tree": git("write-tree"),
        "dirty": bool(git("status", "--porcelain")),
        "status": git("status", "--porcelain"),
        "command": "cargo test --test contract_surface",
        "surface": {
            "path": frozen.relative_to(ROOT).as_posix(),
            "sha256": sha256(frozen),
            "bytes": frozen.stat().st_size,
        },
        "exit_codes": codes,
        "files": documents,
    }
    (OUT / "freeze.json").write_text(json.dumps(freeze, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({
        "commit": freeze["commit"],
        "dirty": freeze["dirty"],
        "surface": freeze["surface"]["sha256"],
        "files": len(documents),
        "exit_codes": len(codes),
    }, ensure_ascii=False, indent=2))
    return 0


def check() -> int:
    freeze_path = OUT / "freeze.json"
    if not freeze_path.is_file():
        print("freeze.json missing; run without --check first", file=sys.stderr)
        return 1
    freeze = json.loads(freeze_path.read_text(encoding="utf-8"))
    current = sha256(SURFACE)
    errors: list[str] = []
    if current != freeze["surface"]["sha256"]:
        errors.append(f"command surface drift: {current} != {freeze['surface']['sha256']}")
    for item in freeze["files"]:
        path = ROOT / item["path"]
        if not path.is_file():
            errors.append(f"missing {item['path']}")
            continue
        if sha256(path) != item["sha256"]:
            errors.append(f"drift {item['path']}")
    print(json.dumps({"errors": errors, "files": len(freeze["files"])}, ensure_ascii=False, indent=2))
    return 1 if errors else 0


def selftest() -> int:
    sample = Path(__file__).read_bytes()
    first = hashlib.sha256(sample).hexdigest()
    second = hashlib.sha256(sample).hexdigest()
    if first != second:
        print("selftest: unstable hash", file=sys.stderr)
        return 1
    if not re.match(r"^[0-9a-f]{64}$", first):
        print("selftest: bad hash shape", file=sys.stderr)
        return 1
    print("selftest: ok")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--selftest", action="store_true")
    args = parser.parse_args()
    if args.selftest:
        return selftest()
    if args.check:
        return check()
    return build()


if __name__ == "__main__":
    raise SystemExit(main())
