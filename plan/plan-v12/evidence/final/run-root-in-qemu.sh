#!/bin/sh
# 在 QEMU 来宾中运行 tests/real_kernel.rs 的完整 24 个场景。
# 宿主只负责启动；loop/mount/LVM 全部发生在来宾内核。
set -eu
cd /workspace
BINARY=$(ls -t target/debug/deps/real_kernel-* | grep -v '\.d$' | head -1)
DISKEDIT_BIN=/workspace/target/debug/DiskEdit
WORK=/tmp/root-vm
INITRAMFS=$WORK/initramfs
rm -rf "$WORK"
for d in bin sbin lib lib64 proc sys dev tmp run workspace/target/debug/deps; do mkdir -p "$WORK/root/$d"; done
ROOT=$WORK/root

copy_exec() {
    original=$(command -v "$1" 2>/dev/null || readlink -f "$1")
    src=$(readlink -f "$original")
    dest="$ROOT$src"
    mkdir -p "$(dirname "$dest")"
    cp "$src" "$dest"
    chmod 755 "$dest"
    if [ "$original" != "$src" ]; then
        mkdir -p "$ROOT$(dirname "$original")"
        ln -sf "$src" "$ROOT$original"
    fi
    ldd "$src" 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i ~ /^\//) print $i}' | sort -u | while read -r lib; do
        mkdir -p "$ROOT$(dirname "$lib")"
        cp -L "$lib" "$ROOT$lib"
    done
}

for tool in sh bash dash mount umount swapon swapoff losetup partx blockdev sfdisk ntfs-3g ntfs-3g.probe \
    mkfs.ext4 e2fsck dumpe2fs resize2fs mkfs.btrfs btrfs mkswap swaplabel mkfs.xfs xfs_growfs \
    xfs_repair xfs_admin xfs_db btrfstune mkfs.fat mkfs.vfat fsck.vfat fsck.fat fatlabel mkfs.exfat fsck.exfat exfatlabel mkntfs mkfs.ntfs ntfsresize ntfsfix ntfslabel ntfsinfo mkfs.f2fs \
    fsck.f2fs resize.f2fs tune2fs fsck xfs_db pvcreate pvresize fsadm vgcreate vgs lvcreate lvextend vgmknodes pvs lvs dmsetup blkid md5sum df \
    truncate sync modprobe kmod id uname cat ls mkdir rm cp mv grep sed awk readlink cut tr head tail expr basename dirname date rmdir sleep chmod poweroff stat touch ln find sort uniq wc; do
    path=$(command -v "$tool" 2>/dev/null || true)
    [ -n "$path" ] || { echo "missing $tool" >&2; exit 1; }
    copy_exec "$path"
done
# fsck 按 fsck.<type> 分派；ext4/ext3/ext2 都由 e2fsck 承担。
for kind in ext2 ext3 ext4; do
    ln -sf /usr/sbin/e2fsck "$ROOT/usr/sbin/fsck.$kind"
    mkdir -p "$ROOT/sbin"
    ln -sf /usr/sbin/e2fsck "$ROOT/sbin/fsck.$kind"
done

# LVM 的多个入口是同一可执行文件的符号链接；复制链接本身。
for tool in pvcreate pvresize fsadm vgcreate vgs lvcreate lvextend vgmknodes pvs lvs; do
    src=$(command -v "$tool")
    dest="$ROOT$src"
    rm -f "$dest"
    cp -a "$src" "$dest"
done
copy_exec "$BINARY"
copy_exec "$DISKEDIT_BIN"
mkdir -p "$ROOT/workspace/target/debug/deps"
cp "$BINARY" "$ROOT/workspace/$BINARY"
cp "$DISKEDIT_BIN" "$ROOT/workspace/target/debug/DiskEdit"

# 通用 shell 工具由静态 busybox 补齐；已复制的真实工具保持优先。
copy_exec /bin/busybox
for applet in $(busybox --list); do
    found=0
    for dir in bin sbin usr/bin usr/sbin; do
        [ -e "$ROOT/$dir/$applet" ] || [ -L "$ROOT/$dir/$applet" ] && found=1
    done
    if [ "$found" -eq 0 ]; then
        mkdir -p "$ROOT/usr/bin"
        ln -sf /bin/busybox "$ROOT/usr/bin/$applet"
    fi
done

# 测试通过 CARGO_MANIFEST_DIR 的编译期路径定位工作区；证据关闭，避免写宿主页。
cat > "$ROOT/init" <<'INIT'
#!/bin/sh
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
export HOME=/root
export LC_ALL=C
export LANG=C
export DISKEDIT_ROOT=1
export DISKEDIT_REQUIRE_ROOT=1
export DISKEDIT_EVIDENCE=0
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mkdir -p /dev/pts /dev/shm
mount -t devpts devpts /dev/pts 2>/dev/null || true
mount -t tmpfs tmpfs /dev/shm 2>/dev/null || true
# 运行期需要可写的 /tmp 与 /run；根文件系统本身也是可写 initramfs。
mkdir -p /run/lock /tmp
cd /workspace
/workspace/target/debug/deps/real_kernel-bin --nocapture --test-threads=1
echo "REAL_KERNEL_EXIT=$?"
sync
poweroff -f 2>/dev/null || exit 0
INIT
# init 里的路径必须与实际二进制名一致。
sed -i "s#real_kernel-bin#$(basename "$BINARY")#" "$ROOT/init"
chmod 755 "$ROOT/init"
ln -sf /usr/bin/dash "$ROOT/bin/sh"
ln -sf /usr/bin/bash "$ROOT/bin/bash"
ln -sf /usr/bin/kmod "$ROOT/sbin/modprobe"
for link in /sbin/mount.ntfs /sbin/mount.ntfs-3g /usr/sbin/mount.ntfs /usr/sbin/mount.ntfs-3g; do
    mkdir -p "$ROOT$(dirname "$link")"
    ln -sf /usr/bin/ntfs-3g "$ROOT$link"
done

# 模块树与 modules.dep；modprobe 在来宾里按 uname -r 查找。
mkdir -p "$ROOT/lib/modules"
cp -a /lib/modules/6.8.0-155-generic "$ROOT/lib/modules/"
# 内核与模块版本一致；实际启动内核来自 /boot。
(cd "$ROOT" && find . | sort | cpio -o -H newc 2>/dev/null | gzip -1 > "$INITRAMFS")

KERNEL=/boot/vmlinuz-6.8.0-155-generic
qemu-system-x86_64 \
    -nodefaults -no-user-config -m 2048 -smp 2 -display none \
    -monitor none -serial stdio \
    -kernel "$KERNEL" -initrd "$INITRAMFS" \
    -append "console=ttyS0,115200 quiet loglevel=2" \
    -machine q35,accel=tcg -cpu max \
    -no-reboot \
    > /tmp/qemu-root-vm.log 2>&1
code=$?
echo "qemu exit=$code"
grep -E '=== PREFLIGHT|=== REAL_KERNEL_SUMMARY|^PASS |^FAIL |test result:|panicked' /tmp/qemu-root-vm.log | tail -80
exit $code
