//! GPT 位置与保护 MBR 维护并入判定层：位置/保护 MBR 维护直接并入本次表写，不另起一个事务。
//!
//! 维护动作与目标命令的表改动写在同一批字节里：主/备头由 [`GptTable::segments`] 按
//! 规范位置写入，保护 MBR 段直接取 readiness 携带的
//! [`diskedit_core::policy::gpt::PmbrPlan`] 结果。这样"先维护表位置
//! 再执行命令"之间的中间态不存在，写事务的原像与回滚覆盖整张新表。
//! 主备头不可读、规范位置备份损坏、主备副本分歧或声明头长内扩展字节非零的既有表不在此
//! 维护，由 `adopt` 拒绝。

use diskedit_core::policy::gpt::GptReadiness;
use diskedit_core::region::Region;
use diskedit_core::table::create::Segment;
use diskedit_core::table::edit::GptTable;

use super::super::Refusal;

/// 维护判定的结果：需要落地的保护 MBR 段（已合规或保持 `Keep` 时为 `None`）。
pub struct Repaired {
    pub protective_mbr: Option<Vec<u8>>,
}

/// 消费观察层派生的表写就绪结论，并把重算后的 `last_usable_lba` 落进表头。
///
/// `Refused`（保护 MBR 不自洽/不纯、主备头不可读或规范位置备份损坏、主备副本分歧、
/// 声明头长内 `92..header_size` 扩展字节非零、容器容不下备份元数据、分区越出新上界、
/// 条目步长非 128 倍数）都归 `TableDamaged`
/// 拒绝，且不改动 `table` 的任何字段。这里只按结论做事，不重扫问题集合，也不重新
/// 调用保护 MBR 字节谓词——PMBR 字节已在
/// [`diskedit_core::policy::gpt::PmbrPlan`] 判定期固化。
pub fn adopt(table: &mut GptTable, readiness: &GptReadiness) -> Result<Repaired, Refusal> {
    if let Some(error) = readiness.refusal_error() {
        return Err(Refusal::TableDamaged {
            why: error.to_string(),
        });
    }
    if let Some(new_last_usable) = readiness.new_last_usable() {
        table.header.last_usable_lba = new_last_usable;
    }
    Ok(Repaired {
        protective_mbr: readiness.protective_mbr_bytes(),
    })
}

/// 把保护 MBR 段追加到表段之后；无需重写时保持原样。
pub fn append_protective(segments: &mut Vec<Segment>, protective: Option<Vec<u8>>) {
    let Some(bytes) = protective else {
        return;
    };
    let region = Region::bytes(&bytes);
    segments.push(Segment { region, bytes });
}

#[cfg(test)]
mod tests {
    use super::*;
    use diskedit_core::policy::gpt::{PmbrError, PmbrPlan};
    use diskedit_core::table::create::{gpt_content, protective_mbr_image};
    use diskedit_core::table::gpt::parse::{GptCopy, GptEvidence, classify};
    use diskedit_core::table::{GptHeader, Guid};

    fn clean_image_and_lba0() -> (Vec<u8>, u64, Vec<u8>) {
        let total_bytes: u64 = 4096 * 512;
        let sector: u64 = 512;
        let content = gpt_content(total_bytes, sector, Guid([3; 16])).expect("GPT content");
        let last_lba = content.layout.last_lba();
        let mut bytes = vec![0u8; total_bytes as usize];
        for segment in content.segments {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        let mut entries = vec![diskedit_core::table::PartitionEntry::EMPTY; 128];
        entries[0] = diskedit_core::table::edit::new_entry(
            100,
            200,
            Guid([0x83; 16]),
            Guid([0x42; 16]),
            "one",
        );
        let header = diskedit_core::table::GptHeader::parse(&bytes[512..1024]).expect("header");
        let table = GptTable {
            header,
            entries: entries.clone(),
            sector_size: sector,
            total_bytes,
        };
        for segment in table.segments(&entries).expect("segments") {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        let lba0 = protective_mbr_image(&[0u8; 512], last_lba + 1);
        bytes[..512].copy_from_slice(&lba0);
        (bytes, last_lba, lba0)
    }

    fn classify_image(bytes: &[u8], last_lba: u64) -> GptCopy {
        let header = diskedit_core::table::GptHeader::parse(&bytes[512..1024]).ok();
        let primary_len = header.as_ref().map_or(16_384, |h| {
            h.number_of_partition_entries as usize * h.size_of_partition_entry as usize
        });
        let primary_lba = header.as_ref().map_or(2, |h| h.partition_entry_lba) as usize;
        let primary_array = &bytes[primary_lba * 512..primary_lba * 512 + primary_len];
        let backup_sector = (last_lba * 512) as usize;
        let backup_header = &bytes[backup_sector..backup_sector + 512];
        let backup_lba = GptHeader::parse(backup_header)
            .ok()
            .map_or(last_lba - 32, |h| h.partition_entry_lba);
        let backup_start = (backup_lba * 512) as usize;
        let backup_len = GptHeader::parse(backup_header).ok().map_or(16_384, |h| {
            h.number_of_partition_entries as usize * h.size_of_partition_entry as usize
        });
        let backup_array = &bytes[backup_start..backup_start + backup_len];
        match classify(
            &bytes[512..1024],
            primary_array,
            backup_header,
            backup_array,
            last_lba,
            512,
        ) {
            GptEvidence::Usable(copy) => copy,
            other @ (GptEvidence::Absent | GptEvidence::Damaged(_)) => {
                panic!("fixture must classify usable: {other:?}")
            }
        }
    }

    fn clean_copy_and_lba0() -> (GptCopy, Vec<u8>) {
        let (bytes, last_lba, lba0) = clean_image_and_lba0();
        (classify_image(&bytes, last_lba), lba0)
    }

    fn repair_crc(bytes: &mut [u8], header_at: usize) {
        let size =
            u32::from_le_bytes(bytes[header_at + 12..header_at + 16].try_into().unwrap()) as usize;
        bytes[header_at + 16..header_at + 20].fill(0);
        let crc = diskedit_core::table::crc32(&bytes[header_at..header_at + size]);
        bytes[header_at + 16..header_at + 20].copy_from_slice(&crc.to_le_bytes());
    }

    fn odd_step_copy() -> GptCopy {
        let last: u64 = 4095;
        let logical = 128usize * 130;
        let array = vec![0u8; logical];
        let crc = diskedit_core::table::gpt::write::array_crc(&array);
        let mut bytes = vec![0u8; 512];
        bytes[..8].copy_from_slice(b"EFI PART");
        bytes[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&92u32.to_le_bytes());
        bytes[24..32].copy_from_slice(&1u64.to_le_bytes());
        bytes[32..40].copy_from_slice(&last.to_le_bytes());
        bytes[40..48].copy_from_slice(&35u64.to_le_bytes());
        bytes[48..56].copy_from_slice(&(last - 34).to_le_bytes());
        bytes[72..80].copy_from_slice(&2u64.to_le_bytes());
        bytes[80..84].copy_from_slice(&128u32.to_le_bytes());
        bytes[84..88].copy_from_slice(&130u32.to_le_bytes());
        bytes[88..92].copy_from_slice(&crc.to_le_bytes());
        let crc = diskedit_core::table::crc32(&bytes[..92]);
        bytes[16..20].copy_from_slice(&crc.to_le_bytes());
        match classify(&bytes, &array, &[0u8; 512], &[0u8; 512], last, 512) {
            GptEvidence::Usable(copy) => copy,
            other @ (GptEvidence::Absent | GptEvidence::Damaged(_)) => {
                panic!("130-byte step fixture must classify usable: {other:?}")
            }
        }
    }

    fn table(header: &diskedit_core::table::GptHeader) -> GptTable {
        GptTable {
            header: header.clone(),
            entries: Vec::new(),
            sector_size: 512,
            total_bytes: 4096 * 512,
        }
    }

    #[test]
    fn clean_readiness_leaves_the_header_untouched() {
        let (copy, lba0) = clean_copy_and_lba0();
        let pmbr = PmbrPlan::derive(&lba0, 4096 * 512, 512);
        let readiness = GptReadiness::derive(&copy, &pmbr, 4095, 512);
        assert!(readiness.is_clean());
        let mut table = table(&copy.header);
        let original = table.header.clone();
        let Repaired { protective_mbr } =
            adopt(&mut table, &readiness).expect("Clean readiness admitted");
        assert!(protective_mbr.is_none());
        assert_eq!(table.header, original);
    }

    #[test]
    fn refused_readiness_is_a_damaged_table_regardless_of_its_error() {
        let (copy, _) = clean_copy_and_lba0();
        let mut table = table(&copy.header);
        let original = table.header.clone();

        for pmbr in [
            PmbrPlan::Refuse(PmbrError::Inconsistent),
            PmbrPlan::Refuse(PmbrError::NotNormalizable),
        ] {
            let readiness = GptReadiness::derive(&copy, &pmbr, 4095, 512);
            assert!(adopt(&mut table, &readiness).is_err());
            assert_eq!(table.header, original);
        }

        let odd_copy = odd_step_copy();
        let readiness = GptReadiness::derive(&odd_copy, &PmbrPlan::Keep, 4095, 512);
        let Err(Refusal::TableDamaged { why }) = adopt(&mut table, &readiness) else {
            panic!("Refused readiness must be TableDamaged");
        };
        assert!(why.contains("entry size 130"), "{why}");
        assert_eq!(table.header, original);
    }

    #[test]
    fn protective_mbr_bytes_come_from_the_plan_without_recomputing() {
        let (copy, lba0) = clean_copy_and_lba0();
        let mut broken = lba0.clone();
        broken[510] = 0x00;
        let pmbr = PmbrPlan::derive(&broken, 4096 * 512, 512);
        let readiness = GptReadiness::derive(&copy, &pmbr, 4095, 512);
        let expected = readiness.protective_mbr_bytes().expect("write planned");
        let mut table = table(&copy.header);
        let original = table.header.clone();
        let Repaired { protective_mbr } =
            adopt(&mut table, &readiness).expect("PMBR repair admitted");
        assert_eq!(protective_mbr, Some(expected));
        assert_eq!(
            table.header, original,
            "PMBR-only repair leaves header geometry alone"
        );
    }

    #[test]
    fn adopt_refuses_damaged_or_diverging_copies_without_mutating_table() {
        let (base, last_lba, _) = clean_image_and_lba0();
        let backup_header = (last_lba * 512) as usize;
        let mut cases = Vec::new();

        let mut primary_crc = base.clone();
        primary_crc[512 + 16] ^= 0xFF;
        cases.push(("primary header CRC", primary_crc));

        let mut primary_sig = base.clone();
        primary_sig[512..520].fill(0);
        cases.push(("primary signature", primary_sig));

        let mut backup_crc = base.clone();
        backup_crc[backup_header + 16] ^= 0xFF;
        cases.push(("backup header CRC", backup_crc));

        let mut backup_sig = base.clone();
        backup_sig[backup_header..backup_header + 8].fill(0);
        cases.push(("backup signature", backup_sig));

        let mut metadata_diverge = base.clone();
        metadata_diverge[1024 + 56] = b'Z';
        let array_crc = diskedit_core::table::crc32(&metadata_diverge[1024..1024 + 16_384]);
        metadata_diverge[512 + 88..512 + 92].copy_from_slice(&array_crc.to_le_bytes());
        repair_crc(&mut metadata_diverge, 512);
        cases.push(("metadata divergence", metadata_diverge));

        let mut lba_diverge = base.clone();
        lba_diverge[1024 + 40..1024 + 48].copy_from_slice(&201u64.to_le_bytes());
        let array_crc = diskedit_core::table::crc32(&lba_diverge[1024..1024 + 16_384]);
        lba_diverge[512 + 88..512 + 92].copy_from_slice(&array_crc.to_le_bytes());
        repair_crc(&mut lba_diverge, 512);
        cases.push(("LBA divergence", lba_diverge));

        for (name, bytes) in cases {
            let copy = classify_image(&bytes, last_lba);
            assert!(!copy.issues.is_empty(), "{name}: {:?}", copy.issues);
            let readiness = GptReadiness::derive(&copy, &PmbrPlan::Keep, last_lba, 512);
            assert!(readiness.refusal_error().is_some(), "{name}");
            let mut table = table(&copy.header);
            table.entries = copy.entries.clone();
            let original = table.clone();
            let Err(refusal @ Refusal::TableDamaged { .. }) = adopt(&mut table, &readiness) else {
                panic!("{name}: adopt must refuse damaged or diverging copies");
            };
            assert_eq!(
                crate::app::report::exit::exit_of_refusal(&refusal),
                crate::app::report::exit::REFUSED,
                "{name}"
            );
            let Refusal::TableDamaged { why } = &refusal else {
                unreachable!()
            };
            assert!(
                why.contains("does not automatically repair or adopt"),
                "{name}: {why}"
            );
            assert!(
                !why.contains("PrimaryUnreadable") && !why.contains("CopiesDiverge"),
                "{name}: {why}"
            );
            assert_eq!(table.header, original.header, "{name}");
            assert_eq!(table.entries, original.entries, "{name}");
            let next = refusal.next_step();
            assert!(
                next.contains("records show") && next.contains("undo") && next.contains("replay"),
                "{name}: damaged-table guidance must point own-record recovery to undo/replay: {next}"
            );
            assert!(
                !next.contains("recover from a backup copy"),
                "{name}: guidance must not suggest backup-copy adoption: {next}"
            );
        }
    }

    #[test]
    fn adopt_rebases_last_usable_for_stale_backup_pointer_only() {
        let (mut bytes, last_lba, _) = clean_image_and_lba0();
        bytes[512 + 32..512 + 40].copy_from_slice(&(last_lba - 100).to_le_bytes());
        repair_crc(&mut bytes, 512);
        let copy = classify_image(&bytes, last_lba);
        let readiness = GptReadiness::derive(&copy, &PmbrPlan::Keep, last_lba, 512);
        let mut table = table(&copy.header);
        table.entries = copy.entries.clone();
        let Repaired { protective_mbr } =
            adopt(&mut table, &readiness).expect("stale backup position maintenance admitted");
        assert_eq!(table.header.last_usable_lba, last_lba - 32 - 1);
        assert!(protective_mbr.is_none());
    }
}
