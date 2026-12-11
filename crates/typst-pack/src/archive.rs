//! The pack archive: a ZIP file holding a `typst-pack.toml` manifest and the
//! pack's content.
//!
//! See the
//! [pack format](https://github.com/sagikazarmark/typst-pack/blob/main/docs/reference/pack-format.md)
//! for the layout and verification rules.

mod container;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};

use zip::CompressionMethod;
use zip::result::ZipError;

use crate::font::Face;
use crate::layout::{
    PROJECT_PREFIX, font_member_digest, font_member_name, package_member_prefix,
    split_package_member,
};
pub use crate::manifest::FORMAT_VERSION;
use crate::manifest::{
    self, FaceEntry, FileEntry, FontEntry, MANIFEST_PATH, Manifest, PackageEntry,
};
use crate::pack::{FontInput, GENERATOR, PackInput, PackageContent, PackageInput, Producer};
use crate::payload::SharedBytes;
use crate::{Digest, LimitExceeded, Pack, PackError};

/// The compression methods a pack archive's members may use: the ones this
/// crate's ZIP reader is built to decompress.
const COMPRESSION_METHODS: &[CompressionMethod] =
    &[CompressionMethod::Stored, CompressionMethod::Deflated];

/// Encodes a pack as archive bytes, recording this crate as the generator.
///
/// The recorded Typst version is the pack's own
/// ([`Pack::typst_version`]), so re-encoding a decoded pack keeps the Typst
/// version it was created with, or records none if it had none. A pack built
/// by this crate records the embedded Typst version.
///
/// The output is deterministic for a given build: members are written in a
/// fixed order with a fixed timestamp (1980-01-01), permissions, and
/// compression level.
pub fn encode(pack: &Pack) -> Vec<u8> {
    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        typst_version: pack.typst_version().unwrap_or_default().to_owned(),
        generator: GENERATOR.to_owned(),
        entrypoint: pack.entrypoint().to_owned(),
        files: pack
            .file_digests()
            .map(|(path, digest)| FileEntry {
                path: path.to_owned(),
                digest,
            })
            .collect(),
        packages: pack
            .package_requirements()
            .iter()
            .map(|requirement| PackageEntry {
                spec: requirement.spec.clone(),
                digest: requirement.digest,
                embedded: requirement.embedded,
            })
            .collect(),
        fonts: pack
            .font_requirements()
            .iter()
            .map(|requirement| FontEntry {
                digest: requirement.digest,
                embedded: requirement.embedded,
                faces: requirement.faces.iter().map(FaceEntry::from).collect(),
            })
            .collect(),
        metadata: pack.metadata().cloned(),
    };

    // Pack validation keeps every member name within the ZIP limit.
    let mut zip = container::Writer::new(CompressionMethod::Deflated);
    zip.add(MANIFEST_PATH, manifest.to_toml().as_bytes());
    for (path, data) in pack.files() {
        zip.add(&format!("{PROJECT_PREFIX}{path}"), data);
    }
    for (spec, tree) in pack.packages() {
        let prefix = package_member_prefix(spec);
        for (path, data) in tree.files() {
            zip.add(&format!("{prefix}{path}"), data);
        }
    }
    for requirement in pack.font_requirements() {
        if let Some(data) = pack.font_data(&requirement.digest) {
            zip.add(&font_member_name(&requirement.digest, data), data);
        }
    }
    zip.finish()
}

/// Encodes a pack and writes it to a stream, then flushes the stream.
pub fn write(mut writer: impl Write, pack: &Pack) -> io::Result<()> {
    writer.write_all(&encode(pack))?;
    writer.flush()
}

/// Ceilings for decoding an untrusted pack archive.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct DecodeLimits {
    /// Maximum size of the archive itself.
    pub max_archive_bytes: u64,
    /// Maximum number of archive members.
    pub max_members: u64,
    /// Maximum decompressed size of one member.
    pub max_member_bytes: u64,
    /// Maximum combined decompressed size of all members.
    pub max_total_bytes: u64,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_archive_bytes: 512 * 1024 * 1024,
            max_members: 100_000,
            max_member_bytes: 256 * 1024 * 1024,
            max_total_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

/// Archive bytes that could not be read or decoded into a pack.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DecodeError {
    /// The archive could not be read from its stream.
    #[error("failed to read pack archive bytes")]
    Io(#[from] io::Error),
    /// A decode limit was exceeded.
    #[error(transparent)]
    Limit(#[from] LimitExceeded),
    /// The bytes are not a valid ZIP archive. The ZIP reader's own error is
    /// the source.
    #[error("not a valid ZIP archive")]
    Zip(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// A member could not be decompressed.
    #[error("archive member {name:?} could not be read")]
    UnreadableMember {
        name: String,
        #[source]
        source: io::Error,
    },
    /// A member name is not a canonical, safe relative path.
    #[error("archive member {0:?} has an unsafe name")]
    UnsafeMemberName(String),
    /// Two members share one name.
    #[error("archive member {0:?} appears more than once")]
    DuplicateMember(String),
    /// A member is a link or another special entry.
    #[error("archive member {0:?} is not a regular file or directory")]
    UnsupportedMemberKind(String),
    /// The archive holds no manifest.
    #[error("the archive contains no {MANIFEST_PATH} manifest (is this a Typst Pack?)")]
    MissingManifest,
    /// The manifest is not UTF-8.
    #[error("the {MANIFEST_PATH} manifest is not valid UTF-8")]
    ManifestNotUtf8,
    /// The manifest is not valid TOML of the expected shape. The TOML
    /// parser's own error is the source.
    #[error("failed to parse the {MANIFEST_PATH} manifest")]
    InvalidManifest(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The manifest admits more than one reading of the archive: a path
    /// that is not canonical, or a path, package, or font container declared
    /// twice.
    #[error("the {MANIFEST_PATH} manifest is ambiguous: {0}")]
    AmbiguousManifest(String),
    /// The manifest declares no format version.
    #[error("the {MANIFEST_PATH} manifest has no integer `format-version`")]
    MissingFormatVersion,
    /// The manifest declares a format version this reader does not implement.
    #[error("unsupported pack format version {0} (this reader supports version {FORMAT_VERSION})")]
    UnsupportedVersion(i64),
    /// A member is not declared by the manifest.
    #[error("archive member {0:?} is not declared by the manifest")]
    UndeclaredMember(String),
    /// A declared file, package, or font is missing.
    #[error("{0} is declared by the manifest but missing from the archive")]
    MissingMember(String),
    /// Content does not match the digest the manifest declares.
    #[error("{name} does not match its declared digest {declared} (actual {actual})")]
    DigestMismatch {
        name: String,
        declared: Digest,
        actual: Digest,
    },
    /// The content does not form a valid pack.
    #[error(transparent)]
    InvalidPack(#[from] PackError),
}

impl DecodeError {
    fn zip(error: ZipError) -> Self {
        Self::Zip(Box::new(error))
    }

    pub(crate) fn manifest(error: toml::de::Error) -> Self {
        Self::InvalidManifest(Box::new(error))
    }
}

/// Reads and decodes a pack from a stream, reading at most
/// [`DecodeLimits::max_archive_bytes`].
pub fn read(reader: impl Read, limits: DecodeLimits) -> Result<Pack, DecodeError> {
    let mut archive = Vec::new();
    reader
        .take(limits.max_archive_bytes.saturating_add(1))
        .read_to_end(&mut archive)?;
    decode(&archive, limits)
}

/// Decodes archive bytes into a pack, verifying every member against the
/// digest the manifest declares for it.
pub fn decode(archive: &[u8], limits: DecodeLimits) -> Result<Pack, DecodeError> {
    let (mut members, mut reader) = container::open(archive, limits, COMPRESSION_METHODS)?;
    let manifest_index = members
        .remove(MANIFEST_PATH)
        .ok_or(DecodeError::MissingManifest)?;
    // Every format version but this crate's is refused before any other key
    // is interpreted.
    let manifest = match manifest::read_version(&reader.read(manifest_index, MANIFEST_PATH)?)? {
        (FORMAT_VERSION, table) => Manifest::parse(table)?,
        (version, _) => return Err(DecodeError::UnsupportedVersion(version)),
    };

    let declared_files = manifest
        .files
        .iter()
        .map(|entry| entry.path.as_str())
        .collect::<BTreeSet<_>>();
    let embedded_packages = manifest
        .packages
        .iter()
        .filter(|entry| entry.embedded)
        .map(|entry| (package_member_prefix(&entry.spec), entry))
        .collect::<BTreeMap<_, _>>();
    let embedded_fonts = manifest
        .fonts
        .iter()
        .filter(|entry| entry.embedded)
        .map(|entry| entry.digest)
        .collect::<BTreeSet<_>>();

    let mut files = Vec::new();
    let mut package_files = BTreeMap::<String, Vec<(String, SharedBytes)>>::new();
    let mut font_data = BTreeMap::new();
    for (name, index) in members {
        if let Some(path) = name
            .strip_prefix(PROJECT_PREFIX)
            .filter(|path| declared_files.contains(path))
        {
            files.push((path.to_owned(), reader.read_shared(index, &name)?));
        } else if let Some((prefix, path)) = split_package_member(&name)
            .filter(|(prefix, _)| embedded_packages.contains_key(*prefix))
        {
            let data = reader.read_shared(index, &name)?;
            package_files
                .entry(prefix.to_owned())
                .or_default()
                .push((path.to_owned(), data));
        } else if let Some(digest) =
            font_member_digest(&name).filter(|digest| embedded_fonts.contains(digest))
        {
            if font_data.contains_key(&digest) {
                return Err(DecodeError::DuplicateMember(name));
            }
            let data = reader.read_shared(index, &name)?;
            // The name follows from the content, so a container has exactly
            // one name.
            if font_member_name(&digest, &data) != name {
                return Err(DecodeError::UndeclaredMember(name));
            }
            font_data.insert(digest, data);
        } else {
            return Err(DecodeError::UndeclaredMember(name));
        }
    }

    let present = files
        .iter()
        .map(|(path, _)| path.as_str())
        .collect::<BTreeSet<_>>();
    if let Some(path) = declared_files.difference(&present).next() {
        return Err(DecodeError::MissingMember(format!("project file {path:?}")));
    }
    let packages = manifest
        .packages
        .iter()
        .map(|entry| {
            let content = if entry.embedded {
                PackageContent::Files {
                    files: package_files
                        .remove(&package_member_prefix(&entry.spec))
                        .ok_or_else(|| {
                            DecodeError::MissingMember(format!("package {}", entry.spec))
                        })?,
                    embedded: true,
                }
            } else {
                PackageContent::Declared(entry.digest)
            };
            Ok(PackageInput {
                spec: entry.spec.clone(),
                content,
            })
        })
        .collect::<Result<_, DecodeError>>()?;
    let fonts = manifest
        .fonts
        .iter()
        .map(|entry| {
            Ok(if entry.embedded {
                FontInput::Bytes {
                    data: font_data.remove(&entry.digest).ok_or_else(|| {
                        DecodeError::MissingMember(format!("font container {}", entry.digest))
                    })?,
                    embedded: true,
                }
            } else {
                FontInput::Declared {
                    digest: entry.digest,
                    faces: entry.faces.iter().map(Face::from).collect(),
                }
            })
        })
        .collect::<Result<_, DecodeError>>()?;

    let recorded = |value: &str| (!value.is_empty()).then(|| value.to_owned());
    let pack = Pack::construct(PackInput {
        entrypoint: manifest.entrypoint.clone(),
        metadata: manifest.metadata.clone(),
        producer: Producer {
            typst_version: recorded(&manifest.typst_version),
            generator: recorded(&manifest.generator),
        },
        files,
        packages,
        fonts,
    })?;
    verify_digests(&pack, &manifest)?;
    Ok(pack)
}

/// Compares the digests derived from the decoded content with the declared
/// ones.
fn verify_digests(pack: &Pack, manifest: &Manifest) -> Result<(), DecodeError> {
    let mismatch = |name: String, declared: Digest, actual: Digest| {
        (declared != actual).then_some(DecodeError::DigestMismatch {
            name,
            declared,
            actual,
        })
    };
    let declared_files = manifest
        .files
        .iter()
        .map(|entry| (entry.path.as_str(), entry.digest))
        .collect::<BTreeMap<_, _>>();
    let files = pack.file_digests().filter_map(|(path, actual)| {
        mismatch(
            format!("project file {path:?}"),
            declared_files[path],
            actual,
        )
    });
    let mut declared_packages = manifest.packages.clone();
    declared_packages.sort_by_cached_key(|entry| entry.spec.to_string());
    let packages = declared_packages
        .iter()
        .zip(pack.package_requirements())
        .filter_map(|(declared, actual)| {
            mismatch(
                format!("package {}", declared.spec),
                declared.digest,
                actual.digest,
            )
        });
    let fonts = manifest
        .fonts
        .iter()
        .zip(pack.font_requirements())
        .filter_map(|(declared, actual)| {
            mismatch(
                format!("font container {}", declared.digest),
                declared.digest,
                actual.digest,
            )
        });
    match files.chain(packages).chain(fonts).next() {
        Some(error) => Err(error),
        None => Ok(()),
    }
}
