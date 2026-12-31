use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

/// Configuration for building a reproducible in-memory FAT12 test image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FatImageOptions {
    pub volume_label: String,
    pub bytes_per_sector: u16,
    pub sectors_per_cluster: u8,
    pub reserved_sectors: u16,
    pub num_fats: u8,
    pub root_entry_count: u16,
    pub total_sectors: u32,
    pub fixed_dos_date: u16,
    pub fixed_dos_time: u16,
}

impl Default for FatImageOptions {
    fn default() -> Self {
        Self {
            volume_label: "RAVOMIO".to_owned(),
            bytes_per_sector: 512,
            sectors_per_cluster: 1,
            reserved_sectors: 1,
            num_fats: 2,
            root_entry_count: 64,
            total_sectors: 128, // 64 KiB default test image
            fixed_dos_date: 0x5921, // 2024-09-01
            fixed_dos_time: 0x0000, // 00:00:00
        }
    }
}

/// Metadata for a single file or directory recorded in the image manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FatEntryInfo {
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub clusters: u32,
    pub first_cluster: u32,
    pub lfn_entries: usize,
}

/// Reproducible FAT12 test image built purely in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FatImage {
    pub bytes: Vec<u8>,
    pub manifest: Vec<FatEntryInfo>,
    pub total_clusters: u32,
    pub used_clusters: u32,
    pub cluster_size_bytes: u32,
}

#[derive(Debug, Clone)]
struct StagedEntry {
    rel_path: String,
    name: String,
    is_dir: bool,
    data: Vec<u8>,
    lfn_entries: usize,
}

/// Builds a reproducible in-memory FAT12 image from a read-only asset directory.
///
/// Validates LFN length (<= 255 UTF-16 code units), illegal FAT characters,
/// case-insensitive name collisions within each directory, root directory entry
/// limits, and cluster capacity without writing to any physical disk.
pub fn build_fat_image_from_dir(src: &Path, opts: &FatImageOptions) -> Result<FatImage> {
    validate_options(opts)?;
    ensure!(
        src.is_dir(),
        "source asset path `{}` is not a directory",
        src.display()
    );

    let mut staged = Vec::new();
    collect_dir(src, "", &mut staged)?;
    // Deterministic ordering by normalized forward-slash relative path.
    staged.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let bps = opts.bytes_per_sector as usize;
    let spc = opts.sectors_per_cluster as usize;
    let cluster_size = bps * spc;
    let root_dir_sectors = (opts.root_entry_count as usize * 32).div_ceil(bps);
    let total_sectors = opts.total_sectors as usize;
    let reserved = opts.reserved_sectors as usize;
    let num_fats = opts.num_fats as usize;

    // Iteratively find minimal fat_size_sectors for FAT12 (1.5 bytes per cluster).
    let mut fat_size_sectors = 1usize;
    loop {
        let overhead = reserved + num_fats * fat_size_sectors + root_dir_sectors;
        ensure!(
            overhead < total_sectors,
            "image too small: overhead ({overhead} sectors) >= total_sectors ({total_sectors})"
        );
        let data_sectors = total_sectors - overhead;
        let data_clusters = data_sectors / spc;
        let needed_fat_bytes = ((data_clusters + 2) * 3).div_ceil(2);
        let needed_fat_sectors = needed_fat_bytes.div_ceil(bps);
        if needed_fat_sectors <= fat_size_sectors {
            break;
        }
        fat_size_sectors = needed_fat_sectors;
    }

    let overhead = reserved + num_fats * fat_size_sectors + root_dir_sectors;
    let data_sectors = total_sectors - overhead;
    let total_clusters = (data_sectors / spc) as u32;
    ensure!(
        total_clusters <= 4084,
        "FAT12 supports at most 4084 clusters (got {total_clusters}); increase sectors_per_cluster or reduce total_sectors"
    );

    let mut image = vec![0u8; total_sectors * bps];
    let mut fat_table = vec![0u16; total_clusters as usize + 2];
    fat_table[0] = 0x0FF8;
    fat_table[1] = 0x0FFF;
    let mut next_cluster: u32 = 2;

    // Group children by parent directory path ("" for root).
    let mut children_by_dir: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, entry) in staged.iter().enumerate() {
        let parent = parent_path(&entry.rel_path).to_owned();
        children_by_dir.entry(parent).or_default().push(idx);
    }

    // Reserve clusters for root directory capacity check (1 entry for volume label).
    let root_children = children_by_dir.get("").cloned().unwrap_or_default();
    let mut root_slots = 1usize; // volume label entry
    for &idx in &root_children {
        root_slots += staged[idx].lfn_entries + 1;
    }
    ensure!(
        root_slots <= opts.root_entry_count as usize,
        "root directory overflow: need {root_slots} entries, capacity is {}",
        opts.root_entry_count
    );

    let data_offset = overhead * bps;
    let mut manifest = Vec::with_capacity(staged.len());
    let mut first_clusters = vec![0u32; staged.len()];
    let mut cluster_counts = vec![0u32; staged.len()];

    // Allocate clusters for directories first (1 cluster each for simplicity & determinism).
    for (idx, entry) in staged.iter().enumerate() {
        if entry.is_dir {
            let child_slots = children_by_dir
                .get(&entry.rel_path)
                .map(|v| {
                    2 + v
                        .iter()
                        .map(|&ci| staged[ci].lfn_entries + 1)
                        .sum::<usize>()
                })
                .unwrap_or(2);
            let dir_clusters = (child_slots * 32).div_ceil(cluster_size);
            let first = alloc_chain(
                &mut fat_table,
                &mut next_cluster,
                total_clusters,
                dir_clusters as u32,
                &entry.rel_path,
            )?;
            first_clusters[idx] = first;
            cluster_counts[idx] = dir_clusters as u32;
        }
    }

    // Allocate clusters and write file payloads.
    for (idx, entry) in staged.iter().enumerate() {
        if !entry.is_dir {
            let clusters = if entry.data.is_empty() {
                0
            } else {
                entry.data.len().div_ceil(cluster_size) as u32
            };
            let first = if clusters > 0 {
                alloc_chain(
                    &mut fat_table,
                    &mut next_cluster,
                    total_clusters,
                    clusters,
                    &entry.rel_path,
                )?
            } else {
                0
            };
            if clusters > 0 {
                let start = data_offset + (first as usize - 2) * cluster_size;
                image[start..start + entry.data.len()].copy_from_slice(&entry.data);
            }
            first_clusters[idx] = first;
            cluster_counts[idx] = clusters;
        }
    }

    // Write root directory entries.
    let root_offset = (reserved + num_fats * fat_size_sectors) * bps;
    let mut cursor = root_offset;
    write_volume_label(&mut image[cursor..cursor + 32], &opts.volume_label, opts);
    cursor += 32;
    for (seq, &idx) in root_children.iter().enumerate() {
        let entry = &staged[idx];
        let short_name = make_short_name(&entry.name, seq + 1);
        write_entry_with_lfn(
            &mut image,
            &mut cursor,
            &entry.name,
            &short_name,
            entry.is_dir,
            first_clusters[idx],
            entry.data.len() as u32,
            opts,
        );
    }

    // Write subdirectory entries (`.` + `..` + children).
    for (idx, entry) in staged.iter().enumerate() {
        if !entry.is_dir {
            continue;
        }
        let dir_start = data_offset + (first_clusters[idx] as usize - 2) * cluster_size;
        let mut dcur = dir_start;
        let parent_first = parent_first_cluster(&entry.rel_path, &staged, &first_clusters);
        write_dir_entry(
            &mut image[dcur..dcur + 32],
            b".          ",
            0x10,
            first_clusters[idx],
            0,
            opts,
        );
        dcur += 32;
        write_dir_entry(
            &mut image[dcur..dcur + 32],
            b"..         ",
            0x10,
            parent_first,
            0,
            opts,
        );
        dcur += 32;
        if let Some(children) = children_by_dir.get(&entry.rel_path) {
            for (seq, &cidx) in children.iter().enumerate() {
                let child = &staged[cidx];
                let short_name = make_short_name(&child.name, seq + 1);
                write_entry_with_lfn(
                    &mut image,
                    &mut dcur,
                    &child.name,
                    &short_name,
                    child.is_dir,
                    first_clusters[cidx],
                    child.data.len() as u32,
                    opts,
                );
            }
        }
    }

    // Encode FAT12 tables into FAT1..FATn.
    let fat_bytes = encode_fat12(&fat_table, fat_size_sectors * bps);
    for fat_idx in 0..num_fats {
        let start = (reserved + fat_idx * fat_size_sectors) * bps;
        image[start..start + fat_bytes.len()].copy_from_slice(&fat_bytes);
    }

    // Write Boot Sector / BPB.
    write_bpb(
        &mut image[0..bps],
        opts,
        fat_size_sectors as u16,
    );

    // Build sorted manifest.
    for (idx, entry) in staged.iter().enumerate() {
        manifest.push(FatEntryInfo {
            path: entry.rel_path.clone(),
            is_dir: entry.is_dir,
            size_bytes: entry.data.len() as u64,
            clusters: cluster_counts[idx],
            first_cluster: first_clusters[idx],
            lfn_entries: entry.lfn_entries,
        });
    }

    Ok(FatImage {
        bytes: image,
        manifest,
        total_clusters,
        used_clusters: next_cluster - 2,
        cluster_size_bytes: cluster_size as u32,
    })
}

/// Formats a deterministic human-readable manifest of the entries inside a `FatImage`.
pub fn format_manifest(image: &FatImage) -> String {
    let mut out = format!(
        "# FAT12 image: {} bytes, cluster={} bytes, clusters={}/{}\n",
        image.bytes.len(),
        image.cluster_size_bytes,
        image.used_clusters,
        image.total_clusters
    );
    for e in &image.manifest {
        let kind = if e.is_dir { "DIR " } else { "FILE" };
        out.push_str(&format!(
            "{kind}\t{}\tsize={}\tclusters={}\tfirst={}\tlfn={}\n",
            e.path, e.size_bytes, e.clusters, e.first_cluster, e.lfn_entries
        ));
    }
    out
}

fn validate_options(opts: &FatImageOptions) -> Result<()> {
    ensure!(
        matches!(opts.bytes_per_sector, 512 | 1024 | 2048 | 4096),
        "bytes_per_sector must be 512, 1024, 2048, or 4096 (got {})",
        opts.bytes_per_sector
    );
    ensure!(
        opts.sectors_per_cluster.is_power_of_two() && opts.sectors_per_cluster > 0,
        "sectors_per_cluster must be a positive power of two (got {})",
        opts.sectors_per_cluster
    );
    ensure!(opts.reserved_sectors >= 1, "reserved_sectors must be >= 1");
    ensure!(opts.num_fats >= 1, "num_fats must be >= 1");
    ensure!(opts.root_entry_count > 0, "root_entry_count must be > 0");
    ensure!(opts.total_sectors > 0, "total_sectors must be > 0");
    Ok(())
}

fn collect_dir(dir: &Path, rel_prefix: &str, out: &mut Vec<StagedEntry>) -> Result<()> {
    let mut raw_entries = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
        let entry = entry?;
        raw_entries.push(entry);
    }
    // Sort raw entries deterministically before collision checking.
    raw_entries.sort_by_key(|e| e.file_name());

    let mut seen_lower = HashSet::new();
    for entry in raw_entries {
        let file_name = entry.file_name();
        let name = file_name
            .to_str()
            .with_context(|| format!("non-UTF-8 file name in {}", dir.display()))?
            .to_owned();

        validate_fat_name(&name)?;
        let lower = name.to_lowercase();
        if !seen_lower.insert(lower.clone()) {
            bail!(
                "case-insensitive FAT filename collision in `{}`: `{}`",
                if rel_prefix.is_empty() { "/" } else { rel_prefix },
                name
            );
        }

        let rel_path = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };

        let utf16_len = name.encode_utf16().count();
        let lfn_entries = utf16_len.div_ceil(13);

        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            out.push(StagedEntry {
                rel_path: rel_path.clone(),
                name,
                is_dir: true,
                data: Vec::new(),
                lfn_entries,
            });
            collect_dir(&entry.path(), &rel_path, out)?;
        } else if file_type.is_file() {
            let data = fs::read(entry.path())
                .with_context(|| format!("read file {}", entry.path().display()))?;
            out.push(StagedEntry {
                rel_path,
                name,
                is_dir: false,
                data,
                lfn_entries,
            });
        } else {
            bail!("unsupported filesystem entry type: `{}`", rel_path);
        }
    }
    Ok(())
}

fn validate_fat_name(name: &str) -> Result<()> {
    ensure!(!name.is_empty(), "FAT filename must not be empty");
    let utf16_len = name.encode_utf16().count();
    ensure!(
        utf16_len <= 255,
        "FAT LFN exceeds 255 UTF-16 code units: `{name}` ({utf16_len})"
    );
    for ch in name.chars() {
        ensure!(
            ch >= ' ' && !matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'),
            "illegal FAT character `{ch}` in filename `{name}`"
        );
    }
    Ok(())
}

fn parent_path(rel_path: &str) -> &str {
    match rel_path.rsplit_once('/') {
        Some((p, _)) => p,
        None => "",
    }
}

fn parent_first_cluster(rel_path: &str, staged: &[StagedEntry], first_clusters: &[u32]) -> u32 {
    let parent = parent_path(rel_path);
    if parent.is_empty() {
        return 0; // root dir
    }
    staged
        .iter()
        .position(|e| e.rel_path == parent)
        .map(|i| first_clusters[i])
        .unwrap_or(0)
}

fn alloc_chain(
    fat: &mut [u16],
    next_cluster: &mut u32,
    total_clusters: u32,
    count: u32,
    rel_path: &str,
) -> Result<u32> {
    let available = (total_clusters + 2).saturating_sub(*next_cluster);
    ensure!(
        count <= available,
        "insufficient FAT image capacity for `{rel_path}`: need {count} clusters, only {available} free"
    );
    let first = *next_cluster;
    for i in 0..count {
        let cur = first + i;
        fat[cur as usize] = if i + 1 == count {
            0x0FFF
        } else {
            (cur + 1) as u16
        };
    }
    *next_cluster += count;
    Ok(first)
}

fn make_short_name(name: &str, seq: usize) -> [u8; 11] {
    let mut out = [b' '; 11];
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, e),
        _ => (name, ""),
    };
    let suffix = format!("~{seq}");
    let stem_max = 8usize.saturating_sub(suffix.len());
    let mut pos = 0usize;
    for b in stem.bytes() {
        if pos >= stem_max {
            break;
        }
        if b.is_ascii_alphanumeric() || b == b'_' {
            out[pos] = b.to_ascii_uppercase();
            pos += 1;
        }
    }
    if pos == 0 {
        out[0] = b'F';
        pos = 1;
    }
    for b in suffix.bytes() {
        if pos < 8 {
            out[pos] = b;
            pos += 1;
        }
    }
    let mut epos = 0usize;
    for b in ext.bytes() {
        if epos >= 3 {
            break;
        }
        if b.is_ascii_alphanumeric() {
            out[8 + epos] = b.to_ascii_uppercase();
            epos += 1;
        }
    }
    out
}

fn lfn_checksum(short_name: &[u8; 11]) -> u8 {
    let mut sum = 0u8;
    for &b in short_name {
        sum = sum.rotate_right(1).wrapping_add(b);
    }
    sum
}

#[allow(clippy::too_many_arguments)]
fn write_entry_with_lfn(
    image: &mut [u8],
    cursor: &mut usize,
    long_name: &str,
    short_name: &[u8; 11],
    is_dir: bool,
    first_cluster: u32,
    size_bytes: u32,
    opts: &FatImageOptions,
) {
    let utf16: Vec<u16> = long_name.encode_utf16().collect();
    let lfn_count = utf16.len().div_ceil(13);
    let checksum = lfn_checksum(short_name);

    // LFN entries are stored in reverse order, with 0x40 marking the last (first on disk).
    for part in (0..lfn_count).rev() {
        let mut entry = [0xFFu8; 32];
        let mut seq = (part + 1) as u8;
        if part + 1 == lfn_count {
            seq |= 0x40;
        }
        entry[0] = seq;
        entry[11] = 0x0F; // LFN attribute
        entry[12] = 0;
        entry[13] = checksum;
        entry[26] = 0;
        entry[27] = 0;

        let base = part * 13;
        let offsets = [
            1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30,
        ];
        for (i, &off) in offsets.iter().enumerate() {
            let idx = base + i;
            let code = if idx < utf16.len() {
                utf16[idx]
            } else if idx == utf16.len() {
                0x0000
            } else {
                0xFFFF
            };
            entry[off..off + 2].copy_from_slice(&code.to_le_bytes());
        }
        image[*cursor..*cursor + 32].copy_from_slice(&entry);
        *cursor += 32;
    }

    let attr = if is_dir { 0x10 } else { 0x20 };
    write_dir_entry(
        &mut image[*cursor..*cursor + 32],
        short_name,
        attr,
        first_cluster,
        size_bytes,
        opts,
    );
    *cursor += 32;
}

fn write_volume_label(slot: &mut [u8], label: &str, opts: &FatImageOptions) {
    let mut name = [b' '; 11];
    for (i, b) in label.bytes().take(11).enumerate() {
        name[i] = b.to_ascii_uppercase();
    }
    write_dir_entry(slot, &name, 0x08, 0, 0, opts);
}

fn write_dir_entry(
    slot: &mut [u8],
    short_name: &[u8; 11],
    attr: u8,
    first_cluster: u32,
    size_bytes: u32,
    opts: &FatImageOptions,
) {
    slot.fill(0);
    slot[0..11].copy_from_slice(short_name);
    slot[11] = attr;
    slot[22..24].copy_from_slice(&opts.fixed_dos_time.to_le_bytes());
    slot[24..26].copy_from_slice(&opts.fixed_dos_date.to_le_bytes());
    slot[26..28].copy_from_slice(&(first_cluster as u16).to_le_bytes());
    slot[28..32].copy_from_slice(&size_bytes.to_le_bytes());
}

fn encode_fat12(entries: &[u16], len_bytes: usize) -> Vec<u8> {
    let mut out = vec![0u8; len_bytes];
    let mut i = 0usize;
    let mut byte_pos = 0usize;
    while i < entries.len() && byte_pos + 1 < len_bytes {
        let a = entries[i] & 0x0FFF;
        let b = if i + 1 < entries.len() {
            entries[i + 1] & 0x0FFF
        } else {
            0
        };
        out[byte_pos] = (a & 0xFF) as u8;
        out[byte_pos + 1] = (((a >> 8) & 0x0F) | ((b & 0x0F) << 4)) as u8;
        if byte_pos + 2 < len_bytes {
            out[byte_pos + 2] = ((b >> 4) & 0xFF) as u8;
        }
        i += 2;
        byte_pos += 3;
    }
    out
}

fn write_bpb(sector: &mut [u8], opts: &FatImageOptions, fat_size_sectors: u16) {
    sector.fill(0);
    sector[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
    sector[3..11].copy_from_slice(b"RAVOMIO ");
    sector[11..13].copy_from_slice(&opts.bytes_per_sector.to_le_bytes());
    sector[13] = opts.sectors_per_cluster;
    sector[14..16].copy_from_slice(&opts.reserved_sectors.to_le_bytes());
    sector[16] = opts.num_fats;
    sector[17..19].copy_from_slice(&opts.root_entry_count.to_le_bytes());
    if opts.total_sectors <= u16::MAX as u32 {
        sector[19..21].copy_from_slice(&(opts.total_sectors as u16).to_le_bytes());
    } else {
        sector[32..36].copy_from_slice(&opts.total_sectors.to_le_bytes());
    }
    sector[21] = 0xF8; // fixed disk media descriptor
    sector[22..24].copy_from_slice(&fat_size_sectors.to_le_bytes());
    sector[38] = 0x29; // extended boot signature
    sector[39..43].copy_from_slice(&0x2024_0901u32.to_le_bytes()); // fixed volume serial
    let mut label = [b' '; 11];
    for (i, b) in opts.volume_label.bytes().take(11).enumerate() {
        label[i] = b.to_ascii_uppercase();
    }
    sector[43..54].copy_from_slice(&label);
    sector[54..62].copy_from_slice(b"FAT12   ");
    sector[510] = 0x55;
    sector[511] = 0xAA;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reproducible_builds_produce_identical_bytes_and_manifest() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("alpha.bin"), b"hello").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/图标.dat"), b"world!").unwrap();

        let opts = FatImageOptions::default();
        let img1 = build_fat_image_from_dir(dir.path(), &opts).unwrap();
        let img2 = build_fat_image_from_dir(dir.path(), &opts).unwrap();

        assert_eq!(img1.bytes, img2.bytes);
        assert_eq!(img1.manifest, img2.manifest);
        assert_eq!(format_manifest(&img1), format_manifest(&img2));
        // Boot signature check.
        assert_eq!(&img1.bytes[510..512], &[0x55, 0xAA]);
    }

    #[test]
    fn supports_chinese_lfn_and_reports_lfn_entries() {
        let dir = tempfile::tempdir().unwrap();
        let name = "中文测试长文件名资源_背景图.bin";
        fs::write(dir.path().join(name), vec![0xAB; 128]).unwrap();

        let img = build_fat_image_from_dir(dir.path(), &FatImageOptions::default()).unwrap();
        assert_eq!(img.manifest.len(), 1);
        let entry = &img.manifest[0];
        assert_eq!(entry.path, name);
        assert_eq!(entry.size_bytes, 128);
        assert_eq!(entry.clusters, 1);
        let expected_lfn = name.encode_utf16().count().div_ceil(13);
        assert_eq!(entry.lfn_entries, expected_lfn);
    }

    #[test]
    fn detects_case_insensitive_filename_collision() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Icon.bin"), b"a").unwrap();
        fs::write(dir.path().join("icon.bin"), b"b").unwrap();

        let err = build_fat_image_from_dir(dir.path(), &FatImageOptions::default()).unwrap_err();
        assert!(
            err.to_string().contains("collision"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn handles_cluster_boundaries_and_empty_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("empty.bin"), []).unwrap();
        fs::write(dir.path().join("exact.bin"), vec![1u8; 512]).unwrap();
        fs::write(dir.path().join("plus_one.bin"), vec![2u8; 513]).unwrap();

        let opts = FatImageOptions {
            bytes_per_sector: 512,
            sectors_per_cluster: 1,
            ..Default::default()
        };
        let img = build_fat_image_from_dir(dir.path(), &opts).unwrap();

        let empty = img.manifest.iter().find(|e| e.path == "empty.bin").unwrap();
        let exact = img.manifest.iter().find(|e| e.path == "exact.bin").unwrap();
        let plus = img
            .manifest
            .iter()
            .find(|e| e.path == "plus_one.bin")
            .unwrap();

        assert_eq!(empty.clusters, 0);
        assert_eq!(empty.first_cluster, 0);
        assert_eq!(exact.clusters, 1);
        assert_eq!(plus.clusters, 2);
        assert_eq!(img.used_clusters, 3);
    }

    #[test]
    fn rejects_insufficient_capacity() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("big.bin"), vec![0x5Au8; 64 * 1024]).unwrap();

        let opts = FatImageOptions {
            total_sectors: 32, // 16 KiB total image
            ..Default::default()
        };
        let err = build_fat_image_from_dir(dir.path(), &opts).unwrap_err();
        assert!(
            err.to_string().contains("insufficient FAT image capacity"),
            "unexpected error: {err}"
        );
    }
}
