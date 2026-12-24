//! `GptLayout` 封装与几何区间不变量。
//!
//! 静态 AST 检查保证七个几何字段私有、五个区间访问器只读取预算好的 `Region`，
//! 不在访问时做裸算术或 `expect`；属性测试用独立 checked 公式核对工厂在各扇区尺寸
//! 与容量边界上的五个区间非空、有序且不超过目标容量。

use std::collections::BTreeSet;
use std::path::Path;

use diskedit_core::geometry::SectorSize;
use diskedit_core::region::Region;
use diskedit_core::table::TableError;
use diskedit_core::table::create::{self, gpt_layout};

const REGION_METHODS: [&str; 5] = [
    "protective",
    "primary_header",
    "primary_array",
    "backup_array",
    "backup_header",
];

#[derive(Default)]
struct RegionBodyCheck {
    expect_or_unwrap_calls: usize,
    binary_arithmetic: usize,
}

impl<'ast> syn::visit::Visit<'ast> for RegionBodyCheck {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if call.method == "expect" || call.method == "unwrap" {
            self.expect_or_unwrap_calls += 1;
        }
        syn::visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
        if matches!(
            expr.op,
            syn::BinOp::Add(_) | syn::BinOp::Mul(_) | syn::BinOp::Sub(_)
        ) {
            self.binary_arithmetic += 1;
        }
        syn::visit::visit_expr_binary(self, expr);
    }
}

fn is_region_return_type(output: &syn::ReturnType) -> bool {
    let syn::ReturnType::Type(_, ty) = output else {
        return false;
    };
    let syn::Type::Path(type_path) = ty.as_ref() else {
        return false;
    };
    type_path
        .path
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "Region")
}

#[test]
fn gpt_layout_fields_are_private_and_region_accessors_are_precomputed() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/core/src/table/create.rs");
    let source = std::fs::read_to_string(&path).expect("create.rs 可读");
    let file = syn::parse_file(&source).expect("create.rs 可解析为 Rust AST");

    let layouts: Vec<&syn::ItemStruct> = file
        .items
        .iter()
        .filter_map(|item| {
            if let syn::Item::Struct(item_struct) = item
                && item_struct.ident == "GptLayout"
            {
                Some(item_struct)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(layouts.len(), 1, "GptLayout 结构体定义必须恰好一处");
    let syn::Fields::Named(fields) = &layouts[0].fields else {
        panic!("GptLayout 必须是命名字段结构体");
    };
    assert!(
        fields.named.len() >= 7,
        "GptLayout 几何字段数异常：{}",
        fields.named.len()
    );
    for field in &fields.named {
        assert!(
            matches!(field.vis, syn::Visibility::Inherited)
                && !matches!(
                    field.vis,
                    syn::Visibility::Public(_) | syn::Visibility::Restricted(_)
                ),
            "GptLayout 字段 {:?} 必须私有（Visibility::Inherited）",
            field.ident
        );
    }

    let mut found_methods: BTreeSet<String> = BTreeSet::new();
    for item in &file.items {
        let syn::Item::Impl(item_impl) = item else {
            continue;
        };
        if item_impl.trait_.is_some() {
            continue;
        }
        let syn::Type::Path(self_path) = item_impl.self_ty.as_ref() else {
            continue;
        };
        if !self_path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "GptLayout")
        {
            continue;
        }
        for member in &item_impl.items {
            let syn::ImplItem::Fn(method) = member else {
                continue;
            };
            let name = method.sig.ident.to_string();
            if !REGION_METHODS.contains(&name.as_str()) {
                continue;
            }
            assert!(
                matches!(method.vis, syn::Visibility::Public(_)),
                "区间访问器 {name} 必须保持 pub"
            );
            assert!(
                method.sig.inputs.len() == 1 && is_region_return_type(&method.sig.output),
                "区间访问器 {name} 必须只收 &self 并按值返回 Region"
            );
            let mut check = RegionBodyCheck::default();
            syn::visit::visit_block(&mut check, &method.block);
            assert_eq!(
                check.expect_or_unwrap_calls, 0,
                "区间访问器 {name} 不得调用 expect/unwrap"
            );
            assert_eq!(
                check.binary_arithmetic, 0,
                "区间访问器 {name} 不得做二元乘加算术，应直接返回工厂预算的 Region"
            );
            assert!(found_methods.insert(name), "区间访问器重复定义");
        }
    }
    assert_eq!(
        found_methods.len(),
        REGION_METHODS.len(),
        "五个区间访问器必须全部找到：{found_methods:?}"
    );
}

fn independent_region(lba_start: u64, lba_len: u64, sector_size: u64) -> Option<Region> {
    let start = lba_start.checked_mul(sector_size)?;
    let end_lba = lba_start.checked_add(lba_len)?;
    let end = end_lba.checked_mul(sector_size)?;
    let region = Region::new(start, end).ok()?;
    if region.is_empty() {
        None
    } else {
        Some(region)
    }
}

/// 独立 UEFI 布局公式：LBA0 保护 MBR、LBA1 主头、LBA2 起 `span` 块主数组、
/// 紧贴末 LBA 之前 `span` 块备份数组、末 LBA 备份头。
fn expected_regions(total_bytes: u64, sector_size: u64) -> Option<[Region; 5]> {
    if sector_size == 0 {
        return None;
    }
    let entry_bytes = u64::from(create::DEFAULT_ENTRY_COUNT)
        .checked_mul(u64::from(create::DEFAULT_ENTRY_SIZE))?;
    let span = entry_bytes.div_ceil(sector_size);
    let min_sectors = span.checked_mul(2)?.checked_add(4)?;
    let total_lba = total_bytes / sector_size;
    if total_lba < min_sectors {
        return None;
    }
    let last_lba = total_lba.checked_sub(1)?;
    let first_usable = 2u64.checked_add(span)?;
    let backup_array_lba = last_lba.checked_sub(span)?;
    let last_usable = backup_array_lba.checked_sub(1)?;
    if first_usable > last_usable {
        return None;
    }
    Some([
        independent_region(0, 1, sector_size)?,
        independent_region(1, 1, sector_size)?,
        independent_region(2, span, sector_size)?,
        independent_region(backup_array_lba, span, sector_size)?,
        independent_region(last_lba, 1, sector_size)?,
    ])
}

#[test]
fn gpt_layout_factory_matches_independent_checked_geometry_across_boundaries() {
    assert_eq!(diskedit_core::table::PRIMARY_HEADER_LBA, 1);
    assert_eq!(diskedit_core::table::PRIMARY_ARRAY_LBA, 2);
    assert_eq!(create::DEFAULT_ENTRY_COUNT, 128);
    assert_eq!(create::DEFAULT_ENTRY_SIZE, 128);

    let mut sector_sizes: Vec<u64> = SectorSize::ALLOWED.to_vec();
    sector_sizes.extend([
        1,
        513,
        1000,
        3 * 512,
        1 << 20,
        1u64 << 32,
        1u64 << 60,
        u64::MAX,
        0,
    ]);
    sector_sizes.sort_unstable();
    sector_sizes.dedup();

    let mut checked_cases = 0usize;
    let mut ok_cases = 0usize;
    for sector_size in sector_sizes {
        let mut totals: BTreeSet<u64> = BTreeSet::new();
        totals.extend([0, sector_size, 1 << 20, 16 << 20, u64::MAX - 1, u64::MAX]);
        totals.insert(u64::MAX / 2);
        if sector_size > 0 {
            let span = (128u64 * 128u64).div_ceil(sector_size);
            if let Some(min_sectors) = span.checked_mul(2).and_then(|v| v.checked_add(4)) {
                let min_bytes = min_sectors.saturating_mul(sector_size);
                totals.insert(min_bytes.saturating_sub(1));
                totals.insert(min_bytes);
                totals.insert(min_bytes.saturating_add(1));
                totals.insert(min_bytes.saturating_add(sector_size - 1));
                totals.insert(min_bytes.saturating_add(sector_size));
                totals.insert(min_bytes.saturating_add(sector_size.saturating_mul(17)));
            }
        }

        for total_bytes in totals {
            checked_cases += 1;
            let expected = expected_regions(total_bytes, sector_size);
            let result = gpt_layout(total_bytes, sector_size);
            match expected {
                None => assert!(
                    matches!(result, Err(TableError::InvalidGeometry(_))),
                    "total_bytes={total_bytes} sector_size={sector_size} 独立公式拒绝，实际：{result:?}"
                ),
                Some(expected) => {
                    let layout = result.unwrap_or_else(|error| {
                        panic!(
                            "total_bytes={total_bytes} sector_size={sector_size} 独立公式允许，却返回 {error:?}"
                        )
                    });
                    ok_cases += 1;
                    assert_eq!(
                        layout.regions(),
                        expected,
                        "total_bytes={total_bytes} sector_size={sector_size} 五区间不符合独立公式"
                    );
                    let individual = [
                        layout.protective(),
                        layout.primary_header(),
                        layout.primary_array(),
                        layout.backup_array(),
                        layout.backup_header(),
                    ];
                    assert_eq!(individual, expected, "单区间访问器与 regions() 不一致");
                    for region in expected {
                        assert!(!region.is_empty(), "预算区间不得为空：{region:?}");
                        assert!(region.start() < region.end());
                        assert!(
                            region.end() <= total_bytes,
                            "区间 {region:?} 末端越出 total_bytes={total_bytes}"
                        );
                    }
                }
            }
        }
    }
    assert!(checked_cases >= 200, "边界组合覆盖数异常：{checked_cases}");
    assert!(ok_cases >= 50, "合法几何对照用例过少：{ok_cases}");
}
