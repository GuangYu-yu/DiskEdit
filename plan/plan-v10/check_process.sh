#!/usr/bin/env bash
# 过程守卫（R5）：根拓扑与注释叙事词的本地可执行检查。
#
# 用法：tmp/plan/check_process.sh [base]
# base 缺省为计划锚点；HEAD 必须仍以 base 为祖先，即不得换根重挂。
# 不改 CI yml：本脚本是提交前检查，评审清单要求提交前运行一次。
set -u

BASE="${1:-f0c80cb39a38028a96ae57143138b140c6be736c}"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
fail=0
report() {
    printf '%s\n' "$*" >&2
    fail=1
}

if ! git -C "$ROOT" merge-base --is-ancestor "$BASE" HEAD; then
    report "孤儿重挂：HEAD 不是 $BASE 的后代"
fi

# 计划表格每行列数必须与表头一致；对账表漏列会让结论不可机读。
for table in "$ROOT"/tmp/plan/*.tsv; do
    [ -f "$table" ] || continue
    while IFS= read -r line; do
        report "计划表格列数不一致：$line"
    done < <(awk -F'\t' 'NR==1 {want=NF} NF!=want {printf "%s:%d 有 %d 列，表头 %d 列\n", FILENAME, NR, NF, want}' "$table")
done

# 整树替换：单次提交同时删除与新增各不少于 20 个文件。
for commit in $(git -C "$ROOT" rev-list "$BASE..HEAD"); do
    deleted=$(git -C "$ROOT" diff-tree --no-commit-id --name-status -r "$commit" |
        awk '$1 == "D"' | wc -l | tr -d ' ')
    added=$(git -C "$ROOT" diff-tree --no-commit-id --name-status -r "$commit" |
        awk '$1 == "A"' | wc -l | tr -d ' ')
    if [ "$deleted" -ge 20 ] && [ "$added" -ge 20 ]; then
        report "整树替换嫌疑：$commit 删除 $deleted 个、新增 $added 个文件"
    fi
done

# 注释叙事词：只查未提交的 .rs 新增行，且只查注释行。
banned='原实现|改为|兼容|迁移|不再|原先|旧写法|修复了|历史'
hits=$(git -C "$ROOT" diff --unified=0 HEAD -- '*.rs' ':(exclude)tmp/plan' |
    grep -E '^\+' | grep -vE '^\+\+\+' | grep -E "$banned" |
    grep -E '^\+[[:space:]]*(//|/\*|\*)' || true)
if [ -n "$hits" ]; then
    while IFS= read -r line; do
        report "注释叙事词：$line"
    done <<<"$hits"
fi

if [ "$fail" -ne 0 ]; then
    echo "过程守卫：失败" >&2
    exit 1
fi
echo "过程守卫：通过"
