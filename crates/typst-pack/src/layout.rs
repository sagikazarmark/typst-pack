//! Where the content of a pack lives in a `.typk` archive.
//!
//! The `packages/<namespace>/<name>/<version>/<path>` and
//! `fonts/<hex digest>.<extension>` names are the dependency layout: the
//! archive stores embedded packages and font containers under them, and
//! extraction ([`extract::plan`](crate::extract::plan)) writes them to the
//! same paths. The `project/` prefix and the member-name budget belong to the
//! archive alone; extraction writes project files at their root-relative
//! paths.
//!
//! Every valid project snapshot and pack fits every layout this crate writes:
//! validation refuses a path that [`fits_project_path`] or
//! [`fits_package_path`] rejects, so encoding never meets a member name it
//! cannot write.

use typst::syntax::package::PackageSpec;

use crate::Digest;
use crate::font;

/// The archive member prefix of project files.
pub(crate) const PROJECT_PREFIX: &str = "project/";

/// The prefix of embedded package files.
const PACKAGES_PREFIX: &str = "packages/";

/// The prefix of embedded font containers.
const FONTS_PREFIX: &str = "fonts/";

/// Every extension [`font::file_extension`] chooses.
const FONT_EXTENSIONS: [&str; 5] = ["ttf", "otf", "ttc", "woff", "woff2"];

/// The longest member name a ZIP archive can hold.
const MAX_MEMBER_NAME: usize = u16::MAX as usize;

/// Whether a project file's archive member name fits the ZIP limit.
pub(crate) fn fits_project_path(path: &str) -> bool {
    PROJECT_PREFIX.len() + path.len() <= MAX_MEMBER_NAME
}

/// Whether the archive member name of an embedded package file fits the ZIP
/// limit.
pub(crate) fn fits_package_path(spec: &PackageSpec, path: &str) -> bool {
    package_member_prefix(spec).len() + path.len() <= MAX_MEMBER_NAME
}

/// The prefix of an embedded package's files, with the trailing slash.
pub(crate) fn package_member_prefix(spec: &PackageSpec) -> String {
    format!(
        "{PACKAGES_PREFIX}{}/{}/{}/",
        spec.namespace, spec.name, spec.version
    )
}

/// Splits `packages/<namespace>/<name>/<version>/<path>` into its package
/// prefix, with the trailing slash, and the package-relative path.
pub(crate) fn split_package_member(name: &str) -> Option<(&str, &str)> {
    let end = name.match_indices('/').nth(3)?.0 + 1;
    name.starts_with(PACKAGES_PREFIX)
        .then(|| name.split_at(end))
}

/// The name of an embedded font container: its digest and the extension its
/// leading bytes imply.
pub(crate) fn font_member_name(digest: &Digest, data: &[u8]) -> String {
    let extension = font::file_extension(data);
    format!("{FONTS_PREFIX}{}.{extension}", digest.to_hex())
}

/// The digest a `fonts/<hex digest>.<extension>` name declares.
pub(crate) fn font_member_digest(name: &str) -> Option<Digest> {
    let (hex, extension) = name.strip_prefix(FONTS_PREFIX)?.split_once('.')?;
    FONT_EXTENSIONS
        .contains(&extension)
        .then(|| Digest::from_hex(hex))?
}
