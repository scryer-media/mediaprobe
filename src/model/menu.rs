//! A Blu-ray or DVD disc's own menu, as `read_disc_menu` reads it.

use serde::{Deserialize, Serialize};

/// Whether a disc's menu could be read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscMenuStatus {
    /// The disc has no menu that could be found: no Blu-ray index, no top
    /// menu or first play that plays a playlist, or no menu graphics in the
    /// clips those playlists play; or, on a DVD, no menu program chain whose
    /// first cell shows buttons.
    #[default]
    None,
    /// The menu was read; [`DiscMenu::pages`] holds it.
    Available,
    /// The index runs a Java (BD-J) object for the top menu, first play or a
    /// title. Java menus are not read.
    Java,
    /// The menu's files are malformed, encrypted or past the reader's
    /// bounds.
    Unreadable,
}

/// A disc's menu: a Blu-ray's HDMV menu or a DVD's menus, their pages and
/// buttons, and what each button leads to. The menu is read, never run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscMenu {
    /// Whether the menu could be read.
    pub status: DiscMenuStatus,
    /// The menu's pages, in the order the disc lists them; empty unless
    /// `status` is `available`.
    pub pages: Vec<MenuPage>,
}

/// One page of a disc menu. A DVD page is one menu program chain, as its
/// first cell shows it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuPage {
    /// The page's number in the menu, from 0 in the order the pages are
    /// read, unique on the disc; `page` targets name it. A Blu-ray page
    /// is also named by [`playlist`](Self::playlist) and
    /// [`graphics_page`](Self::graphics_page), a DVD page by
    /// [`program_chain`](Self::program_chain).
    pub id: u8,
    /// The width of the video the page is drawn over, in pixels.
    pub width: u16,
    /// The height of that video, in pixels.
    pub height: u16,
    /// The video frame the page is drawn over.
    pub background: MenuBackground,
    /// The page's buttons, in the order the disc lists them.
    pub buttons: Vec<MenuButton>,
    /// DVD: the menu program chain the page is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program_chain: Option<MenuProgramChain>,
    /// Blu-ray: the playlist whose interactive graphics carry the page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist: Option<u32>,
    /// Blu-ray: the page's id in that playlist's graphics, as the disc's
    /// commands name it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graphics_page: Option<u8>,
    /// Blu-ray: the index titles found to play that playlist, in the order
    /// they were followed: `0` is the top menu, `0xffff` first play, and
    /// others are titles the top menu, first play or another page's
    /// buttons lead to.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub titles: Vec<u32>,
    /// Blu-ray: whether the page is a pop-up menu, shown over a playing
    /// title only when the viewer asks for it. Its [`playlist`](Self::playlist)
    /// is then a title with a menu of its own, not a menu, and a button
    /// that leads to that playlist plays the title. `false` for a page
    /// that is always on show.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pop_up: bool,
    /// DVD: the subpicture the page's buttons are drawn from; `None` on a
    /// Blu-ray, and on a DVD page whose subpicture is scrambled or was not
    /// found in the page's first cell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subpicture: Option<MenuSubpicture>,
}

/// Which DVD menu program chain a page is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuProgramChain {
    /// The title set whose menus hold it, `0` for the video manager's.
    pub title_set: u8,
    /// Its number among that domain's menu program chains, from 1.
    pub number: u16,
    /// The language unit it is read from, as a two-letter code; `None` when
    /// its code is not a language.
    pub language: Option<String>,
}

/// A DVD subpicture unit, as the disc carries it: a two-bit run-length
/// image, its display area and its colours, the way a menu shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuSubpicture {
    /// The whole unit: its size, the offset of its control sequences, the
    /// two fields' run-length data and the control sequences.
    pub data: Vec<u8>,
    /// The program chain's 16 colours, three bytes each: Y, Cr and Cb.
    pub palette: Vec<u8>,
}

/// Where a menu page's background video is.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuBackground {
    /// The clip's path inside the disc, as [`DiscSegment::path`](crate::DiscSegment::path)
    /// spells it.
    pub clip: String,
    /// Seconds after the play item's IN time at which the page is shown.
    pub time: f64,
    /// Seconds after the play item's IN time of a frame to show behind the
    /// page: one where its artwork has settled, past the fade or animation
    /// a menu's video opens with and before the one it closes its loop
    /// with. Blu-ray: midway from when the page is shown to the play
    /// item's OUT time. DVD: when the highlight starts, which the disc sets
    /// for when the menu is ready.
    pub frame: f64,
}

/// A rectangle on a menu page, in pixels from its top left corner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuRect {
    /// Pixels from the page's left edge.
    pub x: u16,
    /// Pixels from the page's top edge.
    pub y: u16,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
}

/// One button of a menu page.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuButton {
    /// The button's id, as the disc's commands name it.
    pub id: u16,
    /// Blu-ray: whether the button runs its commands as soon as it is
    /// selected, without waiting to be activated. A page whose every button
    /// does so passes straight on to where they lead; it is never shown
    /// for a choice.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub auto_action: bool,
    /// Where the button is drawn; its size is that of its normal image, or
    /// zero when it has none.
    pub rect: MenuRect,
    /// The button as drawn when it is not selected; `None` when it has no
    /// image or the image cannot be decoded.
    pub image: Option<MenuImage>,
    /// The button as drawn when it is selected; `None` as for `image`.
    pub selected_image: Option<MenuImage>,
    /// The button as drawn when it is activated; `None` as for `image`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activated_image: Option<MenuImage>,
    /// DVD: the colours the page's subpicture takes inside the button's
    /// rectangle when it is selected and when it is activated. A DVD button
    /// has no images of its own; it is drawn from the page's
    /// [`subpicture`](MenuPage::subpicture). `None` on a Blu-ray, and on a
    /// DVD button with no highlight colours.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub highlight: Option<MenuHighlight>,
    /// What the button's commands lead to, in the order they were found,
    /// with repeats left out. A movie object the commands jump to is
    /// followed, and what it starts is listed instead.
    pub targets: Vec<MenuTarget>,
}

/// A DVD button's highlight colours.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuHighlight {
    /// While the button is selected.
    pub selected: MenuColours,
    /// While the button is activated.
    pub activated: MenuColours,
}

/// The colours of a DVD subpicture's four pixel values: background,
/// pattern, first and second emphasis.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuColours {
    /// Each pixel value's entry in the subpicture's 16-colour palette.
    pub colours: [u8; 4],
    /// Each pixel value's contrast, 0 transparent to 15 opaque.
    pub contrasts: [u8; 4],
}

/// A palette image: one palette index per pixel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuImage {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// 256 entries of four bytes each: Y, Cr, Cb and transparency (0 is
    /// fully transparent), as the disc defines them. An entry the disc does
    /// not define is all zero.
    pub palette: Vec<u8>,
    /// `width * height` palette indexes, row by row from the top.
    pub pixels: Vec<u8>,
}

/// What kind of thing a menu button leads to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuTargetKind {
    /// A playlist, by its number.
    #[default]
    Playlist,
    /// An index title: `0` is the top menu, `0xffff` first play. On a DVD,
    /// a title of the disc's title table, from 1, as
    /// [`DiscTitle::id`](crate::DiscTitle::id) numbers it, and `0xffff`
    /// first play.
    Title,
    /// Another page of the menu, by its [`id`](MenuPage::id); `number` is
    /// `None` when the page the commands name was not read.
    Page,
    /// A movie object that could not be followed.
    Object,
    /// DVD: a chapter of a title; `number` is the title, as for `title`,
    /// and [`chapter`](MenuTarget::chapter) the chapter, from 1.
    Chapter,
    /// DVD: a menu program chain that is not one of the pages, by its
    /// number in the domain [`title_set`](MenuTarget::title_set) names;
    /// `number` is `None` when the disc defines no such menu.
    Menu,
}

/// One thing a menu button leads to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuTarget {
    /// What kind of thing the target is.
    pub kind: MenuTargetKind,
    /// The playlist, title, page or object number; `None` when it is taken
    /// from a value the button's commands do not set.
    pub number: Option<u32>,
    /// The primary audio stream number the commands select on the way;
    /// `None` when they select none or it is not known.
    pub audio: Option<u16>,
    /// The subtitle stream number the commands select on the way; `None` as
    /// for `audio`.
    pub subtitle: Option<u16>,
    /// Whether the target depends on a value the button's commands do not
    /// set: its number, or a branch taken on the way to it. The disc may
    /// never reach a computed target.
    pub computed: bool,
    /// DVD: the chapter of a `chapter` target, from 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chapter: Option<u32>,
    /// DVD: the title set whose menus a `menu` target is in, `0` for the
    /// video manager's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_set: Option<u8>,
    /// Blu-ray: the numbered index title whose movie object the commands
    /// went on in on the way to the target, when they jumped to one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<u32>,
    /// Where a `playlist` target comes, from 0, in the run of playlists one
    /// path of the commands plays one after another, as a "play all"
    /// button does; `None` when the path plays this one alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u16>,
    /// Blu-ray: the mark a `playlist` target starts at, from 0, in the
    /// playlist's mark table, which numbers its chapters'
    /// [`id`](crate::Chapter::id)s; `None` when it starts at the beginning or
    /// the mark is not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mark: Option<u32>,
    /// Blu-ray: the play item a `playlist` target starts at, from 0, when
    /// the commands play the playlist from one of its items; `None` when it
    /// starts at the beginning or at a mark. A target whose item the
    /// commands do not set is [`computed`](Self::computed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<u32>,
}
