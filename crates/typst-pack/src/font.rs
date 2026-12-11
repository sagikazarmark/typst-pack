//! Font containers, their faces, and the requirements a pack records.
//!
//! A container is one font file or multi-face collection. Creation selects
//! containers from an ordered list of [`Entry`] values, each either embedded
//! in the pack or left for external fulfillment; nothing joins that list
//! implicitly, so a pack does not depend on which fonts a host happens to
//! offer. An entry may be lazy: its faces are offered by their metadata and
//! its container is read only if a compile uses it.

use std::fmt;
use std::sync::{Arc, OnceLock};

#[cfg(feature = "embedded-fonts")]
use typst::foundations::Bytes;
use typst::text::{Font, FontInfo, FontStretch, FontStyle, FontWeight};
use typst_kit::fonts::FontSource;

use crate::Digest;
use crate::payload::SharedBytes;

/// The exact validated bytes of one font file or multi-face collection.
#[derive(Clone, Debug)]
pub struct Container {
    data: SharedBytes,
    digest: Digest,
    fonts: Vec<Font>,
    faces: Vec<Face>,
}

impl Container {
    /// Validates font bytes, or returns `None` when they hold no face the
    /// embedded Typst engine can read.
    pub fn new(data: impl Into<Vec<u8>>) -> Option<Self> {
        Self::from_shared(SharedBytes::new(data.into()))
    }

    pub(crate) fn from_shared(data: SharedBytes) -> Option<Self> {
        let fonts = Font::iter(data.to_typst()).collect::<Vec<_>>();
        if fonts.is_empty() {
            return None;
        }
        Some(Self {
            digest: Digest::of(&data),
            faces: fonts.iter().map(Face::of).collect(),
            data,
            fonts,
        })
    }

    /// The exact container bytes.
    pub fn data(&self) -> &[u8] {
        self.data.as_slice()
    }

    /// The SHA-256 of the container bytes.
    pub fn digest(&self) -> Digest {
        self.digest
    }

    /// The readable faces in container order.
    pub fn faces(&self) -> &[Face] {
        &self.faces
    }

    pub(crate) fn fonts(&self) -> &[Font] {
        &self.fonts
    }

    pub(crate) fn shared_data(&self) -> &SharedBytes {
        &self.data
    }
}

impl PartialEq for Container {
    fn eq(&self, other: &Self) -> bool {
        self.data == other.data
    }
}

impl Eq for Container {}

/// The selection metadata of one face of a font container.
///
/// A pack's manifest records faces in its own format; see the
/// [pack format](https://github.com/sagikazarmark/typst-pack/blob/main/docs/reference/pack-format.md#manifest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Face {
    /// The face index within the container.
    pub index: u32,
    /// The typographic family name.
    pub family: String,
    /// The face's style.
    pub style: FontStyle,
    /// The face's weight.
    pub weight: FontWeight,
    /// The face's stretch.
    pub stretch: FontStretch,
}

impl Face {
    pub(crate) fn of(font: &Font) -> Self {
        let info = font.info();
        Self {
            index: font.index(),
            family: info.family.clone(),
            style: info.variant.style,
            weight: info.variant.weight,
            stretch: info.variant.stretch,
        }
    }
}

impl fmt::Display for Face {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let style = match self.style {
            FontStyle::Normal => "normal",
            FontStyle::Italic => "italic",
            FontStyle::Oblique => "oblique",
        };
        let family = if self.family.is_empty() {
            "(unnamed face)"
        } else {
            &self.family
        };
        write!(
            formatter,
            "{family} ({style}, weight {}, stretch {:?})",
            self.weight.to_number(),
            self.stretch.to_ratio()
        )
    }
}

/// One exact font container a pack needs. Every face of the container is
/// available to the document at compile time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requirement {
    /// The SHA-256 of the container bytes.
    pub digest: Digest,
    /// Whether the container's bytes are stored in the pack.
    pub embedded: bool,
    /// The faces of the container, in container order.
    pub faces: Vec<Face>,
}

impl Requirement {
    /// The family names of the container's faces, deduplicated, for messages.
    pub(crate) fn families(&self) -> String {
        let mut families = Vec::<&str>::new();
        for face in &self.faces {
            if !families.contains(&face.family.as_str()) {
                families.push(&face.family);
            }
        }
        if families.is_empty() {
            "unknown family".to_owned()
        } else {
            families.join(", ")
        }
    }
}

/// A font container creation may select, embedded in the pack or not.
///
/// An entry either holds its container or loads it on first use. A lazy
/// entry lets a host offer every font it has without reading them: creation
/// selects among the faces by their metadata, as Typst does, and loads only
/// the containers a discovery compile sets text in. Cloning an entry is cheap
/// and shares what it loaded.
#[derive(Clone, Debug)]
pub struct Entry {
    source: Source,
    /// Whether a created pack stores the container's bytes.
    pub embedded: bool,
}

#[derive(Clone)]
enum Source {
    Loaded(Container),
    Lazy(Lazy),
}

/// A container read on first use, at most once.
#[derive(Clone)]
struct Lazy {
    /// Each face's index within the container and its selection metadata.
    faces: Arc<[(u32, FontInfo)]>,
    load: Arc<dyn Fn() -> Option<Container> + Send + Sync>,
    container: Arc<OnceLock<Option<Container>>>,
}

impl Lazy {
    fn container(&self) -> Option<&Container> {
        self.container.get_or_init(|| (self.load)()).as_ref()
    }

    /// Whether `container` has exactly the faces the entry was offered by.
    fn lists(&self, container: &Container) -> bool {
        let listed = self.faces.iter().map(|(index, info)| (*index, info));
        let fonts = container.fonts.iter();
        fonts.map(|font| (font.index(), font.info())).eq(listed)
    }
}

impl Entry {
    /// An entry holding its container.
    pub fn new(container: Container, embedded: bool) -> Self {
        Self {
            source: Source::Loaded(container),
            embedded,
        }
    }

    /// An entry that calls `load` the first time one of its faces is needed.
    ///
    /// `faces` lists, in container order, each face's index within the
    /// container and the metadata Typst selects fonts by ([`FontInfo::new`]
    /// reads it from font bytes without building a font). `load` runs at
    /// most once.
    ///
    /// A pack holds containers, so what creation selects must not depend on
    /// a listing that turned out wrong. When `load` returns `None` the entry
    /// counts as never offered, and when the container has other faces than
    /// the listed ones it is offered by its own; creation then repeats its
    /// discovery compiles over what the entry really is.
    pub fn lazy(
        faces: impl IntoIterator<Item = (u32, FontInfo)>,
        load: impl Fn() -> Option<Container> + Send + Sync + 'static,
        embedded: bool,
    ) -> Self {
        Self {
            source: Source::Lazy(Lazy {
                faces: faces.into_iter().collect(),
                load: Arc::new(load),
                container: Arc::default(),
            }),
            embedded,
        }
    }

    /// The container, loading it now if the entry is lazy and has not been
    /// used; `None` when it cannot be loaded.
    pub fn container(&self) -> Option<&Container> {
        match &self.source {
            Source::Loaded(container) => Some(container),
            Source::Lazy(lazy) => lazy.container(),
        }
    }

    /// The typographic family name of each face, without loading anything.
    #[cfg(feature = "fs")]
    pub(crate) fn families(&self) -> Vec<&str> {
        match &self.source {
            Source::Loaded(container) => {
                let faces = container.faces.iter();
                faces.map(|face| face.family.as_str()).collect()
            }
            Source::Lazy(lazy) => {
                let faces = lazy.faces.iter();
                faces.map(|(_, info)| info.family.as_str()).collect()
            }
        }
    }

    /// Whether the entry was offered by a listing its container did not
    /// match: it did not load, or loaded as other faces.
    pub(crate) fn is_stale(&self) -> bool {
        let Source::Lazy(lazy) = &self.source else {
            return false;
        };
        match lazy.container.get() {
            None => false,
            Some(None) => true,
            Some(Some(container)) => !lazy.lists(container),
        }
    }

    /// The entry's faces as a world's font slots, in container order: the
    /// container's own once it has been asked for (none if it did not load),
    /// and the listed ones of a lazy entry until then.
    pub(crate) fn slots(&self) -> Vec<(Slot, FontInfo)> {
        let lazy = match &self.source {
            Source::Loaded(container) => return loaded_slots(&container.fonts),
            Source::Lazy(lazy) => lazy,
        };
        match lazy.container.get() {
            Some(Some(container)) => loaded_slots(&container.fonts),
            Some(None) => Vec::new(),
            None => {
                let faces = lazy.faces.iter();
                faces
                    .map(|(index, info)| {
                        let slot = Slot(SlotKind::Lazy {
                            lazy: lazy.clone(),
                            index: *index,
                        });
                        (slot, info.clone())
                    })
                    .collect()
            }
        }
    }
}

impl fmt::Debug for Source {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Loaded(container) => container.fmt(formatter),
            Self::Lazy(lazy) => formatter
                .debug_struct("Lazy")
                .field("faces", &lazy.faces.len())
                .field("loaded", &lazy.container.get().is_some())
                .finish(),
        }
    }
}

/// One face of a world's font book: a loaded font, or a face of a lazy entry.
pub(crate) struct Slot(SlotKind);

enum SlotKind {
    Loaded(Font),
    Lazy { lazy: Lazy, index: u32 },
}

impl FontSource for Slot {
    fn load(&self) -> Option<Font> {
        match &self.0 {
            SlotKind::Loaded(font) => Some(font.clone()),
            SlotKind::Lazy { lazy, index } => {
                let mut fonts = lazy.container()?.fonts.iter();
                fonts.find(|font| font.index() == *index).cloned()
            }
        }
    }
}

/// Loaded fonts as a world's font slots.
pub(crate) fn loaded_slots(fonts: &[Font]) -> Vec<(Slot, FontInfo)> {
    let fonts = fonts.iter();
    fonts
        .map(|font| (Slot(SlotKind::Loaded(font.clone())), font.info().clone()))
        .collect()
}

/// Typst's embedded fonts as containers, in Typst's own order.
///
/// They never join creation's fonts implicitly; add them where they should
/// rank, embedded or not, like any other container.
#[cfg(feature = "embedded-fonts")]
pub fn embedded() -> impl Iterator<Item = Container> {
    // Typst exposes its embedded fonts one face at a time. Every face of one
    // container carries that container's exact bytes, so first-seen order over
    // the faces recovers the containers Typst ships, in Typst's own order.
    let mut containers: Vec<Bytes> = Vec::new();
    for (font, _) in typst_kit::fonts::embedded() {
        if !containers.iter().any(|data| data == font.data()) {
            containers.push(font.data().clone());
        }
    }
    containers.into_iter().map(|data| {
        Container::from_shared(SharedBytes::from_typst(data))
            .expect("Typst's embedded fonts are readable")
    })
}

/// The conventional file extension of a font container, chosen by its leading
/// bytes: `otf` (`OTTO`), `ttc` (`ttcf`), `woff` (`wOFF`), `woff2` (`wOF2`),
/// and `ttf` otherwise.
pub(crate) fn file_extension(data: &[u8]) -> &'static str {
    match data.get(..4) {
        Some(b"OTTO") => "otf",
        Some(b"ttcf") => "ttc",
        Some(b"wOFF") => "woff",
        Some(b"wOF2") => "woff2",
        _ => "ttf",
    }
}

/// Whether a file extension names a font container, compared
/// case-insensitively.
#[cfg(any(feature = "fs", feature = "opendal"))]
pub(crate) fn is_container_extension(extension: &str) -> bool {
    ["ttf", "ttc", "otf", "otc"]
        .iter()
        .any(|supported| extension.eq_ignore_ascii_case(supported))
}
