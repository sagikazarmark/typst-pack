# ADR-0018: Pack Model, Identity, and Archive Format

## Status

Accepted

## Context

This ADR consolidates the pack-model decisions of ADR-0002, ADR-0009, ADR-0010,
and the identity parts of ADR-0012, revised by the August 2026 architecture
review (`docs/research/2026-08-architecture-review.md`) and the October 2026
simplification (`docs/research/2026-10-simplification.md`). Earlier ADRs are
in git history (last at tag `v0.5.0`); this record does not depend on them.

A pack must mean the same thing however it was produced (builder, creation, or
archive decoding) and however it is stored. Earlier designs let identity depend
on Rust `Hash` output and spread archive safety checks across a hand-rolled ZIP
layer, which made identities unportable and the format hard to describe. A
project can be stored as bytes too (a directory, or a ZIP of one such as
Typesetter's `.typz`), which looks like a pack without carrying a pack's
requirements.

## Decision

**The Pack owns whole-pack invariants.** A pack is one entrypoint, a set of
project files, package requirements, and font requirements. Every way of
obtaining a pack goes through one whole-pack validation: canonical paths, the
entrypoint is present, package trees and font containers agree with their
declarations, and every requirement is either embedded or external. Values
already validated by their own constructors (project snapshot, package tree,
font container) are not validated again.

**Pack formats and project formats are separate codec levels.** A pack
format maps bytes to and from a pack without losing its content (an encoder
records itself as the informational `generator`), and every pack decoder ends
in the whole-pack validation; `.typk` is the one pack format. A project format
maps bytes or storage to and from a project snapshot (entrypoint and project
files); the project directory, read from a filesystem or from storage, is the
one project format today, and a ZIP whose root is the project, with a root
`typst.toml` naming the entrypoint (as Typesetter's `.typz`), would be
another. A pack is obtained from a project only by creation (ADR-0019).
Writing a pack in a project format keeps only its project and is lossy: its
requirements, embedded packages, and fonts are dropped.

**Identity is semantic, not representational.** Every identity is a SHA-256
digest written `sha256:<hex>` over a documented, domain-tagged,
length-prefixed preimage:

- file and font container: the exact bytes;
- package tree: every file path and file digest, in path order;
- pack: entrypoint, project files, packages (spec, tree digest, embedded) and
  font containers (digest, embedded), excluding metadata and every archive
  detail;
- compilation: the running Typst version, a compilation behavior revision,
  pack identity, the normalized request, and the digests of the external
  packages and fonts it was fulfilled with.

Limits, crate features, build profile, storage location, and host facts never
contribute. The preimages are specified in `docs/reference/pack-format.md`,
which is the normative reference; a change to the encoding bumps its domain tag.

**Compilation caches follow behavior across releases.** A release can change
packaging or the CLI without changing compilation. The `typst-pack/compilation/v2`
preimage therefore uses `typst_pack::TYPST_VERSION` and a revision (initially
`1`) instead of the release and engine string `typst_pack::VERSION`. The engine
is the one compiling the pack, regardless of which one produced the archive.
Increment the revision when a library or dependency change can affect the
result for the same engine, pack and request, for example by changing font
selection, document time or export defaults.

**The archive is a self-verifying ZIP.** A `.typk` archive holds a
`typst-pack.toml` manifest, project files, embedded packages, and embedded
font containers. The manifest lists every file with its digest, one
`[[packages]]` list (spec, tree digest, `embedded`), and one `[[fonts]]` row
per container with its faces (family, style, weight) so a recipient can see
what an external font must provide. `typst-version`, `generator`, and
`[metadata]` are informational. The archive code owns the layout (member
prefixes and names), and extraction writes embedded packages and fonts in the
same `packages/…` and `fonts/…` layout. Whole-pack validation keeps every
member name within the archive's name budget, so every valid pack fits every
layout the crate writes and encoding cannot fail. Decoding verifies every
member against the manifest, refuses undeclared, missing, duplicate, unsafe,
or special members, bounds declared and inflated sizes, and then submits the
result to the same whole-pack validation. The ZIP library is trusted for
container parsing; the manifest digests, not ZIP-level cross-checks, establish
integrity. Encoding is deterministic for a given build.

**Versioning.** `format-version` changes with every incompatible format
change, and a reader rejects every version it does not implement. Unknown
manifest keys are ignored, so compatible additions need no new version. While
the crate is 0.x there is no legacy reader and no migration shim, and no
other pack or project format is supported. The format version belongs to the
encoding, not the pack: a pack records none, an encoder writes the version it
targets, and whatever reports a file's version reads it from the bytes. The
producer's `typst-version` and `generator` differ: they describe where the
content came from, so a pack keeps them, and re-encoding writes the recorded
Typst version back out.

## Consequences

- Equal packs have equal identities across hosts, builds, and archive
  re-encodings. Switching from v1 to v2 compilation keys causes a one-time
  cache miss without changing pack identities or requiring archive migration.
- A pack's archive can be verified without compiling it.
- Another pack format or `.typk` version would be one more decoder ending in
  the same validation, and another project format one more project reader
  feeding creation; neither changes the pack model or its identity.
- Supporting an older pack format means keeping an old typst-pack release; this
  is accepted while the format is pre-1.0.
