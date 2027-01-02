//! Platform-independent menu tree and action definitions.
//!
//! Stable IDs identify menus and items across configuration reloads. Labels are
//! presentation only and deliberately do not participate in validation or
//! identity.

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::path::Path;

use crate::limits::{HARD_MAX_MENU_DEPTH, MAX_CHILDREN_PER_RING};

/// The largest configurable menu depth accepted by the validator.
///
/// Radial menus become impractical long before this limit. The ceiling exists
/// to keep validation recursion bounded when configuration is untrusted.
pub const HARD_MAX_DEPTH: usize = HARD_MAX_MENU_DEPTH;

/// A single menu-local activation key. ASCII letters are case-insensitive.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ItemShortcut {
    /// A printable character other than whitespace or reserved number keys.
    Character(char),
    /// A function key from F1 through F35.
    Function(u8),
    /// The Super (logo) key.
    Super,
}

impl ItemShortcut {
    /// Parses a printable character or F1-F35; navigation keys are reserved.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("super") {
            return Some(Self::Super);
        }
        let mut chars = value.chars();
        let first = chars.next()?;
        if chars.next().is_none() {
            return (!first.is_control() && !first.is_whitespace() && !first.is_ascii_digit())
                .then_some(Self::Character(first.to_ascii_lowercase()));
        }
        let number = value
            .strip_prefix('F')
            .or_else(|| value.strip_prefix('f'))?;
        let number: u8 = number.parse().ok()?;
        (1..=35).contains(&number).then_some(Self::Function(number))
    }
}

/// A radial menu whose item order determines clockwise placement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Menu {
    /// Stable ID used to refer to this menu.
    pub id: String,
    /// Top-level items in clockwise order.
    pub items: Vec<MenuItem>,
    /// Optional center leaves keyed by the owning menu or folder ID.
    pub centers: std::collections::BTreeMap<String, MenuItem>,
    /// Angular layout applied consistently to every ring in the tree.
    pub layout: crate::layout::ItemLayout,
}

impl Menu {
    /// Creates a menu without changing the supplied item order.
    pub fn new(id: impl Into<String>, items: Vec<MenuItem>) -> Self {
        Self {
            id: id.into(),
            items,
            centers: std::collections::BTreeMap::new(),
            layout: crate::layout::ItemLayout::default(),
        }
    }

    /// Validates this tree using [`HARD_MAX_DEPTH`].
    ///
    /// # Errors
    ///
    /// Returns the first error encountered in deterministic, depth-first item
    /// order.
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.validate_with_max_depth(HARD_MAX_DEPTH)
    }

    /// Validates this tree using a caller-selected maximum item depth.
    ///
    /// The menu itself is at depth zero and its direct items are at depth one.
    /// IDs share one namespace: the menu ID and every item ID in its tree must
    /// all be unique.
    ///
    /// # Errors
    ///
    /// Returns [`ValidationError::MaximumDepthAboveHardLimit`] when
    /// `maximum_depth` exceeds [`HARD_MAX_DEPTH`], or the first tree error in
    /// deterministic, depth-first item order.
    pub fn validate_with_max_depth(&self, maximum_depth: usize) -> Result<(), ValidationError> {
        if maximum_depth > HARD_MAX_DEPTH {
            return Err(ValidationError::MaximumDepthAboveHardLimit {
                requested: maximum_depth,
                hard_limit: HARD_MAX_DEPTH,
            });
        }

        let root_path = MenuPath::root();
        validate_id(&self.id, &root_path)?;
        if self.items.is_empty() {
            return Err(ValidationError::EmptyMenu {
                id: self.id.clone(),
            });
        }
        validate_child_count(&self.id, &root_path, self.items.len())?;
        validate_angles(&self.items, self.layout)?;

        let mut seen = HashMap::new();
        let previous = seen.insert(self.id.as_str(), root_path);
        debug_assert!(previous.is_none());

        let mut indices = Vec::new();
        for center in self.centers.values() {
            validate_item(
                center,
                &mut indices,
                1,
                maximum_depth,
                self.layout,
                &mut seen,
            )?;
        }
        for (index, item) in self.items.iter().enumerate() {
            indices.push(index);
            validate_item(item, &mut indices, 1, maximum_depth, self.layout, &mut seen)?;
            indices.pop();
        }

        Ok(())
    }

    /// Finds an item by its stable ID anywhere in the menu tree.
    ///
    /// Validated menus have globally unique IDs, so a successful lookup is
    /// unambiguous. Invalid trees are searched in deterministic depth-first
    /// order.
    #[must_use]
    pub fn item_by_id(&self, id: &str) -> Option<&MenuItem> {
        self.items
            .iter()
            .find_map(|item| find_item(item, id))
            .or_else(|| self.centers.values().find(|item| item.id() == id))
    }

    /// Center of the current ring, independent of angular selection.
    #[must_use]
    pub fn center_at(&self, path: &[String]) -> Option<&MenuItem> {
        self.centers.get(path.last().unwrap_or(&self.id))
    }

    /// Returns the ordered items in the ring reached through `branch_path`.
    ///
    /// Each path component is a stable branch ID, not a presentation label or
    /// child index. An empty path returns the root ring. A path returns `None`
    /// when any component is absent from its expected ring or names a leaf.
    #[must_use]
    pub fn ring(&self, branch_path: &[String]) -> Option<&[MenuItem]> {
        let mut ring = self.items.as_slice();
        for branch_id in branch_path {
            let branch = ring.iter().find(|item| item.id() == branch_id)?;
            ring = branch.children()?;
        }
        Some(ring)
    }

    /// Returns the branch that owns the ring reached through `branch_path`.
    ///
    /// The empty path denotes the menu root and therefore has no owning branch.
    /// Invalid paths also return `None`; callers that need to distinguish those
    /// cases can use [`Self::ring`] first.
    #[must_use]
    pub fn branch_at_path(&self, branch_path: &[String]) -> Option<&MenuItem> {
        let (last_id, parent_path) = branch_path.split_last()?;
        self.ring(parent_path)?
            .iter()
            .find(|item| item.id() == last_id)
            .filter(|item| item.is_branch())
    }
}

/// A finite angle in degrees clockwise from the right, in `[0, 360)`.
/// Stored as bits to retain exact floating-point values and structural equality.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ItemAngle(u64);

impl ItemAngle {
    /// Returns `None` for non-finite or out-of-range degrees.
    #[must_use]
    pub fn new(degrees: f64) -> Option<Self> {
        (degrees.is_finite() && (0.0..360.0).contains(&degrees))
            .then(|| Self((if degrees == 0.0 { 0.0 } else { degrees }).to_bits()))
    }

    /// Returns degrees clockwise from the right.
    #[must_use]
    pub fn degrees(self) -> f64 {
        f64::from_bits(self.0)
    }
}

/// A menu item is either a branch or an actionable leaf.
///
/// Modeling these as enum variants makes an action/children conflict
/// unrepresentable.
///
/// ```compile_fail
/// use swirl_core::menu::{Action, MenuItem};
///
/// let invalid = MenuItem::Branch {
///     id: "tools".into(),
///     label: "Tools".into(),
///     icon: None,
///     children: Vec::new(),
///     action: Action::exec(["tool"]),
/// };
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MenuItem {
    /// An item that opens another ordered ring of items.
    Branch {
        /// Stable item ID.
        id: String,
        /// Human-readable presentation label.
        label: String,
        /// Optional absolute path or Freedesktop icon-theme name.
        icon: Option<String>,
        /// Optional fixed angle; otherwise placed automatically.
        angle: Option<ItemAngle>,
        /// Optional key that activates this item in its own ring.
        shortcut: Option<ItemShortcut>,
        /// Child items in clockwise order.
        children: Vec<Self>,
    },
    /// An item that performs exactly one action.
    Leaf {
        /// Stable item ID.
        id: String,
        /// Human-readable presentation label.
        label: String,
        /// Optional absolute path or Freedesktop icon-theme name.
        icon: Option<String>,
        /// Optional fixed angle; otherwise placed automatically.
        angle: Option<ItemAngle>,
        /// Optional key that activates this item in its own ring.
        shortcut: Option<ItemShortcut>,
        /// Action performed after selection.
        action: Action,
    },
}

impl MenuItem {
    /// Creates a branch without changing the supplied child order.
    pub fn branch(id: impl Into<String>, label: impl Into<String>, children: Vec<Self>) -> Self {
        Self::Branch {
            id: id.into(),
            label: label.into(),
            icon: None,
            angle: None,
            shortcut: None,
            children,
        }
    }

    /// Creates a branch with an icon reference, without changing child order.
    pub fn branch_with_icon(
        id: impl Into<String>,
        label: impl Into<String>,
        icon: impl Into<String>,
        children: Vec<Self>,
    ) -> Self {
        Self::Branch {
            id: id.into(),
            label: label.into(),
            icon: Some(icon.into()),
            angle: None,
            shortcut: None,
            children,
        }
    }

    /// Creates an actionable leaf.
    pub fn leaf(id: impl Into<String>, label: impl Into<String>, action: Action) -> Self {
        Self::Leaf {
            id: id.into(),
            label: label.into(),
            icon: None,
            angle: None,
            shortcut: None,
            action,
        }
    }

    /// Creates an actionable leaf with an icon reference.
    pub fn leaf_with_icon(
        id: impl Into<String>,
        label: impl Into<String>,
        icon: impl Into<String>,
        action: Action,
    ) -> Self {
        Self::Leaf {
            id: id.into(),
            label: label.into(),
            icon: Some(icon.into()),
            angle: None,
            shortcut: None,
            action,
        }
    }

    /// Sets the optional menu-local activation key.
    #[must_use]
    pub fn with_shortcut(mut self, value: Option<ItemShortcut>) -> Self {
        match &mut self {
            Self::Branch { shortcut, .. } | Self::Leaf { shortcut, .. } => *shortcut = value,
        }
        self
    }

    /// Returns this item's menu-local activation key.
    #[must_use]
    pub fn shortcut(&self) -> Option<ItemShortcut> {
        match self {
            Self::Branch { shortcut, .. } | Self::Leaf { shortcut, .. } => *shortcut,
        }
    }

    /// Sets a fixed angle, or restores automatic placement with `None`.
    #[must_use]
    pub fn with_angle(mut self, value: Option<ItemAngle>) -> Self {
        match &mut self {
            Self::Branch { angle, .. } | Self::Leaf { angle, .. } => *angle = value,
        }
        self
    }

    /// Returns the optional fixed angle.
    #[must_use]
    pub fn angle(&self) -> Option<ItemAngle> {
        match self {
            Self::Branch { angle, .. } | Self::Leaf { angle, .. } => *angle,
        }
    }

    /// Returns the item's stable ID.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Branch { id, .. } | Self::Leaf { id, .. } => id,
        }
    }

    /// Returns the item's presentation label.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Branch { label, .. } | Self::Leaf { label, .. } => label,
        }
    }

    /// Returns the optional icon reference used for presentation.
    #[must_use]
    pub fn icon(&self) -> Option<&str> {
        match self {
            Self::Branch { icon, .. } | Self::Leaf { icon, .. } => icon.as_deref(),
        }
    }

    /// Returns the children of a branch, or `None` for a leaf.
    #[must_use]
    pub fn children(&self) -> Option<&[Self]> {
        match self {
            Self::Branch { children, .. } => Some(children),
            Self::Leaf { .. } => None,
        }
    }

    /// Returns the action of a leaf, or `None` for a branch.
    #[must_use]
    pub const fn action(&self) -> Option<&Action> {
        match self {
            Self::Branch { .. } => None,
            Self::Leaf { action, .. } => Some(action),
        }
    }

    /// Returns whether this item opens a child ring.
    #[must_use]
    pub const fn is_branch(&self) -> bool {
        matches!(self, Self::Branch { .. })
    }

    /// Returns whether this item performs an action.
    #[must_use]
    pub const fn is_leaf(&self) -> bool {
        matches!(self, Self::Leaf { .. })
    }
}

/// An action performed after a leaf item is selected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    /// Simulates keys or pastes text after the overlay has closed.
    Input {
        /// Validated keyboard steps.
        sequence: crate::input::InputSequence,
    },
    /// Executes an argument vector directly, without shell expansion.
    ///
    /// The first element is the executable and the remaining elements are its
    /// arguments.
    Exec {
        /// Executable followed by its arguments.
        argv: Vec<String>,
    },
    /// Launches an installed application by its Freedesktop desktop-file ID.
    DesktopEntry {
        /// Desktop-file ID, including the `.desktop` suffix.
        id: String,
    },
    /// Opens an absolute local path or URI with the desktop default handler.
    Open {
        /// Exact target passed as one argument to the desktop opener.
        target: String,
    },
    /// Invokes a generation-local Lua handler after the overlay is hidden.
    Callback {
        /// Opaque handler identifier assigned while loading one script generation.
        handler_id: HandlerId,
    },
}

/// Opaque identifier for a callback owned by one script generation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct HandlerId(u64);

impl HandlerId {
    /// Creates a non-zero handler identifier.
    #[must_use]
    pub const fn new(value: u64) -> Option<Self> {
        if value == 0 { None } else { Some(Self(value)) }
    }

    /// Returns the generation-local numeric value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl Action {
    /// Creates a direct-execution action from an argument vector.
    ///
    /// This constructor intentionally permits an empty vector so configuration
    /// can be parsed into the domain type and then rejected by [`Menu::validate`].
    pub fn exec<I, S>(argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::Exec {
            argv: argv.into_iter().map(Into::into).collect(),
        }
    }

    /// Creates an installed-application action from a desktop-file ID.
    pub fn desktop_entry(id: impl Into<String>) -> Self {
        Self::DesktopEntry { id: id.into() }
    }

    /// Creates a default-handler action for an absolute path or URI.
    pub fn open(target: impl Into<String>) -> Self {
        Self::Open {
            target: target.into(),
        }
    }

    /// Creates a generation-local post-hide callback action.
    #[must_use]
    pub const fn callback(handler_id: HandlerId) -> Self {
        Self::Callback { handler_id }
    }

    /// Returns the argument vector for a direct-execution action.
    #[must_use]
    pub fn exec_argv(&self) -> Option<&[String]> {
        match self {
            Self::Exec { argv } => Some(argv),
            Self::DesktopEntry { .. }
            | Self::Open { .. }
            | Self::Callback { .. }
            | Self::Input { .. } => None,
        }
    }

    /// Returns the desktop-file ID for an installed-application action.
    #[must_use]
    pub fn desktop_entry_id(&self) -> Option<&str> {
        match self {
            Self::DesktopEntry { id } => Some(id),
            Self::Exec { .. } | Self::Open { .. } | Self::Callback { .. } | Self::Input { .. } => {
                None
            }
        }
    }

    /// Returns the target for a default-handler action.
    #[must_use]
    pub fn open_target(&self) -> Option<&str> {
        match self {
            Self::Open { target } => Some(target),
            Self::Exec { .. }
            | Self::DesktopEntry { .. }
            | Self::Callback { .. }
            | Self::Input { .. } => None,
        }
    }

    /// Returns the generation-local callback identifier.
    #[must_use]
    pub const fn handler_id(&self) -> Option<HandlerId> {
        match self {
            Self::Callback { handler_id } => Some(*handler_id),
            Self::Exec { .. }
            | Self::DesktopEntry { .. }
            | Self::Open { .. }
            | Self::Input { .. } => None,
        }
    }
}

/// Maximum encoded size of a configured desktop-file ID.
pub const MAX_DESKTOP_ENTRY_ID_BYTES: usize = 255;

/// Maximum encoded size of a URI or local-path target.
pub const MAX_OPEN_TARGET_BYTES: usize = 4096;

/// Maximum encoded size of an icon-theme name or absolute icon path.
pub const MAX_ICON_REFERENCE_BYTES: usize = 4096;

/// A deterministic location in a [`Menu`] tree.
///
/// Each index is the child's position at that level. An empty path denotes the
/// menu itself.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct MenuPath(Vec<usize>);

impl MenuPath {
    fn root() -> Self {
        Self(Vec::new())
    }

    fn from_indices(indices: &[usize]) -> Self {
        Self(indices.to_vec())
    }

    /// Returns the ordered child indices below the menu root.
    #[must_use]
    pub fn indices(&self) -> &[usize] {
        &self.0
    }

    /// Returns whether this path identifies the menu rather than an item.
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Display for MenuPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "menu")?;
        for (level, index) in self.0.iter().enumerate() {
            if level == 0 {
                write!(formatter, ".items[{index}]")?;
            } else {
                write!(formatter, ".children[{index}]")?;
            }
        }
        Ok(())
    }
}

/// Why an [`Action::Exec`] action is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecValidationError {
    /// The argument vector has no executable element.
    EmptyArgv,
    /// The executable element contains only whitespace.
    BlankExecutable,
}

impl fmt::Display for ExecValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyArgv => formatter.write_str("the argument vector is empty"),
            Self::BlankExecutable => formatter.write_str("the executable is blank"),
        }
    }
}

impl Error for ExecValidationError {}

/// Why an [`Action::DesktopEntry`] action is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopEntryValidationError {
    /// The desktop-file ID has no visible content.
    Blank,
    /// Leading or trailing whitespace would change the looked-up ID.
    SurroundingWhitespace,
    /// The ID exceeds the bounded launcher input size.
    TooLong,
    /// Desktop entry IDs must include their standard suffix.
    MissingDesktopSuffix,
    /// A leading dash could be interpreted as a launcher option.
    StartsWithOption,
    /// An ID names an installed application, not an arbitrary path.
    ContainsPathSeparator,
    /// Control characters are never valid launcher input.
    ContainsControl,
}

impl fmt::Display for DesktopEntryValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Blank => "the desktop-file ID is blank",
            Self::SurroundingWhitespace => "the desktop-file ID has leading or trailing whitespace",
            Self::TooLong => "the desktop-file ID exceeds the supported size",
            #[cfg(windows)]
            Self::MissingDesktopSuffix => {
                "use a Start menu shortcut ID (.lnk) or system executable (.exe)"
            }
            #[cfg(not(windows))]
            Self::MissingDesktopSuffix => "the desktop-file ID must end in .desktop",
            Self::StartsWithOption => "the desktop-file ID must not begin with a dash",
            Self::ContainsPathSeparator => "the desktop-file ID must not contain path separators",
            Self::ContainsControl => "the desktop-file ID must not contain control characters",
        })
    }
}

impl Error for DesktopEntryValidationError {}

/// Why an [`Action::Open`] action is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenValidationError {
    /// The target has no visible content.
    Blank,
    /// Leading or trailing whitespace would change the opened target.
    SurroundingWhitespace,
    /// The target exceeds the bounded launcher input size.
    TooLong,
    /// Control characters are never valid launcher input.
    ContainsControl,
    /// Filesystem targets must be absolute; other targets need a URI scheme.
    RelativePathWithoutUriScheme,
}

impl fmt::Display for OpenValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Blank => "the open target is blank",
            Self::SurroundingWhitespace => "the open target has leading or trailing whitespace",
            Self::TooLong => "the open target exceeds the supported size",
            Self::ContainsControl => "the open target must not contain control characters",
            Self::RelativePathWithoutUriScheme => {
                "the open target must be an absolute path or contain a URI scheme"
            }
        })
    }
}

impl Error for OpenValidationError {}

/// Why a [`MenuItem`] icon reference is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconValidationError {
    /// The icon reference has no visible content.
    Blank,
    /// Leading or trailing whitespace would change icon lookup.
    SurroundingWhitespace,
    /// The icon reference exceeds the bounded resolver input size.
    TooLong,
    /// Control characters are never valid icon resolver input.
    ContainsControl,
}

impl fmt::Display for IconValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Blank => "the icon reference is blank",
            Self::SurroundingWhitespace => "the icon reference has leading or trailing whitespace",
            Self::TooLong => "the icon reference exceeds the supported size",
            Self::ContainsControl => "the icon reference must not contain control characters",
        })
    }
}

impl Error for IconValidationError {}

/// Validates an icon reference without consulting the filesystem or icon theme.
///
/// # Errors
///
/// Returns a content-free reason when `reference` is not bounded, trimmed,
/// nonblank, and control-free.
pub fn validate_icon_reference(reference: &str) -> Result<(), IconValidationError> {
    let reason = if reference.trim().is_empty() {
        Some(IconValidationError::Blank)
    } else if reference.trim() != reference {
        Some(IconValidationError::SurroundingWhitespace)
    } else if reference.len()
        > if reference.starts_with("data:image/") {
            1_400_000
        } else {
            MAX_ICON_REFERENCE_BYTES
        }
    {
        Some(IconValidationError::TooLong)
    } else if reference.chars().any(char::is_control) {
        Some(IconValidationError::ContainsControl)
    } else {
        None
    };
    reason.map_or(Ok(()), Err)
}

fn application_suffix(id: &str) -> bool {
    if cfg!(windows)
        && Path::new(id)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk") || ext.eq_ignore_ascii_case("exe"))
    {
        return true;
    }
    id.ends_with(".desktop")
}

/// Validates a desktop-file ID without consulting the installed desktop.
///
/// # Errors
///
/// Returns a content-free reason when `id` cannot be passed safely and
/// unambiguously to an installed-application launcher.
pub fn validate_desktop_entry_id(id: &str) -> Result<(), DesktopEntryValidationError> {
    let reason = if id.trim().is_empty() {
        Some(DesktopEntryValidationError::Blank)
    } else if id.trim() != id {
        Some(DesktopEntryValidationError::SurroundingWhitespace)
    } else if id.len() > MAX_DESKTOP_ENTRY_ID_BYTES {
        Some(DesktopEntryValidationError::TooLong)
    } else if !application_suffix(id) {
        Some(DesktopEntryValidationError::MissingDesktopSuffix)
    } else if id.starts_with('-') {
        Some(DesktopEntryValidationError::StartsWithOption)
    } else if id.contains(['/', '\\']) || (cfg!(windows) && id.contains(':')) {
        Some(DesktopEntryValidationError::ContainsPathSeparator)
    } else if id.chars().any(char::is_control) {
        Some(DesktopEntryValidationError::ContainsControl)
    } else {
        None
    };
    reason.map_or(Ok(()), Err)
}

/// Validates an absolute local path or URI without opening it.
///
/// # Errors
///
/// Returns a content-free reason when `target` is not bounded, single-line,
/// and unambiguous. Files do not need to exist when configuration is loaded.
pub fn validate_open_target(target: &str) -> Result<(), OpenValidationError> {
    let reason = if target.trim().is_empty() {
        Some(OpenValidationError::Blank)
    } else if target.trim() != target {
        Some(OpenValidationError::SurroundingWhitespace)
    } else if target.len() > MAX_OPEN_TARGET_BYTES {
        Some(OpenValidationError::TooLong)
    } else if target.chars().any(char::is_control) {
        Some(OpenValidationError::ContainsControl)
    } else if !Path::new(target).is_absolute() && !has_uri_scheme(target) {
        Some(OpenValidationError::RelativePathWithoutUriScheme)
    } else {
        None
    };
    reason.map_or(Ok(()), Err)
}

fn has_uri_scheme(target: &str) -> bool {
    let Some((scheme, _remainder)) = target.split_once(':') else {
        return false;
    };
    // A drive-relative Windows path such as C:notes.txt is not an absolute
    // target. Never reinterpret a drive prefix as a one-letter URL scheme.
    if cfg!(windows) && scheme.len() == 1 {
        return false;
    }
    let mut characters = scheme.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && characters
            .all(|character| character.is_ascii_alphanumeric() || "+-.".contains(character))
}

/// A structural or action error in a menu tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ValidationError {
    /// Two siblings request the same fixed direction.
    DuplicateAngle {
        /// First item using this direction.
        first_id: String,
        /// Second item using this direction.
        duplicate_id: String,
    },
    /// A menu or item has an empty or whitespace-only stable ID.
    BlankId {
        /// Location of the invalid node.
        path: MenuPath,
    },
    /// A menu root has no items to display.
    EmptyMenu {
        /// Stable ID of the empty menu.
        id: String,
    },
    /// A stable ID is used by more than one node.
    DuplicateId {
        /// Repeated stable ID.
        id: String,
        /// Location where the ID was first encountered.
        first_path: MenuPath,
        /// Location of the repeated ID.
        duplicate_path: MenuPath,
    },
    /// A menu or branch contains more items than one ring supports.
    TooManyChildren {
        /// Stable ID of the menu or branch.
        id: String,
        /// Location of the menu or branch.
        path: MenuPath,
        /// Number of direct children found.
        child_count: usize,
        /// Largest supported number of children.
        maximum: usize,
    },
    /// A branch or leaf has an invalid icon reference.
    InvalidIcon {
        /// Stable ID of the item.
        id: String,
        /// Location of the item.
        path: MenuPath,
        /// Specific icon-reference problem.
        reason: IconValidationError,
    },
    /// A leaf has an invalid direct-execution action.
    InvalidExec {
        /// Stable ID of the leaf.
        id: String,
        /// Location of the leaf.
        path: MenuPath,
        /// Specific argument-vector problem.
        reason: ExecValidationError,
    },
    /// A leaf has an invalid installed-application action.
    InvalidDesktopEntry {
        /// Stable ID of the leaf.
        id: String,
        /// Location of the leaf.
        path: MenuPath,
        /// Specific desktop-file ID problem.
        reason: DesktopEntryValidationError,
    },
    /// A leaf has an invalid default-handler action.
    InvalidOpen {
        /// Stable ID of the leaf.
        id: String,
        /// Location of the leaf.
        path: MenuPath,
        /// Specific target problem.
        reason: OpenValidationError,
    },
    /// The configured maximum exceeds the validator's defensive ceiling.
    MaximumDepthAboveHardLimit {
        /// Requested maximum item depth.
        requested: usize,
        /// Largest permitted item depth.
        hard_limit: usize,
    },
    /// An item is nested beyond the configured maximum.
    MaximumDepthExceeded {
        /// Stable ID of the first item beyond the maximum.
        id: String,
        /// Location of that item.
        path: MenuPath,
        /// One-based item depth.
        depth: usize,
        /// Configured maximum item depth.
        maximum: usize,
    },
}

impl fmt::Display for ValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateAngle {
                first_id,
                duplicate_id,
            } => write!(
                formatter,
                "items {first_id:?} and {duplicate_id:?} specify the same angle in one ring"
            ),
            Self::BlankId { path } => write!(formatter, "stable ID is blank at {path}"),
            Self::EmptyMenu { id } => write!(formatter, "menu {id:?} has no items"),
            Self::DuplicateId {
                id,
                first_path,
                duplicate_path,
            } => write!(
                formatter,
                "duplicate stable ID {id:?} at {duplicate_path}; first used at {first_path}"
            ),
            Self::TooManyChildren {
                id,
                path,
                child_count,
                maximum,
            } => write!(
                formatter,
                "menu node {id:?} at {path} has {child_count} children, exceeding the supported maximum of {maximum}"
            ),
            Self::InvalidIcon { id, path, reason } => {
                write!(
                    formatter,
                    "item {id:?} at {path} has an invalid icon reference: {reason}"
                )
            }
            Self::InvalidExec { id, path, reason } => {
                write!(
                    formatter,
                    "leaf {id:?} at {path} has an invalid exec action: {reason}"
                )
            }
            Self::InvalidDesktopEntry { id, path, reason } => write!(
                formatter,
                "leaf {id:?} at {path} has an invalid desktop-entry action: {reason}"
            ),
            Self::InvalidOpen { id, path, reason } => write!(
                formatter,
                "leaf {id:?} at {path} has an invalid open action: {reason}"
            ),
            Self::MaximumDepthAboveHardLimit {
                requested,
                hard_limit,
            } => write!(
                formatter,
                "configured maximum depth {requested} exceeds the hard limit of {hard_limit}"
            ),
            Self::MaximumDepthExceeded {
                id,
                path,
                depth,
                maximum,
            } => write!(
                formatter,
                "item {id:?} at {path} has depth {depth}, exceeding the configured maximum of {maximum}"
            ),
        }
    }
}

impl Error for ValidationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidIcon { reason, .. } => Some(reason),
            Self::InvalidExec { reason, .. } => Some(reason),
            Self::InvalidDesktopEntry { reason, .. } => Some(reason),
            Self::InvalidOpen { reason, .. } => Some(reason),
            _ => None,
        }
    }
}

fn find_item<'menu>(item: &'menu MenuItem, id: &str) -> Option<&'menu MenuItem> {
    if item.id() == id {
        return Some(item);
    }
    item.children()?
        .iter()
        .find_map(|child| find_item(child, id))
}

fn validate_angles(
    items: &[MenuItem],
    layout: crate::layout::ItemLayout,
) -> Result<(), ValidationError> {
    if layout == crate::layout::ItemLayout::Equal {
        return Ok(());
    }
    for (index, item) in items.iter().enumerate() {
        if let Some(angle) = item.angle()
            && let Some(first) = items[..index]
                .iter()
                .find(|other| other.angle() == Some(angle))
        {
            return Err(ValidationError::DuplicateAngle {
                first_id: first.id().to_owned(),
                duplicate_id: item.id().to_owned(),
            });
        }
    }
    Ok(())
}

fn validate_id(id: &str, path: &MenuPath) -> Result<(), ValidationError> {
    if id.trim().is_empty() {
        Err(ValidationError::BlankId { path: path.clone() })
    } else {
        Ok(())
    }
}

fn validate_child_count(
    id: &str,
    path: &MenuPath,
    child_count: usize,
) -> Result<(), ValidationError> {
    if child_count > MAX_CHILDREN_PER_RING {
        Err(ValidationError::TooManyChildren {
            id: id.to_owned(),
            path: path.clone(),
            child_count,
            maximum: MAX_CHILDREN_PER_RING,
        })
    } else {
        Ok(())
    }
}

fn validate_item<'menu>(
    item: &'menu MenuItem,
    indices: &mut Vec<usize>,
    depth: usize,
    maximum_depth: usize,
    layout: crate::layout::ItemLayout,
    seen: &mut HashMap<&'menu str, MenuPath>,
) -> Result<(), ValidationError> {
    let path = MenuPath::from_indices(indices);
    if depth > maximum_depth {
        return Err(ValidationError::MaximumDepthExceeded {
            id: item.id().to_owned(),
            path,
            depth,
            maximum: maximum_depth,
        });
    }

    validate_id(item.id(), &path)?;
    if let Some(first_path) = seen.get(item.id()) {
        return Err(ValidationError::DuplicateId {
            id: item.id().to_owned(),
            first_path: first_path.clone(),
            duplicate_path: path,
        });
    }
    let previous = seen.insert(item.id(), path.clone());
    debug_assert!(previous.is_none());

    if let Some(icon) = item.icon()
        && let Err(reason) = validate_icon_reference(icon)
    {
        return Err(ValidationError::InvalidIcon {
            id: item.id().to_owned(),
            path,
            reason,
        });
    }

    match item {
        MenuItem::Branch { id, children, .. } => {
            validate_child_count(id, &path, children.len())?;
            validate_angles(children, layout)?;

            for (index, child) in children.iter().enumerate() {
                indices.push(index);
                validate_item(child, indices, depth + 1, maximum_depth, layout, seen)?;
                indices.pop();
            }
        }
        MenuItem::Leaf { id, action, .. } => match action {
            Action::Exec { argv } => {
                let reason = if argv.is_empty() {
                    Some(ExecValidationError::EmptyArgv)
                } else if argv[0].trim().is_empty() {
                    Some(ExecValidationError::BlankExecutable)
                } else {
                    None
                };

                if let Some(reason) = reason {
                    return Err(ValidationError::InvalidExec {
                        id: id.clone(),
                        path,
                        reason,
                    });
                }
            }
            Action::DesktopEntry {
                id: desktop_entry_id,
            } => {
                if let Err(reason) = validate_desktop_entry_id(desktop_entry_id) {
                    return Err(ValidationError::InvalidDesktopEntry {
                        id: id.clone(),
                        path,
                        reason,
                    });
                }
            }
            Action::Open { target } => {
                if let Err(reason) = validate_open_target(target) {
                    return Err(ValidationError::InvalidOpen {
                        id: id.clone(),
                        path,
                        reason,
                    });
                }
            }
            Action::Callback { .. } | Action::Input { .. } => {}
        },
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec_leaf(id: &str) -> MenuItem {
        MenuItem::leaf(id, id, Action::exec([id]))
    }

    #[test]
    fn validates_a_nested_tree_and_preserves_child_order() {
        let menu = Menu::new(
            "main",
            vec![
                MenuItem::branch(
                    "tools",
                    "Tools",
                    vec![
                        exec_leaf("editor"),
                        MenuItem::branch(
                            "system",
                            "System",
                            vec![exec_leaf("terminal"), exec_leaf("files")],
                        ),
                    ],
                ),
                exec_leaf("lock"),
            ],
        );

        assert_eq!(menu.validate(), Ok(()));
        assert_eq!(
            menu.items.iter().map(MenuItem::id).collect::<Vec<_>>(),
            ["tools", "lock"]
        );
        let tools = menu.items[0].children().expect("tools is a branch");
        assert_eq!(
            tools.iter().map(MenuItem::id).collect::<Vec<_>>(),
            ["editor", "system"]
        );
        let system = tools[1].children().expect("system is a branch");
        assert_eq!(
            system.iter().map(MenuItem::id).collect::<Vec<_>>(),
            ["terminal", "files"]
        );
        assert_eq!(
            menu.item_by_id("terminal").map(MenuItem::label),
            Some("terminal")
        );
        assert_eq!(menu.item_by_id("tools").map(MenuItem::label), Some("Tools"));
        assert!(menu.item_by_id("missing").is_none());
    }

    #[test]
    fn resolves_rings_by_stable_branch_id_path() {
        let menu = Menu::new(
            "main",
            vec![
                MenuItem::branch(
                    "tools",
                    "Tools",
                    vec![
                        exec_leaf("editor"),
                        MenuItem::branch("system", "System", vec![exec_leaf("terminal")]),
                    ],
                ),
                exec_leaf("browser"),
            ],
        );

        assert_eq!(
            menu.ring(&[])
                .unwrap()
                .iter()
                .map(MenuItem::id)
                .collect::<Vec<_>>(),
            ["tools", "browser"]
        );
        assert_eq!(
            menu.ring(&["tools".to_owned()])
                .unwrap()
                .iter()
                .map(MenuItem::id)
                .collect::<Vec<_>>(),
            ["editor", "system"]
        );
        assert_eq!(
            menu.ring(&["tools".to_owned(), "system".to_owned()])
                .unwrap()
                .iter()
                .map(MenuItem::id)
                .collect::<Vec<_>>(),
            ["terminal"]
        );
        assert!(menu.ring(&["browser".to_owned()]).is_none());
        assert!(menu.ring(&["system".to_owned()]).is_none());
        assert!(
            menu.ring(&["tools".to_owned(), "missing".to_owned()])
                .is_none()
        );
    }

    #[test]
    fn resolves_the_branch_that_owns_a_nested_ring() {
        let menu = Menu::new(
            "main",
            vec![MenuItem::branch(
                "tools",
                "Tools",
                vec![MenuItem::branch(
                    "system",
                    "System",
                    vec![exec_leaf("terminal")],
                )],
            )],
        );

        assert_eq!(
            menu.branch_at_path(&["tools".to_owned()])
                .map(MenuItem::label),
            Some("Tools")
        );
        assert_eq!(
            menu.branch_at_path(&["tools".to_owned(), "system".to_owned()])
                .map(MenuItem::label),
            Some("System")
        );
        assert!(menu.branch_at_path(&[]).is_none());
        assert!(menu.branch_at_path(&["missing".to_owned()]).is_none());
    }

    #[test]
    fn reports_duplicates_across_separate_branches() {
        let menu = Menu::new(
            "main",
            vec![
                MenuItem::branch("left", "Left", vec![exec_leaf("shared")]),
                MenuItem::branch("right", "Right", vec![exec_leaf("shared")]),
            ],
        );

        assert_eq!(
            menu.validate(),
            Err(ValidationError::DuplicateId {
                id: "shared".into(),
                first_path: MenuPath(vec![0, 0]),
                duplicate_path: MenuPath(vec![1, 0]),
            })
        );
    }

    #[test]
    fn branch_and_leaf_are_mutually_exclusive_by_construction() {
        let branch = MenuItem::branch("branch", "Branch", vec![exec_leaf("child")]);
        let leaf = exec_leaf("leaf");

        assert!(branch.is_branch());
        assert!(!branch.is_leaf());
        assert!(branch.children().is_some());
        assert!(branch.action().is_none());
        assert_eq!(branch.icon(), None);

        assert!(leaf.is_leaf());
        assert!(!leaf.is_branch());
        assert!(leaf.children().is_none());
        assert!(leaf.action().is_some());
        assert_eq!(leaf.icon(), None);
    }

    #[test]
    fn branch_and_leaf_icon_constructors_preserve_references_as_data() {
        let branch = MenuItem::branch_with_icon(
            "branch",
            "Branch",
            "applications-utilities",
            vec![exec_leaf("child")],
        );
        let leaf = MenuItem::leaf_with_icon(
            "leaf",
            "Leaf",
            "/home/user/icon with spaces.svg",
            Action::exec(["leaf"]),
        );

        assert_eq!(branch.icon(), Some("applications-utilities"));
        assert_eq!(leaf.icon(), Some("/home/user/icon with spaces.svg"));
        assert_eq!(branch.children().expect("branch children")[0].icon(), None);
    }

    #[test]
    fn action_variants_expose_only_their_own_payload() {
        let exec = Action::exec(["tool", "argument"]);
        assert_eq!(
            exec.exec_argv().expect("exec action has argv"),
            ["tool", "argument"]
        );
        assert_eq!(exec.desktop_entry_id(), None);
        assert_eq!(exec.open_target(), None);

        let desktop = Action::desktop_entry("org.example.Tool.desktop");
        assert_eq!(desktop.exec_argv(), None);
        assert_eq!(desktop.desktop_entry_id(), Some("org.example.Tool.desktop"));
        assert_eq!(desktop.open_target(), None);

        let open = Action::open("https://example.com/path");
        assert_eq!(open.exec_argv(), None);
        assert_eq!(open.desktop_entry_id(), None);
        assert_eq!(open.open_target(), Some("https://example.com/path"));
    }

    #[test]
    fn accepts_an_empty_branch() {
        let menu = Menu::new("main", vec![MenuItem::branch("empty", "Empty", Vec::new())]);

        menu.validate().unwrap();
    }

    #[test]
    fn rejects_an_empty_root_menu() {
        let menu = Menu::new("empty", Vec::new());

        assert_eq!(
            menu.validate(),
            Err(ValidationError::EmptyMenu { id: "empty".into() })
        );
    }

    #[test]
    fn enforces_the_shared_child_count_limit_at_every_ring() {
        let too_many = || {
            (0..=MAX_CHILDREN_PER_RING)
                .map(|index| exec_leaf(&format!("leaf-{index}")))
                .collect::<Vec<_>>()
        };
        let child_count = MAX_CHILDREN_PER_RING + 1;

        let root = Menu::new("main", too_many());
        assert_eq!(
            root.validate(),
            Err(ValidationError::TooManyChildren {
                id: "main".into(),
                path: MenuPath::root(),
                child_count,
                maximum: MAX_CHILDREN_PER_RING,
            })
        );

        let branch = Menu::new(
            "main",
            vec![MenuItem::branch("crowded", "Crowded", too_many())],
        );
        assert_eq!(
            branch.validate(),
            Err(ValidationError::TooManyChildren {
                id: "crowded".into(),
                path: MenuPath(vec![0]),
                child_count,
                maximum: MAX_CHILDREN_PER_RING,
            })
        );
    }

    #[test]
    fn rejects_empty_argv_and_blank_executable() {
        let empty = Menu::new(
            "main",
            vec![MenuItem::leaf(
                "empty-argv",
                "Empty argv",
                Action::Exec { argv: Vec::new() },
            )],
        );
        assert_eq!(
            empty.validate(),
            Err(ValidationError::InvalidExec {
                id: "empty-argv".into(),
                path: MenuPath(vec![0]),
                reason: ExecValidationError::EmptyArgv,
            })
        );

        let blank = Menu::new(
            "main",
            vec![MenuItem::leaf(
                "blank-executable",
                "Blank executable",
                Action::exec([" \t\n", "valid-empty-and-other-arguments-are-allowed"]),
            )],
        );
        assert_eq!(
            blank.validate(),
            Err(ValidationError::InvalidExec {
                id: "blank-executable".into(),
                path: MenuPath(vec![0]),
                reason: ExecValidationError::BlankExecutable,
            })
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_application_ids_are_names_not_paths_or_streams() {
        for id in ["notepad.exe", "Tools!Write a note.LNK"] {
            assert!(validate_desktop_entry_id(id).is_ok());
        }
        for id in [
            r"C:\temp\tool.exe",
            r"..\tool.exe",
            "app.txt:tool.exe",
            "C:tool.exe",
            "bad.bat",
        ] {
            assert!(validate_desktop_entry_id(id).is_err());
        }
    }

    #[test]
    fn validates_desktop_entry_ids_without_echoing_payloads() {
        for (value, reason) in [
            ("", DesktopEntryValidationError::Blank),
            (
                " app.desktop",
                DesktopEntryValidationError::SurroundingWhitespace,
            ),
            ("app", DesktopEntryValidationError::MissingDesktopSuffix),
            (
                "-app.desktop",
                DesktopEntryValidationError::StartsWithOption,
            ),
            (
                "nested/app.desktop",
                DesktopEntryValidationError::ContainsPathSeparator,
            ),
            (
                "app\n.desktop",
                DesktopEntryValidationError::ContainsControl,
            ),
        ] {
            assert_eq!(validate_desktop_entry_id(value), Err(reason));
        }
        let oversized = format!("{}.desktop", "a".repeat(MAX_DESKTOP_ENTRY_ID_BYTES));
        assert_eq!(
            validate_desktop_entry_id(&oversized),
            Err(DesktopEntryValidationError::TooLong)
        );
        assert_eq!(validate_desktop_entry_id("firefox.desktop"), Ok(()));
        assert_eq!(
            validate_desktop_entry_id("Slay the Spire 2.desktop"),
            Ok(())
        );

        let secret = "secret/path.desktop";
        let menu = Menu::new(
            "main",
            vec![MenuItem::leaf(
                "application",
                "Application",
                Action::desktop_entry(secret),
            )],
        );
        let error = menu.validate().expect_err("path-like ID must be rejected");
        assert!(matches!(
            error,
            ValidationError::InvalidDesktopEntry {
                reason: DesktopEntryValidationError::ContainsPathSeparator,
                ..
            }
        ));
        assert!(!format!("{error}").contains(secret));
        assert!(!format!("{error:?}").contains(secret));
    }

    #[test]
    fn validates_open_targets_without_echoing_payloads() {
        for (value, reason) in [
            ("", OpenValidationError::Blank),
            (
                " https://example.com",
                OpenValidationError::SurroundingWhitespace,
            ),
            (
                "relative/file",
                OpenValidationError::RelativePathWithoutUriScheme,
            ),
            (
                "https://example.com\nsecret",
                OpenValidationError::ContainsControl,
            ),
        ] {
            assert_eq!(validate_open_target(value), Err(reason));
        }
        let oversized = format!("https://example.com/{}", "a".repeat(MAX_OPEN_TARGET_BYTES));
        assert_eq!(
            validate_open_target(&oversized),
            Err(OpenValidationError::TooLong)
        );
        for valid in [
            #[cfg(unix)]
            "/home/user/file with spaces.txt",
            #[cfg(windows)]
            r"C:\Users\person\file with spaces.txt",
            "https://example.com/path?q=one%20two",
            "mailto:user@example.com",
            "file:///home/user/file.txt",
        ] {
            assert_eq!(validate_open_target(valid), Ok(()));
        }

        let secret = "private/relative-target";
        let menu = Menu::new(
            "main",
            vec![MenuItem::leaf("document", "Document", Action::open(secret))],
        );
        let error = menu
            .validate()
            .expect_err("relative open target must be rejected");
        assert!(matches!(
            error,
            ValidationError::InvalidOpen {
                reason: OpenValidationError::RelativePathWithoutUriScheme,
                ..
            }
        ));
        assert!(!format!("{error}").contains(secret));
        assert!(!format!("{error:?}").contains(secret));
    }

    #[test]
    fn validates_icon_references_without_echoing_payloads() {
        for (value, reason) in [
            ("", IconValidationError::Blank),
            ("   ", IconValidationError::Blank),
            (
                " applications-utilities",
                IconValidationError::SurroundingWhitespace,
            ),
            (
                "applications\nprivate",
                IconValidationError::ContainsControl,
            ),
        ] {
            assert_eq!(validate_icon_reference(value), Err(reason));
        }
        let oversized = "i".repeat(MAX_ICON_REFERENCE_BYTES + 1);
        assert_eq!(
            validate_icon_reference(&oversized),
            Err(IconValidationError::TooLong)
        );
        for valid in [
            "applications-utilities",
            "org.example.Application",
            "/home/user/icon with spaces.svg",
            "значок-приложения",
        ] {
            assert_eq!(validate_icon_reference(valid), Ok(()));
        }

        let branch_secret = "private\nbranch-icon";
        let branch_menu = Menu::new(
            "main",
            vec![MenuItem::branch_with_icon(
                "tools",
                "Tools",
                branch_secret,
                vec![exec_leaf("terminal")],
            )],
        );
        let branch_error = branch_menu
            .validate()
            .expect_err("control character must reject a branch icon");
        assert!(matches!(
            branch_error,
            ValidationError::InvalidIcon {
                reason: IconValidationError::ContainsControl,
                ..
            }
        ));
        assert!(!format!("{branch_error}").contains(branch_secret));
        assert!(!format!("{branch_error:?}").contains(branch_secret));

        let leaf_secret = "private\nleaf-icon";
        let leaf_menu = Menu::new(
            "main",
            vec![MenuItem::leaf_with_icon(
                "editor",
                "Editor",
                leaf_secret,
                Action::exec(["editor"]),
            )],
        );
        let leaf_error = leaf_menu
            .validate()
            .expect_err("control character must reject a leaf icon");
        assert!(matches!(
            leaf_error,
            ValidationError::InvalidIcon {
                reason: IconValidationError::ContainsControl,
                ..
            }
        ));
        assert!(!format!("{leaf_error}").contains(leaf_secret));
        assert!(!format!("{leaf_error:?}").contains(leaf_secret));
    }

    #[test]
    fn accepts_every_supported_action_variant_in_one_tree() {
        let menu = Menu::new(
            "main",
            vec![
                MenuItem::leaf("exec", "Exec", Action::exec(["true"])),
                MenuItem::leaf(
                    "desktop",
                    "Desktop",
                    Action::desktop_entry("org.example.Tool.desktop"),
                ),
                MenuItem::leaf("open", "Open", Action::open("https://example.com")),
            ],
        );

        assert_eq!(menu.validate(), Ok(()));
    }

    #[test]
    fn rejects_blank_menu_and_item_ids() {
        let blank_menu = Menu::new(" \n", vec![exec_leaf("leaf")]);
        assert_eq!(
            blank_menu.validate(),
            Err(ValidationError::BlankId {
                path: MenuPath::root(),
            })
        );

        let blank_item = Menu::new("main", vec![exec_leaf("\t")]);
        assert_eq!(
            blank_item.validate(),
            Err(ValidationError::BlankId {
                path: MenuPath(vec![0]),
            })
        );
    }

    #[test]
    fn validates_up_to_sixteen_item_levels() {
        fn nested_menu(depth: usize) -> Menu {
            let mut item = exec_leaf(&format!("item-{depth}"));
            for level in (1..depth).rev() {
                item =
                    MenuItem::branch(format!("item-{level}"), format!("Item {level}"), vec![item]);
            }
            Menu::new("main", vec![item])
        }

        assert_eq!(nested_menu(4).validate(), Ok(()));
        assert_eq!(nested_menu(16).validate(), Ok(()));
        assert!(matches!(
            nested_menu(17).validate(),
            Err(ValidationError::MaximumDepthExceeded {
                depth: 17,
                maximum: 16,
                ..
            })
        ));
    }

    #[test]
    fn enforces_configured_and_hard_depth_boundaries() {
        let menu = Menu::new(
            "main",
            vec![MenuItem::branch(
                "one",
                "One",
                vec![MenuItem::branch("two", "Two", vec![exec_leaf("three")])],
            )],
        );

        assert_eq!(menu.validate_with_max_depth(3), Ok(()));
        assert_eq!(
            menu.validate_with_max_depth(2),
            Err(ValidationError::MaximumDepthExceeded {
                id: "three".into(),
                path: MenuPath(vec![0, 0, 0]),
                depth: 3,
                maximum: 2,
            })
        );
        assert_eq!(menu.validate_with_max_depth(HARD_MAX_DEPTH), Ok(()));
        assert_eq!(
            menu.validate_with_max_depth(HARD_MAX_DEPTH + 1),
            Err(ValidationError::MaximumDepthAboveHardLimit {
                requested: HARD_MAX_DEPTH + 1,
                hard_limit: HARD_MAX_DEPTH,
            })
        );
    }

    #[test]
    fn menu_and_items_share_the_same_id_namespace() {
        let menu = Menu::new("main", vec![exec_leaf("main")]);

        assert_eq!(
            menu.validate(),
            Err(ValidationError::DuplicateId {
                id: "main".into(),
                first_path: MenuPath::root(),
                duplicate_path: MenuPath(vec![0]),
            })
        );
    }

    #[test]
    fn error_messages_include_human_readable_context() {
        let error = ValidationError::DuplicateId {
            id: "same".into(),
            first_path: MenuPath(vec![0, 1]),
            duplicate_path: MenuPath(vec![2]),
        };

        assert_eq!(
            error.to_string(),
            "duplicate stable ID \"same\" at menu.items[2]; first used at menu.items[0].children[1]"
        );
    }
}
