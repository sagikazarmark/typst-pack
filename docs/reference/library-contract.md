# Library contract

This page collects guarantees that are useful when integrating the Rust library.
The [library guide](../../crates/typst-pack/docs/library.md) shows how to use it.

## Typst

The crate embeds one exact Typst release, `typst_pack::TYPST_VERSION`, and
Typst's types are part of its API: package specifications, source
diagnostics, features, datetimes, bytes, PDF standards, and the `World` that
`Sources` implements. They are re-exported as `typst_pack::typst` and
`typst_pack::typst_pdf` (and `typst_pack::typst_kit` with the `diagnostics`
feature), so a caller names them without a Typst dependency of its own, which
would have to resolve to the same exact release. Upgrading the embedded Typst
changes those types and every compilation identity, so it is a breaking
release of this crate.

## Pack and identities

A `Pack` is valid only when its entrypoint, project paths, packages, and font
containers agree. The builder and archive decoding validate every part;
creation reuses the validation the `ProjectSnapshot` already passed and
validates the dependencies it adds the same way.

`Pack::with_project` replaces the entrypoint and all project files with a
validated `ProjectSnapshot`. It keeps the producer, metadata, embedded trees
and font bytes, and exact requirements (including font order and face
descriptors). No external bytes are needed. Retained requirements can be
unused or incomplete after an edit; only `create` runs discovery.
`Pack::with_metadata` replaces or removes metadata independently.

Every identity is a SHA-256 `Digest` over a documented preimage (see the
[pack format](pack-format.md#digests)). The pack identity covers the entrypoint, project paths and bytes,
each package's tree digest and whether it is embedded, and each font container's
digest and whether it is embedded, in font book order. Metadata, informational
manifest fields, archive compression and member order, storage locations, and
host configuration do not contribute.

Font requirements are whole containers: compilation exposes every face and
glyph of every required container to Typst, so other text set in a required
font renders with it. Text that needs a font file no discovery compile loaded
has only the pack's fonts to fall back to, so it may render differently than in
Typst with the creator's fonts (for example as missing glyphs); add a variant
whose inputs reach such text. External containers are matched by exact digest,
and fulfillment failures name the families the pack expects.

A compilation identity covers the pack identity, the normalized output and
its controls, the `sys.inputs` strings and byte digests, document time,
features, the digests of the externally supplied packages and font containers
the pack requires, the running `typst_pack::TYPST_VERSION`, and a compilation
behavior revision. Its [preimage](pack-format.md#compilation-identity) excludes
the archive producer, crate release, crate features, build target, build
profile, limits, and export workers.

Use this identity as a cache key for compilation, not a checksum of artifact
bytes. A release-only version bump preserves the key. A change that can affect
the result for the same engine, pack and request requires a revision bump.
The switch to v2 compilation keys invalidates v1 cache entries once; pack
identities and `.typk` archives need no migration.

## Creation and fulfillment

`create` reads one `create::Request`: a validated `ProjectSnapshot`, a
`package::Catalog` and a list of `font::Entry` values that each say whether
the dependency is embedded or external, failed package reads, and the
`create::Settings` the adapters carry too: the discovery target, options
(inputs, document time, features), input variants, and metadata. It does no
I/O of its own, uses no network, and consults no wall clock. A `font::Entry`
holds its container or, built with `font::Entry::lazy`, the faces' selection
metadata and a loader: creation offers every face to Typst and calls the
loader, at most once, only for a container a discovery compile sets text in,
so a host can offer every font it has without reading them. A pack holds
containers, so creation never selects by a listing that proved wrong: when a
loader returns nothing, the entry counts as never offered, and when the
container has other faces than the listed ones, it is offered by its own; in
both cases the discovery compiles are repeated, and the pack is the one that
creation over the corrected entries issues. It compiles the base options and then
each variant with its inputs replacing or adding to the base inputs; the
packages and font containers any of those compiles used become requirements.
Project membership comes only from the snapshot, which the pack carries without
validating it again. The HTML target enables Typst's HTML feature itself.

Creation may return `create::Outcome::MissingPackages`. This is a normal
resumable state: add exact trees to the package catalog (or record a failed
read) and invoke the stateless operation again; a package any variant reached
is reported. A creation whose compiles succeeded returns the pack, the warnings
of all of them without repeats, and the `Sources` of the base compile, which
resolve the spans of every compile's warnings. A failed variant
compile's errors carry a hint naming the variant's inputs. A container supplied
at several font positions becomes one requirement with the disposition of the
first position used. `fs::Packer::pack`
and `opendal::Packer::pack` own the source-specific reading and retry loop;
both take where the project is and its entrypoint, and carry the same
`create::Settings`.

Compilation receives external dependencies as `compile::Request::packages`
(trees under their specifications) and `compile::Request::fonts` (containers).
Each external requirement uses the supplied tree or container whose digest
matches; others are ignored and never reach Typst. A requirement with no
match, or whose specification was supplied only with other bytes, is a
`compile::Error::Unfulfilled` naming the package specification or the font
families. `fs::Host::resolve` finds them in the configured package
directories and font sources.

## Environment independence

Once a `compile::Request` is fixed, compilation does not fall back to ambient
project files, package caches, fonts, environment variables, wall-clock time, or
the network. `DocumentTime`, `sys.inputs`, features, and output controls are
explicit request values. Without a requested offset, `datetime.today()` reads a
`DocumentTime::UnixTimestamp` in UTC (as Typst's `--creation-timestamp`) and a
`DocumentTime::Local` at the UTC offset it carries (as Typst's system clock;
`fs::local_time` captures it, and the CLI uses it when no timestamp is
given); a requested offset shifts either instant. No request, packer, or
`Default` reads the clock: the document time is `DocumentTime::Absent` until
the caller sets it. `DocumentTime::Fixed` is reduced to its date and must have one. A
project file of the pack never changes between
compilations; per-recipient data is an input instead. `Input::Str` values
appear in `sys.inputs` as Typst strings and `Input::Bytes` values as Typst
`bytes`, which `image`, the data loaders, and `str` accept directly; cloning a
request shares input bytes. Inputs do not add project paths or change package
or font requirements.

## Limits

Operations over caller-controlled values need no read limits;
`compile::Request::limits` bounds compiled output with `compile::Limits`
(pages, artifacts, pixels, and bytes), and an exceeded one is
`compile::Error::Limit`. Operations that cross a byte trust boundary take
explicit limits: `archive::DecodeLimits` for archive reading and decoding,
and `ReadLimits` for package archive expansion, filesystem source reading, and
OpenDAL reads. Every limits type is a plain struct with public fields and a
`Default`; an exceeded limit is a `LimitExceeded` naming the resource and the
limit. Limits bound documented retained or generated resources, not process
RSS, allocator overhead, compiler internals, elapsed time, or aggregate
concurrency between independent operations.

## Filesystem adapter

`fs::Host` names where the host keeps fonts and packages; `fs::Packer` holds
one, with the creation policy and `create::Settings`, and `fs::Host::resolve`
uses the same one for a pack's external requirements.

Project, package, and font readers share one bounded walker. It lists each
directory through the handle of its parent and takes `ReadLimits` (entries,
per-file bytes, total bytes; `ReadLimits::default()` is the default for
projects and fonts, and the tighter `ReadLimits::PACKAGE`, 256 MiB in total, for
each package tree or downloaded package archive); an exceeded limit is a
`LimitExceeded` naming the resource. Only selected entries count: files the ignore policy excludes,
or that are not fonts in a font directory, count toward no limit. Reading,
packing, and resolving report one error type, `fs::Error`.

Projects and packages follow symbolic links whose targets resolve beneath the
root, including directory links, and refuse a link resolving outside it with
an error naming the link. A link that leads back into a directory on the
current descent is refused as a cycle, and a link whose target is missing is
a `BrokenSymlink` error. FIFOs, sockets, and devices are refused.
The root itself may be a link, as `@local` development packages commonly are.
Package trees leave out entries named `.git`, `.hg`, or `.svn`, directories
and files (such as a submodule's `.git` link) alike, as Typst Universe bundles
do, so a version-controlled `@local` package reads as the
same tree whatever its repository state.
Project membership comes from the root `.typkignore` policy, applied with
gitignore semantics before any refusal, so an excluded entry is never examined;
nested policy files are ordinary project files.

Font directories are host configuration, and they are scanned rather than
read. Each font file is memory-mapped for the metadata Typst selects fonts
by, as Typst's own font scan does, and offered to creation as a lazy
`font::Entry`; its bytes are read, and its digest computed, only when a
discovery compile sets text in it or a pack requires it. The cost of packing
therefore follows the number of fonts installed, and the memory held follows
the fonts a document uses. The font `ReadLimits` are shared by every font
directory of one operation: `max_entries` bounds the font files scanned,
`max_file_bytes` each font file, and `max_total_bytes` the fonts actually
read.

Links are followed wherever they
lead, only files with a font extension are considered, and an unreadable
directory or file, an unsupported entry, a file over the per-file limit, or an
unparseable font is skipped and reported in `fs::Packed::skipped_fonts` (or
`fs::Resolved::skipped_fonts`) instead of failing the scan. A directory that
reaches the entry limit has the rest of it skipped, and a font that cannot be
read when it is needed, or that would pass the total byte limit, counts as
never offered, and discovery is repeated without it; both are reported the
same way. Only an
explicitly configured font path that cannot be opened
fails the scan. A container several sources offer is passed to creation once,
embedded when any of those sources embeds it: a font file is the same
container as an earlier one with the same canonical path, and its bytes are
hashed and compared when it has exactly the size of one of Typst's embedded
fonts, which loads nothing and counts toward no limit. Two different files
with equal bytes are otherwise two entries, and
creation uses the first one a compile selects. Resolving takes Typst's
embedded fonts first and scans font directories only for containers still
missing, the configured font paths before the system directories. It reads
the font files that have a face of a family the pack records for a missing
container first, and every other font file only while a container is still
missing, so the faces a manifest records stay informational. The CLI prints
skipped fonts as warnings
when `create` succeeds, and on `compile` when a required font is missing.

These checks are validation, not confinement. The adapter uses the process's
ambient authority and claims nothing against a filesystem peer acting between
operations. One assembly's read values are each exact as observed by their
source adapter; the adapter does not establish that they coexisted at a single
instant.

## Writes and recovery

Write policy is explicit. Filesystem writes take `fs::WritePolicy::CreateNew`
(fail when a target exists) or `fs::WritePolicy::Overwrite` (replace or create).
Each file is written to a temporary sibling and then committed: `Overwrite`
renames it over the target, so readers see the old or the new content, and on
Unix the replaced file's permissions carry over except setuid and setgid;
`CreateNew` hard-links it,
which fails on an existing target. When the link fails for any other reason
(FAT and exFAT have no hard links), the temporary file is removed first and the
target is created exclusively and written, which is safe because an exclusive
create never replaces an existing entry; an interrupted write can then leave a
partial file, and later files of the same call skip the temporary file. The
temporary file is removed on every path, and a failed cleanup after a
successful commit is not an error. Nothing is flushed to stable storage, so
there is no crash-durability claim.

`Overwrite` differs from Typst's in-place write in two cases. A read-only
target (mode `0444` on Unix) is replaced, where Typst fails; a writable target
in a directory that admits no new entry is rewritten in place, as Typst does,
since no temporary sibling can be created there, so readers can then observe
a partial file.

`fs::write_file`, `fs::write_archive`, and `fs::write_artifacts` write through
a symbolic link at the
final path component, as Typst writes its output: `Overwrite` replaces the file
the link leads to (creating it when the link dangles) and keeps the link, while
under `CreateNew` any existing link, even a dangling one, is an existing
target. Extraction plans instead refuse links beneath the destination, below.

Before writing an extraction plan, the adapter checks the plan and the
destination and writes nothing if any check fails, listing every issue:
paths must be canonical and portable (no Windows device names, trailing dots
or spaces, or control characters, on every platform), must not collide when
case and Unicode normalization are ignored, and must not conflict with
existing destination entries. Under
`CreateNew` an existing target is an `ExistingTarget` issue. Directories
beneath the destination are created without following links, so a linked
target or a linked or non-directory ancestor beneath the destination is
refused; the destination path itself may contain links.

OpenDAL provides `opendal::WritePolicy::CreateOrVerify` and
`opendal::WritePolicy::Overwrite`; it makes no transactional or multi-key
atomicity promise. An OpenDAL `WriteError` reports the failing key, the
completed keys, and whether the failing key's effect is indeterminate.

Both adapters take the target first, then the data, then the policy:
`fs::write_extraction(destination, plan, policy)`,
`fs::write_artifacts(paths, artifacts, policy)`, and
`opendal::write_extraction(operator, prefix, plan, policy)`,
`opendal::write_artifacts(operator, prefix, keys, artifacts, policy)`.

Write inputs are borrowed, so callers keep them for a retry. A filesystem write
failure names the failing path
and the files already committed; an OpenDAL `WriteError` names the completed
keys, the failing key, and the native cause.

Multi-entry writes may leave a completed prefix. There is no general rollback.
Inspect what was committed, reconcile destination state where needed, then
replay the complete immutable plan or result under a policy suitable for the
application. Cancellation can also leave effects; a dropped future produces no
receipt or error.

## Archive representation

Archive bytes are plain `Vec<u8>` values: `archive::encode` returns them,
`archive::decode` borrows them, and `archive::read` and `archive::write`
compose them with streams. The core archive module does no file or storage
I/O: `fs::read_archive` and `fs::write_archive` read and write pack files, and
`opendal::read_archive` and `opendal::write_archive` archive objects, with the
same shapes: reads take `DecodeLimits` and return a `Pack`, refusing an
oversized file or object before reading it, and writes take a `&Pack`.
`fs::read_archive` failures name the file (`fs::Error::Io`, `Limit`, or
`Decode` with the `DecodeError` as its source); `opendal::read_archive`
fails with `opendal::Error::Decode` for bytes that are not a pack.

Decoding verifies every member against the digest the manifest declares, so a
decoded pack is exactly the content its producer encoded, whatever ZIP writer
produced the archive. Re-encoding a decoded pack yields the canonical encoding,
which may differ from the original archive in compression, timestamps, and
member order, but never in its identity; it keeps the recorded Typst version
(so a mismatch stays visible) and records this crate as the generator.
Applications that promise the original bytes must retain them separately
and invalidate them on edits, including metadata changes that leave the
identity unchanged.

## Errors

Each public operation or adapter has one error type. An error that has a
cause, such as an I/O, storage, ZIP, TOML, or limit error, exposes it through
`std::error::Error::source` and does not repeat it in its own `Display`; print
the whole chain (`error: source: ...`, as the CLI does) to show it. The
exceptions keep a parser's message as text: `package::registry::ExpandError::Malformed`
(gzip and tar) and `fs::Error::InvalidIgnoreFile` (`.typkignore`). Wrappers
that add nothing are transparent. Aggregate errors list every issue in their
`Display`. Archive decoding exposes the ZIP and TOML parsers' errors only as
opaque boxed sources. Error, issue, and outcome enums are `#[non_exhaustive]`,
so a `match` needs a wildcard arm.
