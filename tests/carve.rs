use std::fs;
use std::io::Cursor;

use undelete::carve::{crc, jpeg_len, png_len, scan, write_hit, Hit, Kind, Options};
use undelete::source::Source;

// --------- helpers: build synthetic files and disk images -----------

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn segment(marker: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![0xFF, marker];
    v.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

/// A structurally valid JPEG (not a decodable picture). With `thumb` it
/// carries a tiny JPEG inside APP1, like an EXIF thummbnail.
fn make_jpeg(thumb: bool) -> Vec<u8> {
    let mut j = vec![0xFF, 0xD8];
    if thumb {
        j.extend(segment(
            0xE1,
            &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02, 0xFF, 0xD9],
        ));
    } else {
        j.extend(segment(0x0E0, b"JFIF\0\x01\x01\x01\0\0\x01\0\x01\0\0"));
    }
    j.extend(segment(0xC0, &[8, 0, 1, 0, 1, 1, 1, 0x11, 0])); // SOFO
    j.extend(segment(0xDA, &[1, 1, 0, 0, 63, 0])); // SOS
    j.extend_from_slice(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xd0, 0x56, 0x78]);
    j.extend_from_slice(&[0xFF, 0xD9]);
    j
}

fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut tail = kind.to_vec();
    tail.extend_from_slice(body);
    let mut c = (body.len() as u32).to_be_bytes().to_vec();
    c.extend_from_slice(&tail);
    c.extend_from_slice(&crc(&tail).to_be_bytes());
    c
}

fn make_png() -> Vec<u8> {
    let mut p = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    p.extend(chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0]));
    p.extend(chunk(
        b"IDAT",
        &[0x78, 0x9C, 0x63, 0x60, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01],
    ));
    p.extend(chunk(b"IEND", &[]));
    p
}

fn place(mut img: Vec<u8>, files: &[(usize, &[u8])]) -> Vec<u8> {
    for (off, data) in files {
        img[*off..*off + data.len()].copy_from_slice(data);
    }
    img
}

fn run(img: Vec<u8>, opts: &Options) -> Vec<Hit> {
    let mut src = Source::new(Cursor::new(img)).unwrap();
    scan(&mut src, opts).unwrap()
}

// ------- TESTS ------

#[test]
fn crc_matches_known_vector() {
    assert_eq!(crc(b"123456789"), 0xCBF4_3926);
}

#[test]
fn finds_jpeg_and_png_in_noise() {
    let (jpg, png) = (make_jpeg(false), make_png());
    let img = place(noise(64 << 10, 7), &[(4096, &jpg), (10240, &png)]);
    let hits = run(img, &Options::default());
    assert_eq!(
        hits,
        vec![
            Hit {
                offset: 4096,
                len: jpg.len() as u64,
                kind: Kind::Jpeg
            },
            Hit {
                offset: 10240,
                len: png.len() as u64,
                kind: Kind::Png
            },
        ]
    );
}

#[test]
fn embedded_thumbnail_is_not_reported_separately() {
    let jpg = make_jpeg(true);
    assert_eq!(jpeg_len(&jpg), Some(jpg.len()));
    let img = place(vec![0u8; 8192], &[(1000, &jpg)]);
    let hits = run(
        img,
        &Options {
            align: 1,
            ..Options::default()
        },
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].offset, 1000);
    assert_eq!(hits[0].len, jpg.len() as u64);
}

#[test]
fn truncated_jpeg_is_rejected() {
    let jpg = make_jpeg(false);
    let cut = &jpg[..jpg.len() - 2]; // EOI missing, as overwrtitten
    assert_eq!(jpeg_len(cut), None);
    let img = place(vec![0u8; 4096], &[(512, cut)]);
    assert!(run(img, &Options::default()).is_empty());
}

#[test]
fn png_with_bad_crc_is_rejected() {
    let mut png = make_png();
    let idat_body = 8 + 25 + 8; // signature + IHDR chunk + IDAT header
    png[idat_body] ^= 0xFF;
    assert_eq!(png_len(&png), None);
    let img = place(vec![0u8; 4096], &[(512, &png)]);
    assert!(run(img, &Options::default()).is_empty());
}

#[test]
fn unaligned_file_is_only_found_with_align_1() {
    let png = make_png();
    let img = place(vec![0u8; 4096], &[(700, &png)]);
    assert!(run(img.clone(), &Options::default()).is_empty());
    let hits = run(
        img,
        &Options {
            align: 1,
            ..Options::default()
        },
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].offset, 700);
}

#[test]
fn file_ending_exactly_at_end_of_image() {
    let png = make_png();
    let img = place(vec![0u8; 512 + png.len()], &[(512, &png)]);
    let hits = run(img, &Options::default());
    assert_eq!(
        hits,
        vec![Hit {
            offset: 512,
            len: png.len() as u64,
            kind: Kind::Png
        }]
    );
}

#[test]
fn header_straddling_a_chunk_boundary_is_found() {
    let jpg = make_jpeg(false);
    let offset = (1 << 20) - 1; // header begins 1 byte before the 1 MiB chunk edge
    let img = place(vec![0u8; 2 << 20], &[(offset, &jpg)]);
    let hits = run(
        img,
        &Options {
            align: 1,
            ..Options::default()
        },
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].offset, offset as u64);
}

#[test]
fn empty_and_tiny_images_do_not_panic() {
    assert!(run(Vec::new(), &Options::default()).is_empty());
    assert!(run(vec![0xFF, 0xD8, 0xFF], &Options::default()).is_empty());
    assert!(run(vec![0x89, b'P', b'N', b'G'], &Options::default()).is_empty());
}

#[test]
fn recovery_writes_exact_bytes_and_leaves_source_untouched() {
    let (jpg, png) = (make_jpeg(true), make_png());
    let img = place(noise(32 << 10, 99), &[(1024, &jpg), (8192, &png)]);

    let dir = std::env::temp_dir().join(format!("undelete-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let image_path = dir.join("disk.img");
    fs::write(&image_path, &img).unwrap();

    let mut src = Source::open(&image_path).unwrap();
    let hits = scan(&mut src, &Options::default()).unwrap();
    assert_eq!(hits.len(), 2);

    let out = dir.join("out");
    let p0 = write_hit(&mut src, &hits[0], &out).unwrap();
    let p1 = write_hit(&mut src, &hits[1], &out).unwrap();
    assert_eq!(fs::read(p0).unwrap(), jpg);
    assert_eq!(fs::read(p1).unwrap(), png);
    assert_eq!(
        fs::read(&image_path).unwrap(),
        img,
        "source image must not change"
    );

    fs::remove_dir_all(&dir).unwrap();
}
