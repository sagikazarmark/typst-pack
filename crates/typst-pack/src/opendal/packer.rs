//! Creating a pack from OpenDAL storage.

use std::collections::HashSet;

use ::opendal::Operator;

use super::{
    Error, FontSource, PackageSource, insert_package, read_fonts, read_package, read_project,
};
use crate::create::{self, Created, Outcome};
use crate::package::ReadFailure;
use crate::{ProjectSnapshot, ReadLimits};

/// Creates packs from projects, fonts, and packages held in OpenDAL storage.
///
/// [`pack`](Self::pack) reads the project and fonts, then runs creation.
/// Whenever creation reports missing packages, each one is read from
/// [`packages`](Self::packages) in order, inserted, and creation is resumed.
/// A package that is unavailable, exceeds a read limit (while being read or
/// expanded), or fails to expand or validate is recorded as a package read
/// failure, so creation reports it at the import that needs it. Storage
/// failures, and read limits on the project or fonts, end packing.
///
/// The future is caller-polled and needs no particular async runtime.
/// Between storage reads it runs [`create()`](crate::create()) synchronously,
/// which compiles the document and can take a while: the polling thread is
/// blocked meanwhile. On a shared async executor, poll the future from a
/// blocking-capable task (for example Tokio's `spawn_blocking` with
/// `Handle::block_on`), or drive the building blocks
/// ([`read_project`](super::read_project), [`read_package`],
/// [`insert_package`]) yourself and run `create()` on a blocking thread.
#[derive(Clone, Debug)]
pub struct Packer {
    /// Font prefixes of the project's operator, read in order.
    pub fonts: Vec<FontSource>,
    /// Package sources, tried in order for each missing package.
    pub packages: Vec<PackageSource>,
    /// Whether created packs embed the packages read.
    pub embed_packages: bool,
    /// What discovery compiles and the metadata created packs record.
    pub settings: create::Settings,
    /// Limits for reading the project and the fonts.
    pub limits: ReadLimits,
    /// Limits for reading each package and expanding each package archive.
    pub package_limits: ReadLimits,
}

impl Default for Packer {
    /// No fonts or package sources, embedded packages, default
    /// [`create::Settings`], default limits, and [`ReadLimits::PACKAGE`] for
    /// packages.
    fn default() -> Self {
        Self {
            fonts: Vec::new(),
            packages: Vec::new(),
            embed_packages: true,
            settings: create::Settings::default(),
            limits: ReadLimits::default(),
            package_limits: ReadLimits::PACKAGE,
        }
    }
}

impl Packer {
    /// Creates a pack of the project beneath the prefix `project` (`""` or
    /// ending in `/`) of `operator`, whose entrypoint is `entrypoint`,
    /// relative to the prefix.
    ///
    /// Reads every input and runs creation to completion.
    pub async fn pack(
        &self,
        operator: &Operator,
        project: &str,
        entrypoint: &str,
    ) -> Result<Created, Error> {
        let project = read_project(operator, project, entrypoint, self.limits).await?;
        self.pack_project(operator, project).await
    }

    /// Creates a pack of a project already read, with the fonts and packages
    /// of [`pack`](Self::pack), reading fonts from `operator`.
    // Public once a second project format, such as a project archive, needs
    // to pack the snapshot it decodes.
    pub(crate) async fn pack_project(
        &self,
        operator: &Operator,
        project: ProjectSnapshot,
    ) -> Result<Created, Error> {
        let mut request = create::Request::new(project);
        request.fonts = read_fonts(operator, &self.fonts, self.limits).await?;
        request.settings = self.settings.clone();
        let mut attempted = HashSet::new();
        loop {
            let outcome =
                create::create(&request).map_err(|error| Error::Create(Box::new(error)))?;
            let missing = match outcome {
                Outcome::Created(created) => return Ok(created),
                Outcome::MissingPackages(missing) => missing,
            };
            for spec in missing {
                if !attempted.insert(spec.to_string()) {
                    return Err(Error::RepeatedPackage { spec });
                }
                // A package over a read limit, like one that fails to expand
                // or validate, is recorded as a failure; resumed creation
                // reports it at the importing source span.
                let read = match read_package(&self.packages, &spec, self.package_limits).await {
                    Ok(read) => read,
                    Err(error @ Error::Limit { .. }) => {
                        let failure = ReadFailure::Other(Some(crate::chain(&error)));
                        request.package_failures.insert(spec, failure);
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let _ = insert_package(
                    &mut request,
                    &spec,
                    read,
                    self.embed_packages,
                    self.package_limits,
                );
            }
        }
    }
}
