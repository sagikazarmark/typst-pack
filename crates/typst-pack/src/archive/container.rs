//! The ZIP container of an archive: bounded, unambiguous reading of its
//! members and deterministic writing. It gives members no meaning; the
//! archive format interprets them.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read, Write};

use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::{DecodeError, DecodeLimits};
use crate::LimitExceeded;
use crate::paths::canonical_relative_path;
use crate::payload::SharedBytes;

/// Opens archive bytes and classifies every member before any content is
/// read.
///
/// Returns the indices of the regular files by name, and a reader for their
/// content that decompresses only the given `methods`. Refuses an archive
/// over the size or member limits, duplicate members, names that are not
/// canonical relative paths, links and other special entries, and declared
/// sizes over the limits.
pub(super) fn open<'a>(
    archive: &'a [u8],
    limits: DecodeLimits,
    methods: &'static [CompressionMethod],
) -> Result<(BTreeMap<String, usize>, MemberReader<'a>), DecodeError> {
    LimitExceeded::check(
        archive.len() as u64,
        limits.max_archive_bytes,
        "archive bytes",
    )?;
    let mut zip = ZipArchive::new(Cursor::new(archive)).map_err(DecodeError::zip)?;
    let raw_names = raw_member_names(archive, zip.central_directory_start());
    LimitExceeded::check(
        raw_names.len().max(zip.len()) as u64,
        limits.max_members,
        "archive members",
    )?;
    if raw_names.len() != zip.len() {
        let mut seen = BTreeSet::new();
        return Err(match raw_names.iter().find(|name| !seen.insert(**name)) {
            Some(name) => DecodeError::DuplicateMember(String::from_utf8_lossy(name).into_owned()),
            None => DecodeError::zip(ZipError::InvalidArchive(
                "the central directory entry count does not match its entries".into(),
            )),
        });
    }

    let members = classify_members(&mut zip, limits)?;
    let reader = MemberReader {
        zip,
        limits,
        methods,
        total: 0,
    };
    Ok((members, reader))
}

/// Classifies every member by name and declared size before any content is
/// read, returning the files' indices by name; directories are skipped. Only
/// canonical names of regular files and directories are accepted, so every
/// extractor sees the same tree.
fn classify_members(
    zip: &mut ZipArchive<Cursor<&[u8]>>,
    limits: DecodeLimits,
) -> Result<BTreeMap<String, usize>, DecodeError> {
    let mut members = BTreeMap::new();
    let mut declared_total = 0;
    for index in 0..zip.len() {
        let entry = zip.by_index_raw(index).map_err(DecodeError::zip)?;
        let name = entry.name().map_err(DecodeError::zip)?.into_owned();
        let mode = entry.unix_mode().map(|mode| mode & 0o170000);
        let directory = entry.is_dir();
        let path = if directory {
            name.strip_suffix('/').unwrap_or(&name)
        } else {
            &name
        };
        if canonical_relative_path(path).map_or(true, |canonical| canonical.as_str() != path) {
            return Err(DecodeError::UnsafeMemberName(name));
        }
        match (directory, mode) {
            (true, None | Some(0 | 0o040000)) => continue,
            (false, None | Some(0 | 0o100000)) => {}
            _ => return Err(DecodeError::UnsupportedMemberKind(name)),
        }
        LimitExceeded::check(entry.size(), limits.max_member_bytes, "member bytes")?;
        LimitExceeded::add(
            &mut declared_total,
            entry.size(),
            limits.max_total_bytes,
            "total member bytes",
        )?;
        if members.contains_key(&name) {
            return Err(DecodeError::DuplicateMember(name));
        }
        members.insert(name, index);
    }
    Ok(members)
}

/// Reads member content under the decode limits, metering actual inflated
/// bytes rather than trusting declared sizes.
pub(super) struct MemberReader<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    limits: DecodeLimits,
    /// The compression methods members may use.
    methods: &'static [CompressionMethod],
    total: u64,
}

impl MemberReader<'_> {
    /// Reads one member. A member compressed with a method outside the
    /// allowed ones is unreadable, as one the ZIP reader cannot decompress
    /// is.
    pub(super) fn read(&mut self, index: usize, name: &str) -> Result<Vec<u8>, DecodeError> {
        let entry = self.zip.by_index(index).map_err(DecodeError::zip)?;
        let method = entry.compression();
        if !self.methods.contains(&method) {
            #[expect(
                deprecated,
                reason = "the ZIP reader reports an unsupported method by its number"
            )]
            let number = method.to_u16();
            return Err(DecodeError::UnreadableMember {
                name: name.to_owned(),
                source: ZipError::CompressionMethodNotSupported(number).into(),
            });
        }
        let limit = self
            .limits
            .max_member_bytes
            .min(self.limits.max_total_bytes - self.total);
        let mut data = Vec::with_capacity(entry.size().min(limit).min(1 << 20) as usize);
        entry
            .take(limit.saturating_add(1))
            .read_to_end(&mut data)
            .map_err(|source| DecodeError::UnreadableMember {
                name: name.to_owned(),
                source,
            })?;
        LimitExceeded::check(
            data.len() as u64,
            self.limits.max_member_bytes,
            "member bytes",
        )?;
        LimitExceeded::add(
            &mut self.total,
            data.len() as u64,
            self.limits.max_total_bytes,
            "total member bytes",
        )?;
        Ok(data)
    }

    pub(super) fn read_shared(
        &mut self,
        index: usize,
        name: &str,
    ) -> Result<SharedBytes, DecodeError> {
        self.read(index, name).map(SharedBytes::new)
    }
}

/// The raw member names recorded in the central directory. The ZIP reader
/// keeps only one member per raw name, so duplicates are detected here.
fn raw_member_names(archive: &[u8], start: u64) -> Vec<&[u8]> {
    let mut names = Vec::new();
    let mut at = usize::try_from(start).unwrap_or(usize::MAX);
    while let Some(header) = archive
        .get(at..at.saturating_add(46))
        .filter(|header| header.starts_with(b"PK\x01\x02"))
    {
        let field =
            |offset: usize| usize::from(u16::from_le_bytes([header[offset], header[offset + 1]]));
        let (name, extra, comment) = (field(28), field(30), field(32));
        let Some(raw) = archive.get(at + 46..at + 46 + name) else {
            break;
        };
        names.push(raw);
        at += 46 + name + extra + comment;
    }
    names
}

/// Writes a ZIP archive deterministically: members in the order they are
/// added, each with a fixed timestamp (1980-01-01), `0644` Unix permissions,
/// and one compression method; deflated members use level 6.
pub(super) struct Writer {
    zip: ZipWriter<Cursor<Vec<u8>>>,
    method: CompressionMethod,
}

impl Writer {
    pub(super) fn new(method: CompressionMethod) -> Self {
        Self {
            zip: ZipWriter::new(Cursor::new(Vec::new())),
            method,
        }
    }

    /// Adds a member.
    ///
    /// # Panics
    ///
    /// If `name` repeats an earlier member's or exceeds the ZIP name limit.
    /// Callers write only the names of a validated pack, which are unique
    /// and fit the limit.
    pub(super) fn add(&mut self, name: &str, data: &[u8]) {
        // Deflate may expand incompressible input; nine bits per byte plus
        // framing bounds the compressed size, and the stored size too.
        let bound = data.len() as u64 + (data.len() as u64).div_ceil(8) + 16;
        let level = (self.method == CompressionMethod::Deflated).then_some(6);
        let options = SimpleFileOptions::default()
            .compression_method(self.method)
            .compression_level(level)
            .last_modified_time(zip::DateTime::DEFAULT)
            .system(zip::System::Unix)
            .unix_permissions(0o644)
            .large_file(bound > zip::ZIP64_BYTES_THR);
        self.zip
            .start_file(name, options)
            .expect("member names are unique and short");
        self.zip
            .write_all(data)
            .expect("writing to memory cannot fail");
    }

    pub(super) fn finish(self) -> Vec<u8> {
        self.zip
            .finish()
            .expect("writing to memory cannot fail")
            .into_inner()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_refuses_a_method_outside_the_allowed_ones() {
        let mut writer = Writer::new(CompressionMethod::Deflated);
        writer.add("main.typ", b"= Report\n");
        let archive = writer.finish();

        let (members, mut reader) = open(
            &archive,
            DecodeLimits::default(),
            &[CompressionMethod::Stored],
        )
        .unwrap();
        let error = reader.read(members["main.typ"], "main.typ").unwrap_err();
        let DecodeError::UnreadableMember { name, source } = error else {
            panic!("{error:?}");
        };
        assert_eq!(name, "main.typ");
        assert_eq!(source.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(source.to_string(), "compression method not supported: 8");

        let (members, mut reader) = open(
            &archive,
            DecodeLimits::default(),
            &[CompressionMethod::Deflated],
        )
        .unwrap();
        assert_eq!(
            reader.read(members["main.typ"], "main.typ").unwrap(),
            b"= Report\n"
        );
    }
}
