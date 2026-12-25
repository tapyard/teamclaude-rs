//! Release archives built in memory (`test-helpers/archive-fixtures.js`): a tar.gz as GNU tar writes one and a zip
//! with a central directory, byte by byte, so that a test can also build what no honest tool would.

use std::io::Write;

use flate2::Compression;
use flate2::write::{DeflateEncoder, GzEncoder};

use super::crc32;

fn octal(n: usize, width: usize) -> String {
    format!("{n:0width$o}\0")
}

fn put(header: &mut [u8], at: usize, text: &[u8]) {
    header[at..at + text.len()].copy_from_slice(text);
}

fn tar_header(name: &str, size: usize, kind: u8, linkname: &str) -> [u8; 512] {
    let mut header = [0; 512];
    put(&mut header, 0, &name.as_bytes()[..name.len().min(100)]);
    put(&mut header, 100, octal(0o755, 7).as_bytes());
    put(&mut header, 108, octal(0, 7).as_bytes());
    put(&mut header, 116, octal(0, 7).as_bytes());
    put(&mut header, 124, octal(size, 11).as_bytes());
    put(&mut header, 136, octal(0, 11).as_bytes());
    header[148..156].fill(b' ');
    header[156] = kind;
    put(&mut header, 157, linkname.as_bytes());
    put(&mut header, 257, b"ustar\x0000");
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    put(&mut header, 148, format!("{sum:06o}\0 ").as_bytes());
    header
}

fn padded(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(data);
    out.resize(out.len() + (512 - data.len() % 512) % 512, 0);
}

pub(crate) struct Tar<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
    /// The tar typeflag: `0` a file, `5` a directory, `2` a symlink, `1` a hardlink.
    pub kind: u8,
    pub linkname: &'a str,
}

impl<'a> Tar<'a> {
    pub fn file(name: &'a str, data: &'a [u8]) -> Self {
        Self { name, data, kind: b'0', linkname: "" }
    }

    pub fn of(name: &'a str, kind: u8, linkname: &'a str) -> Self {
        Self { name, data: b"", kind, linkname }
    }
}

pub(crate) fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

pub(crate) fn make_tar_gz(entries: &[Tar]) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in entries {
        if entry.name.len() > 100 {
            let long = format!("{}\0", entry.name);
            out.extend_from_slice(&tar_header("././@LongLink", long.len(), b'L', ""));
            padded(&mut out, long.as_bytes());
        }
        let size = if entry.kind == b'0' { entry.data.len() } else { 0 };
        out.extend_from_slice(&tar_header(entry.name, size, entry.kind, entry.linkname));
        if size > 0 {
            padded(&mut out, entry.data);
        }
    }
    out.resize(out.len() + 1024, 0);
    gzip(&out)
}

#[derive(Default)]
pub(crate) struct Zip<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
    pub stored: bool,
    /// Marks the entry a symlink in its Unix mode, as Info-ZIP records one.
    pub symlink: bool,
    /// A wrong CRC-32 in the central directory.
    pub bad_crc: bool,
}

fn le16(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&u16::try_from(n).unwrap().to_le_bytes());
}

fn le32(out: &mut Vec<u8>, n: u32) {
    out.extend_from_slice(&n.to_le_bytes());
}

pub(crate) fn make_zip(entries: &[Zip]) -> Vec<u8> {
    let mut locals = Vec::new();
    let mut centrals = Vec::new();
    for entry in entries {
        let method = if entry.stored { 0 } else { 8 };
        let body = if entry.stored {
            entry.data.to_vec()
        } else {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(entry.data).unwrap();
            encoder.finish().unwrap()
        };
        let crc = crc32(entry.data, 0);
        let body_length = u32::try_from(body.len()).unwrap();
        let raw_length = u32::try_from(entry.data.len()).unwrap();
        let offset = u32::try_from(locals.len()).unwrap();
        le32(&mut locals, 0x0403_4b50);
        for n in [20, 0x800, method, 0, 0] {
            le16(&mut locals, n);
        }
        for n in [crc, body_length, raw_length] {
            le32(&mut locals, n);
        }
        le16(&mut locals, entry.name.len());
        le16(&mut locals, 0);
        locals.extend_from_slice(entry.name.as_bytes());
        locals.extend_from_slice(&body);

        let mode: u32 = if entry.symlink {
            0o120_777
        } else if entry.name.ends_with('/') {
            0o040_755
        } else {
            0o100_755
        };
        le32(&mut centrals, 0x0201_4b50);
        for n in [(3 << 8) | 20, 20, 0x800, method, 0, 0] {
            le16(&mut centrals, n);
        }
        for n in [if entry.bad_crc { crc ^ 1 } else { crc }, body_length, raw_length] {
            le32(&mut centrals, n);
        }
        for n in [entry.name.len(), 0, 0, 0, 0] {
            le16(&mut centrals, n);
        }
        le32(&mut centrals, mode << 16);
        le32(&mut centrals, offset);
        centrals.extend_from_slice(entry.name.as_bytes());
    }
    let mut out = locals;
    let directory_offset = u32::try_from(out.len()).unwrap();
    out.extend_from_slice(&centrals);
    le32(&mut out, 0x0605_4b50);
    for n in [0, 0, entries.len(), entries.len()] {
        le16(&mut out, n);
    }
    le32(&mut out, u32::try_from(centrals.len()).unwrap());
    le32(&mut out, directory_offset);
    le16(&mut out, 0);
    out
}
