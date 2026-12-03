#!/usr/bin/env python3
"""门禁汇总器：逐门运行命令，按退出码下结论，缺证据不按通过。"""
from __future__ import annotations

import argparse
import json
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
PLAN = ROOT / "tmp" / "plan-v2"
LEDGER = PLAN / "ledger"
PY = sys.executable


def cmd(*parts: str) -> str:
    return " ".join(parts)


GATES: dict[str, dict] = {
    "G0": {"desc": "仪器自检", "command": cmd(PY, str(PLAN / "instruments" / "scan.py"), "--selftest") + " && " + cmd(PY, str(PLAN / "instruments" / "matrix.py"), "--selftest") + " && " + cmd(PY, str(PLAN / "instruments" / "claims.py"), "--selftest") + " && " + cmd(PY, str(PLAN / "instruments" / "freeze.py"), "--selftest") + " && " + cmd(PY, str(PLAN / "instruments" / "mutate.py"), "--selftest")},
    "G1": {"desc": "宿主构建与静态检查", "command": "cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings"},
    "G2": {"desc": "架构守卫", "command": "cargo test --test layer_direction --test single_construction --test inventory --test residue"},
    "G3": {"desc": "不变量编译失败", "command": "cargo test --test invariants"},
    "G4": {"desc": "不变量行为", "command": "cargo test --test case_runner"},
    "G5": {"desc": "记录与恢复", "command": "cargo test --test fault_injection"},
    "G6": {"desc": "命令面与拒绝点", "command": "cargo test --test contract_surface --test refusal_claims"},
    "G7": {"desc": "等价与黄金", "command": "cargo test --test equivalence"},
    "G8": {"desc": "故障注入与载体", "command": "cargo test --test qemu_suite"},
    "G9": {"desc": "生成物", "command": "cargo test --test generated_docs"},
    "G10": {"desc": "证据复核", "command": cmd(PY, str(PLAN / "instruments" / "claims.py"), "--strict")},
    "G11": {"desc": "闭合矩阵", "command": cmd(PY, str(PLAN / "instruments" / "matrix.py"), "--strict") + " && " + cmd(PY, str(PLAN / "instruments" / "mutate.py"), "--check")},
    "G12": {"desc": "约定登记", "command": cmd(PY, str(PLAN / "instruments" / "scan.py"), "--only", "E1,E14", "--strict")},
    "G13": {"desc": "静态自检账本", "command": cmd(PY, str(PLAN / "instruments" / "claims.py"), "--strict")},
    "G14": {"desc": "全仓普查", "command": cmd(PY, str(PLAN / "instruments" / "scan.py"), "--strict")},
}


def run(command: str) -> tuple[int, str, str]:
    result = subprocess.run(command, cwd=ROOT, shell=True, capture_output=True, text=True)
    return result.returncode, result.stdout, result.stderr


def selftest() -> int:
    code, _, _ = run(f"{PY} -c \"import sys; sys.exit(1)\"")
    if code == 0:
        print("selftest: failing command treated as pass", file=sys.stderr)
        return 1
    code, out, err = run(GATES["G0"]["command"])
    if code != 0:
        print(f"selftest: G0 failed\n{out}\n{err}", file=sys.stderr)
        return 1
    print("selftest: ok")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--only", default="", help="逗号分隔，如 G0,G14")
    parser.add_argument("--all", action="store_true")
    parser.add_argument("--selftest", action="store_true")
    parser.add_argument("--list", action="store_true")
    args = parser.parse_args()

    if args.selftest:
        return selftest()
    if args.list:
        for key, gate in GATES.items():
            print(f"{key}\t{gate['desc']}\t{gate['command']}")
        return 0

    selected = list(GATES) if args.all else [item.strip() for item in args.only.split(",") if item.strip()]
    if not selected:
        print("no gates selected; use --only G0 or --all", file=sys.stderr)
        return 2

    results = []
    for key in selected:
        gate = GATES.get(key)
        if not gate:
            results.append({"gate": key, "status": "red", "reason": "unknown gate"})
            continue
        code, out, err = run(gate["command"])
        results.append({
            "gate": key,
            "desc": gate["desc"],
            "command": gate["command"],
            "exit": code,
            "status": "green" if code == 0 else "red",
            "stdout_tail": out[-4000:],
            "stderr_tail": err[-4000:],
        })

    commit = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True).stdout.strip()
    payload = {
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "commit": commit,
        "dirty": bool(subprocess.run(["git", "status", "--porcelain"], cwd=ROOT, capture_output=True, text=True).stdout.strip()),
        "results": results,
    }
    LEDGER.mkdir(parents=True, exist_ok=True)
    (LEDGER / "gate-last.json").write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    red = [item for item in results if item["status"] != "green"]
    for item in results:
        print(f"{item['gate']}\t{item['status']}\t{item.get('desc', '')}")
    print(f"gates={len(results)} red={len(red)}")
    return 1 if red else 0


if __name__ == "__main__":
    raise SystemExit(main())
