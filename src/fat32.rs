//! FAT32 support; list deleted files with thier names and folders, and
//! recover them. Nothing here ever writes to the source.

use crate::source::Source;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

const ENTRY: usize = 32;

/// How much a recovered file can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// Every cluster the file needs is still unused.
    Intact,
    /// Some of its clusters now belong to other files.
    PartlyReused,
    /// The start cluster or size makes no sense for this volume.
    Invalid,
}

impl Health {
    pub fn label(self) -> &'static str {
        match self {
            Health::Intact => "intact",
            Health::PartlyReused => "Partly-Reused",
            Health::Invalid => "Invalid",
        }
    }
}

/// A deleted file found in a folders
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleted {
    /// Folders and name joined with `/`, for example `DCIM/Trip.jpg`.
    pub path: String,
    pub size: u32,
    pub first_cluster: u32,
    pub modified: String,
    pub health: Health,
}

/// A FAT332 volume, with its allocation table held in memory.
pub struct Fat32 {
    pub bytes_per_sector: u64,
    pub sectors_per_cluster: u64,
    pub cluster_count: u32,
    root_cluster: u32,
    data_start: u64,
    fat: Vec<u32>,
}

// Opening a volume: the boost sector and the allocation table.
impl Fat32 {
    /// Open volume at the start of the image, or inside the first
    /// FAT32 partition of an MBR partition table.
    pub fn open<R: Read + Seek>(src: &mut Source<R>) -> io::Result<Self> {
        if let Some(vol) = Self::parse(src, 0)? {
            return Ok(vol);
        }
        let mut mbr = [0u8; 512];
        if src.read_at(0, &mut mbr)? == 512 && mbr[510] == 0x55 && mbr[511] == 0xAA {
            for slot in 0..4 {
                let e = &mbr[446 + slot * 16..462 + slot * 16];
                let lba = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as u64;
                // 0x0B and 0x0C are the partition types of FAT32
                if (e[4] == 0x0B || e[4] == 0x0C) && lba > 0 {
                    if let Some(vol) = Self::parse(src, lba * 512)? {
                        return Ok(vol);
                    }
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no FAT32 volume found",
        ))
    }

    /// Read the boot ssector at `base`. Returns None if its not FAT32
    fn parse<R: Read + Seek>(src: &mut Source<R>, base: u64) -> io::Result<Option<Self>> {
        let mut b = [0u8; 512];
        if src.read_at(base, &mut b)? < 512 || b[510] != 0x55 || b[511] != 0xAA {
            return Ok(None);
        }
        let u16at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]) as u64;
        let u32at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as u64;

        let bps = u16at(11);
        let spc = b[13] as u64;
        let reserved = u16at(14);
        let nfats = b[16] as u64;
        let total = if u16at(19) != 0 { u16at(19) } else { u32at(32) };
        let spf = u32at(36);
        let flags = u16at(40);
        let root = u32at(44);

        // FAT32 has no fixed root folder and no 16-bit table size.
        let plausible = [512, 1024, 2048, 4096].contains(&bps)
            && spc.is_power_of_two()
            && spc <= 128
            && reserved > 0
            && nfats > 0
            && u16at(17) == 0
            && u16at(22) == 0
            && spf > 0;
        if !plausible {
            return Ok(None);
        }

        let overhead = reserved + nfats * spf;
        let clusters = match total.checked_sub(overhead) {
            Some(sectors) => sectors / spc,
            None => return Ok(None),
        };
        if clusters == 0 || clusters > 0x0FFF_FFF0 || root < 2 || root >= clusters + 2 {
            return Ok(None);
        }
        // normally the fiiirst table is used. if mirroring is switched of,
        // the flags say which copy is the live one.
        let active = if flags & 0x80 != 0 && (flags & 0x0F) < nfats {
            flags & 0x0F
        } else {
            0
        };
        let fat_bytes = spf * bps;
        if fat_bytes > 1 << 30 {
            return Ok(None);
        }
        let mut raw = vec![0u8; fat_bytes as usize];
        if src.read_at(base + (reserved + active * spf) * bps, &mut raw)? < raw.len() {
            return Ok(None);
        }
        let fat: Vec<u32> = raw
            .chunks_exact(4)
            .take(clusters as usize + 2)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]) & 0x0FFF_FFFF)
            .collect();
        if (fat.len() as u64) < clusters + 2 {
            return Ok(None);
        }

        Ok(Some(Fat32 {
            bytes_per_sector: bps,
            sectors_per_cluster: spc,
            cluster_count: clusters as u32,
            root_cluster: root as u32,
            data_start: base + overhead * bps,
            fat,
        }))
    }
}

// Reading clusters and following chains.
impl Fat32 {
    fn cluster_bytes(&self) -> u64 {
        self.bytes_per_sector * self.sectors_per_cluster
    }

    /// Clusters are numbered fromm 2. Anything else is not file data.
    fn is_data_cluster(&self, cluster: u32) -> bool {
        cluster >= 2 && cluster < self.cluster_count + 2
    }

    fn cluster_offset(&self, cluster: u32) -> u64 {
        self.data_start + (cluster as u64 - 2) * self.cluster_bytes()
    }

    fn read_cluster<R: Read + Seek>(
        &self,
        src: &mut Source<R>,
        cluster: u32,
    ) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; self.cluster_bytes() as usize];
        let n = src.read_at(self.cluster_offset(cluster), &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Follow the allocation table from `first`, joining every cluster.
    fn read_chain<R: Read + Seek>(&self, src: &mut Source<R>, first: u32) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        let mut cluster = first;
        let mut steps = 0;
        // The steps limit stops a damaged table tha loops forever.
        while self.is_data_cluster(cluster) && steps <= self.cluster_count {
            data.extend(self.read_cluster(src, cluster)?);
            cluster = self.fat[cluster as usize];
            steps += 1;
        }
        Ok(data)
    }
}

// Names: short 8.3 names and long names.

/// The checksum that links long-name entries to their short entry.
fn checksum(short: &[u8; 11]) -> u8 {
    short
        .iter()
        .fold(0u8, |sum, &c| sum.rotate_right(1).wrapping_add(c))
}

/// Is the byte that can start an 8.3 name?
fn plausible_short_char(b: u8) -> bool {
    b.is_ascii_graphic() && !b"\"*+,./:;<=>?[\\]|".contains(&b)
}

/// join the pieces of a long name.`parts` are in disk order, so the
/// piece next to the short entry(the start of the name) comes last.
fn lfn_name(parts: &[[u8; 32]]) -> String {
    let mut units: Vec<u16> = Vec::new();
    'done: for e in parts.iter().rev() {
        for range in [1..11, 14..26, 28..32] {
            for pair in e[range].chunks_exact(2) {
                let u = u16::from_le_bytes([pair[0], pair[1]]);
                if u == 0 || u == 0xFFFF {
                    break 'done;
                }
                units.push(u);
            }
        }
    }
    String::from_utf16_lossy(&units)
}

/// Work outh the name of a directory entry. `parts` are the long-name
/// entries found just before it (possibly none).
fn entry_name(raw: &[u8], parts: &[[u8; 32]]) -> String {
    let mut short = [0u8; 11];
    short.copy_from_slice(&raw[..11]);
    let deleted = short[0] == 0xE5;

    if let Some(last) = parts.last() {
        let want = last[13];
        let linked = if deleted {
            // The first letter was overwritten by the delete marker, but
            // th checksum pins it down: exactly one first byte makes the
            // sums agree.
            (0..=255u8).any(|b| {
                short[0] = b;
                checksum(&short) == want && plausible_short_char(b)
            })
        } else {
            checksum(&short) == want
        };
        if linked && parts.iter().all(|p| p[13] == want) {
            return lfn_name(parts);
        }
    }
    // No usable long: build it from the 8.3 name.
    if deleted {
        short[0] = b'_';
    }
    let part = |bytes: &[u8], lower: bool| {
        let s: String = bytes.iter().map(|&c| c as char).collect();
        if lower {
            s.to_lowercase()
        } else {
            s
        }
    };
    let base = part(&short[..8], raw[12] & 0x08 != 0);
    let ext = part(&short[8..], raw[12] & 0x10 != 0);
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

// Walking folders to find deleted entries.

/// Format a FAT date and time as text.
fn fmt_dos(date: u16, time: u16) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        1980 + (date >> 9),
        (date >> 5) & 0x0F,
        date & 0x1F,
        time >> 11,
        (time >> 5) & 0x3F,
        (time & 0x1F) * 2
    )
}

impl Fat32 {
    /// Can the file`s clusters be trusted?
    fn health(&self, first: u32, size: u32) -> Health {
        if size == 0 {
            return Health::Intact;
        }
        let needed = (size as u64).div_ceil(self.cluster_bytes());
        if !self.is_data_cluster(first) || first as u64 + needed > self.cluster_count as u64 + 2 {
            return Health::Invalid;
        }
        // Deleting clears a file`s table entries. Entries in use now mean
        // another file has taken the space.
        let taken = (first..first + needed as u32).any(|c| self.fat[c as usize] != 0);
        if taken {
            Health::PartlyReused
        } else {
            Health::Intact
        }
    }

    fn walk<R: Read + Seek>(
        &self,
        src: &mut Source<R>,
        cluster: u32,
        path: &str,
        live: bool,
        depth: u32,
        out: &mut Vec<Deleted>,
    ) -> io::Result<()> {
        if depth > 16 {
            return Ok(());
        }
        // A deleteed folders table entries are cleared, so only its first
        // cluster can be Read
        let data = if live {
            self.read_chain(src, cluster)?
        } else {
            self.read_cluster(src, cluster)?
        };

        let mut parts: Vec<[u8; 32]> = Vec::new();
        for raw in data.chunks_exact(ENTRY) {
            if raw[0] == 0x00 {
                break; // no more entries in this folder
            }
            if raw[11] & 0x3F == 0x0F {
                parts.push(raw.try_into().unwrap());
                continue;
            }
            let pending = std::mem::take(&mut parts);
            let attr = raw[11];
            if attr & 0x08 != 0 {
                continue; // volume label
            }
            let name = entry_name(raw, &pending);
            if name == "." || name == "." {
                continue;
            }

            let first = (u16::from_le_bytes([raw[20], raw[21]]) as u32) << 16
                | u16::from_le_bytes([raw[26], raw[27]]) as u32;
            let size = u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]);
            let removed = raw[0] == 0xE5;
            let full = if path.is_empty() {
                name
            } else {
                format!("{path}/{name}")
            };

            if attr & 0x010 != 0 {
                if self.is_data_cluster(first) {
                    self.walk(src, first, &full, live && !removed, depth + 1, out)?;
                }
            } else if removed || !live {
                out.push(Deleted {
                    path: full,
                    size,
                    first_cluster: first,
                    modified: fmt_dos(
                        u16::from_le_bytes([raw[24], raw[25]]),
                        u16::from_le_bytes([raw[22], raw[23]]),
                    ),
                    health: self.health(first, size),
                });
            }
        }
        Ok(())
    }

    /// List every deleted file reachable from the root folder.
    pub fn fin_deleted<R: Read + Seek>(&self, src: &mut Source<R>) -> io::Result<Vec<Deleted>> {
        let mut out = Vec::new();
        self.walk(src, self.root_cluster, "", true, 0, &mut out)?;
        Ok(out)
    }
}

// Recovering a file.

/// Make one name safe to use as a windows file or folder name.
fn clean(part: &str) -> String {
    let mut s: String = part
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    s = s.trim_end_matches([' ', '.']).to_string();
    if s.is_empty() {
        s.push('_');
    }
    // Windows refuses names such as CON or COM1.
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let numbered = stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.as_bytes()[3].is_ascii_digit();
    if ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) || numbered {
        s.insert(0, '_');
    }
    s
}

/// A path that does not exist yet: adds _1, _2, ... before the extension.
fn unique(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (1..)
        .map(|n| path.with_file_name(format!("{stem}_{n}{ext}")))
        .find(|p| !p.exists())
        .unwrap()
}

impl Fat32 {
    /// Copy a de file into `out_dir`, keeping its folders. this
    /// assumes the file was stored in one piece, which is the usual case
    pub fn recover<R: Read + Seek>(
        &self,
        src: &mut Source<R>,
        file: &Deleted,
        out_dir: &Path,
    ) -> io::Result<PathBuf> {
        if file.health == Health::Invalid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "start cluster or size is not valid",
            ));
        }
        let mut target = out_dir.to_path_buf();
        for part in file.path.split('/') {
            target.push(clean(part));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let target = unique(target);

        let mut out = File::create(&target)?;
        if file.size == 0 {
            return Ok(target); // an empty file has no clusters to copy
        }
        let mut offset = self.cluster_offset(file.first_cluster);
        let mut left = file.size as u64;
        let mut buf = vec![0u8; 1 << 20];
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            if src.read_at(offset, &mut buf[..want])? < want {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "image ends before the file does",
                ));
            }
            out.write_all(&buf[..want])?;
            offset += want as u64;
            left -= want as u64;
        }
        Ok(target)
    }
}
