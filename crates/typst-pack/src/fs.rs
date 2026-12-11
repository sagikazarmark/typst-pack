//! Packing project directories, resolving a pack's external requirements
//! from the host, and writing extractions and artifacts to the filesystem.
//!
//! The adapter reads and the core transforms: [`Packer`] reads the project,
//! the host's fonts, and the packages creation reports missing, and creation
//! and compilation run in the core over those bytes.
//!
//! Reading is bounded by [`ReadLimits`] and follows symbolic links only when
//! they resolve beneath the root being read, except in font directories, which
//! are host configuration. These checks are validation, not confinement
//! against a concurrent local peer that rewrites the tree while it is read.

mod fonts;
mod packages;
mod project;
mod walk;
mod write;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};

use typst::diag::SourceDiagnostic;
use typst::syntax::VirtualPath;
use typst::syntax::package::PackageSpec;

use self::fonts::{FontSource, Offered, read_fonts};
use self::packages::PackageDirs;
pub use self::packages::read_package;
pub use self::project::{IGNORE_FILE, read_project};
pub use self::write::{
    WriteError, WriteIssue, WritePolicy, write_archive, write_artifacts, write_extraction,
    write_file,
};
use crate::archive::{self, DecodeError, DecodeLimits};
use crate::compile::DocumentTime;
use crate::create::{self, Outcome};
use crate::pack::names_pack_path;
use crate::{
    Digest, LimitExceeded, Pack, PackError, PackIssue, ProjectSnapshot, ReadLimits, Sources, font,
    package,
};

/// A failed filesystem read, pack, or resolution.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A path could not be read or opened.
    #[error("cannot read `{}`", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// A symbolic link in a project or package leads outside its root.
    #[error("symbolic link `{}` resolves outside `{}`", path.display(), root.display())]
    EscapingSymlink { path: PathBuf, root: PathBuf },
    /// A symbolic link's target does not exist or cannot be resolved.
    #[error("broken symbolic link `{}`", path.display())]
    BrokenSymlink {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// A symbolic link leads back into a directory being read.
    #[error("symbolic link `{}` leads back to a directory it is inside of", path.display())]
    SymlinkCycle { path: PathBuf },
    /// An entry is a FIFO, socket, device, or other special file.
    #[error(
        "unsupported filesystem entry `{}`: only regular files and directories can be read",
        path.display()
    )]
    Unsupported { path: PathBuf },
    /// A project or package path is not UTF-8.
    #[error("path `{}` is not valid UTF-8", path.display())]
    NonUtf8Path { path: PathBuf },
    /// A read limit was exceeded.
    #[error("cannot read `{}`", path.display())]
    Limit {
        path: PathBuf,
        #[source]
        source: LimitExceeded,
    },
    /// The project's ignore file cannot be parsed.
    #[error("invalid `{}`: {message}", path.display())]
    InvalidIgnoreFile { path: PathBuf, message: String },
    /// A font file holds no readable face.
    #[error("`{}` is not a readable font", path.display())]
    InvalidFont { path: PathBuf },
    /// The files read do not form a valid project or package tree.
    #[error(transparent)]
    Invalid(#[from] PackError),
    /// A pack file's bytes are not a valid pack.
    #[error("cannot decode pack `{}`", path.display())]
    Decode {
        path: PathBuf,
        #[source]
        source: Box<DecodeError>,
    },
    /// The entrypoint is outside the project root.
    #[error("`{}` is outside the project root and cannot be packed", .0.display())]
    OutsideRoot(PathBuf),
    /// The entrypoint is a regular file the ignore file excludes.
    #[error("entrypoint `{0}` is excluded by the project's {IGNORE_FILE}")]
    EntrypointIgnored(String),
    /// A package a pack requires externally was found but cannot be read.
    #[error("failed to read {spec}")]
    Package {
        spec: PackageSpec,
        #[source]
        reason: package::ReadFailure,
    },
    /// Creation reported a package missing again after it was supplied.
    #[error("creation requested package {spec} again after it was supplied")]
    RepeatedPackage { spec: PackageSpec },
    /// Creation failed.
    #[error(transparent)]
    Create(Box<create::Error>),
}

/// Reads and decodes a pack file, refusing a file larger than
/// [`DecodeLimits::max_archive_bytes`] before reading it.
///
/// Failures name `path`: [`Error::Io`] when the file cannot be read,
/// [`Error::Limit`] when it is too large, and [`Error::Decode`] when its
/// bytes are not a valid pack.
pub fn read_archive(path: impl AsRef<Path>, limits: DecodeLimits) -> Result<Pack, Error> {
    let path = path.as_ref();
    let bytes = read_archive_bytes(path, limits.max_archive_bytes)?;
    archive::decode(&bytes, limits).map_err(|source| Error::Decode {
        path: path.to_owned(),
        source: Box::new(source),
    })
}

/// Reads an archive file whole, refusing a file larger than `max_bytes`
/// before reading it and one that grows past it while it is read.
///
/// Failures name `path`: [`Error::Io`] when the file cannot be read, and
/// [`Error::Limit`] on archive bytes when it is too large.
fn read_archive_bytes(path: &Path, max_bytes: u64) -> Result<Vec<u8>, Error> {
    let io = |source| Error::Io {
        path: path.to_owned(),
        source,
    };
    let limit = |source| Error::Limit {
        path: path.to_owned(),
        source,
    };
    let file = std::fs::File::open(path).map_err(io)?;
    let size = file.metadata().map_err(io)?.len();
    LimitExceeded::check(size, max_bytes, "archive bytes").map_err(limit)?;
    let mut bytes = Vec::with_capacity(size.min(max_bytes) as usize);
    // The file may have grown since its size was checked.
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(io)?;
    LimitExceeded::check(bytes.len() as u64, max_bytes, "archive bytes").map_err(limit)?;
    Ok(bytes)
}

/// The host's current local time as a document time, as Typst reads the
/// system clock.
///
/// Nothing in this crate reads the clock on its own: a [`Packer`], like every
/// request, uses the document time its options hold, and
/// [`DocumentTime::Absent`] by default. Capture the time once and use it for
/// what should agree on the date:
///
/// ```no_run
/// use typst_pack::fs;
///
/// let mut packer = fs::Packer::default();
/// packer.settings.options.document_time = fs::local_time();
/// ```
pub fn local_time() -> DocumentTime {
    let now = chrono::Local::now();
    DocumentTime::Local {
        seconds: now.timestamp(),
        utc_offset_seconds: now.offset().local_minus_utc(),
    }
}

/// Where the host keeps fonts and packages: what [`Packer::pack`] discovers
/// a project's dependencies in, and what [`resolve`](Self::resolve) supplies
/// a pack's external requirements from.
///
/// Fonts come from the system font directories, Typst's embedded fonts (with
/// the `embedded-fonts` feature), and [`font_paths`](Self::font_paths), in
/// that order. Font directories are scanned for the metadata Typst selects
/// fonts by; a font file is read only when a document uses it or a pack
/// requires it. Packages come from the local package directory, then the
/// package cache, then, only with `download_packages` (and the `egress`
/// feature), the Typst Universe registry.
///
/// Every field exists in every build; a field naming a capability the build
/// lacks has no effect.
#[derive(Clone, Debug)]
pub struct Host {
    /// Directories searched recursively for fonts.
    pub font_paths: Vec<PathBuf>,
    /// Whether the system font directories are searched.
    pub system_fonts: bool,
    /// Whether Typst's embedded fonts are offered. No effect without the
    /// `embedded-fonts` feature.
    pub typst_embedded_fonts: bool,
    /// The local package directory (`namespace/name/version` layout) instead
    /// of the system one.
    pub package_path: Option<PathBuf>,
    /// The package cache directory instead of the system one. It is read
    /// whether or not downloads are enabled, and receives downloads.
    pub package_cache_path: Option<PathBuf>,
    /// Whether packages found in no directory are downloaded from the Typst
    /// Universe registry. No effect without the `egress` feature.
    pub download_packages: bool,
    /// A PEM file of certificates trusted for downloads in addition to the
    /// bundled roots. No effect without the `egress` feature.
    pub certificate: Option<PathBuf>,
    /// Limits for reading each package tree or downloaded package archive
    /// (by default [`ReadLimits::PACKAGE`]).
    pub package_limits: ReadLimits,
    /// Limits shared by every font directory of one operation:
    /// `max_entries` bounds the font files scanned, `max_file_bytes` each
    /// font file, and `max_total_bytes` the fonts actually read. A font file
    /// over the per-file limit is skipped, the rest of a directory is skipped
    /// once the entry limit is reached, and a font that would pass the total
    /// is not read; all are reported as skipped fonts.
    pub font_limits: ReadLimits,
}

impl Default for Host {
    /// System and Typst fonts, the host's package directories without
    /// downloads, default [`ReadLimits`] for fonts, and
    /// [`ReadLimits::PACKAGE`] for packages.
    fn default() -> Self {
        Self {
            font_paths: Vec::new(),
            system_fonts: true,
            typst_embedded_fonts: true,
            package_path: None,
            package_cache_path: None,
            download_packages: false,
            certificate: None,
            package_limits: ReadLimits::PACKAGE,
            font_limits: ReadLimits::default(),
        }
    }
}

/// Creates packs from project directories, using a [`Host`]'s fonts and
/// packages.
///
/// A font container several sources offer is used once, and embedded when
/// any of them embeds it.
///
/// ```no_run
/// use typst_pack::fs;
///
/// # fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let packer = fs::Packer {
///     embed_fonts: true,
///     ..fs::Packer::default()
/// };
/// let packed = packer.pack("path/to/project", "main.typ")?;
/// for warning in &packed.warnings {
///     eprintln!("warning: {}", warning.message);
/// }
/// fs::write_archive("project.typk", &packed.pack, fs::WritePolicy::CreateNew)?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct Packer {
    /// Where fonts and packages are found.
    pub host: Host,
    /// Limits for reading the project directory.
    pub project_limits: ReadLimits,
    /// Whether created packs embed their packages (the default) or record
    /// them as external requirements.
    pub embed_packages: bool,
    /// Whether created packs embed the system and font-path fonts they use.
    pub embed_fonts: bool,
    /// Whether embedding also covers Typst's embedded fonts. No effect
    /// without the `embedded-fonts` feature.
    pub include_typst_embedded_fonts: bool,
    /// What discovery compiles and the metadata created packs record. The
    /// document time is [`DocumentTime::Absent`] unless set; see
    /// [`local_time`].
    pub settings: create::Settings,
}

impl Default for Packer {
    /// The default [`Host`], default [`ReadLimits`] for the project, embedded
    /// packages, external fonts, and default [`create::Settings`].
    fn default() -> Self {
        Self {
            host: Host::default(),
            project_limits: ReadLimits::default(),
            embed_packages: true,
            embed_fonts: false,
            include_typst_embedded_fonts: false,
            settings: create::Settings::default(),
        }
    }
}

/// A pack created from a project directory.
#[derive(Debug)]
#[non_exhaustive]
pub struct Packed {
    /// The pack.
    pub pack: Pack,
    /// Warnings of the discovery compiles.
    pub warnings: Vec<SourceDiagnostic>,
    /// The sources of the base discovery compile, as
    /// [`create::Created::sources`]; project files are named relative to the
    /// current directory.
    pub sources: Sources,
    /// Font files and directories that could not be read and were left out.
    pub skipped_fonts: Vec<Error>,
}

/// The external requirements of a pack found on the filesystem, ready for
/// [`compile::Request::packages`](crate::compile::Request::packages) and
/// [`compile::Request::fonts`](crate::compile::Request::fonts).
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Resolved {
    /// The trees of the external packages found.
    pub packages: Vec<(PackageSpec, package::Tree)>,
    /// The external font containers found.
    pub fonts: Vec<font::Container>,
    /// The directory each package was read from, for dependency reporting.
    pub package_dirs: HashMap<PackageSpec, PathBuf>,
    /// Font files and directories that could not be read and were left out.
    pub skipped_fonts: Vec<Error>,
}

impl Packer {
    /// Creates a pack of the project beneath `root` whose entrypoint is
    /// `entrypoint`, absolute or relative to `root`.
    ///
    /// Every eligible file beneath the root is packed. Creation runs until it
    /// issues a pack: each package it reports missing is read from the
    /// package directories (or downloaded), and a package that cannot be read
    /// is recorded so the compile fails at the import that needs it.
    pub fn pack(
        &self,
        root: impl AsRef<Path>,
        entrypoint: impl AsRef<Path>,
    ) -> Result<Packed, Error> {
        let canonical = |path: &Path| {
            path.canonicalize().map_err(|source| Error::Io {
                path: path.to_owned(),
                source,
            })
        };
        let root = canonical(root.as_ref())?;
        let host_entrypoint = canonical(&root.join(entrypoint))?;
        let entrypoint = VirtualPath::virtualize(&root, &host_entrypoint)
            .map_err(|_| Error::OutsideRoot(host_entrypoint.clone()))?;
        let entrypoint = entrypoint.get_without_slash();
        let project =
            read_project(&root, entrypoint, self.project_limits).map_err(|error| match &error {
                // A regular file that is not a pack is missing only because
                // the ignore file excludes it.
                Error::Invalid(invalid)
                    if host_entrypoint.is_file()
                        && !names_pack_path(entrypoint)
                        && invalid
                            .issues
                            .iter()
                            .any(|issue| matches!(issue, PackIssue::MissingEntrypoint { .. })) =>
                {
                    Error::EntrypointIgnored(entrypoint.to_owned())
                }
                _ => error,
            })?;

        match self.pack_project(project) {
            Ok(packed) => Ok(Packed {
                sources: packed.sources.with_root(root),
                ..packed
            }),
            Err(Error::Create(error)) => Err(Error::Create(Box::new(match *error {
                create::Error::Failed {
                    errors,
                    warnings,
                    sources,
                } => create::Error::Failed {
                    errors,
                    warnings,
                    sources: sources.with_root(root),
                },
                error => error,
            }))),
            Err(error) => Err(error),
        }
    }

    /// Creates a pack of a project already read, using the host's fonts and
    /// packages as [`pack`](Self::pack) does.
    ///
    /// The sources, of the result and of a failed creation, are not rooted:
    /// they name project files by their project paths.
    // Public once a second project format, such as a project archive, needs
    // to pack the snapshot it decodes.
    pub(crate) fn pack_project(&self, project: ProjectSnapshot) -> Result<Packed, Error> {
        let sources = self.host.font_sources(
            self.embed_fonts,
            Some(self.embed_fonts && self.include_typst_embedded_fonts),
        );
        let (fonts, skipped_fonts) = read_fonts(sources, self.host.font_limits)?;
        let mut request = create::Request::new(project);
        request.fonts = unique_fonts(fonts);
        request.settings = self.settings.clone();
        let packages = self.host.package_dirs();
        let mut attempted = BTreeSet::new();
        loop {
            let created = create::create(&request).map_err(|error| Error::Create(Box::new(error)));
            let missing = match created? {
                Outcome::Created(created) => {
                    return Ok(Packed {
                        pack: created.pack,
                        warnings: created.warnings,
                        sources: created.sources,
                        skipped_fonts: skipped_fonts.finish(),
                    });
                }
                Outcome::MissingPackages(missing) => missing,
            };
            for spec in missing {
                // Creation reports neither supplied nor failed packages, so a
                // repeat would loop forever.
                if !attempted.insert(spec.to_string()) {
                    return Err(Error::RepeatedPackage { spec });
                }
                let read = packages.read(&spec).and_then(|found| {
                    request
                        .packages
                        .insert(spec.clone(), found.tree, self.embed_packages)
                        .map_err(|error| package::ReadFailure::Other(Some(error.to_string())))
                });
                if let Err(failure) = read {
                    request.package_failures.insert(spec, failure);
                }
            }
        }
    }
}

impl Host {
    /// Reads the packages and font containers a pack requires externally.
    ///
    /// A package found nowhere and a font container no font source holds are
    /// left out, for [`compile()`](crate::compile()) to report as
    /// unfulfilled. A package that is found but cannot be read is an error.
    ///
    /// Typst's embedded fonts are matched first. Font directories are scanned
    /// only for containers still missing, [`font_paths`](Self::font_paths)
    /// before the system directories, and only the font files that have a
    /// face of a family the pack records for a missing container are read;
    /// every other font file is read only if a container is still missing
    /// after that.
    ///
    /// ```no_run
    /// use typst_pack::archive::DecodeLimits;
    /// use typst_pack::compile::{self, Output, OutputFormat, Request};
    /// use typst_pack::fs;
    ///
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let pack = fs::read_archive("project.typk", DecodeLimits::default())?;
    /// let resolved = fs::Host::default().resolve(&pack)?;
    ///
    /// let mut request = Request::new(pack, Output::new(OutputFormat::Pdf));
    /// request.packages = resolved.packages;
    /// request.fonts = resolved.fonts;
    /// let compiled = compile::compile(&request)?;
    /// fs::write_file("project.pdf", &compiled.artifacts[0].bytes, fs::WritePolicy::CreateNew)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn resolve(&self, pack: &Pack) -> Result<Resolved, Error> {
        let mut resolved = Resolved::default();
        let packages = self.package_dirs();
        for requirement in pack.package_requirements().iter().filter(|r| !r.embedded) {
            match packages.read(&requirement.spec) {
                Ok(found) => {
                    if let Some(root) = found.root {
                        resolved.package_dirs.insert(requirement.spec.clone(), root);
                    }
                    resolved
                        .packages
                        .push((requirement.spec.clone(), found.tree));
                }
                Err(package::ReadFailure::NotFound) => {}
                Err(reason) => {
                    return Err(Error::Package {
                        spec: requirement.spec.clone(),
                        reason,
                    });
                }
            }
        }
        let external = pack.font_requirements().iter();
        let external = external.filter(|requirement| !requirement.embedded);
        let mut required = external
            .clone()
            .map(|requirement| requirement.digest)
            .collect::<BTreeSet<_>>();
        // Typst's own fonts need no directory scan.
        #[cfg(feature = "embedded-fonts")]
        if self.typst_embedded_fonts {
            for container in font::embedded() {
                if required.remove(&container.digest()) {
                    resolved.fonts.push(container);
                }
            }
        }
        if !required.is_empty() {
            // Explicit font paths first, so the shared limits never starve
            // them; matching by digest does not depend on the order.
            let mut sources = self.font_sources(false, None);
            sources.sort_by_key(|source| !matches!(source, FontSource::Directory { .. }));
            let (offered, skipped) = read_fonts(sources, self.font_limits)?;
            // The families a missing container's faces are recorded with. A
            // manifest's faces are informational, so they only order the
            // search: files they name first, then every other file.
            let families = external
                .filter(|requirement| required.contains(&requirement.digest))
                .flat_map(|requirement| &requirement.faces)
                .map(|face| face.family.as_str())
                .filter(|family| !family.is_empty())
                .collect::<BTreeSet<_>>();
            let named = |offered: &&Offered| {
                let offers = offered.entry.families();
                offers.iter().any(|family| families.contains(family))
            };
            let likely = offered.iter().filter(named);
            let others = offered.iter().filter(|offered| !named(offered));
            for offered in likely.chain(others) {
                if required.is_empty() {
                    break;
                }
                if let Some(container) = offered.entry.container()
                    && required.remove(&container.digest())
                {
                    resolved.fonts.push(container.clone());
                }
            }
            resolved.skipped_fonts = skipped.finish();
        }
        Ok(resolved)
    }

    fn package_dirs(&self) -> PackageDirs {
        PackageDirs::new(
            self.package_path.as_deref(),
            self.package_cache_path.as_deref(),
            #[cfg(feature = "egress")]
            self.download_packages
                .then(|| packages::Registry::new(self.certificate.clone())),
            self.package_limits,
        )
    }

    /// The configured font sources; Typst's embedded fonts join with the
    /// disposition `typst` when it is `Some`.
    fn font_sources(&self, embed: bool, typst: Option<bool>) -> Vec<FontSource> {
        let mut sources = Vec::new();
        if self.system_fonts {
            sources.push(FontSource::System { embedded: embed });
        }
        #[cfg(feature = "embedded-fonts")]
        if let Some(embedded) = typst.filter(|_| self.typst_embedded_fonts) {
            sources.push(FontSource::Typst { embedded });
        }
        #[cfg(not(feature = "embedded-fonts"))]
        let _ = typst;
        sources.extend(self.font_paths.iter().map(|path| FontSource::Directory {
            path: path.clone(),
            embedded: embed,
        }));
        sources
    }
}

/// Keeps the first entry of each container, embedded when any entry for it
/// is, so creation never sees one container twice.
///
/// Nothing is loaded to tell: a scanned font file repeats an earlier file
/// with the same canonical path, and its bytes are hashed, kept by nothing
/// and charged to no limit, only when it has exactly the size of a container
/// already in memory (one of Typst's embedded fonts), which a file of
/// another size cannot equal.
fn unique_fonts(offered: Vec<Offered>) -> Vec<font::Entry> {
    let held = offered.iter().filter(|offered| offered.file.is_none());
    let sizes = held
        .filter_map(|offered| Some(offered.entry.container()?.data().len() as u64))
        .collect::<BTreeSet<_>>();
    // The digest of a file of `size` bytes, unless it changed since the scan.
    let hashed = |path: &Path, size: u64| {
        let mut bytes = Vec::new();
        let file = std::fs::File::open(path).ok()?;
        file.take(size.saturating_add(1))
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() as u64 == size).then(|| Digest::of(&bytes))
    };
    let mut paths = HashMap::<PathBuf, usize>::new();
    let mut digests = BTreeMap::<Digest, usize>::new();
    let mut unique = Vec::<font::Entry>::with_capacity(offered.len());
    for Offered { entry, file } in offered {
        let by_path = file.as_ref().and_then(|(path, _)| paths.get(path)).copied();
        let digest = match &file {
            _ if by_path.is_some() => None,
            Some((path, size)) if sizes.contains(size) => hashed(path, *size),
            Some(_) => None,
            None => entry.container().map(font::Container::digest),
        };
        let by_digest = digest.and_then(|digest| digests.get(&digest).copied());
        match by_path.or(by_digest) {
            Some(position) => unique[position].embedded |= entry.embedded,
            None => {
                paths.extend(file.map(|(path, _)| (path, unique.len())));
                digests.extend(digest.map(|digest| (digest, unique.len())));
                unique.push(entry);
            }
        }
    }
    unique
}
