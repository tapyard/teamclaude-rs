//! Taking one file out of a tar.gz or zip archive (`src/archive-extract.js`).
//!
//! Minimal readers for one job, pulling one file out of a release archive (oxinfer, a new version of this program) or out of
//! a crate, not general extractors:
//!
//! - nothing but the wanted entry is ever written, to a path the caller chose, never one the archive names;
//! - every entry name is checked, the skipped ones included: an absolute path, a `..` segment, a drive letter or a
//!   backslash fails the whole archive;
//! - the wanted entry must be a regular file;
//! - sizes are capped while decompressing.
//!
//! Both stream from a file on disk, on a blocking thread: the executable runs to hundreds of megabytes.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use flate2::read::{DeflateDecoder, MultiGzDecoder};

use crate::error::{Error, Result};

/// The largest executable accepted, by default.
pub const DEFAULT_MAX_ENTRY_BYTES: u64 = 1024 * 1024 * 1024;
/// The most a tar.gz may inflate to in all, by default.
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// The `name` of an error for an archive this reader refuses.
pub const ARCHIVE_ERROR: &str = "ArchiveError";

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
/// Pax and GNU long-name headers hold a name or a few records, never more.
const MAX_META_BYTES: u64 = 64 * 1024;

fn refused(message: impl Into<String>) -> Error {
    Error::new(message).with_name(ARCHIVE_ERROR)
}

fn printable(name: &str) -> String {
    name.chars().map(|c| if (' '..='~').contains(&c) { c } else { '?' }).take(120).collect()
}

/// The entry name as path segments, or a refusal when it could point outside the directory it is extracted into.
/// A leading `./` is dropped; a trailing `/` leaves no empty last segment.
pub fn safe_entry_segments(name: &str) -> Result<Vec<String>> {
    if name.contains('\0') {
        return Err(refused("an entry name holds a NUL byte"));
    }
    let shown = || printable(name);
    if name.contains('\\') {
        return Err(refused(format!("entry \"{}\" uses a backslash", shown())));
    }
    if name.starts_with('/') {
        return Err(refused(format!("entry \"{}\" is an absolute path", shown())));
    }
    let bytes = name.as_bytes();
    if bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':') {
        return Err(refused(format!("entry \"{}\" names a drive", shown())));
    }
    let mut parts: Vec<&str> = name.split('/').collect();
    if parts.len() > 1 && parts.last() == Some(&"") {
        parts.pop();
    }
    let segments: Vec<String> = parts.into_iter().filter(|s| *s != ".").map(str::to_string).collect();
    for segment in &segments {
        if segment == ".." {
            return Err(refused(format!("entry \"{}\" climbs out of the archive (..)", shown())));
        }
        if segment.is_empty() {
            return Err(refused(format!("entry \"{}\" has an empty path segment", shown())));
        }
    }
    Ok(segments)
}

/// The file itself at the top of the archive, or inside one top-level directory. `wanted` may be a path.
fn is_wanted(segments: &[String], wanted: &str) -> bool {
    let depth = wanted.split('/').count();
    (depth..=depth + 1).contains(&segments.len()) && segments.iter().rev().take(depth).eq(wanted.rsplit('/'))
}

/// A file this reader created, removed unless the whole archive was accepted.
struct Output {
    file: File,
    path: PathBuf,
    keep: bool,
}

impl Output {
    fn create(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(path)
            .map_err(|err| Error::fs("open", path, &err))?;
        Ok(Self { file, path: path.to_path_buf(), keep: false })
    }

    fn write(&mut self, chunk: &[u8]) -> Result<()> {
        self.file.write_all(chunk).map_err(|err| Error::fs("write", &self.path, &err))
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

// ── tar.gz ──────────────────────────────────────────────────

/// A tar header's numeric field: octal text, or base-256 when the high bit of the first byte is set.
fn tar_number(field: &[u8]) -> Result<u64> {
    if let Some((&first, rest)) = field.split_first()
        && first & 0x80 != 0
    {
        let mut n = u64::from(first & 0x7f);
        for &byte in rest {
            n = n
                .checked_mul(256)
                .map(|n| n + u64::from(byte))
                .filter(|n| *n <= MAX_SAFE_INTEGER)
                .ok_or_else(|| refused("a tar size is out of range"))?;
        }
        return Ok(n);
    }
    let raw = field.split(|b| *b == 0).next().unwrap_or_default();
    let text: String = raw.iter().map(|&b| char::from(b)).collect();
    let text = crate::js::trim(&text);
    if text.is_empty() {
        return Ok(0);
    }
    if !text.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err(refused("a tar header holds a malformed number"));
    }
    u64::from_str_radix(text, 8)
        .ok()
        .filter(|n| *n <= MAX_SAFE_INTEGER)
        .ok_or_else(|| refused("a tar number is out of range"))
}

fn tar_string(field: &[u8]) -> String {
    String::from_utf8_lossy(field.split(|b| *b == 0).next().unwrap_or_default()).into_owned()
}

fn field(header: &[u8; 512], start: usize, end: usize) -> &[u8] {
    header.get(start..end).unwrap_or_default()
}

/// A mismatch means this is not a header, and reading on would misparse everything.
fn tar_checksum_ok(header: &[u8; 512]) -> bool {
    let Ok(stored) = tar_number(field(header, 148, 156)) else { return false };
    let sum: u64 =
        header.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 0x20 } else { u64::from(b) }).sum();
    sum == stored
}

/// Pax extended header records, `<len> <key>=<value>\n`.
fn parse_pax(data: &[u8]) -> Result<Vec<(String, String)>> {
    let malformed = || refused("a pax header is malformed");
    let mut records = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let Some(space) = rest.iter().position(|b| *b == b' ') else { break };
        let length = std::str::from_utf8(rest.get(..space).unwrap_or_default())
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|len| *len > 0 && *len <= rest.len())
            .ok_or_else(malformed)?;
        let record = rest.get(space + 1..length - 1).ok_or_else(malformed)?;
        let record = String::from_utf8_lossy(record);
        if let Some((key, value)) = record.split_once('=').filter(|(key, _)| !key.is_empty()) {
            records.push((key.to_string(), value.to_string()));
        }
        rest = rest.get(length..).unwrap_or_default();
    }
    Ok(records)
}

/// The inflated stream, counted against the cap.
struct Inflated<R> {
    source: R,
    total: u64,
    max_total: u64,
}

impl<R: Read> Inflated<R> {
    /// Up to `buffer.len()` bytes; 0 at the end of the stream.
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let n = loop {
            match self.source.read(buffer) {
                Ok(n) => break n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                    return Err(Error::coded("Z_BUF_ERROR", "unexpected end of file"));
                }
                Err(err) => return Err(Error::coded("Z_DATA_ERROR", err.to_string())),
            }
        };
        self.total += n as u64;
        if self.total > self.max_total {
            return Err(refused(format!("the archive inflates past {} bytes", self.max_total)));
        }
        Ok(n)
    }

    /// Fill `buffer`, or return how much there was.
    fn fill(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let mut filled = 0;
        while let Some(room) = buffer.get_mut(filled..).filter(|room| !room.is_empty()) {
            let n = self.read(room)?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        Ok(filled)
    }

    /// Pass `length` bytes to `sink`; false when the stream ends first.
    fn each(&mut self, mut length: u64, mut sink: impl FnMut(&[u8]) -> Result<()>) -> Result<bool> {
        let mut buffer = vec![0; 64 * 1024];
        while length > 0 {
            let want = usize::try_from(length).unwrap_or(usize::MAX).min(buffer.len());
            let n = self.read(buffer.get_mut(..want).unwrap_or_default())?;
            if n == 0 {
                return Ok(false);
            }
            sink(buffer.get(..n).unwrap_or_default())?;
            length -= n as u64;
        }
        Ok(true)
    }
}

fn extract_tar_gz(archive: &Path, wanted: &str, dest: &Path, max_entry: u64, max_total: u64) -> Result<u64> {
    let source = File::open(archive).map_err(|err| Error::fs("open", archive, &err))?;
    let mut stream = Inflated { source: MultiGzDecoder::new(io::BufReader::new(source)), total: 0, max_total };
    let truncated = || refused("the archive ends inside an entry (truncated)");
    let mut output: Option<Output> = None;
    let mut written = 0;
    let mut next_name: Option<String> = None;
    let mut next_size: Option<u64> = None;
    let mut zero_blocks = 0;
    let mut header = [0; 512];

    while stream.fill(&mut header)? == header.len() {
        if header.iter().all(|b| *b == 0) {
            zero_blocks += 1;
            if zero_blocks >= 2 {
                break;
            }
            continue;
        }
        zero_blocks = 0;
        if !tar_checksum_ok(&header) {
            return Err(refused("a tar header fails its checksum (not a tar archive, or a corrupt one)"));
        }
        let kind = match header.get(156) {
            Some(0) | None => b'0',
            Some(&kind) => kind,
        };
        let mut size = tar_number(field(&header, 124, 136))?;
        let mut name = tar_string(field(&header, 0, 100));
        if field(&header, 257, 263) == b"ustar\0" {
            let prefix = tar_string(field(&header, 345, 500));
            if !prefix.is_empty() {
                name = format!("{prefix}/{name}");
            }
        }
        let padding = |size: u64| (512 - (size % 512)) % 512;

        if matches!(kind, b'x' | b'L' | b'g' | b'K') {
            if size > MAX_META_BYTES {
                return Err(refused("a tar metadata header is too large"));
            }
            let mut data = Vec::new();
            let whole = stream.each(size, |chunk| {
                data.extend_from_slice(chunk);
                Ok(())
            })?;
            if !whole || !stream.each(padding(size), |_| Ok(()))? {
                return Err(truncated());
            }
            if kind == b'L' {
                next_name = Some(tar_string(&data));
            } else if kind == b'x' {
                for (key, value) in parse_pax(&data)? {
                    if key == "path" {
                        next_name = Some(value);
                    } else if key == "size" {
                        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                            return Err(refused("a pax size is malformed"));
                        }
                        next_size = Some(value.parse().unwrap_or(u64::MAX));
                    }
                }
            }
            continue;
        }

        name = next_name.take().unwrap_or(name);
        size = next_size.take().unwrap_or(size);
        let segments = safe_entry_segments(&name)?;
        let mut extract = false;
        if is_wanted(&segments, wanted) {
            let shown = printable(&name);
            if kind != b'0' && kind != b'7' {
                let what = match kind {
                    b'2' => "a symlink",
                    b'1' => "a hardlink",
                    b'5' => "a directory",
                    _ => "not a regular file",
                };
                return Err(refused(format!("the archive's \"{shown}\" is {what}")));
            }
            if output.is_some() {
                return Err(refused(format!("the archive holds more than one \"{wanted}\"")));
            }
            if size == 0 {
                return Err(refused(format!("the archive's \"{shown}\" is empty")));
            }
            if size > max_entry {
                return Err(refused(format!("the archive's \"{shown}\" is larger than {max_entry} bytes")));
            }
            output = Some(Output::create(dest)?);
            extract = true;
        }
        let whole = stream.each(size, |chunk| match output.as_mut() {
            Some(output) if extract => {
                written += chunk.len() as u64;
                output.write(chunk)
            }
            _ => Ok(()),
        })?;
        if !whole || !stream.each(padding(size), |_| Ok(()))? {
            return Err(truncated());
        }
    }
    let Some(mut output) = output else { return Err(refused(format!("the archive holds no \"{wanted}\""))) };
    output.keep = true;
    Ok(written)
}

// ── zip ─────────────────────────────────────────────────────

/// CRC-32 (the zip one), continued from `crc`.
pub fn crc32(buffer: &[u8], crc: u32) -> u32 {
    let mut c = !crc;
    for &byte in buffer {
        c ^= u32::from(byte);
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

struct ZipEntry {
    name: String,
    segments: Vec<String>,
    method: u16,
    flags: u16,
    crc: u32,
    compressed_size: u64,
    size: u64,
    local_offset: u64,
    link: bool,
    directory: bool,
}

/// Little-endian numbers of a record; a short record reads as zeros and fails the signature or bounds checks.
fn u16_at(data: &[u8], at: usize) -> u16 {
    data.get(at..at + 2).and_then(|b| b.try_into().ok()).map_or(0, u16::from_le_bytes)
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    data.get(at..at + 4).and_then(|b| b.try_into().ok()).map_or(0, u32::from_le_bytes)
}

/// Read at `offset`; what lies past the end of the file stays zero.
fn read_at(file: &mut File, offset: u64, buffer: &mut [u8]) -> Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    let mut filled = 0;
    while let Some(room) = buffer.get_mut(filled..).filter(|room| !room.is_empty()) {
        match file.read(room) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// The entries of the central directory, every name checked, and where the directory starts.
fn read_central_directory(file: &mut File, file_size: u64) -> Result<(Vec<ZipEntry>, u64)> {
    let tail_length = file_size.min(22 + 0xffff);
    if tail_length < 22 {
        return Err(refused("not a zip archive (too short)"));
    }
    let mut tail = vec![0; tail_length as usize];
    read_at(file, file_size - tail_length, &mut tail)?;
    let end = (0..=tail.len() - 22)
        .rev()
        .find(|&i| u32_at(&tail, i) == 0x0605_4b50)
        .ok_or_else(|| refused("not a zip archive (no end of central directory)"))?;
    let (disk, directory_disk) = (u16_at(&tail, end + 4), u16_at(&tail, end + 6));
    let count = u16_at(&tail, end + 10);
    let (size, offset) = (u32_at(&tail, end + 12), u32_at(&tail, end + 16));
    if disk != 0 || directory_disk != 0 {
        return Err(refused("a multi-disk zip is not supported"));
    }
    if count == u16::MAX || size == u32::MAX || offset == u32::MAX {
        return Err(refused("a zip64 archive is not supported"));
    }
    if size > 16 * 1024 * 1024 {
        return Err(refused("the zip central directory is too large"));
    }
    if u64::from(offset) + u64::from(size) > file_size {
        return Err(refused("the zip central directory lies outside the file"));
    }
    let mut directory = vec![0; size as usize];
    read_at(file, u64::from(offset), &mut directory)?;

    let malformed = || refused("the zip central directory is malformed");
    let mut entries = Vec::new();
    let mut at = 0;
    for _ in 0..count {
        if at + 46 > directory.len() || u32_at(&directory, at) != 0x0201_4b50 {
            return Err(malformed());
        }
        let made_by = u16_at(&directory, at + 4);
        let flags = u16_at(&directory, at + 8);
        let name_length = usize::from(u16_at(&directory, at + 28));
        let extra_length = usize::from(u16_at(&directory, at + 30));
        let comment_length = usize::from(u16_at(&directory, at + 32));
        let external = u32_at(&directory, at + 38);
        let raw = directory.get(at + 46..at + 46 + name_length).ok_or_else(malformed)?;
        let name = if flags & 0x800 != 0 {
            String::from_utf8_lossy(raw).into_owned()
        } else {
            crate::js::string::latin1_decode(raw)
        };
        let segments = safe_entry_segments(&name)?;
        let unix_mode = if made_by >> 8 == 3 { (external >> 16) & 0o170_000 } else { 0 };
        entries.push(ZipEntry {
            directory: name.ends_with('/') || unix_mode == 0o040_000,
            link: unix_mode == 0o120_000,
            name,
            segments,
            method: u16_at(&directory, at + 10),
            flags,
            crc: u32_at(&directory, at + 16),
            compressed_size: u64::from(u32_at(&directory, at + 20)),
            size: u64::from(u32_at(&directory, at + 24)),
            local_offset: u64::from(u32_at(&directory, at + 42)),
        });
        at += 46 + name_length + extra_length + comment_length;
    }
    Ok((entries, u64::from(offset)))
}

/// The wanted entry and where its data starts, after every entry name has been checked.
fn locate_zip_entry(file: &mut File, wanted: &str, max_entry: u64) -> Result<(ZipEntry, u64)> {
    let file_size = file.metadata()?.len();
    let (entries, directory_offset) = read_central_directory(file, file_size)?;
    let mut matches: Vec<ZipEntry> = entries.into_iter().filter(|e| is_wanted(&e.segments, wanted)).collect();
    if matches.len() > 1 {
        return Err(refused(format!("the archive holds more than one \"{wanted}\"")));
    }
    let entry = matches.pop().ok_or_else(|| refused(format!("the archive holds no \"{wanted}\"")))?;
    let shown = printable(&entry.name);
    let wrong = |what: String| Err(refused(format!("the archive's \"{shown}\" {what}")));
    if entry.link {
        return wrong("is a symlink".into());
    }
    if entry.directory {
        return wrong("is a directory".into());
    }
    if entry.flags & 1 != 0 {
        return wrong("is encrypted".into());
    }
    if entry.method != 0 && entry.method != 8 {
        return wrong(format!("uses an unsupported compression method ({})", entry.method));
    }
    if entry.size == 0 {
        return wrong("is empty".into());
    }
    if entry.size > max_entry {
        return wrong(format!("is larger than {max_entry} bytes"));
    }
    if entry.compressed_size == 0 {
        return wrong("has no data".into());
    }
    let mut local = [0; 30];
    read_at(file, entry.local_offset, &mut local)?;
    if u32_at(&local, 0) != 0x0403_4b50 {
        return Err(refused("a zip local header is malformed"));
    }
    let start = entry.local_offset + 30 + u64::from(u16_at(&local, 26)) + u64::from(u16_at(&local, 28));
    if start + entry.compressed_size > directory_offset {
        return Err(refused("a zip entry overlaps the central directory"));
    }
    Ok((entry, start))
}

fn extract_zip(archive: &Path, wanted: &str, dest: &Path, max_entry: u64) -> Result<u64> {
    let mut file = File::open(archive).map_err(|err| Error::fs("open", archive, &err))?;
    let (entry, start) = locate_zip_entry(&mut file, wanted, max_entry)?;
    file.seek(SeekFrom::Start(start))?;
    let data = file.take(entry.compressed_size);
    let mut stream: Box<dyn Read> =
        if entry.method == 8 { Box::new(DeflateDecoder::new(data)) } else { Box::new(data) };
    let shown = printable(&entry.name);
    let mut output = Output::create(dest)?;
    let mut sum = flate2::Crc::new();
    let mut written = 0_u64;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let n = match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(Error::coded("Z_DATA_ERROR", err.to_string())),
        };
        let chunk = buffer.get(..n).unwrap_or_default();
        written += n as u64;
        if written > entry.size || written > max_entry {
            return Err(refused(format!("the archive's \"{shown}\" inflates past its stated size")));
        }
        sum.update(chunk);
        output.write(chunk)?;
    }
    if written != entry.size {
        return Err(refused(format!("the archive's \"{shown}\" is shorter than its stated size")));
    }
    if sum.sum() != entry.crc {
        return Err(refused(format!("the archive's \"{shown}\" fails its CRC-32 check")));
    }
    output.keep = true;
    Ok(written)
}

/// The caps of an extraction.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_entry_bytes: u64,
    pub max_total_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES, max_total_bytes: DEFAULT_MAX_TOTAL_BYTES }
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|err| Error::new(err.to_string()))
}

/// Extract the entry named `wanted` from the gzipped tar at `archive` into `dest`, created new with mode 0700.
/// Returns the size written.
pub async fn extract_tar_gz_entry(archive: &Path, wanted: &str, dest: &Path, limits: Limits) -> Result<u64> {
    let (archive, wanted, dest) = (archive.to_path_buf(), wanted.to_string(), dest.to_path_buf());
    blocking(move || extract_tar_gz(&archive, &wanted, &dest, limits.max_entry_bytes, limits.max_total_bytes)).await?
}

/// The same from a zip; stored and deflated entries are read, and the CRC-32 is checked.
pub async fn extract_zip_entry(archive: &Path, wanted: &str, dest: &Path, limits: Limits) -> Result<u64> {
    let (archive, wanted, dest) = (archive.to_path_buf(), wanted.to_string(), dest.to_path_buf());
    blocking(move || extract_zip(&archive, &wanted, &dest, limits.max_entry_bytes)).await?
}

#[cfg(test)]
pub(crate) mod fixtures;
#[cfg(test)]
mod tests;
