//! 一次观察内唯一的扇区几何上下文。
//!
//! 目标与请求只在这里解析成一份扇区事实：优先显式 `--sector-size`（只作用于镜像），
//! 其次是句柄报告的平台扇区，最后才把没有内核事实的镜像按固定块大小处理。表观察
//! 沿用同一候选集合，并把实际识别出的表扇区回写进来；其余消费点只读这一份结果。

use diskedit_core::geometry::SectorSize;

use crate::platform::{TargetHandle, TargetKind};

use super::Request;
use super::snapshot::CaptureError;

/// 没有平台扇区事实的镜像文件采用的固定块大小。
const IMAGE_SECTOR_SIZE: u64 = 512;

/// 已解析扇区大小的来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectorSource {
    /// 已打开句柄报告的逻辑扇区大小（块设备来自内核）。
    PlatformReported,
    /// 请求显式给出的 `--sector-size`。
    ExplicitRequest,
    /// 分区表在候选集合中实际命中的扇区尺寸。
    TableProbed,
    /// 镜像文件没有显式值、平台值或表几何时采用的格式固定块大小。
    ImageDefault,
}

/// 一次观察的几何上下文。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeometryContext {
    sector_size: u64,
    source: SectorSource,
    table_sector_size: Option<u64>,
    candidates: Vec<u64>,
}

impl GeometryContext {
    /// 从已打开句柄与拆出的请求覆盖值解析扇区大小与候选集合。
    pub fn resolve_override(
        handle: &dyn TargetHandle,
        sector_override: Option<u64>,
    ) -> Result<Self, CaptureError> {
        let kind = handle.kind();
        if kind.is_block_device() && sector_override.is_some() {
            return Err(CaptureError::SectorSizeOnBlockDevice);
        }
        let platform = match handle.sector_size() {
            Some(bytes) => {
                validate(bytes)?;
                Some(bytes)
            }
            None => None,
        };
        let (sector_size, source) = match kind {
            TargetKind::BlockDevice => {
                let bytes = platform.ok_or(CaptureError::SectorSizeUnknown)?;
                (bytes, SectorSource::PlatformReported)
            }
            TargetKind::File => {
                if let Some(bytes) = sector_override {
                    validate(bytes)?;
                    (bytes, SectorSource::ExplicitRequest)
                } else if let Some(bytes) = platform {
                    (bytes, SectorSource::PlatformReported)
                } else {
                    (IMAGE_SECTOR_SIZE, SectorSource::ImageDefault)
                }
            }
            TargetKind::Other => match sector_override {
                Some(bytes) => {
                    validate(bytes)?;
                    (bytes, SectorSource::ExplicitRequest)
                }
                None => match platform {
                    Some(bytes) => (bytes, SectorSource::PlatformReported),
                    None => return Err(CaptureError::SectorSizeUnknown),
                },
            },
        };
        let len = handle.len();
        let candidates = match source {
            // 平台报告与显式请求的扇区是权威事实：只检查这一个候选，失败就拒绝，
            // 不能再用其它候选把同一目标解释成另一种几何。
            SectorSource::PlatformReported | SectorSource::ExplicitRequest => vec![sector_size],
            SectorSource::TableProbed | SectorSource::ImageDefault => {
                let mut ordered = vec![sector_size];
                if sector_override.is_none() && platform.is_some() {
                    ordered.truncate(1);
                } else {
                    for size in SectorSize::candidates(&[sector_size]) {
                        if size != sector_size && len >= size {
                            ordered.push(size);
                        }
                    }
                }
                ordered
            }
        };
        Ok(Self {
            sector_size,
            source,
            table_sector_size: None,
            candidates,
        })
    }

    /// 供计划重读使用：计划的扇区是权威首选，其它允许候选举报与计划不一致的表。
    pub fn planned(sector_size: u64) -> Result<Self, CaptureError> {
        validate(sector_size)?;
        Ok(Self {
            sector_size,
            source: SectorSource::ExplicitRequest,
            table_sector_size: None,
            candidates: SectorSize::candidates(&[sector_size]),
        })
    }

    /// 请求显式给出的镜像扇区覆盖值；块设备在打开前据此拒绝覆盖。
    pub(crate) fn requested_override(request: &Request) -> Option<u64> {
        request.sector_size()
    }

    /// 供已解析出扇区事实的构造点使用；候选集合只含该值。
    pub fn fixed(sector_size: u64, source: SectorSource) -> Result<Self, CaptureError> {
        validate(sector_size)?;
        Ok(Self {
            sector_size,
            source,
            table_sector_size: None,
            candidates: vec![sector_size],
        })
    }

    #[cfg(test)]
    pub(crate) fn unchecked(sector_size: u64) -> Self {
        Self {
            sector_size,
            source: SectorSource::ImageDefault,
            table_sector_size: None,
            candidates: Vec::new(),
        }
    }

    /// 统一的有效扇区大小；所有 LBA 与偏移换算只消费这一份值。
    pub fn sector_size(&self) -> u64 {
        self.sector_size
    }

    pub fn source(&self) -> SectorSource {
        self.source
    }

    pub fn table_sector_size(&self) -> Option<u64> {
        self.table_sector_size
    }

    pub fn candidates(&self) -> &[u64] {
        &self.candidates
    }

    /// 平台或显式请求指定的权威候选；没有权威候选时为 `None`。
    pub(crate) fn authoritative_sector(&self) -> Option<u64> {
        match self.source {
            SectorSource::PlatformReported | SectorSource::ExplicitRequest => {
                Some(self.sector_size)
            }
            SectorSource::TableProbed | SectorSource::ImageDefault => None,
        }
    }

    /// 记录表观察实际采用的扇区；`probed` 表示该扇区由表几何命中确定。
    pub(crate) fn observed(mut self, table_sector_size: Option<u64>, probed: bool) -> Self {
        self.table_sector_size = table_sector_size;
        let Some(observed) = table_sector_size else {
            return self;
        };
        let already_authoritative = matches!(
            self.source,
            SectorSource::PlatformReported | SectorSource::ExplicitRequest
        ) && self.sector_size == observed;
        if probed && !already_authoritative {
            self.sector_size = observed;
            self.source = SectorSource::TableProbed;
        }
        self
    }
}

fn validate(bytes: u64) -> Result<(), CaptureError> {
    SectorSize::new(bytes)
        .map(|_| ())
        .map_err(|_| CaptureError::UnsupportedSector { bytes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::PlatformResult;
    use std::path::Path;

    struct Probe {
        kind: TargetKind,
        sector: Option<u64>,
        len: u64,
    }

    impl TargetHandle for Probe {
        fn path(&self) -> &Path {
            Path::new("probe")
        }

        fn len(&self) -> u64 {
            self.len
        }

        fn kind(&self) -> TargetKind {
            self.kind
        }

        fn sector_size(&self) -> Option<u64> {
            self.sector
        }

        fn raw_fd(&self) -> Option<i32> {
            None
        }

        fn read_at(&self, _offset: u64, _buffer: &mut [u8]) -> PlatformResult<usize> {
            Ok(0)
        }

        fn write_at(&mut self, _offset: u64, _buffer: &[u8]) -> PlatformResult<usize> {
            Ok(0)
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    fn file(sector: Option<u64>) -> Probe {
        Probe {
            kind: TargetKind::File,
            sector,
            len: 1 << 20,
        }
    }

    #[test]
    fn explicit_request_wins_over_the_image_fallback_and_reported_file_sector() {
        let probe = file(None);
        let geometry = GeometryContext::resolve_override(&probe, Some(4096)).expect("显式几何");
        assert_eq!(geometry.sector_size(), 4096);
        assert_eq!(geometry.source(), SectorSource::ExplicitRequest);
        assert_eq!(geometry.candidates(), &[4096]);

        let probe = file(Some(512));
        let geometry = GeometryContext::resolve_override(&probe, Some(4096)).expect("显式几何");
        assert_eq!(geometry.sector_size(), 4096);
        assert_eq!(geometry.source(), SectorSource::ExplicitRequest);
        assert_eq!(
            geometry.candidates(),
            &[4096],
            "显式扇区是唯一权威候选，不得夹带其它候选回退"
        );
        assert_eq!(geometry.authoritative_sector(), Some(4096));
    }

    #[test]
    fn image_fallback_is_not_reported_as_a_platform_fact() {
        let geometry = GeometryContext::resolve_override(&file(None), None).expect("镜像默认几何");
        assert_eq!(geometry.sector_size(), 512);
        assert_eq!(geometry.source(), SectorSource::ImageDefault);
        assert_eq!(
            geometry.candidates(),
            &[512, 1024, 2048, 4096, 8192, 16384, 32768, 65536]
        );
    }

    #[test]
    fn block_devices_require_a_reported_sector_and_reject_image_overrides() {
        let missing = Probe {
            kind: TargetKind::BlockDevice,
            sector: None,
            len: 1 << 20,
        };
        assert!(matches!(
            GeometryContext::resolve_override(&missing, None),
            Err(CaptureError::SectorSizeUnknown)
        ));
        let reported = Probe {
            kind: TargetKind::BlockDevice,
            sector: Some(4096),
            len: 1 << 20,
        };
        assert!(matches!(
            GeometryContext::resolve_override(&reported, Some(512)),
            Err(CaptureError::SectorSizeOnBlockDevice)
        ));
        let geometry = GeometryContext::resolve_override(&reported, None).expect("块设备几何");
        assert_eq!(geometry.sector_size(), 4096);
        assert_eq!(geometry.source(), SectorSource::PlatformReported);
        assert_eq!(geometry.candidates(), &[4096]);
        let unsupported = Probe {
            kind: TargetKind::BlockDevice,
            sector: Some(520),
            len: 1 << 20,
        };
        assert!(matches!(
            GeometryContext::resolve_override(&unsupported, None),
            Err(CaptureError::UnsupportedSector { bytes: 520 })
        ));
    }

    #[test]
    fn observed_table_sector_replaces_the_container_default_with_its_source() {
        let geometry = GeometryContext::resolve_override(&file(None), None).expect("镜像默认几何");
        let probed = geometry.clone().observed(Some(4096), true);
        assert_eq!(probed.sector_size(), 4096);
        assert_eq!(probed.table_sector_size(), Some(4096));
        assert_eq!(probed.source(), SectorSource::TableProbed);

        let explicit = GeometryContext::resolve_override(&file(None), Some(4096))
            .expect("显式几何")
            .observed(Some(4096), true);
        assert_eq!(explicit.sector_size(), 4096);
        assert_eq!(explicit.source(), SectorSource::ExplicitRequest);

        let empty = geometry.observed(Some(512), false);
        assert_eq!(empty.sector_size(), 512);
        assert_eq!(empty.table_sector_size(), Some(512));
        assert_eq!(empty.source(), SectorSource::ImageDefault);
    }
}
