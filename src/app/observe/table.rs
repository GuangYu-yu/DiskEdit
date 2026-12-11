//! 分区表观察：按候选逻辑块大小读主/备 GPT 副本，回退 MBR。
//!
//! 镜像的容器扇区大小与表自身的逻辑块大小是两件事：GPT 条目 LBA 以表自身的大小
//! 计，MBR 条目以容器的大小计。这里把两者的换算各留在产生它的那一层。

use diskedit_core::fs::ContentKind;
use diskedit_core::geometry::SectorSize;
use diskedit_core::table::create::MBR_SECTOR_BYTES;
use diskedit_core::table::gpt::entries::PartitionEntry;
use diskedit_core::table::gpt::header::GptHeader;
use diskedit_core::table::gpt::parse::{GptEvidence, classify};
use diskedit_core::table::mbr::extended::walk_extended;
use diskedit_core::table::mbr::primary::{self as mbr_primary, MbrEntry};
use diskedit_core::table::{Guid, MAX_ENTRIES, PRIMARY_HEADER_LBA, TableError};

use crate::platform::{PlatformError, PlatformResult, TargetHandle, probe};

/// MBR 的扇区尺寸：LBA 与签名的位置由磁盘 MBR 规范固定在 512 字节上。
const MBR_SECTOR: u64 = MBR_SECTOR_BYTES as u64;

/// 没有用户值也没有内核值时的候选顺序：512 最常见，其后是 1 MiB 对齐下常见的
/// 4096、2048、1024。四个值都取自 [`SectorSize::ALLOWED`]，不另立一份集合。
const DEFAULT_CANDIDATES: [u64; 4] = [
    SectorSize::ALLOWED[0],
    SectorSize::ALLOWED[3],
    SectorSize::ALLOWED[2],
    SectorSize::ALLOWED[1],
];

/// 一个分区在目标上的视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionView {
    pub number: u32,
    pub first_lba: u64,
    pub last_lba: u64,
    pub type_text: String,
    pub name: String,
    /// 分区起点字节，供内容探测使用。
    pub base_bytes: u64,
    /// 分区字节数。
    pub bytes: u64,
    pub content: ContentKind,
}

/// GPT 视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GptView {
    pub sector_size: u64,
    pub disk_guid: String,
    pub last_usable_lba: u64,
    pub partitions: Vec<PartitionView>,
    /// 主 GPT 头 `header_size` 之后的保留字节非零：表仍可用，但头部有损伤，供诊断告警。
    pub reserved_damaged: bool,
}

/// MBR 视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MbrView {
    pub sector_size: u64,
    pub partitions: Vec<PartitionView>,
}

/// 目标的表形态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableView {
    /// 没有可识别的分区表。
    None,
    Gpt(GptView),
    Mbr(MbrView),
    /// 存在表签名但两份副本都不可用。
    Damaged {
        sector_size: u64,
        why: String,
    },
}

impl TableView {
    pub fn partitions(&self) -> &[PartitionView] {
        match self {
            Self::Gpt(view) => &view.partitions,
            Self::Mbr(view) => &view.partitions,
            Self::None | Self::Damaged { .. } => &[],
        }
    }

    pub fn sector_size(&self) -> Option<u64> {
        match self {
            Self::Gpt(view) => Some(view.sector_size),
            Self::Mbr(view) => Some(view.sector_size),
            Self::Damaged { sector_size, .. } => Some(*sector_size),
            Self::None => None,
        }
    }

    pub fn find(&self, number: u32) -> Option<&PartitionView> {
        self.partitions()
            .iter()
            .find(|partition| partition.number == number)
    }

    pub fn last(&self) -> Option<&PartitionView> {
        self.partitions().last()
    }
}

/// 一次 GPT 读取的结论。
enum GptRead {
    Hit(GptView),
    Absent,
    Damaged(String),
}

/// 观察目标的表；`preferred` 是用户显式给出的逻辑块大小。
///
/// 单个候选读取失败不影响其余候选：失败被记下，循环继续。只有全部候选都读取
/// 失败时才返回错误，并把每个候选与它的失败原因一并带出。读成功但内容判为损坏
/// 的候选仍记进 `damaged`，与"读取失败"分开。
pub fn observe(
    handle: &dyn TargetHandle,
    preferred: Option<u64>,
    kernel_sector: Option<u64>,
) -> PlatformResult<TableView> {
    let len = handle.len();
    let candidates = candidate_sizes(preferred, kernel_sector, len);
    let mut damaged: Option<(u64, String)> = None;
    let mut failures: Vec<(u64, PlatformError)> = Vec::new();
    for sector_size in &candidates {
        match read_gpt(handle, *sector_size) {
            Ok(GptRead::Hit(view)) => return Ok(TableView::Gpt(view)),
            Ok(GptRead::Absent) => {}
            Ok(GptRead::Damaged(why)) => damaged = Some((*sector_size, why)),
            Err(error) => failures.push((*sector_size, error)),
        }
    }
    if !failures.is_empty() && failures.len() == candidates.len() {
        return Err(candidates_unreadable(handle, &failures));
    }
    match read_mbr(handle)? {
        MbrRead::View(view) => Ok(TableView::Mbr(view)),
        MbrRead::Absent => Ok(match damaged {
            Some((sector_size, why)) => TableView::Damaged { sector_size, why },
            None => TableView::None,
        }),
        MbrRead::Damaged(why) => Ok(TableView::Damaged {
            sector_size: MBR_SECTOR,
            why,
        }),
    }
}

/// 全部候选都读取失败时的错误：逐个列出试过的候选与其失败原因。
fn candidates_unreadable(
    handle: &dyn TargetHandle,
    failures: &[(u64, PlatformError)],
) -> PlatformError {
    let tried = failures
        .iter()
        .map(|(sector_size, error)| format!("{sector_size}-byte sectors: {error}"))
        .collect::<Vec<_>>()
        .join("; ");
    PlatformError::io(
        handle.path(),
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("no GPT candidate could be read, tried {tried}"),
        ),
    )
}

/// 尝试的顺序：用户值、内核值、[`DEFAULT_CANDIDATES`]；去重且只保留目标能容纳的。
fn candidate_sizes(preferred: Option<u64>, kernel: Option<u64>, len: u64) -> Vec<u64> {
    let mut sizes = Vec::new();
    for size in preferred
        .into_iter()
        .chain(kernel)
        .chain(DEFAULT_CANDIDATES)
    {
        if SectorSize::new(size).is_ok() && len >= size && !sizes.contains(&size) {
            sizes.push(size);
        }
    }
    sizes
}

/// LBA 到字节偏移；乘法回绕按结构化错误返回，不静默截断。
fn sector_offset(lba: u64, sector_size: u64) -> PlatformResult<u64> {
    lba.checked_mul(sector_size)
        .ok_or_else(|| PlatformError::parse("sector offset overflow"))
}

fn read_sector(handle: &dyn TargetHandle, lba: u64, sector_size: u64) -> PlatformResult<Vec<u8>> {
    let offset = sector_offset(lba, sector_size)?;
    let mut buffer = vec![0u8; sector_size as usize];
    read_exact(handle, offset, &mut buffer)?;
    Ok(buffer)
}

fn read_exact(handle: &dyn TargetHandle, offset: u64, buffer: &mut [u8]) -> PlatformResult<()> {
    let mut filled = 0;
    while filled < buffer.len() {
        let at = offset
            .checked_add(filled as u64)
            .ok_or_else(|| PlatformError::parse("read offset overflow"))?;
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

/// 读一份 GPT；签名在场但不可用时给出原因。
fn read_gpt(handle: &dyn TargetHandle, sector_size: u64) -> PlatformResult<GptRead> {
    let last_lba = handle.len() / sector_size;
    if last_lba < 2 {
        return Ok(GptRead::Absent);
    }
    let last_lba = last_lba - 1;
    let header_bytes = read_sector(handle, PRIMARY_HEADER_LBA, sector_size)?;
    let header = match GptHeader::parse(&header_bytes) {
        Ok(header) => header,
        Err(TableError::MissingSignature) => return Ok(GptRead::Absent),
        Err(error) => return Ok(GptRead::Damaged(format!("primary header: {error:?}"))),
    };
    let array_bytes = header
        .number_of_partition_entries
        .checked_mul(header.size_of_partition_entry)
        .ok_or_else(|| PlatformError::parse("GPT entry array size overflow"))?;
    if array_bytes == 0 || header.number_of_partition_entries > MAX_ENTRIES {
        return Ok(GptRead::Damaged(
            "GPT entry array is out of range".to_owned(),
        ));
    }
    let array_lba = header.partition_entry_lba;
    // 条目数组的位置由不可信的头部给出：数组越出介质的头部是损坏的表，判为
    // damaged，绝不让它的 LBA 驱动越界读。
    let array_offset = sector_offset(array_lba, sector_size)?;
    if array_offset
        .checked_add(u64::from(array_bytes))
        .is_none_or(|end| end > handle.len())
    {
        return Ok(GptRead::Damaged(
            "GPT entry array lies beyond the target".to_owned(),
        ));
    }
    let primary_array = read_bytes(handle, array_offset, array_bytes as usize)?;
    let span = (array_bytes as u64).div_ceil(sector_size);
    let backup_header_offset = sector_offset(last_lba, sector_size)?;
    let backup_header = read_backup(handle, backup_header_offset, sector_size as usize)?;
    let backup_array_lba = last_lba.saturating_sub(span);
    let backup_array = read_backup(
        handle,
        sector_offset(backup_array_lba, sector_size)?,
        array_bytes as usize,
    )?;
    match classify(
        &header_bytes,
        &primary_array,
        &backup_header,
        &backup_array,
        last_lba,
        sector_size,
    ) {
        GptEvidence::Absent => Ok(GptRead::Absent),
        GptEvidence::Damaged(error) => Ok(GptRead::Damaged(format!("GPT: {error:?}"))),
        GptEvidence::Usable(copy) => {
            let mut partitions = Vec::new();
            for (index, entry) in copy
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| !entry.partition_type_guid.is_zero())
            {
                // 条目区间越出介质同样判为损坏：GPT 条目的 LBA 由盘面给出，
                // 不能作为读取偏移直接信任。
                let base = entry.starting_lba.saturating_mul(sector_size);
                let bytes = entry
                    .ending_lba
                    .saturating_sub(entry.starting_lba)
                    .saturating_add(1)
                    .saturating_mul(sector_size);
                if base.saturating_add(bytes) > handle.len() {
                    return Ok(GptRead::Damaged(format!(
                        "GPT entry {} claims bytes beyond the target",
                        index + 1
                    )));
                }
                partitions.push(gpt_partition(handle, sector_size, index, entry)?);
            }
            Ok(GptRead::Hit(GptView {
                sector_size,
                disk_guid: guid_text(copy.header.disk_guid),
                last_usable_lba: copy.header.last_usable_lba,
                partitions,
                reserved_damaged: reserved_damage(&header_bytes, copy.header.header_size),
            }))
        }
    }
}

/// 主 GPT 头 `header_size` 之后的保留字节是否有非零：规范要求其余字节为零，
/// 非零说明头部被越界写过（不破坏 CRC 与解析，但值得在诊断里告警）。
fn reserved_damage(header: &[u8], header_size: u32) -> bool {
    header
        .get(header_size as usize..)
        .is_some_and(|rest| rest.iter().any(|&byte| byte != 0))
}

fn gpt_partition(
    handle: &dyn TargetHandle,
    sector_size: u64,
    index: usize,
    entry: &PartitionEntry,
) -> PlatformResult<PartitionView> {
    let first_lba = entry.starting_lba;
    let last_lba = entry.ending_lba;
    let bytes = last_lba
        .saturating_sub(first_lba)
        .saturating_add(1)
        .saturating_mul(sector_size);
    let base_bytes = first_lba.saturating_mul(sector_size);
    let content = probe::identify(handle, base_bytes, bytes)?;
    Ok(PartitionView {
        number: u32::try_from(index + 1).unwrap_or(u32::MAX),
        first_lba,
        last_lba,
        type_text: guid_text(entry.partition_type_guid),
        name: entry.name.to_string_lossy(),
        base_bytes,
        bytes,
        content,
    })
}

fn read_bytes(handle: &dyn TargetHandle, offset: u64, len: usize) -> PlatformResult<Vec<u8>> {
    let mut buffer = vec![0u8; len];
    read_exact(handle, offset, &mut buffer)?;
    Ok(buffer)
}

/// 读取 GPT 备份区；越出介质即表与介质不一致，按读失败拒绝而不是当成缺失。
///
/// 备份位置来自盘面头部：越界时返回错误，调用方不会把"读不到备份"误判成
/// "这张表没有备份"，也不会拿主副本继续改写一个自相矛盾的目标。
fn read_backup(handle: &dyn TargetHandle, offset: u64, len: usize) -> PlatformResult<Vec<u8>> {
    if offset.saturating_add(len as u64) > handle.len() {
        return Err(PlatformError::parse(format!(
            "backup GPT at bytes {offset}..{} lies beyond the {}-byte target",
            offset.saturating_add(len as u64),
            handle.len()
        )));
    }
    read_bytes(handle, offset, len)
}

/// MBR 读出的三种结局：无表、可用视图、表自认的分区越出介质。
enum MbrRead {
    /// 没有 MBR 签名，或目标装不下一个扇区。
    Absent,
    /// 可用视图。
    View(MbrView),
    /// 有签名，但某个条目声称的字节范围越出目标：表与介质不一致，不是读故障。
    Damaged(String),
}

fn read_mbr(handle: &dyn TargetHandle) -> PlatformResult<MbrRead> {
    // 目标装不下一个 MBR 扇区时没有表可读，这是"无表"而不是读故障。
    if handle.len() < MBR_SECTOR {
        return Ok(MbrRead::Absent);
    }
    let sector = read_bytes(handle, 0, MBR_SECTOR_BYTES)?;
    let mbr = match mbr_primary::parse(&sector) {
        Ok(mbr) => mbr,
        Err(TableError::MbrSignatureMissing) => return Ok(MbrRead::Absent),
        Err(error) => return Err(PlatformError::parse(format!("MBR: {error:?}"))),
    };
    if is_protective(&mbr) {
        // 保护性 MBR 只是 GPT 的占位；GPT 不可用时不算 MBR 表。
        return Ok(MbrRead::Absent);
    }
    let media_bytes = handle.len();
    let mut partitions = Vec::new();
    for (index, entry) in mbr.entries.iter().enumerate() {
        if entry.is_empty() || entry.is_extended() {
            continue;
        }
        // 条目区间越出介质说明表与盘面不一致：判为表损坏，绝不让它的 LBA 驱动
        // 越界读——残槽里的样式字节会被解析成指向任意偏移的"分区"。
        if let Some(why) = mbr_entry_damage(entry, media_bytes) {
            return Ok(MbrRead::Damaged(why));
        }
        partitions.push(mbr_partition(
            handle,
            u32::try_from(index + 1).unwrap_or(u32::MAX),
            *entry,
        )?);
    }
    if let Some(extended) = mbr.extended() {
        let base = u64::from(extended.start_lba);
        let end = match base.checked_add(u64::from(extended.size_lba)) {
            Some(end) if end * MBR_SECTOR <= media_bytes.max(1) => end,
            _ => {
                return Ok(MbrRead::Damaged(
                    "MBR extended container claims bytes beyond the target".to_owned(),
                ));
            }
        };
        let logicals = walk_extended(base, (base, end), |lba| {
            let offset = sector_offset(lba, MBR_SECTOR)
                .map_err(|_| TableError::InvalidGeometry("logical sector offset overflow"))?;
            if offset + MBR_SECTOR_BYTES as u64 > media_bytes {
                return Err(TableError::InvalidGeometry(
                    "extended boot record lies beyond the target",
                ));
            }
            let mut buffer = vec![0u8; MBR_SECTOR_BYTES];
            read_exact(handle, offset, &mut buffer)
                .map_err(|_| TableError::InvalidGeometry("cannot read extended boot record"))?;
            Ok(buffer)
        })
        .map_err(|error| PlatformError::parse(format!("MBR extended chain: {error:?}")))?;
        for (index, entry) in logicals.into_iter().enumerate() {
            if let Some(why) = mbr_entry_damage(&entry, media_bytes) {
                return Ok(MbrRead::Damaged(why));
            }
            partitions.push(mbr_partition(
                handle,
                u32::try_from(index + 5).unwrap_or(u32::MAX),
                entry,
            )?);
        }
    }
    Ok(MbrRead::View(MbrView {
        sector_size: MBR_SECTOR,
        partitions,
    }))
}

/// 一个 MBR 条目声称的字节范围是否越出介质；越出即表损坏。
///
/// 零长度条目不是"空槽"：空槽在这里之前已按类型字节滤掉，留下的是声明了类型
/// 却不声明长度的记录。它同样是不自洽的盘面事实，按表损坏拒绝，不按跳过处理。
fn mbr_entry_damage(entry: &MbrEntry, media_bytes: u64) -> Option<String> {
    let first = u64::from(entry.start_lba).checked_mul(MBR_SECTOR)?;
    let bytes = u64::from(entry.size_lba).checked_mul(MBR_SECTOR)?;
    if bytes == 0 {
        return Some(format!(
            "MBR entry of type 0x{:02X} claims a zero-length range at LBA {}",
            entry.part_type, entry.start_lba
        ));
    }
    let end = first.checked_add(bytes)?;
    (end > media_bytes).then(|| {
        format!(
            "MBR entry claims bytes {}..{}, beyond the {}-byte target",
            first, end, media_bytes
        )
    })
}

fn mbr_partition(
    handle: &dyn TargetHandle,
    number: u32,
    entry: MbrEntry,
) -> PlatformResult<PartitionView> {
    let first_lba = u64::from(entry.start_lba);
    let bytes = u64::from(entry.size_lba) * MBR_SECTOR;
    let base_bytes = first_lba * MBR_SECTOR;
    let content = probe::identify(handle, base_bytes, bytes)?;
    Ok(PartitionView {
        number,
        first_lba,
        last_lba: first_lba
            .saturating_add(u64::from(entry.size_lba))
            .saturating_sub(1),
        type_text: format!("0x{:02X}", entry.part_type),
        name: String::new(),
        base_bytes,
        bytes,
        content,
    })
}

fn is_protective(mbr: &mbr_primary::Mbr) -> bool {
    // 空表不是保护性 MBR：零条目的 MBR 仍是可识别的 msdos 表。
    let mut protective = false;
    for entry in mbr.entries.iter().filter(|entry| !entry.is_empty()) {
        if entry.part_type != 0xEE {
            return false;
        }
        protective = true;
    }
    protective
}

/// GPT GUID 的规范文本：前三组按小端还原。
pub fn guid_text(guid: Guid) -> String {
    let b = guid.0;
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_gpt_header_damage_is_detected() {
        let mut header = vec![0u8; 512];
        assert!(!reserved_damage(&header, 92), "全零保留区不算损伤");
        header[400] = 1;
        assert!(reserved_damage(&header, 92), "保留区非零应判损伤");
        // header_size 覆盖到的字节不参与保留区判断。
        header[400] = 0;
        assert!(!reserved_damage(&header, 512));
    }

    #[test]
    fn guid_renders_the_canonical_mixed_endian_form() {
        let guid = Guid([
            0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e,
            0xc9, 0x3b,
        ]);
        assert_eq!(guid_text(guid), "C12A7328-F81F-11D2-BA4B-00A0C93EC93B");
    }

    #[test]
    fn sector_offsets_reject_multiplication_overflow() {
        assert_eq!(sector_offset(2048, 512).expect("偏移可算"), 1 << 20);
        assert!(sector_offset(u64::MAX, 4096).is_err());
        assert!(sector_offset(u64::MAX / 2, 4096).is_err());
    }

    #[test]
    fn candidate_order_is_preferred_then_kernel_then_defaults() {
        assert_eq!(
            candidate_sizes(Some(4096), Some(512), 1 << 20),
            vec![4096, 512, 2048, 1024]
        );
        assert_eq!(
            candidate_sizes(None, None, 4096),
            vec![512, 4096, 2048, 1024]
        );
    }

    /// 只在主头扇区上有内容的句柄，记录每一次读取的偏移与长度。
    struct Recording {
        bytes: Vec<u8>,
        reads: std::cell::RefCell<Vec<(u64, usize)>>,
    }

    impl TargetHandle for Recording {
        fn path(&self) -> &std::path::Path {
            std::path::Path::new("<test gpt image>")
        }

        fn len(&self) -> u64 {
            self.bytes.len() as u64
        }

        fn kind(&self) -> crate::platform::TargetKind {
            crate::platform::TargetKind::File
        }

        fn raw_fd(&self) -> Option<i32> {
            None
        }

        fn sector_size(&self) -> Option<u64> {
            None
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            self.reads.borrow_mut().push((offset, buf.len()));
            let start = offset as usize;
            let end = (start + buf.len()).min(self.bytes.len());
            let copied = end.saturating_sub(start);
            buf[..copied].copy_from_slice(&self.bytes[start..end]);
            Ok(copied)
        }

        fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
            Err(PlatformError::not_supported("test handle is read-only"))
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    #[test]
    fn a_header_declaring_more_than_the_cap_is_refused_before_the_array_is_read() {
        let header = GptHeader {
            revision: 0x0001_0000,
            primary_lba: 1,
            backup_lba: 2047,
            first_usable_lba: 34,
            last_usable_lba: 2014,
            disk_guid: Guid([7; 16]),
            partition_entry_lba: 2,
            number_of_partition_entries: MAX_ENTRIES + 1,
            size_of_partition_entry: 128,
            header_size: 92,
            entry_array_crc32: 0,
        };
        let header_bytes = header
            .serialize(512, &vec![0u8; ((MAX_ENTRIES + 1) as usize) * 128])
            .expect("超过上限的头部本身可序列化");
        let mut image = vec![0u8; 1 << 20];
        image[512..1024].copy_from_slice(&header_bytes);
        let handle = Recording {
            bytes: image,
            reads: std::cell::RefCell::new(Vec::new()),
        };

        match read_gpt(&handle, 512).expect("读 GPT 本身不失败") {
            GptRead::Damaged(why) => assert!(why.contains("out of range"), "{why}"),
            GptRead::Hit(_) => panic!("超过上限的计数不得读成一张表"),
            GptRead::Absent => panic!("超过上限的计数不得当作没有 GPT"),
        }
        assert_eq!(
            handle.reads.borrow().as_slice(),
            [(512, 512)],
            "只读主头所在扇区：条目数组在读取与分配之前就被拒绝"
        );
    }
}
