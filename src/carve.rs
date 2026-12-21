use crate::source::Source;
use std::fs;
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Jpeg,
    Png,
}

impl Kind {
    pub fn extension(self) -> &'static str {
        match self {
            Kind::Jpeg => "jpg",
            Kind::Png => "png",
        }
    }
}

/// A validated file found in the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub offset: u64,
    pub len: u64,
    pub kind: Kind,
}

pub struct Options {
    /// Only test offers that are multiples of this. Files start On
    /// sector/cluster boundaries, so 512 removes most false positives.
    pub align: u64,
    /// Largest file we will try to carve, in bytes
    pub max_file_size: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            align: 512,
            max_file_size: 32 << 20,
        }
    }
}

const CHUNK: usize = 1 << 20;
const MAX_HEADER: usize = 8;

fn match_header(d: &[u8]) -> Option<Kind> {
    if d.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(Kind::Jpeg)
    } else if d.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some(Kind::Png)
    } else {
        None
    }
}

/// Standard CRC-32 (IEEE), as used by PNG and ZIP.
pub fn crc(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (!(crc & 1)).wrapping_add(1);
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Walk PNG chunks, checking evry CRC, and return the length up to IEND.
pub fn png_len(data: &[u8]) -> Option<usize> {
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if !data.starts_with(&SIG) {
        return None;
    }
    let mut i = 8;
    let mut first = true;
    loop {
        if i + 12 > data.len() {
            return None;
        }
        let len = u32::from_be_bytes(data[i..i + 4].try_into().ok()?) as usize;
        let ctype = &data[i + 4..i + 8];
        if len > 0x7FFF_FFFF || !ctype.iter().all(|b| b.is_ascii_alphabetic()) {
            return None;
        }
        if first {
            if ctype != &b"IHDR"[..] || len != 13 {
                return None;
            }
            first = false
        }
        let end = i.checked_add(12)?.checked_add(len)?;
        if end > data.len() {
            return None;
        }
        let stored = u32::from_be_bytes(data[end - 4..end].try_into().ok()?);
        if crc(&data[i + 4..end - 4]) != stored {
            return None;
        }
        i = end;
        if ctype == &b"IEND"[..] {
            return Some(i);
        }
    }
}

/// Walk a JPEG segment by segment and return its total length.
///
/// Walking segments (instead of searching for the first FF D9) means and
/// EXIF thumbnail inside an APP1 segment cannot end the file early.
pub fn jpeg_len(data: &[u8]) -> Option<usize> {
    if !data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return None;
    }
    let mut i = 2;
    let mut saw_frame = false;
    loop {
        if i + 1 >= data.len() || data[i] != 0xFF {
            return None;
        }
        while i + 1 < data.len() && data[i + 1] == 0xFF {
            i += 1; // fill bytes before a marker
        }
        if i + 1 >= data.len() {
            return None;
        }
        let marker = data[i + 1];
        i += 2;
        match marker {
            0xD9 => return if saw_frame { Some(i) } else { None },
            0x00 | 0xD8 => return None,
            0x01 | 0xD0..=0xD7 => continue, // markers with no length field
            _ => {
                if i + 2 > data.len() {
                    return None;
                }
                let seg = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
                if seg < 2 || i + seg > data.len() {
                    return None;
                }
                // S0F0..S0F15 except DHT (C4), JPG (C8) AND (CC)
                if (0xC0..=0xCF).contains(&marker) && ![0xC4, 0xC8, 0xCC].contains(&marker) {
                    saw_frame = true;
                }
                i += seg;
                if marker == 0xDA {
                    // Entropy-coded scan data: runs until a real marker.
                    loop {
                        if i + 1 >= data.len() {
                            return None;
                        }
                        if data[i] == 0xFF {
                            let next = data[i + 1];
                            if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                                i += 2; // stuffed byte or restart marker
                                continue;
                            }
                            if next == 0xFF {
                                i += 1;
                                continue;
                            }
                            break;
                        }
                        i += 1;
                    }
                }
            }
        }
    }
}

/// Scan the whole source and return every validated file, in offset order.
pub fn scan<R: Read + Seek>(src: &mut Source<R>, opts: &Options) -> io::Result<Vec<Hit>> {
    let align = opts.align.max(1);
    let total = src.len();
    let mut hits = Vec::new();
    let mut buf = vec![0u8; CHUNK + MAX_HEADER];
    let mut pos = 0u64;

    while pos < total {
        let n = src.read_at(pos, &mut buf)?;
        if n == 0 {
            break;
        }
        let data = &buf[..n];
        // Except at the very end, leave the tail to the next chunk so a
        // header that straddles at the boundary is still whole.
        let limit = if pos + n as u64 >= total {
            n
        } else {
            CHUNK.min(n)
        };

        let mut i = ((align - pos % align) % align) as usize;
        let mut resume = None;
        while i < limit {
            if let Some(kind) = match_header(&data[i..]) {
                let offset = pos + i as u64;
                if let Some(len) = carve_at(src, kind, offset, opts.max_file_size)? {
                    hits.push(Hit { offset, len, kind });
                    // Skip past the file so embedded thumbnails are not
                    // reported as separate files.
                    resume = Some(offset + len);
                    break;
                }
            }
            i += align as usize;
        }
        pos = resume.unwrap_or(pos + limit as u64);
    }
    Ok(hits)
}

fn carve_at<R: Read + Seek>(
    src: &mut Source<R>,
    kind: Kind,
    offset: u64,
    max: usize,
) -> io::Result<Option<u64>> {
    let want = (src.len() - offset).min(max as u64) as usize;
    let mut window = vec![0u8; want];
    let n = src.read_at(offset, &mut window)?;
    window.truncate(n);
    let len = match kind {
        Kind::Jpeg => jpeg_len(&window),
        Kind::Png => png_len(&window),
    };
    Ok(len.map(|len| len as u64))
}

/// Write one hit into `out_dir`. The source is never modified.
pub fn write_hit<R: Read + Seek>(
    src: &mut Source<R>,
    hit: &Hit,
    out_dir: &Path,
) -> io::Result<PathBuf> {
    fs::create_dir_all(out_dir)?;
    let mut data = vec![0u8; hit.len as usize];
    if src.read_at(hit.offset, &mut data)? != data.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "source ended early",
        ));
    }
    let name = format!("recovered_{:012x}.{}", hit.offset, hit.kind.extension());
    let path = out_dir.join(name);
    fs::write(&path, &data)?;
    Ok(path)
}
