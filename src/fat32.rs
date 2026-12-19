//! FAT32 support; list deleted files with thier names and folders, and
//! recover them. Nothing here ever writes to the source.

use crate::source::Source;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

const Entry: usize = 32;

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
			Health::Invalid => "Invalid"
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
	pub fn open<R: Read + Seek> (src: &mut Source<R>) -> io::Result<Self> {
		if let Some(vol) = Self::parse(src, 0)? {
			return Ok(vol);
		}
		let mut mbr = [0u8; 512];
		if src.read_at(0, &mut mbr)? == 512
			&& mbr[510] == 0x55
			&& mbr[511] == 0xAA
		{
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
	fn parse<R: Read + Seek>(
		src: &mut Source<R>,
		base: u64,
	) -> io::Result<Option<Self>> {
		let mut b = [0u8; 512];
		if src.read_at(base, &mut b)? < 512 || b[510] != 0x55 || b[511] != 0xAA
		{
			return Ok(None);
		}
		let u16at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]) as u64;
		let u32at = |i: usize| {
			u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as u64
		};

		let bps = u16at(11);
		let spc = b[13] as u64;
		let reserved = u16at(14);
		let	nfats = b[16] as u64;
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
		if clusters == 0
			|| clusters > 0x0FFF_FFF0
			|| root < 2
			|| root >= clusters + 2
		{
			return Ok(None)
		}
		// normally the fiiirst table is used. if mirroring is switched of,
		// the flags say which copy is the live one.
		let active = if flags & 0x80 != 0 && (flags & 0x0F) < nfats {
			flags & 0x0F
		}else {
			0
		};
		let fat_bytes = spf * bps;
		if fat_bytes > 1 << 30 {
			return Ok(None);
		}
		let mut raw = vec![0u8; fat_bytes as usize];
		if src.read_at(base + (reserved + active * spf) * bps, &mut raw)?
			< raw.len()
		{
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
	fn read_chain<R: Read + Seek>(
		&self,
		src: &mut Source<R>,
		first: u32,
	) -> io::Result<Vec<u8>> {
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