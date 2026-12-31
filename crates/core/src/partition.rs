use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fs, path::Path};

/// Single entry in a local flash partition table (TOML).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PartitionEntry {
    /// Logical partition name (e.g. `bootloader`, `partition_table`, `nvs`, `app`).
    pub name: String,
    /// Start offset in bytes from the beginning of flash.
    pub offset: u64,
    /// Length of the partition in bytes.
    pub size: u64,
    /// Marks a region as reserved (cannot be used as an application flash target).
    #[serde(default)]
    pub reserved: bool,
}

impl PartitionEntry {
    /// Exclusive end offset (`offset + size`), returning `None` on overflow.
    pub fn end_offset(&self) -> Option<u64> {
        self.offset.checked_add(self.size)
    }
}

/// Local flash partition table describing application and reserved regions.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PartitionTable {
    pub partitions: Vec<PartitionEntry>,
}

/// Summary of checking an application image against a target partition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FlashFitReport {
    pub partition_name: String,
    pub target_offset: u64,
    pub partition_size: u64,
    pub image_size: u64,
    /// Signed space delta: `partition_size - image_size`.
    /// `0` means exact fit; negative means overflow.
    pub remaining_bytes: i128,
    pub reserved_regions: Vec<ReservedRegionSummary>,
}

/// Compact summary of a reserved partition region.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReservedRegionSummary {
    pub name: String,
    pub offset: u64,
    pub size: u64,
}

impl PartitionTable {
    /// Loads and validates a partition table TOML file from disk.
    pub fn load_from_path(path: &Path) -> Result<Self> {
        if !path.is_file() {
            bail!("未找到分区表文件：{}", path.display());
        }
        let text = fs::read_to_string(path)
            .with_context(|| format!("无法读取分区表文件：{}", path.display()))?;
        Self::from_toml_str(&text)
            .with_context(|| format!("分区表校验失败：{}", path.display()))
    }

    /// Parses and validates a partition table from a TOML string.
    pub fn from_toml_str(text: &str) -> Result<Self> {
        let table: Self = toml::from_str(text).context("无效的分区表 TOML 格式")?;
        table.validate()?;
        Ok(table)
    }

    /// Validates names, non-zero sizes, overflow safety, and non-overlapping ranges.
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.partitions.is_empty(), "分区表不能为空");

        let mut names = BTreeSet::new();
        let mut ranges: Vec<(&str, u64, u64)> = Vec::with_capacity(self.partitions.len());

        for entry in &self.partitions {
            let trimmed = entry.name.trim();
            ensure!(!trimmed.is_empty(), "分区名称不能为空");
            ensure!(
                names.insert(trimmed.to_owned()),
                "分区表存在重复分区名：`{trimmed}`"
            );
            ensure!(
                entry.size > 0,
                "分区 `{trimmed}` 容量必须大于 0 字节"
            );
            let end = entry.end_offset().with_context(|| {
                format!(
                    "分区 `{trimmed}` 范围溢出：offset=0x{:x}, size={}",
                    entry.offset, entry.size
                )
            })?;
            ranges.push((trimmed, entry.offset, end));
        }

        ranges.sort_by_key(|&(_, start, _)| start);
        for pair in ranges.windows(2) {
            let (prev_name, prev_start, prev_end) = pair[0];
            let (curr_name, curr_start, curr_end) = pair[1];
            ensure!(
                prev_end <= curr_start,
                "分区重叠：`{prev_name}` [0x{prev_start:x}..0x{prev_end:x}) 与 `{curr_name}` [0x{curr_start:x}..0x{curr_end:x}) 重叠 {} 字节",
                prev_end - curr_start
            );
        }

        Ok(())
    }

    /// Checks whether an application image of `image_size` bytes fits into `target_name`.
    pub fn check_image_fit(&self, target_name: &str, image_size: u64) -> Result<FlashFitReport> {
        let target = self
            .partitions
            .iter()
            .find(|p| p.name == target_name)
            .with_context(|| format!("分区表中未找到目标应用分区：`{target_name}`"))?;

        ensure!(
            !target.reserved,
            "目标分区 `{target_name}` (offset=0x{:x}, size={}) 已标记为保留区，禁止写入应用镜像",
            target.offset,
            target.size
        );

        let remaining_bytes = target.size as i128 - image_size as i128;
        if remaining_bytes < 0 {
            let overflow = image_size - target.size;
            bail!(
                "镜像超出目标分区 `{target_name}` 容量：offset=0x{:x}, 分区容量={} 字节, 镜像长度={} 字节, 差值=-{} 字节（超出 {} 字节）",
                target.offset,
                target.size,
                image_size,
                overflow,
                overflow
            );
        }

        let reserved_regions = self
            .partitions
            .iter()
            .filter(|p| p.reserved)
            .map(|p| ReservedRegionSummary {
                name: p.name.clone(),
                offset: p.offset,
                size: p.size,
            })
            .collect();

        Ok(FlashFitReport {
            partition_name: target.name.clone(),
            target_offset: target.offset,
            partition_size: target.size,
            image_size,
            remaining_bytes,
            reserved_regions,
        })
    }
}

/// Loads `table_path`, reads the byte length of `image_path`, and verifies it fits `target_name`.
pub fn check_image_file_fit(
    table_path: &Path,
    target_name: &str,
    image_path: &Path,
) -> Result<FlashFitReport> {
    let table = PartitionTable::load_from_path(table_path)?;
    let meta = fs::metadata(image_path)
        .with_context(|| format!("无法读取镜像文件信息：{}", image_path.display()))?;
    ensure!(
        meta.is_file(),
        "镜像路径不是普通文件：{}",
        image_path.display()
    );
    table.check_image_fit(target_name, meta.len())
}

/// Formats a [`FlashFitReport`] into a concise human-readable line.
pub fn format_fit_report(report: &FlashFitReport) -> String {
    let mut out = format!(
        "分区校验通过：target={} offset=0x{:x} partition={}B image={}B delta=+{}B",
        report.partition_name,
        report.target_offset,
        report.partition_size,
        report.image_size,
        report.remaining_bytes
    );
    if !report.reserved_regions.is_empty() {
        let names: Vec<&str> = report
            .reserved_regions
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        out.push_str(&format!(" reserved=[{}]", names.join(", ")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TABLE: &str = r#"
[[partitions]]
name = "bootloader"
offset = 0x0
size = 0x8000
reserved = true

[[partitions]]
name = "nvs"
offset = 0x9000
size = 0x6000
reserved = true

[[partitions]]
name = "app"
offset = 0x10000
size = 0x100000
"#;

    #[test]
    fn exact_fit_passes_with_zero_delta() {
        let table = PartitionTable::from_toml_str(SAMPLE_TABLE).unwrap();
        let report = table.check_image_fit("app", 0x100000).unwrap();
        assert_eq!(report.partition_name, "app");
        assert_eq!(report.target_offset, 0x10000);
        assert_eq!(report.partition_size, 0x100000);
        assert_eq!(report.image_size, 0x100000);
        assert_eq!(report.remaining_bytes, 0);
        assert_eq!(report.reserved_regions.len(), 2);

        let text = format_fit_report(&report);
        assert!(text.contains("target=app"));
        assert!(text.contains("offset=0x10000"));
        assert!(text.contains("delta=+0B"));
        assert!(text.contains("reserved=[bootloader, nvs]"));
    }

    #[test]
    fn one_byte_overflow_fails_with_delta_and_offset() {
        let table = PartitionTable::from_toml_str(SAMPLE_TABLE).unwrap();
        let err = table.check_image_fit("app", 0x100001).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("offset=0x10000"), "unexpected msg: {msg}");
        assert!(msg.contains("差值=-1 字节"), "unexpected msg: {msg}");
        assert!(msg.contains("超出 1 字节"), "unexpected msg: {msg}");
    }

    #[test]
    fn overlapping_partitions_are_rejected() {
        let overlap_toml = r#"
[[partitions]]
name = "bootloader"
offset = 0x0
size = 0x10001
reserved = true

[[partitions]]
name = "app"
offset = 0x10000
size = 0x100000
"#;
        let err = PartitionTable::from_toml_str(overlap_toml).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("分区重叠"), "unexpected msg: {msg}");
        assert!(msg.contains("1 字节"), "unexpected msg: {msg}");
    }

    #[test]
    fn reserved_target_partition_is_rejected() {
        let table = PartitionTable::from_toml_str(SAMPLE_TABLE).unwrap();
        let err = table.check_image_fit("bootloader", 1024).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("保留区"), "unexpected msg: {msg}");
    }

    #[test]
    fn missing_partition_table_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.toml");
        let image = dir.path().join("app.bin");
        fs::write(&image, [0u8; 64]).unwrap();

        let err = check_image_file_fit(&missing, "app", &image).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("未找到分区表文件"), "unexpected msg: {msg}");
    }
}
