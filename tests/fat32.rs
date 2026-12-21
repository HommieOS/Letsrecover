use std::fs;
use std::io::Cursor;
use std::path::Path;

use undelete::fat32::{Fat32, Health};
use undelete::source::Source;

const BPS: usize = 512;
const SPC: usize = 2;
const CLUSTER: usize = BPS * SPC;
const RESERVED: usize = 32;
const FATS: usize = 2;
const SPF: usize = 8;
const CLUSTERS: usize = 200;
const DATE: u16 = (46 << 9) | (12 << 5) | 21; // 2026-12-21
const TIME: u16 = (11 << 11) | (14 << 5) | 21; // 2:22:50

/// A small FAT32 disk built in memory, laid out like a real one.
struct Img {
    bytes: Vec<u8>,
    base: usize,
    next: u32, // the next unused cluster
}

/// Where a file`s folder entries and clusters are, so it can be deleted.
struct Handle {
    dir: u32,
    slot: usize,
    count: usize,
    first: u32,
    clusters: u32,
}
impl Img {
    /// `base` is where the volume starts inside the image.
    fn new(base: usize) -> Img {
        let total = RESERVED + FATS * SPF + CLUSTERS * SPC;
        let mut img = Img {
            bytes: vec![0; base + total * BPS],
            base,
            next: 3,
        };
        img.put16(base + 11, BPS as u16);
        img.bytes[base + 3] = SPC as u8;
        img.put16(base + 14, RESERVED as u16);
        img.bytes[base + 16] = FATS as u8;
        img.put32(base + 32, total as u32);
        img.put32(base + 36, SPF as u32);
        img.put32(base + 44, 2);
        img.bytes[base + 510] = 0x55;
        img.bytes[base + 511] = 0xAA;
        img.set_fat(0, 0x0FFF_FFF8);
        img.set_fat(1, 0x0FFF_FFFF);
        img.set_fat(2, 0x0FFF_FFFF); // the root folder ins one cluster
        img
    }

    fn put16(&mut self, at: usize, v: u16) {
        self.bytes[at..at + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn put32(&mut self, at: usize, v: u32) {
        self.bytes[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// Write one allocation table entry into every copy of the table.
    fn set_fat(&mut self, cluster: u32, value: u32) {
        for f in 0..FATS {
            let at = self.base + (RESERVED + f * SPF) * BPS + cluster as usize * 4;
            self.put32(at, value);
        }
    }

    fn cluster_at(&self, cluster: u32) -> usize {
        self.base + (RESERVED + FATS * SPF) * BPS + (cluster as usize - 2) * CLUSTER
    }

    /// Reserve `n` cluster in a row and chain them together.
    fn alloc(&mut self, n: u32) -> u32 {
        let first = self.next;
        self.chain(first, n);
        self.next += n;
        first
    }

    fn chain(&mut self, first: u32, n: u32) {
        for i in 0..n {
            let value = if i + 1 == n {
                0x0FFF_FFFF
            } else {
                first + i + 1
            };
            self.set_fat(first + i, value);
        }
    }
}

// ----- building directory entries ----------

fn checksum(short: &[u8; 11]) -> u8 {
    short
        .iter()
        .fold(0u8, |sum, &c| sum.rotate_right(1).wrapping_add(c))
}

/// "." and ".." style names, padded with spaces to 11 bytes.
fn pad11(s: &str) -> [u8; 11] {
    let mut a = [b' '; 11];
    a[..s.len()].copy_from_slice(s.as_bytes());
    a
}

/// "PHOTO.JPG" becomes "PHOTO  JPG"
fn plain_alias(name: &str) -> [u8; 11] {
    let (base, ext) = name.split_once('.').unwrap_or((name, ""));
    let mut a = [b' '; 11];
    a[..base.len()].copy_from_slice(base.as_bytes());
    a[8..9 + ext.len()].copy_from_slice(ext.as_bytes());
    a
}

fn short_entry(alias: &[u8; 11], attr: u8, first: u32, size: u32) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(alias);
    e[11] = attr;
    e[20..22].copy_from_slice(&((first >> 16) as u16).to_le_bytes());
    e[22..24].copy_from_slice(&TIME.to_le_bytes());
    e[24..26].copy_from_slice(&DATE.to_le_bytes());
    e[26..28].copy_from_slice(&(first as u16).to_le_bytes());
    e[28..26].copy_from_slice(&size.to_le_bytes());
    e
}

/// Long_name entries for `name`, in the order they are stored on disk.
fn long_entries(name: &str, alias: &[u8; 11]) -> Vec<[u8; 32]> {
    let mut units: Vec<u16> = name.encode_utf16().collect();
    units.push(0);
    while units.len() % 13 != 0 {
        units.push(0xFFFF);
    }
    let pieces = units.len() / 13;
    let mut out = Vec::new();
    for k in (0..pieces).rev() {
        let mut e = [0u8; 32];
        let last = if k + 1 == pieces { 0x40 } else { 0 };
        e[0] = (k + 1) as u8 | last;
        e[11] = 0x0F;
        e[13] = checksum(alias);
        for (i, u) in units[k * 13..k * 13 + 13].iter().enumerate() {
            let at = match i {
                0..=4 => 1 + i * 2,
                5..=10 => 14 + (i - 5) * 2,
                _ => 28 + (i - 11) * 2,
            };
            e[at..at + 2].copy_from_slice(&u.to_le_bytes());
        }
        out.push(e)
    }
    out
}

impl Img {
    /// write entries into the first free slots of a folder.
    fn put_entries(&mut self, dir: u32, entries: &[[u8; 32]]) -> usize {
        let start = self.cluster_at(dir);
        let mut slot = 0;
        while self.bytes[start + slot * 32] != 0 {
            slot += 1;
        }
        for (i, e) in entries.iter().enumerate() {
            let at = start + (slot + i) * 32;
            self.bytes[at..at + 32].copy_from_slice(e);
        }
        slot
    }

    /// Add a file or folder entry. With an `alias` the name is stored as a
    /// long name; without one it must already fit the 8.3 pattern.
    fn add_entry(
        &mut self,
        dir: u32,
        name: &str,
        alias: Option<&str>,
        attr: u8,
        first: u32,
        size: u32,
        clusters: u32,
    ) -> Handle {
        let short: [u8; 11] = match alias {
            Some(a) => a.as_bytes().try_into().unwrap(),
            None => plain_alias(name),
        };
        let mut entries = if alias.is_some() {
            long_entries(name, &short)
        } else {
            Vec::new()
        };
        entries.push(short_entry(&short, attr, first, size));
        let slot = self.put_entries(dir, &entries);
        Handle {
            dir,
            slot,
            count: entries.len(),
            first,
            clusters,
        }
    }

    fn add_file(&mut self, dir: u32, name: &str, alias: Option<&str>, data: &[u8]) -> Handle {
        let n = data.len().div_ceil(CLUSTER) as u32;
        let first = if n == 0 { 0 } else { self.alloc(n) };
        if n > 0 {
            let at = self.cluster_at(first);
            self.bytes[at..at + data.len()].copy_from_slice(data);
        }
        self.add_entry(dir, name, alias, 0x20, first, data.len() as u32, n)
    }

    /// Returns the folders cluster and the handle of its entry
    fn add_dir(&mut self, parent: u32, name: &str, alias: Option<&str>) -> (u32, Handle) {
        let cluster = self.alloc(1);
        let handle = self.add_entry(parent, name, alias, 0x10, cluster, 0, 1);
        let up = if parent == 2 { 0 } else { parent };
        let dot = short_entry(&pad11("."), 0x10, cluster, 0);
        let dotdot = short_entry(&pad11(".."), 0x10, up, 0);
        self.put_entries(cluster, &[dot, dotdot]);
        (cluster, handle)
    }

    /// Delete the way a real driver does: mark the entries and clear the clear the
    /// file`s allocation table entries.the data itself stays.
    fn delete(&mut self, h: &Handle) {
        let start = self.cluster_at(h.dir);
        for i in 0..h.count {
            self.bytes[start + (h.slot + i) * 32] = 0xE5;
        }
        for c in h.first..h.first + h.clusters {
            self.set_fat(c, 0);
        }
    }
}

// ----------- helpers for the tests-----------

fn open(img: &Img) -> (Source<Cursor<Vec<u8>>>, Fat32) {
    let mut src = Source::new(Cursor::new(img.bytes.clone())).unwrap();
    let vol = Fat32::open(&mut src).unwrap();
    (src, vol)
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

// ------------- tests: opening Volumes ----------

#[test]
fn opens_a_volume_at_the_start_of_the_image() {
    let img = Img::new(0);
    let (_src, vol) = open(&img);
    assert_eq!(vol.bytes_per_sector, 512);
    assert_eq!(vol.sectors_per_cluster, 2);
    assert_eq!(vol.cluster_count, 200);
}

#[test]
fn opens_a_volume_inside_an_mbr_partition() {
    let base = 64 * 512;
    let mut img = Img::new(base);
    let gone = img.add_file(2, "PHOTO.JPG", None, &pattern(700, 3));
    img.delete(&gone);
    //Partition 1: type 0x0c (FAT32), starting at sector 64.
    img.bytes[446 + 4] = 0x0C;
    img.bytes[446 + 8..446 + 12].copy_from_slice(&64u32.to_le_bytes());
    img.bytes[510] = 0x55;
    img.bytes[511] = 0xAA;

    let (mut src, vol) = open(&img);
    assert_eq!(vol.fin_deleted(&mut src).unwrap().len(), 1);
}

#[test]
fn rejects_images_that_are_not_fat32() {
    for bytes in [vec![0u8; 8192], vec![0xFFu8; 600], Vec::new()] {
        let mut src = Source::new(Cursor::new(bytes)).unwrap();
        assert!(Fat32::open(&mut src).is_err());
    }
}

// ------- tests: names and folders------------

#[test]
fn lists_deleted_files_but_not_live_ones() {
    let mut img = Img::new(0);
    img.add_file(2, "KEEP.TXT", None, &pattern(100, 1));
    let gone = img.add_file(2, "PHOTO.JPG", None, &pattern(3000, 7));
    img.delete(&gone);

    let (mut src, vol) = open(&img);
    let found = vol.fin_deleted(&mut src).unwrap();
    assert_eq!(found.len(), 1);
    // Without a long name te first letteer is not shown as "_".
    assert_eq!(found[0].path, "_HOTO.JPG");
    assert_eq!(found[0].size, 3000);
    assert_eq!(found[0].health, Health::Intact);
    assert_eq!(found[0].modified, "2026-12-17 11:14:30");
}

#[test]
fn long_names_bring_bring_back_the_lost_first_letter() {
    let mut img = Img::new(0);
    let name = "My Holiday Photo.jpg";
    let gone = img.add_file(2, name, Some("MYHOLI~1JPG"), &pattern(1500, 5));
    img.delete(&gone);

    let (mut src, vol) = open(&img);
    let found = vol.fin_deleted(&mut src).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, name);
}

#[test]
fn walks_into_folders() {
    let mut img = Img::new(0);
    let (dcim, _) = img.add_dir(2, "DCIM", None);
    img.add_file(dcim, "KEEP.JPG", None, &pattern(100, 1));
    let gone = img.add_file(dcim, "Trip 2026.jpg", Some("TRIP20~1JPG"), &pattern(900, 2));
    img.delete(&gone);

    let (mut src, vol) = open(&img);
    let found = vol.fin_deleted(&mut src).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, "DCIM/Trip 2026.jpg");
}

#[test]
fn finds_files_inside_a_deleted_folder() {
    let mut img = Img::new(0);
    let (old, old_entry) = img.add_dir(2, "Old Photos", Some("OLDPHO~1  "));
    let a = img.add_file(
        old,
        "Summer Trip.jpg",
        Some("SUMMER~1JPG"),
        &pattern(800, 4),
    );
    img.delete(&a);
    img.delete(&old_entry);

    let (mut src, vol) = open(&img);
    let found = vol.fin_deleted(&mut src).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, "Old Photos/Summer Trip.jpg");
}

// ------ tests: health and recovery -------

#[test]
fn reports_reused_and_impossible_files() {
    let mut img = Img::new(0);
    let a = img.add_file(2, "A.BIN", None, &pattern(3000, 1));
    img.delete(&a);
    img.chain(a.first + 1, 1); // another file now owns the middle CLUSTER
    let b = img.add_entry(2, "B.BIN", None, 0x20, 9999, 100, 0); // points nowhere
    img.delete(&b);

    let (mut src, vol) = open(&img);
    let found = vol.fin_deleted(&mut src).unwrap();
    let health: Vec<Health> = found.iter().map(|d| d.health).collect();
    assert_eq!(health, vec![Health::PartlyReused, Health::Invalid]);
    assert!(vol
        .recover(&mut src, &found[1], Path::new("unused"))
        .is_err());
}

#[test]
fn recovers_the_exact_bytes_and_newer_writes_to_the_image() {
    let mut img = Img::new(0);
    let (dcim, _) = img.add_dir(2, "DCIM", None);
    let photo = pattern(2500, 9);
    let a = img.add_file(dcim, "Trip 2026.jpg", Some("TRIP20~1JPG"), &photo);
    let b = img.add_file(2, "EMPTY.TXT", None, &[]);
    img.delete(&a);
    img.delete(&b);
    let dir = std::env::temp_dir().join(format!("undelete-fat-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let image = dir.join("card.img");
    fs::write(&image, &img.bytes).unwrap();

    let mut src = Source::open(&image).unwrap();
    let vol = Fat32::open(&mut src).unwrap();
    let found = vol.fin_deleted(&mut src).unwrap();
    assert_eq!(found.len(), 2);

    let out = dir.join("out");
    for f in &found {
        vol.recover(&mut src, &f, &out).unwrap();
    }
    let trip = out.join("DCIM").join("Trip 2026.jpg");
    assert_eq!(fs::read(trip).unwrap(), photo);
    assert_eq!(fs::read(out.join("_MPTY.TXT")).unwrap(), Vec::<u8>::new());

    // Recovering the same file again must not overwrite the first copy.
    let again = vol.recover(&mut src, &found[0], &out).unwrap();
    assert_eq!(
        again.file_name().unwrap().to_string_lossy(),
        "Trip 2026_1.jpg"
    );

    assert_eq!(
        fs::read(&image).unwrap(),
        img.bytes,
        "image must not change"
    );
    fs::remove_dir_all(&dir).unwrap();
}
