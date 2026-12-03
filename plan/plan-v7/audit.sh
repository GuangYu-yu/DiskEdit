#!/usr/bin/env bash
# 审计计划：锚点是否可解析、证据是否齐全、测试是否全部被归类。
# 状态由锚点与证据推导，不读取任何手写状态。CI 的 YAML 只由 Rust 测试解析一次，
# 这里不再重复解析，避免两套解析给出不同结论。

set -uo pipefail

PLAN=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$PLAN/../../.." && pwd)
PROPS="$PLAN/properties.tsv"
BASE="$PLAN/tests.baseline"
MODE=${1:---report}

# 工作树必须与当前提交一致：否则证据描述的是另一棵树，不能拿来闭合。
CLEAN=1
if [ -n "$(git -C "$ROOT" status --porcelain 2>/dev/null)" ]; then
    CLEAN=0
fi

# 锚点指纹：锚点一变，旧证据自动失效，不能拿旧结论闭合新机制。
anchor_hash() {
    printf '%s' "$1" | shasum -a 256 | cut -d' ' -f1
}

# 剥掉注释再匹配锚点：注释里提到符号不算机制存在。
strip_comments() {
    perl -0pe 's{/\*.*?\*/}{}gs; s{^\s*//!.*$}{}mg; s{^\s*///.*$}{}mg; s{//.*$}{}mg' "$1"
}

# 证据必须能读出结论：门名、当前提交、锚点指纹、nonce、执行器与加速方式；
# 重档还要求实际跑过（passed>0、skipped==0、不允许 not_applicable）。
# 空文件、只有 {}、旧提交或脏工作树上的结论都不算证据。
evidence_ok() {
    local file=$1 expected_anchor=$2
    local gate passed skipped commit resolved head
    [ "$CLEAN" -eq 1 ] || return 1
    [ -s "$file" ] || return 1
    grep -q '"gate"' "$file" || return 1
    grep -qE '"nonce"[[:space:]]*:[[:space:]]*"[^"]+"' "$file" || return 1
    grep -qE "\"anchor\"[[:space:]]*:[[:space:]]*\"$expected_anchor\"" "$file" || return 1
    grep -qE '"exit"[[:space:]]*:[[:space:]]*0([^0-9]|$)' "$file" || return 1
    grep -qE '"failed"[[:space:]]*:[[:space:]]*[1-9]' "$file" && return 1

    commit=$(sed -n 's/.*"commit"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$file" | head -1)
    [ -n "$commit" ] || return 1
    head=$(git -C "$ROOT" rev-parse HEAD 2>/dev/null) || return 1
    resolved=$(git -C "$ROOT" rev-parse --verify "$commit^{commit}" 2>/dev/null) || return 1
    [ "$resolved" = "$head" ] || return 1

    gate=$(sed -n 's/.*"gate"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$file" | head -1)
    case "$gate" in
    root | carrier | equivalence)
        grep -qE '"executor"[[:space:]]*:[[:space:]]*"[^"]+"' "$file" || return 1
        grep -qE '"acceleration"[[:space:]]*:[[:space:]]*"[^"]+"' "$file" || return 1
        if grep -qE '"not_applicable"[[:space:]]*:[[:space:]]*true' "$file"; then
            return 1
        fi
        passed=$(sed -n 's/.*"passed"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$file" | head -1)
        skipped=$(sed -n 's/.*"skipped"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$file" | head -1)
        [ -n "$passed" ] && [ "$passed" -gt 0 ] || return 1
        [ -n "$skipped" ] && [ "$skipped" -eq 0 ] || return 1
        if [ "$gate" = carrier ]; then
            grep -qE '"no_network"[[:space:]]*:[[:space:]]*true' "$file" || return 1
            grep -qE '"acceleration"[[:space:]]*:[[:space:]]*"kvm"' "$file" || return 1
        fi
        ;;
    *)
        # 轻档：不适用只在未声明能力时允许，且必须给出原因。
        if grep -qE '"not_applicable"[[:space:]]*:[[:space:]]*true' "$file"; then
            grep -qE '"required"[[:space:]]*:[[:space:]]*false' "$file" || return 1
            grep -qE '"why"[[:space:]]*:[[:space:]]*"[^"]+"' "$file" || return 1
        fi
        ;;
    esac
    return 0
}

# 锚点形如 `路径::记号`：文件里必须出现该记号（去掉注释后）。
anchor_ok() {
    local anchor=$1
    local file=${anchor%%::*} needle=${anchor#*::} body
    [ -f "$ROOT/$file" ] || return 1
    body=$(strip_comments "$ROOT/$file")
    grep -qF -- "$needle" <<<"$body"
}

# 证据按锚点指纹查找：声明路径只是方便人读，harness 写哪儿由它自己决定。
# 同一锚点有多份（通过之后的"不适用"运行会另写一份）时，取任意一份能通过校验的。
find_evidence() {
    local declared=$1 hash=$2 file
    [ "$CLEAN" -eq 1 ] || return 1
    if [ -f "$ROOT/$declared" ] && evidence_ok "$ROOT/$declared" "$hash"; then
        printf '%s' "$ROOT/$declared"
        return 0
    fi
    for file in "$ROOT"/tmp/evidence/*.json; do
        [ -f "$file" ] || continue
        grep -qE "\"anchor\"[[:space:]]*:[[:space:]]*\"$hash\"" "$file" || continue
        if evidence_ok "$file" "$hash"; then
            printf '%s' "$file"
            return 0
        fi
    done
    return 1
}

if [ "$CLEAN" -eq 0 ]; then
    echo "工作树有未提交改动：所有证据一律不成立"
fi

printf '%-4s %-4s %-4s %s\n' id 锚点 证据 性质
closed=0; open=0; pending=0
while IFS=$'\t' read -r id invariant anchor falsifier evidence; do
    [ -z "${id:-}" ] && continue
    [ "$id" = "id" ] && continue
    if anchor_ok "$anchor"; then
        if find_evidence "$evidence" "$(anchor_hash "$anchor")" >/dev/null; then
            state=closed; closed=$((closed + 1)); a=有; e=有
        else
            state=open; open=$((open + 1)); a=有; e=缺
        fi
    else
        state=pending; pending=$((pending + 1)); a=缺; e=缺
    fi
    printf '%-4s %-4s %-4s %s\n' "$id" "$a" "$e" "$invariant"
done < "$PROPS"

echo
echo "closed=$closed open=$open pending=$pending"

# 测试文件基线：首次运行建立；之后新增文件未出现在清单锚点或基线中即失败，
# 已登记的文件被删除也要显式从基线移除，不能让基线悄悄失真。
untracked=0
baseline_missing=0
stale=0
if [ -f "$BASE" ]; then
    while IFS= read -r rel; do
        [ -z "$rel" ] && continue
        [ -e "$ROOT/$rel" ] || {
            echo "基线中已删除的测试文件: $rel"
            stale=$((stale + 1))
        }
    done < "$BASE"
    for file in "$ROOT"/tests/*.rs; do
        rel="tests/$(basename "$file")"
        grep -qxF "$rel" "$BASE" && continue
        grep -qF "$rel::" "$PROPS" && continue
        echo "未归类的测试文件: $rel"
        untracked=$((untracked + 1))
    done
else
    echo "缺少测试基线: ${BASE}；拒绝自举，先人工确认现有测试清单"
    baseline_missing=1
fi

# 旧机制不得回潮。
residue=0
while IFS= read -r hit; do
    [ -z "$hit" ] && continue
    echo "残留: $hit"
    residue=$((residue + 1))
done < <(grep -rnE 'debootstrap|DISKEDIT_QEMU_MIRROR' \
    "$ROOT/tests" "$ROOT/.github/workflows" 2>/dev/null)

dirty=$((1 - CLEAN))

# 每次审计留快照：计划推进本身也要有执行痕迹。
commit=$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)
stamp=$(date +%Y%m%dT%H%M%S)
snapshot="$ROOT/tmp/evidence/v7-audit-$stamp.json"
mkdir -p "$(dirname "$snapshot")"
printf '{"gate":"plan-audit","commit":"%s","closed":%d,"open":%d,"pending":%d,"residue":%d,"untracked":%d,"baseline_missing":%d,"stale":%d,"dirty":%d}\n' \
    "$commit" "$closed" "$open" "$pending" "$residue" \
    "${untracked:-0}" "${baseline_missing:-0}" "${stale:-0}" "$dirty" > "$snapshot"

if [ "$MODE" = "--check" ]; then
    if [ ! -s "$PROPS" ]; then
        echo "属性清单为空: $PROPS"
    fi
    if [ "$closed" -eq 0 ]; then
        echo "没有任何闭合项；不能凭空清单通过"
    fi
    if [ -s "$PROPS" ] && [ "$closed" -gt 0 ] \
        && [ "$open" -eq 0 ] && [ "$pending" -eq 0 ] \
        && [ "$residue" -eq 0 ] && [ "$untracked" -eq 0 ] \
        && [ "$baseline_missing" -eq 0 ] && [ "${stale:-0}" -eq 0 ] \
        && [ "$dirty" -eq 0 ]; then
        echo "审计通过"
    else
        echo "审计未通过"
        exit 1
    fi
fi
