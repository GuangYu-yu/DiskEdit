#!/usr/bin/env bash
# R7：internals「续跑边界」的声明与代码事实双向对账。
#
# 代码事实由 catalog 的尺寸回读行给出；文档不得再保留被代码否定的旧声明，
# 且必须陈述当前事实。任一侧不成立即红。
set -u

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
EN="$ROOT/docs/en/internals.md"
ZH="$ROOT/docs/zh/internals.md"
CATALOG="$ROOT/crates/core/src/fs/catalog.rs"
fail=0
report() {
    printf '%s\n' "$*" >&2
    fail=1
}

# 代码事实：xfs 有尺寸探针（读挂载点），f2fs 以工具退出码为结果。
grep -q 'XFS_SIZE_READ' "$CATALOG" || report "代码缺失 XFS 尺寸探针行"
grep -q 'XfsDataGeometry' "$CATALOG" || report "代码缺失 xfs 几何解析"
grep -q 'F2FS_SIZE_READ' "$CATALOG" || report "代码缺失 f2fs 尺寸结论行"

# 文档不得再声明已被代码否定的旧事实。
grep -q 'not shrunk / verified / unverified' "$EN" &&
    report "en 仍声明收缩三态"
grep -q '未收缩 / 已验证 / 未验证' "$ZH" &&
    report "zh 仍声明收缩三态"
grep -q 'f2fs, xfs and vfat have no read-back' "$EN" &&
    report "en 仍称 xfs 无回读"
grep -q 'f2fs、xfs 与 vfat 没有读回' "$ZH" &&
    report "zh 仍称 xfs 无回读"

# 文档必须陈述当前事实：xfs 读挂载点、f2fs 以退出码为结果。
grep -qiE 'xfs[^.]*mount point' "$EN" || report "en 未陈述 xfs 读挂载点"
grep -qE 'xfs[^。]*挂载点' "$ZH" || report "zh 未陈述 xfs 读挂载点"
grep -qiE 'f2fs[^.]*exit code' "$EN" || report "en 未陈述 f2fs 以退出码为结果"
grep -qE 'f2fs[^。]*退出码' "$ZH" || report "zh 未陈述 f2fs 以退出码为结果"

if [ "$fail" -ne 0 ]; then
    echo "文档对账：失败" >&2
    exit 1
fi
echo "文档对账：通过"
