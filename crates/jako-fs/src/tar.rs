// SPDX-License-Identifier: GPL-2.0-only
//! Minimal POSIX ustar reader and writer.
//!
//! Only regular files and directories are supported. The writer is
//! deterministic: mtime, uid and gid are 0 and modes are fixed, so the same
//! input always produces the same bytes. Every header checksum is verified
//! on read.

use alloc::string::String;
use alloc::vec::Vec;

const BLOCK: usize = 512;
const NAME_LEN: usize = 100;
const PREFIX_LEN: usize = 155;

/// Errors from reading or writing an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TarError {
    /// The archive ends inside a header or file body.
    Truncated,
    /// A header's checksum does not match.
    BadChecksum,
    /// A numeric field is not valid octal.
    BadNumber,
    /// A name is not UTF-8, or does not fit in ustar's name/prefix fields.
    BadName,
    /// An entry type other than regular file or directory.
    Unsupported(u8),
}

/// What an archive entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind<'a> {
    /// A directory.
    Dir,
    /// A regular file with its contents.
    File(&'a [u8]),
}

/// An entry read from an archive: the path is owned (ustar splits it across
/// two fields), and file contents borrow from the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadEntry<'a> {
    /// Path inside the archive (`/`-separated, no leading `./`).
    pub path: String,
    /// Directory or file contents.
    pub kind: EntryKind<'a>,
}

/// One entry to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry<'a> {
    /// Path inside the archive (`/`-separated, no leading `/`).
    pub path: &'a str,
    /// Directory or file contents.
    pub kind: EntryKind<'a>,
}

impl<'a> Entry<'a> {
    /// A directory entry.
    pub const fn dir(path: &'a str) -> Self {
        Self {
            path,
            kind: EntryKind::Dir,
        }
    }
    /// A file entry.
    pub const fn file(path: &'a str, data: &'a [u8]) -> Self {
        Self {
            path,
            kind: EntryKind::File(data),
        }
    }
}

fn field(h: &[u8], at: usize, len: usize) -> Result<&[u8], TarError> {
    h.get(at..at + len).ok_or(TarError::Truncated)
}

fn cstr(b: &[u8]) -> Result<&str, TarError> {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    core::str::from_utf8(b.get(..end).unwrap_or(&[])).map_err(|_| TarError::BadName)
}

fn octal(b: &[u8]) -> Result<u64, TarError> {
    let mut v: u64 = 0;
    for &c in b {
        match c {
            b'0'..=b'7' => {
                v = v
                    .checked_mul(8)
                    .and_then(|v| v.checked_add(u64::from(c - b'0')))
                    .ok_or(TarError::BadNumber)?
            }
            0 | b' ' => {}
            _ => return Err(TarError::BadNumber),
        }
    }
    Ok(v)
}

fn checksum(h: &[u8]) -> u64 {
    h.iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                u64::from(b' ')
            } else {
                u64::from(b)
            }
        })
        .sum()
}

/// Iterator over the entries of an archive.
#[derive(Debug)]
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    done: bool,
}

impl<'a> Reader<'a> {
    /// Read `data` as a ustar archive.
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            done: false,
        }
    }

    fn next_entry(&mut self) -> Result<Option<ReadEntry<'a>>, TarError> {
        loop {
            let header = self
                .data
                .get(self.pos..self.pos + BLOCK)
                .ok_or(TarError::Truncated)?;
            if header.iter().all(|&b| b == 0) {
                return Ok(None); // end-of-archive marker
            }
            if octal(field(header, 148, 8)?)? != checksum(header) {
                return Err(TarError::BadChecksum);
            }
            let size = usize::try_from(octal(field(header, 124, 12)?)?)
                .map_err(|_| TarError::BadNumber)?;
            let body_start = self.pos + BLOCK;
            let body = self
                .data
                .get(body_start..body_start + size)
                .ok_or(TarError::Truncated)?;
            self.pos = body_start + size.div_ceil(BLOCK) * BLOCK;

            let name = cstr(field(header, 0, NAME_LEN)?)?;
            let prefix = cstr(field(header, 345, PREFIX_LEN)?)?;
            let typeflag = *header.get(156).ok_or(TarError::Truncated)?;
            let kind = match typeflag {
                b'0' | 0 => EntryKind::File(body),
                b'5' => EntryKind::Dir,
                // PAX/GNU metadata entries we don't need; skip them.
                b'x' | b'g' => continue,
                other => return Err(TarError::Unsupported(other)),
            };
            let mut path = String::new();
            if !prefix.is_empty() {
                path.push_str(prefix);
                path.push('/');
            }
            path.push_str(name);
            let path = String::from(path.trim_start_matches("./"));
            return Ok(Some(ReadEntry { path, kind }));
        }
    }
}

impl<'a> Iterator for Reader<'a> {
    type Item = Result<ReadEntry<'a>, TarError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.next_entry() {
            Ok(Some(e)) => Some(Ok(e)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

fn put(h: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(dst) = h.get_mut(at..at + bytes.len()) {
        dst.copy_from_slice(bytes);
    }
}

fn put_octal(h: &mut [u8], at: usize, len: usize, value: u64) -> Result<(), TarError> {
    // `len - 1` octal digits, zero-padded, then NUL.
    let mut digits = [b'0'; 24];
    let width = len - 1;
    let mut v = value;
    for i in (0..width).rev() {
        if let Some(d) = digits.get_mut(i) {
            *d = b'0' + (v % 8) as u8;
        }
        v /= 8;
    }
    if v != 0 {
        return Err(TarError::BadNumber);
    }
    put(h, at, digits.get(..width).unwrap_or(&[]));
    put(h, at + width, &[0]);
    Ok(())
}

/// Split `path` into ustar `(prefix, name)`.
fn split_path(path: &str) -> Result<(&str, &str), TarError> {
    if path.len() <= NAME_LEN {
        return Ok(("", path));
    }
    // Split at a '/' so that the name fits in 100 bytes and the prefix in 155.
    for (i, _) in path.match_indices('/') {
        let (prefix, rest) = (path.get(..i).unwrap_or(""), path.get(i + 1..).unwrap_or(""));
        if prefix.len() <= PREFIX_LEN && rest.len() <= NAME_LEN && !rest.is_empty() {
            return Ok((prefix, rest));
        }
    }
    Err(TarError::BadName)
}

/// Write `entries` as a ustar archive, in the given order.
pub fn write(entries: &[Entry<'_>]) -> Result<Vec<u8>, TarError> {
    let mut out = Vec::new();
    for entry in entries {
        let mut path = String::from(entry.path.trim_start_matches('/'));
        if matches!(entry.kind, EntryKind::Dir) && !path.ends_with('/') {
            path.push('/');
        }
        let (prefix, name) = split_path(&path)?;
        let (typeflag, mode, data): (u8, u64, &[u8]) = match entry.kind {
            EntryKind::Dir => (b'5', 0o755, &[]),
            EntryKind::File(d) => (b'0', 0o644, d),
        };
        let mut h = [0u8; BLOCK];
        put(&mut h, 0, name.as_bytes());
        put_octal(&mut h, 100, 8, mode)?;
        put_octal(&mut h, 108, 8, 0)?; // uid
        put_octal(&mut h, 116, 8, 0)?; // gid
        put_octal(&mut h, 124, 12, data.len() as u64)?;
        put_octal(&mut h, 136, 12, 0)?; // mtime: fixed for reproducibility
        put(&mut h, 156, &[typeflag]);
        put(&mut h, 257, b"ustar\0");
        put(&mut h, 263, b"00");
        put(&mut h, 345, prefix.as_bytes());
        let sum = checksum(&h);
        put_octal(&mut h, 148, 7, sum)?; // six digits + NUL ...
        put(&mut h, 155, b" "); // ... + space
        out.extend_from_slice(&h);
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(BLOCK), 0);
    }
    out.resize(out.len() + 2 * BLOCK, 0); // end-of-archive marker
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn roundtrip() {
        let long = "d/".repeat(60) + "file.txt"; // > 100 bytes: needs the prefix field
        let entries = [
            Entry::dir("etc"),
            Entry::file("etc/motd", b"hi\n"),
            Entry::file(&long, b"x"),
        ];
        let archive = write(&entries).unwrap();
        assert_eq!(archive.len() % BLOCK, 0);
        let read: Vec<ReadEntry<'_>> = Reader::new(&archive).map(Result::unwrap).collect();
        assert_eq!(read.len(), 3);
        assert_eq!(
            (read[0].path.as_str(), read[0].kind),
            ("etc/", EntryKind::Dir)
        );
        assert_eq!(
            (read[1].path.as_str(), read[1].kind),
            ("etc/motd", EntryKind::File(b"hi\n"))
        );
        assert_eq!(read[2].path, long);
    }

    #[test]
    fn deterministic() {
        let e = [Entry::file("a", b"1")];
        assert_eq!(write(&e).unwrap(), write(&e).unwrap());
    }

    #[test]
    fn detects_corruption_and_truncation() {
        let mut archive = write(&[Entry::file("a", b"hello")]).unwrap();
        let truncated = &archive[..BLOCK + 2];
        assert_eq!(
            Reader::new(truncated).next(),
            Some(Err(TarError::Truncated))
        );
        archive[0] ^= 1; // flip a name bit: checksum mismatch
        assert_eq!(
            Reader::new(&archive).next(),
            Some(Err(TarError::BadChecksum))
        );
    }

    #[test]
    fn rejects_unsupported_types() {
        let mut archive = write(&[Entry::file("link", b"")]).unwrap();
        archive[156] = b'2'; // symlink
        let sum = checksum(&archive[..BLOCK]);
        put_octal(&mut archive, 148, 7, sum).unwrap();
        assert_eq!(
            Reader::new(&archive).next(),
            Some(Err(TarError::Unsupported(b'2')))
        );
    }

    #[test]
    fn empty_archive() {
        let archive = vec![0u8; 2 * BLOCK];
        assert_eq!(Reader::new(&archive).count(), 0);
        assert_eq!(Reader::new(&[]).next(), Some(Err(TarError::Truncated)));
    }

    #[test]
    fn real_tar_can_read_ours() {
        // Compatibility with GNU tar is checked by xtask (`tar tvf`); here we
        // at least pin the magic and checksum format.
        let archive = write(&[Entry::file("a", b"")]).unwrap();
        assert_eq!(&archive[257..263], b"ustar\0");
        assert_eq!(archive[154], 0);
        assert_eq!(archive[155], b' ');
    }
}
