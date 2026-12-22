//! A Blu-ray disc's HDMV menu: the interactive graphics stream of the clips
//! its top menu and first play present, and what each button leads to. A
//! DVD's menus are read by [`dvd`].
//!
//! Nothing is run. The graphics are decoded from the first complete display
//! set in those clips, and each button's commands are followed through the
//! movie objects by [`hdmv::button_targets`]. The titles those buttons lead
//! to are followed in turn, and each playlist they play whose clips carry
//! interactive graphics adds its pages, until the bounds below are reached.
//!
//! The interactive composition, its pages, button overlap groups and
//! buttons are laid out as libbluray's `ig_decode.c` reads them
//! (`_decode_interactive_composition`, `_decode_page`, `_decode_bog`,
//! `_decode_button`); no code is copied.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::io::{Seek, SeekFrom};
use std::ops::RangeInclusive;

use super::folder::{self, DiscFolder};
use super::hdmv::{self, Command};
use super::image::{ImageError, ImageFile};
use super::navigation;
use crate::container::ts::{self, Pes, PesAssembler};
use crate::source::{BoundedSource, ExtentSource, MediaSource};
use crate::{
    DiscMenu, DiscMenuStatus, DiscTitle, MenuBackground, MenuButton, MenuImage, MenuPage, MenuRect,
    MenuTargetKind, ProbeError,
};

/// Bytes one menu read may take from the folder.
const READ_BUDGET: u64 = 512 * 1024 * 1024;
/// Reads and seeks one menu read may make.
const IO_LIMIT: u64 = 65_536;
/// Bytes of one clip read in search of its graphics.
const CLIP_READ_LIMIT: u64 = 128 * 1024 * 1024;
/// Playlists read in search of pages, over every title followed.
const PLAYLIST_LIMIT: usize = 16;
/// Index titles followed from the top menu, first play and pages.
const TITLE_LIMIT: usize = 32;
/// The index title numbers of the top menu and first play.
const TOP_MENU: u32 = 0;
const FIRST_PLAY: u32 = 0xffff;
/// Clips read in search of the graphics.
const CLIP_LIMIT: usize = 16;
/// Movie objects followed from the top menu and first play.
const OBJECT_LIMIT: usize = 64;
/// Pages one menu may have.
const PAGE_LIMIT: usize = 256;
/// Buttons one page may have.
const BUTTON_LIMIT: usize = 512;
/// Width and height an image may have.
const IMAGE_SIDE_LIMIT: u16 = 4096;
/// Bytes one menu may hold: graphics segments as they are reassembled, and
/// decoded images.
const MENU_BYTES: usize = 64 * 1024 * 1024;
/// The packet ids that carry interactive graphics.
const GRAPHICS_PIDS: RangeInclusive<u16> = 0x1400..=0x141f;
/// Bytes of a palette: 256 entries of Y, Cr, Cb and transparency.
const PALETTE_BYTES: usize = 1024;
/// The object id that names no object.
const NO_OBJECT: u16 = 0xffff;

const SEGMENT_PALETTE: u8 = 0x14;
const SEGMENT_OBJECT: u8 = 0x15;
const SEGMENT_COMPOSITION: u8 = 0x18;
const SEGMENT_END: u8 = 0x80;

/// The menu cannot be read: malformed, encrypted or past a bound.
#[derive(Debug)]
struct Unreadable;
impl From<ImageError> for Unreadable {
    fn from(_: ImageError) -> Self {
        Self
    }
}
impl From<ProbeError> for Unreadable {
    fn from(_: ProbeError) -> Self {
        Self
    }
}
impl From<std::io::Error> for Unreadable {
    fn from(_: std::io::Error) -> Self {
        Self
    }
}
type Result<T> = std::result::Result<T, Unreadable>;

fn status(status: DiscMenuStatus) -> DiscMenu {
    DiscMenu {
        status,
        pages: Vec::new(),
    }
}

/// Reads the menu of the disc in `folder`, a DVD's in its `language` unit
/// when it has one.
pub(crate) fn read(folder: &mut dyn DiscFolder, language: Option<&str>) -> DiscMenu {
    read_menu(folder, language).unwrap_or_else(|Unreadable| status(DiscMenuStatus::Unreadable))
}

fn read_menu(folder: &mut dyn DiscFolder, language: Option<&str>) -> Result<DiscMenu> {
    let (image, source) = folder::open(folder)?;
    let mut source = BoundedSource::new(source, READ_BUDGET).with_io_limit(IO_LIMIT);
    let source: &mut dyn MediaSource = &mut source;
    if !image.files.contains_key("BDMV/INDEX.BDMV")
        && image.files.contains_key("VIDEO_TS/VIDEO_TS.IFO")
    {
        return dvd::read(&image, source, language);
    }
    let Some(index) = image.files.get("BDMV/INDEX.BDMV") else {
        return Ok(status(DiscMenuStatus::None));
    };
    let mut navigation_budget = super::NAVIGATION_BUDGET;
    let index = navigation::index(&super::read_navigation(
        source,
        index,
        &mut navigation_budget,
    )?)?;
    let entries = || {
        index
            .first_play
            .iter()
            .chain(&index.top_menu)
            .chain(&index.titles)
    };
    if entries().any(|entry| entry.java_object.is_some()) {
        return Ok(status(DiscMenuStatus::Java));
    }
    let starts: Vec<(u32, usize)> = [(TOP_MENU, &index.top_menu), (FIRST_PLAY, &index.first_play)]
        .into_iter()
        .filter_map(|(title, entry)| Some((title, usize::from(entry.as_ref()?.movie_object?))))
        .collect();
    if starts.is_empty() {
        return Ok(status(DiscMenuStatus::None));
    }
    let objects = image.files.get("BDMV/MOVIEOBJECT.BDMV").ok_or(Unreadable)?;
    let objects = navigation::movie_object_commands(&super::read_navigation(
        source,
        objects,
        &mut navigation_budget,
    )?)?;
    let title_objects: Vec<Option<usize>> = index
        .titles
        .iter()
        .map(|entry| entry.movie_object.map(usize::from))
        .collect();
    let no_menus = BTreeSet::new();
    let steps = Cell::new(hdmv::MENU_STEP_LIMIT);
    let disc = hdmv::Disc {
        objects: &objects,
        titles: index.titles.len() as u32,
        title_objects: &title_objects,
        menus: &no_menus,
        top_menu: index.top_menu.is_some(),
        first_play: index.first_play.is_some(),
        steps: &steps,
    };
    let mut walk = Walk {
        image: &image,
        disc: &disc,
        budget: MENU_BYTES,
        navigation_budget,
        clips_read: HashSet::new(),
        playlists: BTreeMap::new(),
        groups: Vec::new(),
        failed: false,
    };
    let mut queue: VecDeque<(u32, usize)> = starts.into_iter().collect();
    let mut followed: HashSet<u32> = queue.iter().map(|(title, _)| *title).collect();
    while let Some((title, object)) = queue.pop_front() {
        let first = walk.groups.len();
        if walk.title(source, title, object).is_err() {
            walk.failed = true;
        }
        // The titles the new pages' buttons lead to are followed next.
        for group in &walk.groups[first..] {
            for target in group
                .pages
                .iter()
                .flat_map(|page| &page.buttons)
                .flat_map(|b| &b.targets)
            {
                // The title a target plays through, or the title it is.
                let next = match (target.kind, target.title) {
                    (_, Some(title)) => title,
                    (MenuTargetKind::Title, None) => match target.number {
                        Some(title) => title,
                        None => continue,
                    },
                    _ => continue,
                };
                let entry = match next {
                    TOP_MENU => index.top_menu.as_ref(),
                    FIRST_PLAY => index.first_play.as_ref(),
                    n => index.titles.get((n as usize).wrapping_sub(1)),
                };
                if let Some(object) = entry.and_then(|entry| entry.movie_object)
                    && followed.len() < TITLE_LIMIT
                    && followed.insert(next)
                {
                    queue.push_back((next, usize::from(object)));
                }
            }
        }
    }
    let Walk {
        mut groups, failed, ..
    } = walk;
    // With every menu's playlist known, each button is followed again: a
    // run of playlists ends where it comes back to a menu. A playlist whose
    // graphics are a pop-up menu is a title that plays through, not a menu
    // to come back to.
    let menus: BTreeSet<u32> = groups
        .iter()
        .filter(|group| group.pages.iter().any(|page| !page.pop_up))
        .map(|group| group.playlist)
        .collect();
    // The second pass has a budget of its own.
    let steps = Cell::new(hdmv::MENU_STEP_LIMIT);
    let disc = hdmv::Disc {
        menus: &menus,
        steps: &steps,
        ..disc
    };
    for group in &mut groups {
        for (page, commands) in group.pages.iter_mut().zip(&group.commands) {
            for (button, commands) in page.buttons.iter_mut().zip(commands) {
                button.targets = hdmv::button_targets(commands, &disc);
            }
        }
    }
    if groups.is_empty() {
        return Ok(status(if failed {
            DiscMenuStatus::Unreadable
        } else {
            DiscMenuStatus::None
        }));
    }
    Ok(DiscMenu {
        status: DiscMenuStatus::Available,
        pages: number_pages(groups),
    })
}

/// The pages one playlist's graphics hold, and the titles found to play it.
struct Group {
    playlist: u32,
    titles: Vec<u32>,
    pages: Vec<MenuPage>,
    /// Each page's buttons' commands.
    commands: Vec<Vec<Vec<Command>>>,
}

/// The walk over the titles a menu reaches, and what it has read so far.
struct Walk<'a> {
    image: &'a super::image::Image,
    disc: &'a hdmv::Disc<'a>,
    budget: usize,
    navigation_budget: u64,
    clips_read: HashSet<String>,
    /// Each playlist read: the group its pages are, `None` when it has none.
    playlists: BTreeMap<u32, Option<usize>>,
    groups: Vec<Group>,
    /// Whether a clip or playlist could not be read.
    failed: bool,
}

impl Walk<'_> {
    /// Reads the pages of the playlists movie object `object` plays for
    /// index title `title`.
    fn title(&mut self, source: &mut dyn MediaSource, title: u32, object: usize) -> Result<()> {
        for number in start_playlists(self.disc.objects, &[object]) {
            if let Some(known) = self.playlists.get(&number) {
                if let Some(group) = known.and_then(|at| self.groups.get_mut(at))
                    && !group.titles.contains(&title)
                {
                    group.titles.push(title);
                }
                continue;
            }
            if self.playlists.len() >= PLAYLIST_LIMIT {
                return Ok(());
            }
            self.playlists.insert(number, None);
            let id = format!("{number:05}");
            let Some(file) = self.image.files.get(&format!("BDMV/PLAYLIST/{id}.MPLS")) else {
                continue;
            };
            let playlist = navigation::playlist(
                &super::read_navigation(source, file, &mut self.navigation_budget)?,
                id,
            )?;
            if let Some((pages, commands)) = self.playlist_pages(source, &playlist)?
                && !pages.is_empty()
            {
                self.playlists.insert(number, Some(self.groups.len()));
                self.groups.push(Group {
                    playlist: number,
                    titles: vec![title],
                    pages,
                    commands,
                });
            }
        }
        Ok(())
    }

    /// The pages of the first display set in the clips `playlist` plays;
    /// `None` when none of them holds one.
    fn playlist_pages(
        &mut self,
        source: &mut dyn MediaSource,
        playlist: &DiscTitle,
    ) -> Result<Option<Paged>> {
        for (clip, declared) in graphics_clips(playlist, &mut self.failed) {
            if !self.clips_read.insert(clip.to_string()) {
                continue;
            }
            if self.clips_read.len() > CLIP_LIMIT {
                return Err(Unreadable);
            }
            let Some(file) = self.image.files.get(clip) else {
                // Graphics the table declares are there to read, but not
                // in this folder: the menu cannot be told from none.
                self.failed |= declared;
                continue;
            };
            if let Some(set) = display_set(source, file, &mut self.budget)? {
                let background = background(playlist, clip, set.pts);
                return pages(&set, &background, self.disc, &mut self.budget).map(Some);
            }
        }
        Ok(None)
    }
}

/// The clips that may carry the graphics of `playlist`, in the order to read
/// them, each with whether a stream table says it does.
///
/// A play item's stream table places its graphics in the item's own clip or
/// in a subpath's, and no other clip is named for that item: a title's
/// feature clips are passed over unread. Only a playlist with an item that
/// has no table, which says nothing, has that item's clip and every
/// subpath's searched. Graphics placed in a subpath the playlist does not
/// have set `misplaced`: they are declared, and cannot be found.
fn graphics_clips<'a>(playlist: &'a DiscTitle, misplaced: &mut bool) -> Vec<(&'a str, bool)> {
    let mut clips = Vec::new();
    // Many items may name one subpath; its clips are listed once.
    let mut named = BTreeSet::new();
    let mut undeclared = false;
    for (at, segment) in playlist.segments.iter().enumerate() {
        // The playlist lists each distinct table once; its item says which.
        let table = playlist
            .play_items
            .get(at)
            .and_then(|item| item.stream_table)
            .and_then(|table| playlist.stream_tables.get(table as usize));
        let Some(table) = table else {
            undeclared = true;
            clips.push((segment.path.as_str(), false));
            continue;
        };
        if table.menus.iter().any(|stream| stream.subpath.is_none()) {
            clips.push((segment.path.as_str(), true));
        }
        for number in table.menus.iter().filter_map(|stream| stream.subpath) {
            if !named.insert(number) {
                continue;
            }
            match playlist.subpaths.get(usize::from(number)) {
                Some(path) => clips.extend(path.clips.iter().map(|clip| (clip.as_str(), true))),
                None => *misplaced = true,
            }
        }
    }
    if undeclared {
        let searched = playlist.subpaths.iter().flat_map(|path| &path.clips);
        clips.extend(searched.map(|clip| (clip.as_str(), false)));
    }
    clips
}

/// Numbers the pages of every group in turn, and points each `page` target
/// at the page its own graphics name, or at none when that page was not
/// read.
fn number_pages(groups: Vec<Group>) -> Vec<MenuPage> {
    let mut pages = Vec::new();
    for group in groups {
        let first = pages.len();
        // Only pages within [`PAGE_LIMIT`] are kept, and only they are named.
        let ids: BTreeMap<u8, u8> = group
            .pages
            .iter()
            .enumerate()
            .filter_map(|(at, page)| Some((page.id, u8::try_from(first + at).ok()?)))
            .collect();
        for (at, mut page) in group.pages.into_iter().enumerate() {
            if first + at >= PAGE_LIMIT {
                return pages;
            }
            page.graphics_page = Some(page.id);
            page.id = (first + at) as u8;
            page.playlist = Some(group.playlist);
            page.titles = group.titles.clone();
            for target in page
                .buttons
                .iter_mut()
                .flat_map(|button| &mut button.targets)
            {
                if target.kind == MenuTargetKind::Page {
                    target.number = target
                        .number
                        .and_then(|number| u8::try_from(number).ok())
                        .and_then(|number| ids.get(&number))
                        .map(|id| u32::from(*id));
                    target.computed |= target.number.is_none();
                }
            }
            pages.push(page);
        }
    }
    pages
}

/// The playlists the movie objects `starts` play, directly or through the
/// movie objects they jump to or call, in the order they are found.
fn start_playlists(objects: &[Vec<Command>], starts: &[usize]) -> Vec<u32> {
    let mut playlists = Vec::new();
    let mut queue: VecDeque<usize> = starts.iter().copied().collect();
    let mut visited = HashSet::new();
    while let Some(object) = queue.pop_front() {
        if visited.len() >= OBJECT_LIMIT {
            break;
        }
        if !visited.insert(object) {
            continue;
        }
        for command in objects.get(object).into_iter().flatten() {
            if command.group != 0 || command.operands == 0 || !command.immediate_destination {
                continue;
            }
            match (command.sub_group, command.branch) {
                (2, 0..=2) => {
                    if !playlists.contains(&command.destination) && playlists.len() < PLAYLIST_LIMIT
                    {
                        playlists.push(command.destination);
                    }
                }
                (1, 0 | 2) => queue.push_back(command.destination as usize),
                _ => {}
            }
        }
    }
    playlists
}

/// Where the page is drawn: the main-path clip that carries the graphics,
/// or the playlist's first clip when a subpath carries them, at the
/// composition's time after that play item's IN time, with the frame to
/// show behind it midway from then to the play item's end.
fn background(playlist: &DiscTitle, clip: &str, pts: Option<u64>) -> MenuBackground {
    let segment = playlist
        .segments
        .iter()
        .find(|segment| segment.path == clip)
        .or_else(|| playlist.segments.first());
    let Some(segment) = segment else {
        return MenuBackground {
            clip: clip.to_string(),
            ..MenuBackground::default()
        };
    };
    let time = pts
        .map_or(0.0, |pts| pts as f64 / 90_000.0 - segment.in_seconds)
        .max(0.0);
    let span = segment.out_seconds - segment.in_seconds;
    MenuBackground {
        clip: segment.path.clone(),
        time,
        frame: if span > time {
            time + (span - time) / 2.0
        } else {
            time
        },
    }
}

/// One complete display set of a graphics stream.
#[derive(Default)]
struct DisplaySet {
    /// Whether a composition has started the display set.
    decoding: bool,
    /// The composition segment, its fragments joined.
    composition: Option<Vec<u8>>,
    /// Its presentation time.
    pts: Option<u64>,
    /// A composition whose later fragments have not arrived.
    pending_composition: Option<Vec<u8>>,
    palettes: BTreeMap<u8, Box<[u8; PALETTE_BYTES]>>,
    /// Each object's data, from its length field on, its fragments joined.
    objects: BTreeMap<u16, Vec<u8>>,
    /// Objects whose later fragments have not arrived, by id and version.
    pending_objects: BTreeMap<[u8; 3], Vec<u8>>,
}

fn charge(budget: &mut usize, bytes: usize) -> Result<()> {
    *budget = budget.checked_sub(bytes).ok_or(Unreadable)?;
    Ok(())
}

/// The first and last in sequence flags of a fragment's sequence byte.
fn sequence(byte: u8) -> (bool, bool) {
    (byte & 0x80 != 0, byte & 0x40 != 0)
}

impl DisplaySet {
    /// Takes one segment; true when it completes the display set.
    fn segment(&mut self, pes: Pes, budget: &mut usize) -> Result<bool> {
        let segment = pes.payload;
        let Some(length) = segment.get(1..3) else {
            return Ok(false);
        };
        let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
        let Some(segment) = segment.get(..3 + length) else {
            return Ok(false);
        };
        match segment[0] {
            SEGMENT_COMPOSITION => {
                let Some(&flags) = segment.get(11) else {
                    return Ok(false);
                };
                let complete = match sequence(flags) {
                    (true, true) => {
                        charge(budget, segment.len())?;
                        Some(segment.to_vec())
                    }
                    (true, false) => {
                        charge(budget, segment.len())?;
                        self.pending_composition = Some(segment.to_vec());
                        None
                    }
                    (false, last) => match &mut self.pending_composition {
                        Some(pending) if pending[8..11] == segment[8..11] => {
                            charge(budget, segment.len() - 12)?;
                            pending.extend_from_slice(&segment[12..]);
                            if last {
                                self.pending_composition.take()
                            } else {
                                None
                            }
                        }
                        _ => None,
                    },
                };
                if let Some(composition) = complete {
                    // An epoch start drops what earlier display sets defined.
                    if composition[10] >> 6 == 2 {
                        self.palettes.clear();
                        self.objects.clear();
                        self.pending_objects.clear();
                    }
                    self.composition = Some(composition);
                    self.pts = pes.pts;
                    self.decoding = true;
                }
            }
            SEGMENT_PALETTE if self.decoding => {
                let Some(&id) = segment.get(3) else {
                    return Ok(false);
                };
                let normal = self
                    .composition
                    .as_ref()
                    .is_some_and(|composition| composition[10] >> 6 == 0);
                if !self.palettes.contains_key(&id) {
                    charge(budget, PALETTE_BYTES)?;
                }
                let palette = self
                    .palettes
                    .entry(id)
                    .or_insert_with(|| Box::new([0; PALETTE_BYTES]));
                // A normal-case composition updates a palette's entries;
                // any other replaces it.
                if !normal {
                    palette.fill(0);
                }
                for entry in segment.get(5..).unwrap_or_default().as_chunks::<5>().0 {
                    let at = usize::from(entry[0]) * 4;
                    palette[at..at + 4].copy_from_slice(&entry[1..]);
                }
            }
            SEGMENT_OBJECT if self.decoding => {
                let Some(&flags) = segment.get(6) else {
                    return Ok(false);
                };
                let key = [segment[3], segment[4], segment[5]];
                let id = u16::from_be_bytes([segment[3], segment[4]]);
                charge(budget, segment.len() - 7)?;
                match sequence(flags) {
                    (true, true) => {
                        self.objects.insert(id, segment[7..].to_vec());
                    }
                    (true, false) => {
                        self.pending_objects.insert(key, segment[7..].to_vec());
                    }
                    (false, last) => {
                        if let Some(pending) = self.pending_objects.get_mut(&key) {
                            pending.extend_from_slice(&segment[7..]);
                            if last && let Some(object) = self.pending_objects.remove(&key) {
                                self.objects.insert(id, object);
                            }
                        }
                    }
                }
            }
            SEGMENT_END if self.decoding => return Ok(true),
            _ => {}
        }
        Ok(false)
    }
}

/// The first complete display set in the clip `file`: the first graphics
/// packet id to complete one wins. `None` when the clip holds none within
/// [`CLIP_READ_LIMIT`].
fn display_set(
    source: &mut dyn MediaSource,
    file: &ImageFile,
    budget: &mut usize,
) -> Result<Option<DisplaySet>> {
    let mut clip = ExtentSource::new(source, file.extents.clone())?;
    if super::encrypted(&mut clip, true)? {
        return Err(Unreadable);
    }
    clip.seek(SeekFrom::Start(0))?;
    let mut streams = BTreeMap::<u16, (PesAssembler, DisplaySet)>::new();
    let mut outcome = Ok(None);
    ts::each_packet(&mut clip, GRAPHICS_PIDS, CLIP_READ_LIMIT, |pid, packet| {
        let (assembler, set) = streams.entry(pid).or_default();
        let Some(pes) = assembler.push(packet) else {
            return true;
        };
        match set.segment(pes, budget) {
            Ok(false) => true,
            Ok(true) => {
                outcome = Ok(streams.remove(&pid).map(|(_, set)| set));
                false
            }
            Err(error) => {
                outcome = Err(error);
                false
            }
        }
    })?;
    outcome
}

/// A cursor over a segment's bytes that refuses to read past them.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(count).ok_or(Unreadable)?;
        let bytes = self.bytes.get(self.at..end).ok_or(Unreadable)?;
        self.at = end;
        Ok(bytes)
    }
    fn skip(&mut self, count: usize) -> Result<()> {
        self.take(count).map(drop)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }
}

/// Skips an in or out effect sequence: its windows, and its effects with
/// their composition objects.
fn skip_effects(reader: &mut Reader<'_>) -> Result<()> {
    let windows = usize::from(reader.u8()?);
    reader.skip(windows * 9)?;
    for _ in 0..reader.u8()? {
        reader.skip(4)?;
        for _ in 0..reader.u8()? {
            reader.skip(3)?;
            let cropped = reader.u8()? & 0x80 != 0;
            reader.skip(if cropped { 12 } else { 4 })?;
        }
    }
    Ok(())
}

/// A composition's pages, and each page's buttons' commands.
type Paged = (Vec<MenuPage>, Vec<Vec<Vec<Command>>>);

/// The pages of a display set's composition, with their buttons' images and
/// targets.
fn pages(
    set: &DisplaySet,
    background: &MenuBackground,
    disc: &hdmv::Disc<'_>,
    budget: &mut usize,
) -> Result<Paged> {
    let composition = set.composition.as_deref().ok_or(Unreadable)?;
    let mut header = Reader {
        bytes: composition,
        at: 3,
    };
    let width = header.u16()?;
    let height = header.u16()?;
    header.skip(5)?;
    // After the joined fragments, the length field must state what is left.
    let length = header.take(3)?;
    let length =
        usize::from(length[0]) << 16 | usize::from(length[1]) << 8 | usize::from(length[2]);
    if length != composition.len() - header.at {
        return Err(Unreadable);
    }
    let mut reader = header;
    // A stream model of 0 (multiplexed) carries two timeouts. The bit after
    // it is the user interface model: 0 always on, 1 pop-up.
    let models = reader.u8()?;
    let pop_up = models & 0x40 != 0;
    if models & 0x80 == 0 {
        reader.skip(10)?;
    }
    reader.skip(3)?;
    let count = usize::from(reader.u8()?);
    if count > PAGE_LIMIT {
        return Err(Unreadable);
    }
    let mut pages = Vec::with_capacity(count);
    let mut all_commands = Vec::with_capacity(count);
    for _ in 0..count {
        let id = reader.u8()?;
        reader.skip(1 + 8)?;
        skip_effects(&mut reader)?;
        skip_effects(&mut reader)?;
        reader.skip(1 + 2 + 2)?;
        let palette = set.palettes.get(&reader.u8()?).map(|palette| &**palette);
        let mut buttons = Vec::new();
        let mut commands = Vec::new();
        for _ in 0..reader.u8()? {
            reader.skip(2)?;
            let count = usize::from(reader.u8()?);
            if buttons.len() + count > BUTTON_LIMIT {
                return Err(Unreadable);
            }
            for _ in 0..count {
                let (button, its) = button(&mut reader, set, palette, disc, budget)?;
                buttons.push(button);
                commands.push(its);
            }
        }
        pages.push(MenuPage {
            id,
            width,
            height,
            background: background.clone(),
            buttons,
            pop_up,
            ..MenuPage::default()
        });
        all_commands.push(commands);
    }
    Ok((pages, all_commands))
}

/// One button: where it is, its images, and what its commands lead to.
fn button(
    reader: &mut Reader<'_>,
    set: &DisplaySet,
    palette: Option<&[u8; PALETTE_BYTES]>,
    disc: &hdmv::Disc<'_>,
    budget: &mut usize,
) -> Result<(MenuButton, Vec<Command>)> {
    let id = reader.u16()?;
    reader.skip(2)?;
    let auto_action = reader.u8()? & 0x80 != 0;
    let x = reader.u16()?;
    let y = reader.u16()?;
    reader.skip(8)?;
    let normal = reader.u16()?;
    reader.skip(2 + 1 + 1)?;
    let selected = reader.u16()?;
    reader.skip(2 + 1 + 1)?;
    let activated = reader.u16()?;
    reader.skip(2)?;
    let commands = usize::from(reader.u16()?);
    let commands: Vec<Command> = reader
        .take(commands * 12)?
        .as_chunks::<12>()
        .0
        .iter()
        .map(Command::decode)
        .collect();
    let (width, height) = set
        .objects
        .get(&normal)
        .and_then(|object| object_size(object))
        .unwrap_or_default();
    let targets = hdmv::button_targets(&commands, disc);
    let button = MenuButton {
        id,
        auto_action,
        rect: MenuRect {
            x,
            y,
            width,
            height,
        },
        image: object_image(set, normal, palette, budget)?,
        selected_image: object_image(set, selected, palette, budget)?,
        activated_image: object_image(set, activated, palette, budget)?,
        highlight: None,
        targets,
    };
    Ok((button, commands))
}

/// An object's width and height, from its header.
fn object_size(object: &[u8]) -> Option<(u16, u16)> {
    let header = object.get(3..7)?;
    Some((
        u16::from_be_bytes([header[0], header[1]]),
        u16::from_be_bytes([header[2], header[3]]),
    ))
}

/// Object `id` decoded with `palette`. `None` when there is no such object,
/// or it is empty, larger than [`IMAGE_SIDE_LIMIT`] or malformed.
fn object_image(
    set: &DisplaySet,
    id: u16,
    palette: Option<&[u8; PALETTE_BYTES]>,
    budget: &mut usize,
) -> Result<Option<MenuImage>> {
    if id == NO_OBJECT {
        return Ok(None);
    }
    let Some(object) = set.objects.get(&id) else {
        return Ok(None);
    };
    let Some((width, height)) = object_size(object) else {
        return Ok(None);
    };
    let length =
        usize::from(object[0]) << 16 | usize::from(object[1]) << 8 | usize::from(object[2]);
    if length != object.len() - 3
        || width == 0
        || height == 0
        || width > IMAGE_SIDE_LIMIT
        || height > IMAGE_SIDE_LIMIT
    {
        return Ok(None);
    }
    let pixels = usize::from(width) * usize::from(height);
    charge(budget, pixels + PALETTE_BYTES)?;
    let Some(pixels) = run_length_decode(&object[7..], pixels, usize::from(height)) else {
        return Ok(None);
    };
    Ok(Some(MenuImage {
        width,
        height,
        palette: palette.map_or_else(|| vec![0; PALETTE_BYTES], |palette| palette.to_vec()),
        pixels,
    }))
}

/// Decodes an object's run-length coded pixels; `None` unless they come to
/// exactly `count` pixels. Line ends are not needed to place pixels, since
/// every line is the image's width, but a code that places no pixel is one
/// and there are no more of them than the image's `lines`: every code then
/// places a pixel or ends one of those lines, so the work is bounded by the
/// image's size whatever its coded length.
fn run_length_decode(mut coded: &[u8], count: usize, mut lines: usize) -> Option<Vec<u8>> {
    let mut pixels = Vec::with_capacity(count);
    while let [first, rest @ ..] = coded {
        coded = rest;
        let (run, colour) = if *first != 0 {
            (1, *first)
        } else {
            let [flags, rest @ ..] = coded else {
                return None;
            };
            coded = rest;
            let mut run = usize::from(flags & 0x3f);
            if flags & 0x40 != 0 {
                let [low, rest @ ..] = coded else {
                    return None;
                };
                coded = rest;
                run = run << 8 | usize::from(*low);
            }
            let colour = if flags & 0x80 != 0 {
                let [colour, rest @ ..] = coded else {
                    return None;
                };
                coded = rest;
                *colour
            } else {
                0
            };
            (run, colour)
        };
        if run == 0 {
            lines = lines.checked_sub(1)?;
            continue;
        }
        if pixels.len() + run > count {
            return None;
        }
        pixels.resize(pixels.len() + run, colour);
    }
    (pixels.len() == count).then_some(pixels)
}

mod dvd;

#[cfg(test)]
mod tests;
