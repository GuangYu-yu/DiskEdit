//! 盘上内容识别：按字节区间比对签名。
//!
//! 输入是已打开的句柄、区间起点与长度；输出只有内容类别。具体偏移与魔术字只
//! 在这里出现，上层拿到的是 `ContentKind`。读失败与"没有已知签名"严格区分：
//! 后者是 [`ContentKind::Unknown`]，前者是 `Err`。

use diskedit_core::fs::{ContentKind, FsKind};

use super::{PlatformError, PlatformResult, TargetHandle};

const SQUASHFS_MAGIC: &[u8; 4] = b"hsqs";
const EROFS_MAGIC: [u8; 4] = [0xE2, 0xE1, 0xF5, 0xE0];
const LUKS_MAGIC: &[u8; 6] = b"LUKS\xba\xbe";
const BITLOCKER_MAGIC: &[u8; 8] = b"-FVE-FS-";
const BCACHEFS_MAGIC_OFFSET: u64 = 4096 + 24;
const BCACHEFS_MAGIC: [u8; 16] = [
    0xc6, 0x85, 0x73, 0xf6, 0x66, 0xce, 0x90, 0xa9, 0xd9, 0x6a, 0x60, 0xcf, 0x80, 0x3d, 0xf7, 0xef,
];
const JFS_SB_OFFSET: u64 = 32768;
const JFS_MAGIC: &[u8; 4] = b"JFS1";
const UDF_VRS_OFFSET: u64 = 32768;
const UDF_VRS_MAGIC: &[u8; 5] = b"BEA01";
const REISERFS_MAGIC_OFFSET: u64 = 65536 + 52;
const REISERFS_MAGICS: [&[u8]; 3] = [b"ReIsErFs", b"ReIsEr2Fs", b"ReIsEr3Fs"];
const EXT_MAGIC: u16 = 0xEF53;
pub(crate) const SWAP_MAGIC: &[u8; 10] = b"SWAPSPACE2";
/// 本机 swapon 能处理的页大小。
const SWAPON_PAGES: [u64; 4] = [4096, 8192, 16384, 65536];
/// 能认出 swap 元数据的页大小（libblkid 口径，含 32K）。
const BLKID_PAGES: [u64; 5] = [4096, 8192, 16384, 32768, 65536];

/// 识别一段区间的内容类别。
pub fn identify(
    handle: &dyn TargetHandle,
    base: u64,
    len_bytes: u64,
) -> PlatformResult<ContentKind> {
    let reader = Reader {
        handle,
        base,
        len: len_bytes,
    };
    let hit = |offset: u64, len: usize| reader.read(offset, len);

    if hit(0, 4)?.as_deref() == Some(SQUASHFS_MAGIC)
        && hit(0, 96)?.is_some_and(|bytes| valid_squashfs(&bytes))
    {
        return Ok(ContentKind::Filesystem(FsKind::Squashfs));
    }
    if hit(1024, 4)?.as_deref() == Some(&EROFS_MAGIC)
        && hit(1024, 128)?.is_some_and(|bytes| valid_erofs(&bytes))
    {
        return Ok(ContentKind::Filesystem(FsKind::Erofs));
    }
    if hit(1024, 1024)?.is_some_and(|bytes| valid_ext(&bytes)) {
        return Ok(ContentKind::Filesystem(FsKind::Ext));
    }
    if hit(0, 256)?.is_some_and(|bytes| valid_xfs(&bytes)) {
        return Ok(ContentKind::Filesystem(FsKind::Xfs));
    }
    if hit(0x10000, 176)?.is_some_and(|bytes| valid_btrfs(&bytes)) {
        return Ok(ContentKind::Filesystem(FsKind::Btrfs));
    }
    for offset in [0x400u64, 0x1400] {
        if let Some(bytes) = hit(offset, 128)?
            && valid_f2fs(&bytes)
        {
            return Ok(ContentKind::Filesystem(FsKind::F2fs));
        }
    }
    if hit(0, 512)?.is_some_and(|bytes| valid_exfat(&bytes)) {
        return Ok(ContentKind::Filesystem(FsKind::Exfat));
    }
    if hit(0, 512)?.is_some_and(|bytes| valid_vfat(&bytes)) {
        return Ok(ContentKind::Filesystem(FsKind::Vfat));
    }
    if hit(0, 512)?.is_some_and(|bytes| valid_ntfs(&bytes)) {
        return Ok(ContentKind::Filesystem(FsKind::Ntfs));
    }
    if hit(0x400, 512)?.is_some_and(|bytes| valid_hfsplus(&bytes)) {
        return Ok(ContentKind::Filesystem(FsKind::HfsPlus));
    }
    if hit(0x20, 64)?.is_some_and(|bytes| valid_apfs(&bytes)) {
        return Ok(ContentKind::Filesystem(FsKind::Apfs));
    }
    for offset in [0u64, 512, 1024, 1536] {
        if let Some(bytes) = hit(offset, 32)?
            && &bytes[0..8] == b"LABELONE"
            && &bytes[24..32] == b"LVM2 001"
        {
            return Ok(ContentKind::Lvm2Pv);
        }
    }
    if hit(0, 8)?.is_some_and(|bytes| valid_luks(&bytes)) {
        return Ok(ContentKind::Luks);
    }
    if hit(0, 512)?.is_some_and(|bytes| valid_bitlocker(&bytes)) {
        return Ok(ContentKind::BitLocker);
    }
    if hit(BCACHEFS_MAGIC_OFFSET, 16)?.as_deref() == Some(&BCACHEFS_MAGIC) {
        return Ok(ContentKind::Filesystem(FsKind::Bcachefs));
    }
    if hit(JFS_SB_OFFSET, 4)?.as_deref() == Some(JFS_MAGIC) {
        return Ok(ContentKind::Filesystem(FsKind::Jfs));
    }
    if hit(UDF_VRS_OFFSET, 5)?.as_deref() == Some(UDF_VRS_MAGIC)
        && let Some(nsr) = hit(UDF_VRS_OFFSET + 2048, 5)?
        && (nsr.as_slice() == b"NSR02" || nsr.as_slice() == b"NSR03")
    {
        return Ok(ContentKind::Filesystem(FsKind::Udf));
    }
    if let Some(bytes) = hit(REISERFS_MAGIC_OFFSET, 10)?
        && REISERFS_MAGICS.iter().any(|magic| bytes.starts_with(magic))
    {
        return Ok(ContentKind::Filesystem(FsKind::Reiserfs));
    }
    if swap_hit(&reader)? {
        return Ok(ContentKind::Swap);
    }
    Ok(ContentKind::Unknown)
}

/// 一段区间上的按偏移读取器；越界不是读故障。
struct Reader<'a> {
    handle: &'a dyn TargetHandle,
    base: u64,
    len: u64,
}

impl Reader<'_> {
    fn read(&self, offset: u64, len: usize) -> PlatformResult<Option<Vec<u8>>> {
        let Some(end) = offset.checked_add(len as u64) else {
            return Ok(None);
        };
        if end > self.len {
            return Ok(None);
        }
        let Some(position) = self.base.checked_add(offset) else {
            return Ok(None);
        };
        let mut buffer = vec![0u8; len];
        read_exact_at(self.handle, position, &mut buffer)?;
        Ok(Some(buffer))
    }
}

fn read_exact_at(handle: &dyn TargetHandle, offset: u64, buffer: &mut [u8]) -> PlatformResult<()> {
    let mut filled = 0;
    while filled < buffer.len() {
        let at = offset
            .checked_add(filled as u64)
            .ok_or_else(|| PlatformError::parse("probe offset overflow"))?;
        let read = handle.read_at(at, &mut buffer[filled..])?;
        if read == 0 {
            return Err(PlatformError::io(
                handle.path(),
                std::io::Error::from(std::io::ErrorKind::UnexpectedEof),
            ));
        }
        filled += read;
    }
    Ok(())
}

fn le_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().expect("两字节"))
}

fn le_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("四字节"))
}

fn le_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("八字节"))
}

fn be_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes(bytes[at..at + 2].try_into().expect("两字节"))
}

fn be_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("四字节"))
}

fn be_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(bytes[at..at + 8].try_into().expect("八字节"))
}

fn power_of_two_between(value: u64, min: u64, max: u64) -> bool {
    value >= min && value <= max && value.is_power_of_two()
}

fn valid_ext(sb: &[u8]) -> bool {
    if sb.len() < 1024 || le_u16(sb, 56) != EXT_MAGIC {
        return false;
    }
    let inodes = le_u32(sb, 0);
    let blocks_lo = u64::from(le_u32(sb, 4));
    let blocks_hi = if sb.len() >= 344 {
        u64::from(le_u32(sb, 0x150))
    } else {
        0
    };
    let log_block_size = le_u32(sb, 24);
    let blocks_per_group = le_u32(sb, 32);
    let inodes_per_group = le_u32(sb, 40);
    inodes > 0
        && (blocks_lo > 0 || blocks_hi > 0)
        && log_block_size <= 6
        && blocks_per_group > 0
        && inodes_per_group > 0
}

fn valid_xfs(sb: &[u8]) -> bool {
    if sb.len() < 256 || &sb[0..4] != b"XFSB" {
        return false;
    }
    let block_size = u64::from(be_u32(sb, 4));
    let dblocks = be_u64(sb, 8);
    let agblocks = u64::from(be_u32(sb, 84));
    let agcount = u64::from(be_u32(sb, 88));
    let sector_size = u64::from(be_u16(sb, 102));
    let inode_size = u64::from(be_u16(sb, 104));
    power_of_two_between(block_size, 512, 65536)
        && dblocks > 0
        && agblocks > 0
        && agcount > 0
        && power_of_two_between(sector_size, 512, 65536)
        && (256..=4096).contains(&inode_size)
        && inode_size % 256 == 0
}

fn valid_btrfs(sb: &[u8]) -> bool {
    if sb.len() < 176 || sb[64..72] != 0x4D5F_5366_5248_425Fu64.to_le_bytes() {
        return false;
    }
    let total_bytes = le_u64(sb, 0x70);
    let num_devices = le_u64(sb, 0x88);
    let sectorsize = u64::from(le_u32(sb, 0x90));
    let nodesize = u64::from(le_u32(sb, 0x94));
    power_of_two_between(sectorsize, 4096, 65536)
        && power_of_two_between(nodesize, sectorsize, 65536)
        && total_bytes > 0
        && total_bytes.is_multiple_of(sectorsize)
        && num_devices > 0
}

fn valid_f2fs(sb: &[u8]) -> bool {
    if sb.len() < 128 || le_u32(sb, 0) != 0xF2F5_2010 {
        return false;
    }
    let log_sectorsize = le_u32(sb, 8);
    let log_blocksize = le_u32(sb, 16);
    let log_blocks_per_seg = le_u32(sb, 20);
    let block_count = le_u64(sb, 36);
    let segment_count = le_u32(sb, 48);
    let segment_count_main = le_u32(sb, 68);
    (9..=16).contains(&log_sectorsize)
        && (9..=16).contains(&log_blocksize)
        && log_blocksize >= log_sectorsize
        && (1..=16).contains(&log_blocks_per_seg)
        && block_count > 0
        && segment_count > 0
        && segment_count_main > 0
        && segment_count_main <= segment_count
}

fn valid_ntfs_bpb(bytes: &[u8]) -> bool {
    if bytes.len() < 512 {
        return false;
    }
    let sector = u64::from(le_u16(bytes, 11));
    let cluster = u64::from(bytes[13]);
    matches!(sector, 512 | 1024 | 2048 | 4096)
        && power_of_two_between(cluster, 1, 128)
        && bytes[510..512] == [0x55, 0xaa]
}

fn valid_ntfs(bytes: &[u8]) -> bool {
    &bytes[3..11] == b"NTFS    " && valid_ntfs_bpb(bytes) && le_u64(bytes, 40) > 0
}

fn valid_vfat(bytes: &[u8]) -> bool {
    let fat32 = &bytes[0x52..0x5A] == b"FAT32   ";
    let fat12_16 = &bytes[0x36..0x3E] == b"FAT12   " || &bytes[0x36..0x3E] == b"FAT16   ";
    if !(fat32 || fat12_16) {
        return false;
    }
    let sector = u64::from(le_u16(bytes, 11));
    let cluster = u64::from(bytes[13]);
    let reserved = le_u16(bytes, 14);
    let fats = bytes[16];
    let total = if le_u16(bytes, 19) != 0 {
        u64::from(le_u16(bytes, 19))
    } else {
        u64::from(le_u32(bytes, 32))
    };
    matches!(sector, 512 | 1024 | 2048 | 4096)
        && power_of_two_between(cluster, 1, 128)
        && reserved > 0
        && matches!(fats, 1 | 2)
        && total > 0
        && bytes[510..512] == [0x55, 0xaa]
}

fn valid_exfat(bytes: &[u8]) -> bool {
    if bytes.len() < 512 || &bytes[3..11] != b"EXFAT   " {
        return false;
    }
    let volume_length = le_u64(bytes, 72);
    let sector_shift = bytes[108];
    let cluster_shift = bytes[109];
    let fats = bytes[110];
    (9..=12).contains(&sector_shift)
        && u16::from(cluster_shift) + u16::from(sector_shift) <= 25
        && matches!(fats, 1 | 2)
        && volume_length > 0
        && bytes[510..512] == [0x55, 0xaa]
}

fn valid_squashfs(sb: &[u8]) -> bool {
    if sb.len() < 96 || &sb[0..4] != SQUASHFS_MAGIC {
        return false;
    }
    let magic = le_u32(sb, 0);
    let block_size = u64::from(le_u32(sb, 12));
    let major = le_u16(sb, 28);
    let bytes_used = le_u64(sb, 40);
    magic == 0x7371_7368
        && (3..=4).contains(&major)
        && power_of_two_between(block_size, 4096, 1 << 20)
        && bytes_used > 0
}

fn valid_erofs(sb: &[u8]) -> bool {
    if sb.len() < 128 || sb[0..4] != EROFS_MAGIC {
        return false;
    }
    let blkszbits = sb[12];
    (9..=16).contains(&blkszbits)
}

fn valid_hfsplus(sb: &[u8]) -> bool {
    if sb.len() < 512 || (&sb[0..2] != b"H+" && &sb[0..2] != b"HX") {
        return false;
    }
    let block_size = u64::from(be_u32(sb, 40));
    let total_blocks = u64::from(be_u32(sb, 44));
    power_of_two_between(block_size, 512, 1 << 30) && total_blocks > 0
}

fn valid_apfs(sb: &[u8]) -> bool {
    if sb.len() < 64 || &sb[0..4] != b"NXSB" {
        return false;
    }
    let block_size = u64::from(le_u32(sb, 4));
    let block_count = le_u64(sb, 8);
    power_of_two_between(block_size, 4096, 65536) && block_count > 0
}

fn valid_luks(header: &[u8]) -> bool {
    if header.len() < 8 || &header[0..6] != LUKS_MAGIC {
        return false;
    }
    matches!(be_u16(header, 6), 1 | 2)
}

fn valid_bitlocker(bytes: &[u8]) -> bool {
    if bytes.len() < 512 || &bytes[3..11] != BITLOCKER_MAGIC {
        return false;
    }
    let sector = u64::from(le_u16(bytes, 11));
    matches!(sector, 512 | 1024 | 2048 | 4096) && bytes[510..512] == [0x55, 0xaa]
}

/// swap 魔数可能出现的候选页大小列表（去重且主机页大小优先）。
fn swap_pages() -> Vec<u64> {
    let mut pages: Vec<u64> = Vec::with_capacity(SWAPON_PAGES.len() + 1);
    let host = host_page();
    if SWAPON_PAGES.contains(&host) {
        pages.push(host);
    }
    pages.extend(SWAPON_PAGES.iter().copied().filter(|page| *page != host));
    pages.extend(
        BLKID_PAGES
            .iter()
            .copied()
            .filter(|page| !SWAPON_PAGES.contains(page)),
    );
    pages
}

fn swap_magic_offset(page: u64) -> u64 {
    page - SWAP_MAGIC.len() as u64
}

/// swap 魔数相对分区起点的候选偏移列表，与类型探针读取位置共用同一来源。
pub(crate) fn swap_magic_offsets() -> Vec<u64> {
    swap_pages().into_iter().map(swap_magic_offset).collect()
}

/// swap 签名命中且头内自洽。
fn swap_hit(reader: &Reader<'_>) -> PlatformResult<bool> {
    for page in swap_pages() {
        if reader.len < page {
            continue;
        }
        let Some(magic) = reader.read(swap_magic_offset(page), SWAP_MAGIC.len())? else {
            continue;
        };
        if magic.as_slice() != SWAP_MAGIC {
            continue;
        }
        if !SWAPON_PAGES.contains(&page) {
            // 只有 libblkid 认得的页大小不能被本机 swapon 激活，不计入 swap。
            continue;
        }
        let Some(info) = reader.read(1024, 8)? else {
            continue;
        };
        let version = u32::from_le_bytes(info[0..4].try_into().expect("四字节"));
        let last_page = u32::from_le_bytes(info[4..8].try_into().expect("四字节"));
        return Ok(version == 1 && u64::from(last_page) < reader.len / page);
    }
    Ok(false)
}

fn host_page() -> u64 {
    crate::platform::page_size()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::TargetKind;
    use std::path::Path;

    /// 句柄读回 0 字节：用来钉住 EOF 按读故障上行，不折成"没有签名"。
    struct ZeroRead;

    impl TargetHandle for ZeroRead {
        fn path(&self) -> &Path {
            Path::new("zero-read")
        }

        fn len(&self) -> u64 {
            4096
        }

        fn kind(&self) -> TargetKind {
            TargetKind::File
        }

        fn sector_size(&self) -> Option<u64> {
            Some(512)
        }

        fn raw_fd(&self) -> Option<i32> {
            // 测试句柄不持有宿主描述符，不能被载体按继承方式转交。
            None
        }

        fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> PlatformResult<usize> {
            Ok(0)
        }

        fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
            Ok(0)
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    #[test]
    fn a_zero_byte_read_is_an_io_error_not_an_unknown_content() {
        let error = identify(&ZeroRead, 0, 4096).expect_err("读不到必须上行故障");
        assert!(
            matches!(error, PlatformError::Io { .. }),
            "短读必须是 I/O 故障，不能折成 Unknown：{error}"
        );
    }

    struct BytesHandle(Vec<u8>);

    impl TargetHandle for BytesHandle {
        fn path(&self) -> &Path {
            Path::new("bytes")
        }

        fn len(&self) -> u64 {
            self.0.len() as u64
        }

        fn kind(&self) -> TargetKind {
            TargetKind::File
        }

        fn sector_size(&self) -> Option<u64> {
            Some(512)
        }

        fn raw_fd(&self) -> Option<i32> {
            None
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            let start = offset as usize;
            if start >= self.0.len() {
                return Ok(0);
            }
            let len = buf.len().min(self.0.len() - start);
            buf[..len].copy_from_slice(&self.0[start..start + len]);
            Ok(len)
        }

        fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
            Ok(0)
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    fn identify_bytes(bytes: Vec<u8>) -> ContentKind {
        identify(&BytesHandle(bytes), 0, 1 << 20).expect("识别不应报 I/O 故障")
    }

    fn valid_ext() -> Vec<u8> {
        let mut bytes = vec![0u8; 1 << 20];
        let sb = &mut bytes[1024..2048];
        sb[0..4].copy_from_slice(&16u32.to_le_bytes());
        sb[4..8].copy_from_slice(&256u32.to_le_bytes());
        sb[24..28].copy_from_slice(&0u32.to_le_bytes());
        sb[32..36].copy_from_slice(&8192u32.to_le_bytes());
        sb[40..44].copy_from_slice(&16u32.to_le_bytes());
        sb[56..58].copy_from_slice(&0xEF53u16.to_le_bytes());
        bytes
    }

    fn valid_xfs() -> Vec<u8> {
        let mut bytes = vec![0u8; 1 << 20];
        bytes[0..4].copy_from_slice(b"XFSB");
        bytes[4..8].copy_from_slice(&4096u32.to_be_bytes());
        bytes[8..16].copy_from_slice(&1024u64.to_be_bytes());
        bytes[84..88].copy_from_slice(&1024u32.to_be_bytes());
        bytes[88..92].copy_from_slice(&1u32.to_be_bytes());
        bytes[102..104].copy_from_slice(&512u16.to_be_bytes());
        bytes[104..106].copy_from_slice(&512u16.to_be_bytes());
        bytes
    }

    fn valid_btrfs() -> Vec<u8> {
        let mut bytes = vec![0u8; 1 << 20];
        let sb = &mut bytes[0x10000..];
        sb[64..72].copy_from_slice(&0x4D5F_5366_5248_425Fu64.to_le_bytes());
        sb[0x70..0x78].copy_from_slice(&(1u64 << 20).to_le_bytes());
        sb[0x88..0x90].copy_from_slice(&1u64.to_le_bytes());
        sb[0x90..0x94].copy_from_slice(&4096u32.to_le_bytes());
        sb[0x94..0x98].copy_from_slice(&16384u32.to_le_bytes());
        bytes
    }

    fn valid_f2fs() -> Vec<u8> {
        let mut bytes = vec![0u8; 1 << 20];
        let sb = &mut bytes[1024..1024 + 128];
        sb[0..4].copy_from_slice(&0xF2F5_2010u32.to_le_bytes());
        sb[4..6].copy_from_slice(&1u16.to_le_bytes());
        sb[6..8].copy_from_slice(&16u16.to_le_bytes());
        sb[8..12].copy_from_slice(&9u32.to_le_bytes());
        sb[12..16].copy_from_slice(&3u32.to_le_bytes());
        sb[16..20].copy_from_slice(&12u32.to_le_bytes());
        sb[20..24].copy_from_slice(&9u32.to_le_bytes());
        sb[36..44].copy_from_slice(&32768u64.to_le_bytes());
        sb[48..52].copy_from_slice(&63u32.to_le_bytes());
        sb[68..72].copy_from_slice(&56u32.to_le_bytes());
        bytes
    }

    fn valid_ntfs() -> Vec<u8> {
        let mut bytes = vec![0u8; 1 << 20];
        bytes[3..11].copy_from_slice(b"NTFS    ");
        bytes[11..13].copy_from_slice(&512u16.to_le_bytes());
        bytes[13] = 8;
        bytes[40..48].copy_from_slice(&1024u64.to_le_bytes());
        bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
        bytes
    }

    fn valid_vfat() -> Vec<u8> {
        let mut bytes = vec![0u8; 1 << 20];
        bytes[11..13].copy_from_slice(&512u16.to_le_bytes());
        bytes[13] = 1;
        bytes[14..16].copy_from_slice(&32u16.to_le_bytes());
        bytes[16] = 2;
        bytes[32..36].copy_from_slice(&2048u32.to_le_bytes());
        bytes[0x52..0x5A].copy_from_slice(b"FAT32   ");
        bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
        bytes
    }

    fn valid_exfat() -> Vec<u8> {
        let mut bytes = vec![0u8; 1 << 20];
        bytes[3..11].copy_from_slice(b"EXFAT   ");
        bytes[72..80].copy_from_slice(&4096u64.to_le_bytes());
        bytes[108] = 9;
        bytes[109] = 3;
        bytes[110] = 1;
        bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
        bytes
    }

    #[test]
    fn corrupt_superblocks_are_not_treated_as_known_filesystems() {
        let mut ext = vec![0u8; 1 << 20];
        ext[0x438..0x43a].copy_from_slice(&0xEF53u16.to_le_bytes());
        assert_eq!(identify_bytes(ext), ContentKind::Unknown);

        let mut xfs = vec![0u8; 1 << 20];
        xfs[0..4].copy_from_slice(b"XFSB");
        assert_eq!(identify_bytes(xfs), ContentKind::Unknown);

        let mut btrfs = vec![0u8; 1 << 20];
        btrfs[0x10040..0x10048].copy_from_slice(&0x4D5F_5366_5248_425Fu64.to_le_bytes());
        assert_eq!(identify_bytes(btrfs), ContentKind::Unknown);

        let mut f2fs = vec![0u8; 1 << 20];
        f2fs[1024..1028].copy_from_slice(&0xF2F5_2010u32.to_le_bytes());
        assert_eq!(identify_bytes(f2fs), ContentKind::Unknown);

        let mut ntfs = vec![0u8; 1 << 20];
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        assert_eq!(identify_bytes(ntfs), ContentKind::Unknown);

        let mut vfat = vec![0u8; 1 << 20];
        vfat[0x52..0x5A].copy_from_slice(b"FAT32   ");
        assert_eq!(identify_bytes(vfat), ContentKind::Unknown);

        let mut exfat = vec![0u8; 1 << 20];
        exfat[3..11].copy_from_slice(b"EXFAT   ");
        assert_eq!(identify_bytes(exfat), ContentKind::Unknown);
    }

    #[test]
    fn valid_superblocks_still_identify_their_family() {
        assert_eq!(
            identify_bytes(valid_ext()),
            ContentKind::Filesystem(FsKind::Ext)
        );
        assert_eq!(
            identify_bytes(valid_xfs()),
            ContentKind::Filesystem(FsKind::Xfs)
        );
        assert_eq!(
            identify_bytes(valid_btrfs()),
            ContentKind::Filesystem(FsKind::Btrfs)
        );
        assert_eq!(
            identify_bytes(valid_f2fs()),
            ContentKind::Filesystem(FsKind::F2fs)
        );
        assert_eq!(
            identify_bytes(valid_ntfs()),
            ContentKind::Filesystem(FsKind::Ntfs)
        );
        assert_eq!(
            identify_bytes(valid_vfat()),
            ContentKind::Filesystem(FsKind::Vfat)
        );
        assert_eq!(
            identify_bytes(valid_exfat()),
            ContentKind::Filesystem(FsKind::Exfat)
        );
    }
}
