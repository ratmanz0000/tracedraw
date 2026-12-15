//! Container detection: bare RIFF, or ZIP wrapping a RIFF stream.

use crate::{Error, Result};
use std::io::Read;

/// CDR major version, as encoded in the RIFF form type (`CDR9`,
/// `CDRA` = 10, ... `CDRE` = 14, `CDRH` = 17, `CDRJ` = 18,
/// `CDRK` = 19, and so on; the letter `I` is not used).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u16);

impl Version {
    pub fn from_form_type(form: &[u8; 4]) -> Option<Version> {
        let c = form[3];
        // Templates carry `CDT` and their own letters: `CDTQ` holds a
        // version 21 template (its `vrsn` 2100). The `vrsn` chunk, read
        // later, has the last word.
        if &form[..3] == b"CDT" {
            return match c {
                b'A'..=b'Z' => Some(Version(5 + (c - b'A') as u16)),
                _ => None,
            };
        }
        // Symbol libraries carry `CSL` and letters of their own: `CSLE`
        // holds a version 20 library (its `vrsn` 2000).
        if &form[..3] == b"CSL" {
            return match c {
                b'A'..=b'Z' => Some(Version(16 + (c - b'A') as u16)),
                _ => None,
            };
        }
        if &form[..3] != b"CDR" && &form[..3] != b"cdr" {
            return None;
        }
        // Digits are versions 1 to 9; letters continue from `A` = 10 with
        // `I` skipped: `H` = 17, `J` = 18, `N` = 22, `O` = 23. From there
        // some updates took a letter of their own: `P` = 24, `Q` = 24 (its
        // later update), `R` = 25, `S` = 25 (update), `T` = 26, `U` = 27.
        // Version 3 files carry a space. The `vrsn` chunk has the last word.
        match c {
            b' ' => Some(Version(3)),
            b'1'..=b'9' => Some(Version((c - b'0') as u16)),
            b'A'..=b'H' => Some(Version(10 + (c - b'A') as u16)),
            b'J'..=b'O' => Some(Version(9 + (c - b'A') as u16)),
            b'P' | b'Q' => Some(Version(24)),
            b'R' | b'S' => Some(Version(25)),
            b'T'..=b'Z' => Some(Version(26 + (c - b'T') as u16)),
            _ => None,
        }
    }

    /// Human name: 9 → "CDR version 9", 21 → "CDR version 21".
    pub fn name(self) -> String {
        match self.0 {
            0 => "CDR (unknown version)".into(),
            v => format!("CDR version {v}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Container {
    pub kind: ContainerKind,
    pub version: Version,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerKind {
    Riff,
    /// ZIP archive; the RIFF stream is the named member. version 16 and later
    /// store most chunk payloads outside the RIFF stream, in the members
    /// listed by `content/dataFileList.dat` (`data_files`, in that order).
    Zip {
        riff_member: String,
        data_files: Vec<String>,
    },
}

const RIFF_MEMBERS: &[&str] = &[
    "content/riffData.cdr",
    "content/riffdata.cdr",
    "riffData.cdr",
    "content/root.dat",
];

const DATA_FILE_LIST: &str = "content/dataFileList.dat";

pub fn detect(bytes: &[u8]) -> Result<Container> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" {
        let form: [u8; 4] = bytes[8..12].try_into().map_err(|_| Error::NotCdr)?;
        let version = Version::from_form_type(&form).ok_or(Error::NotCdr)?;
        return Ok(Container {
            kind: ContainerKind::Riff,
            version,
        });
    }
    if bytes.len() >= 4 && &bytes[0..4] == b"PK\x03\x04" {
        let cursor = std::io::Cursor::new(bytes);
        let mut archive = zip::ZipArchive::new(cursor)?;
        let member = RIFF_MEMBERS
            .iter()
            .find(|m| archive.by_name(m).is_ok())
            .map(|m| m.to_string())
            .or_else(|| {
                archive
                    .file_names()
                    .filter_map(|n| n.ok())
                    .find(|n| n.to_ascii_lowercase().ends_with("riffdata.cdr"))
                    .map(String::from)
            })
            .ok_or_else(|| {
                Error::UnsupportedContainer("ZIP without a riffData.cdr member".into())
            })?;
        let mut head = [0u8; 12];
        {
            let mut f = archive.by_name(&member)?;
            f.read_exact(&mut head).map_err(|_| Error::Truncated(0))?;
        }
        if &head[0..4] != b"RIFF" {
            return Err(Error::UnsupportedContainer(format!(
                "{member} is not a RIFF stream"
            )));
        }
        let form: [u8; 4] = head[8..12].try_into().map_err(|_| Error::NotCdr)?;
        let version = Version::from_form_type(&form).ok_or(Error::NotCdr)?;
        // version 16+: the order of external data streams.
        let mut data_files = Vec::new();
        if let Ok(mut list) = archive.by_name(DATA_FILE_LIST) {
            let mut text = String::new();
            if list.read_to_string(&mut text).is_ok() {
                data_files = text
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
            }
        }
        return Ok(Container {
            kind: ContainerKind::Zip {
                riff_member: member,
                data_files,
            },
            version,
        });
    }
    Err(Error::NotCdr)
}

thread_local! {
    /// Set while [`accept_damaged`] runs on this thread.
    static ACCEPT_DAMAGED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The streams read damaged meanwhile, with why.
    static DAMAGED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `read` with damaged streams accepted (#4332): a stream whose
/// checksum does not match or that ends short gives what could be read,
/// instead of refusing the whole file. Gives what `read` gives and the
/// streams that were damaged, with why.
pub fn accept_damaged<R>(read: impl FnOnce() -> R) -> (R, Vec<String>) {
    let before = ACCEPT_DAMAGED.with(|a| a.replace(true));
    DAMAGED.with(|d| d.borrow_mut().clear());
    let out = read();
    ACCEPT_DAMAGED.with(|a| a.set(before));
    (out, DAMAGED.with(|d| std::mem::take(&mut *d.borrow_mut())))
}

fn accepting_damaged() -> bool {
    ACCEPT_DAMAGED.with(|a| a.get())
}

/// Whether reading a member failed because the member is damaged: its
/// checksum does not match, its compressed data is broken, or it ends
/// before its declared size.
pub fn is_damage(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof
    )
}

/// A member `name` whose reading stopped with `e` after `read` bytes:
/// kept (noted as damaged) when damaged streams are accepted and some of
/// it was read; else the error, [`Error::Damaged`] for a damaged member.
fn keep_damaged(name: &str, e: &std::io::Error, read: &[u8]) -> Result<()> {
    if !is_damage(e) {
        return Err(Error::Io(std::io::Error::new(e.kind(), e.to_string())));
    }
    if accepting_damaged() && !read.is_empty() {
        log::warn!("{name} is damaged ({e}); {} bytes read kept", read.len());
        DAMAGED.with(|d| d.borrow_mut().push(format!("{name}: {e}")));
        return Ok(());
    }
    Err(Error::Damaged(format!("{name}: {e}")))
}

/// The RIFF stream as a contiguous byte vector.
pub fn riff_stream(bytes: &[u8], container: &Container) -> Result<Vec<u8>> {
    match &container.kind {
        ContainerKind::Riff => Ok(bytes.to_vec()),
        ContainerKind::Zip { riff_member, .. } => {
            let cursor = std::io::Cursor::new(bytes);
            let mut archive = zip::ZipArchive::new(cursor)?;
            let f = archive.by_name(riff_member)?;
            // Read as far as the archive declares, within the ceiling, as
            // the data streams are: a book of some 300 pages in a 1 GB
            // file keeps more than 512 MB of records, and a fixed 512 MB
            // cut the stream there, so the pages after it were lost and
            // the last one read was cut short (#2833). The size the
            // archive claims is not trusted for the allocation, and a
            // member inflating past it stops at 512 MB or at that size,
            // whichever is larger.
            let declared = f.size();
            let limit = member_limit(declared);
            let mut out = Vec::with_capacity(declared.min(MAX_STREAM) as usize);
            if let Err(e) = f.take(limit).read_to_end(&mut out) {
                keep_damaged(riff_member, &e, &out)?;
            }
            if cut_short(out.len() as u64, limit, declared) {
                log::warn!("{riff_member} inflates past {limit} bytes; cut off there");
            }
            Ok(out)
        }
    }
}

/// The external data streams of an version 16+ file, in `dataFileList.dat` order.
/// A missing member yields an empty stream so indices stay aligned.
pub fn external_streams(bytes: &[u8], container: &Container) -> Vec<Vec<u8>> {
    let ContainerKind::Zip { data_files, .. } = &container.kind else {
        return Vec::new();
    };
    data_files
        .iter()
        .map(|name| {
            external_member(bytes, container, name).unwrap_or_else(|| {
                log::warn!("data stream {name} listed but missing from the archive");
                Vec::new()
            })
        })
        .collect()
}

/// Read an external data member (`content/data/<name>`) from a ZIP file.
/// Returns None for a RIFF container or a missing member.
pub fn external_member(bytes: &[u8], container: &Container, name: &str) -> Option<Vec<u8>> {
    if container.kind == ContainerKind::Riff {
        return None;
    }
    let cursor = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor).ok()?;
    let candidates = [
        format!("content/data/{name}"),
        format!("content/{name}"),
        name.to_string(),
    ];
    for c in candidates {
        if let Ok(f) = archive.by_name(&c) {
            // The member's own size, as the archive declares it, within
            // the ceiling: a drawing of large bitmaps declares its
            // `Bitmaps.dat` honestly (850 MB in a version 27 file of two
            // pictures on a 1.5 m page, #323), a bomb claims less than it
            // inflates to and stops there.
            let declared = f.size();
            let limit = member_limit(declared);
            let mut out = Vec::with_capacity(declared.min(MAX_STREAM) as usize);
            let read = match f.take(limit).read_to_end(&mut out) {
                Ok(_) => true,
                // A damaged data stream: what was read, when asked for.
                Err(e) => accepting_damaged() && keep_damaged(&c, &e, &out).is_ok(),
            };
            if read {
                if cut_short(out.len() as u64, limit, declared) {
                    log::warn!("{c} inflates past {limit} bytes; cut off there");
                }
                return Some(out);
            }
        }
    }
    None
}

/// How many bytes the package's streams take once inflated, by the sizes
/// its directory declares: the RIFF stream and every data stream that
/// `dataFileList.dat` lists, each within the ceiling it is read to
/// ([`member_limit`]). 0 for RIFF files. Reading them all holds this much
/// at once, so the program can tell before inflating anything whether
/// the machine has room (#5865).
pub fn inflated_size(bytes: &[u8], container: &Container) -> u64 {
    let ContainerKind::Zip {
        riff_member,
        data_files,
    } = &container.kind
    else {
        return 0;
    };
    let Ok(mut archive) = zip::ZipArchive::new(std::io::Cursor::new(bytes)) else {
        return 0;
    };
    let mut size = |name: &str| {
        archive
            .by_name(name)
            .map(|f| f.size().min(member_limit(f.size())))
            .ok()
    };
    let mut total = size(riff_member).unwrap_or(0);
    for name in data_files {
        let candidates = [
            format!("content/data/{name}"),
            format!("content/{name}"),
            name.to_string(),
        ];
        let found = candidates.iter().find_map(|c| size(c));
        total = total.saturating_add(found.unwrap_or(0));
    }
    total
}

/// Whether `free` bytes of memory hold the package's streams once
/// inflated ([`inflated_size`]): a version 16+ file of large pictures
/// declares gigabytes of data streams, and reading them all with less
/// memory free ran the machine out of memory instead of saying so
/// (#5865). Unknown free memory (0) lets every file through.
pub fn room_for_streams(bytes: &[u8], container: &Container, free: u64) -> Result<()> {
    if free == 0 {
        return Ok(());
    }
    let need = inflated_size(bytes, container);
    if need > free {
        return Err(Error::NeedsMemory { need, free });
    }
    Ok(())
}

/// A member of the ZIP package by its exact name, read up to `limit`
/// bytes; `None` for RIFF files, packages without it and members past
/// the limit.
pub fn own_member(bytes: &[u8], container: &Container, name: &str, limit: u64) -> Option<Vec<u8>> {
    if container.kind == ContainerKind::Riff {
        return None;
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).ok()?;
    let f = archive.by_name(name).ok()?;
    if f.size() > limit {
        log::warn!("{name} declares {} bytes; left out", f.size());
        return None;
    }
    let mut out = Vec::new();
    f.take(limit + 1).read_to_end(&mut out).ok()?;
    (out.len() as u64 <= limit).then_some(out)
}

/// The most a member of the package (the RIFF stream, a data stream) or
/// one compressed block may inflate to: a file that claims more is a
/// decompression bomb or damaged, and is read only up to here.
pub const MAX_STREAM: u64 = 512 << 20;

/// The most an external data member may inflate to when the archive
/// declares it that large (the bitmaps of a big drawing).
pub const MAX_DATA_STREAM: u64 = 3 << 30;

/// How far a data member declared `declared` bytes long may inflate:
/// [`MAX_STREAM`] at least, its declared size up to [`MAX_DATA_STREAM`].
pub fn member_limit(declared: u64) -> u64 {
    declared.clamp(MAX_STREAM, MAX_DATA_STREAM)
}

/// Whether a member read to `len` bytes under `limit` was cut off: it
/// filled the limit while claiming another size (a bomb inflating past
/// what it declares, or a member larger than the ceiling).
pub fn cut_short(len: u64, limit: u64, declared: u64) -> bool {
    len >= limit && declared != limit
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A package whose RIFF stream's checksum does not match (#4332): the
    /// file is refused as damaged, which the window offers to open
    /// anyway; read with damaged streams accepted, the stream comes back
    /// whole and is named as damaged.
    #[test]
    fn a_damaged_stream_is_refused_or_read_anyway() {
        use std::io::Write;
        let mut riff = b"RIFF\x10\0\0\0CDRE".to_vec();
        riff.extend_from_slice(&[7u8; 64]);
        let mut buf = Vec::new();
        {
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            w.start_file("content/riffData.cdr", opts).expect("member");
            w.write_all(&riff).expect("written");
            w.finish().expect("finished");
        }
        // One byte of the stored stream changed: its checksum fails.
        let at = buf
            .windows(riff.len())
            .position(|win| win == riff.as_slice())
            .expect("the stream is stored");
        buf[at + 20] ^= 0xff;
        let c = detect(&buf).expect("the package is found");
        match riff_stream(&buf, &c) {
            Err(Error::Damaged(why)) => assert!(why.contains("riffData.cdr"), "{why}"),
            other => panic!("not refused as damaged: {:?}", other.map(|v| v.len())),
        }
        let (read, damaged) = accept_damaged(|| riff_stream(&buf, &c));
        assert_eq!(read.expect("read anyway").len(), riff.len());
        assert_eq!(damaged.len(), 1, "{damaged:?}");
        // Nothing is left accepted afterwards.
        assert!(matches!(riff_stream(&buf, &c), Err(Error::Damaged(_))));
    }

    /// A data member inflates to the size the archive declares for it,
    /// within the ceiling (a big drawing's bitmaps, #323), and never
    /// below the plain limit; it is cut short when it fills the limit
    /// while claiming another size.
    #[test]
    fn data_members_inflate_to_their_declared_size_within_the_ceiling() {
        assert_eq!(super::member_limit(1 << 20), super::MAX_STREAM);
        assert_eq!(super::member_limit(851_688_712), 851_688_712);
        assert_eq!(super::member_limit(5 << 30), super::MAX_DATA_STREAM);
        // Read whole: not cut.
        assert!(!super::cut_short(851_688_712, 851_688_712, 851_688_712));
        assert!(!super::cut_short(100, super::MAX_STREAM, 100));
        // A member claiming 100 bytes that fills the plain limit: a bomb.
        assert!(super::cut_short(super::MAX_STREAM, super::MAX_STREAM, 100));
        // Past the ceiling: cut there.
        assert!(super::cut_short(
            super::MAX_DATA_STREAM,
            super::MAX_DATA_STREAM,
            5 << 30
        ));
    }

    /// The streams' inflated size comes from the sizes the archive
    /// declares, data streams listed by `dataFileList.dat` included, and
    /// a package needing more than the free memory is refused with both
    /// sizes instead of being read (#5865).
    #[test]
    fn a_package_larger_than_the_free_memory_is_refused_before_reading() {
        use std::io::Write;
        let riff = b"RIFF\x04\0\0\0CDRN".to_vec();
        let mut buf = Vec::new();
        {
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            w.start_file("content/riffData.cdr", opts).expect("member");
            w.write_all(&riff).expect("written");
            w.start_file("content/dataFileList.dat", opts)
                .expect("member");
            w.write_all(b"Bitmaps.dat\nmissing.dat\n").expect("written");
            w.start_file("content/data/Bitmaps.dat", opts)
                .expect("member");
            w.write_all(&vec![0u8; 300_000]).expect("written");
            w.finish().expect("finished");
        }
        let c = detect(&buf).expect("the package is found");
        let need = inflated_size(&buf, &c);
        assert_eq!(need, riff.len() as u64 + 300_000);
        // Far smaller packed than inflated: the declared sizes count.
        assert!((buf.len() as u64) < need / 10, "{} packed", buf.len());
        assert!(room_for_streams(&buf, &c, need).is_ok());
        assert!(room_for_streams(&buf, &c, 0).is_ok(), "unknown memory");
        match room_for_streams(&buf, &c, 100_000) {
            Err(e @ Error::NeedsMemory { .. }) => {
                let why = e.to_string();
                assert!(why.contains("about 1 MB"), "{why}");
                assert!(why.contains("only 1 MB is free"), "{why}");
            }
            other => panic!("not refused: {other:?}"),
        }
        let big = Error::NeedsMemory {
            need: 9_400_000_000,
            free: 3_200_000_000,
        }
        .to_string();
        assert!(big.contains("about 9.4 GB"), "{big}");
        assert!(big.contains("only 3.2 GB is free"), "{big}");
        let mut b = b"RIFF".to_vec();
        b.extend_from_slice(&4u32.to_le_bytes());
        b.extend_from_slice(b"CDRC");
        assert_eq!(inflated_size(&b, &detect(&b).unwrap()), 0);
    }

    #[test]
    fn version_letters() {
        assert_eq!(Version::from_form_type(b"CDR9"), Some(Version(9)));
        assert_eq!(Version::from_form_type(b"CDR "), Some(Version(3)));
        assert_eq!(Version::from_form_type(b"CDRD"), Some(Version(13)));
        assert_eq!(Version::from_form_type(b"CDRH"), Some(Version(17)));
        // `I` is not used; `J` is version 18 and `K` is 19.
        assert_eq!(Version::from_form_type(b"CDRI"), None);
        assert_eq!(Version::from_form_type(b"CDRJ"), Some(Version(18)));
        assert_eq!(Version::from_form_type(b"CDRN"), Some(Version(22)));
        // Files saved in each version from 23 to 27 (and two updates).
        assert_eq!(Version::from_form_type(b"CDRO"), Some(Version(23)));
        assert_eq!(Version::from_form_type(b"CDRP"), Some(Version(24)));
        assert_eq!(Version::from_form_type(b"CDRQ"), Some(Version(24)));
        assert_eq!(Version::from_form_type(b"CDRR"), Some(Version(25)));
        assert_eq!(Version::from_form_type(b"CDRS"), Some(Version(25)));
        assert_eq!(Version::from_form_type(b"CDRT"), Some(Version(26)));
        assert_eq!(Version::from_form_type(b"CDRU"), Some(Version(27)));
        assert_eq!(
            Version::from_form_type(b"CDRK").map(|v| v.name()),
            Some("CDR version 19".to_string())
        );
        assert_eq!(Version::from_form_type(b"cdr8"), Some(Version(8)));
        assert_eq!(Version(13).name(), "CDR version 13");
        assert_eq!(Version::from_form_type(b"WAVE"), None);
        // Templates.
        assert_eq!(Version::from_form_type(b"CDTQ"), Some(Version(21)));
        // A symbol library: `CSLE` with `vrsn` 2000.
        assert_eq!(Version::from_form_type(b"CSLE"), Some(Version(20)));
        assert_eq!(Version::from_form_type(b"CSL1"), None);
        assert_eq!(Version::from_form_type(b"CDT1"), None);
    }

    #[test]
    fn detects_riff() {
        let mut b = b"RIFF".to_vec();
        b.extend_from_slice(&4u32.to_le_bytes());
        b.extend_from_slice(b"CDRC");
        let c = detect(&b).unwrap();
        assert_eq!(c.kind, ContainerKind::Riff);
        assert_eq!(c.version, Version(12));
    }

    #[test]
    fn rejects_garbage() {
        assert!(matches!(detect(b"hello world!"), Err(Error::NotCdr)));
    }
}
