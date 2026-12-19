//! A Blu-ray disc's own menu, as `read_disc_menu` reads it.

use serde::{Deserialize, Serialize};

/// Whether a disc's menu could be read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscMenuStatus {
    /// The disc has no menu that could be found: no Blu-ray index, no top
    /// menu or first play that plays a playlist, or no menu graphics in the
    /// clips those playlists play.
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

/// A Blu-ray disc's HDMV menu: its pages and buttons, and what each button
/// leads to. The menu is read, never run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscMenu {
    /// Whether the menu could be read.
    pub status: DiscMenuStatus,
    /// The menu's pages, in the order the disc lists them; empty unless
    /// `status` is `available`.
    pub pages: Vec<MenuPage>,
}

/// One page of a disc menu.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuPage {
    /// The page's id, as the disc's commands name it.
    pub id: u8,
    /// The width of the video the page is drawn over, in pixels.
    pub width: u16,
    /// The height of that video, in pixels.
    pub height: u16,
    /// The video frame the page is drawn over.
    pub background: MenuBackground,
    /// The page's buttons, in the order the disc lists them.
    pub buttons: Vec<MenuButton>,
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
    /// Where the button is drawn; its size is that of its normal image, or
    /// zero when it has none.
    pub rect: MenuRect,
    /// The button as drawn when it is not selected; `None` when it has no
    /// image or the image cannot be decoded.
    pub image: Option<MenuImage>,
    /// The button as drawn when it is selected; `None` as for `image`.
    pub selected_image: Option<MenuImage>,
    /// What the button's commands lead to, in the order they were found,
    /// with repeats left out. A movie object the commands jump to is
    /// followed, and what it starts is listed instead.
    pub targets: Vec<MenuTarget>,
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
    /// An index title: `0` is the top menu, `0xffff` first play.
    Title,
    /// Another page of the same menu, by its id.
    Page,
    /// A movie object that could not be followed.
    Object,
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
}
