//! A Blu-ray disc's HDMV menu: the interactive graphics stream of the clips
//! its top menu and first play present, and what each button leads to. A
//! DVD's menus are read by [`dvd`].
//!
//! Nothing is run. The graphics are decoded from the first complete display
//! set in those clips, and each button's commands are followed through the
//! movie objects by [`hdmv::button_targets`].

use std::collections::{BTreeMap, HashSet, VecDeque};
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
    ProbeError,
};

/// Bytes one menu read may take from the folder.
const READ_BUDGET: u64 = 512 * 1024 * 1024;
/// Reads and seeks one menu read may make.
const IO_LIMIT: u64 = 65_536;
/// Bytes of one clip read in search of its graphics.
const CLIP_READ_LIMIT: u64 = 128 * 1024 * 1024;
/// Playlists the top menu and first play may name that are read.
const PLAYLIST_LIMIT: usize = 16;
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

/// Reads the menu of the disc in `folder`.
pub(crate) fn read(folder: &mut dyn DiscFolder) -> DiscMenu {
    read_menu(folder).unwrap_or_else(|Unreadable| status(DiscMenuStatus::Unreadable))
}

fn read_menu(folder: &mut dyn DiscFolder) -> Result<DiscMenu> {
    let (image, source) = folder::open(folder)?;
    let mut source = BoundedSource::new(source, READ_BUDGET).with_io_limit(IO_LIMIT);
    let source: &mut dyn MediaSource = &mut source;
    if !image.files.contains_key("BDMV/INDEX.BDMV")
        && image.files.contains_key("VIDEO_TS/VIDEO_TS.IFO")
    {
        return dvd::read(&image, source);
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
    let starts: Vec<usize> = [&index.top_menu, &index.first_play]
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.movie_object)
        .map(usize::from)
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
    let disc = hdmv::Disc {
        objects: &objects,
        titles: index.titles.len() as u32,
        top_menu: index.top_menu.is_some(),
        first_play: index.first_play.is_some(),
    };
    let mut budget = MENU_BYTES;
    let mut clips_read = HashSet::new();
    for number in start_playlists(&objects, &starts) {
        let id = format!("{number:05}");
        let Some(file) = image.files.get(&format!("BDMV/PLAYLIST/{id}.MPLS")) else {
            continue;
        };
        let playlist = navigation::playlist(
            &super::read_navigation(source, file, &mut navigation_budget)?,
            id,
        )?;
        let clips = playlist
            .segments
            .iter()
            .map(|segment| &segment.path)
            .chain(playlist.subpaths.iter().flat_map(|path| &path.clips));
        for clip in clips {
            if !clips_read.insert(clip.clone()) {
                continue;
            }
            if clips_read.len() > CLIP_LIMIT {
                return Err(Unreadable);
            }
            let Some(file) = image.files.get(clip) else {
                continue;
            };
            if let Some(set) = display_set(source, file, &mut budget)? {
                let pages = pages(
                    &set,
                    &background(&playlist, clip, set.pts),
                    &disc,
                    &mut budget,
                )?;
                if pages.is_empty() {
                    return Ok(status(DiscMenuStatus::None));
                }
                return Ok(DiscMenu {
                    status: DiscMenuStatus::Available,
                    pages,
                });
            }
        }
    }
    Ok(status(DiscMenuStatus::None))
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
/// composition's time after that play item's IN time.
fn background(playlist: &DiscTitle, clip: &str, pts: Option<u64>) -> MenuBackground {
    let segment = playlist
        .segments
        .iter()
        .find(|segment| segment.path == clip)
        .or_else(|| playlist.segments.first());
    let Some(segment) = segment else {
        return MenuBackground {
            clip: clip.to_string(),
            time: 0.0,
        };
    };
    let time = pts.map_or(0.0, |pts| pts as f64 / 90_000.0 - segment.in_seconds);
    MenuBackground {
        clip: segment.path.clone(),
        time: time.max(0.0),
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

/// The pages of a display set's composition, with their buttons' images and
/// targets.
fn pages(
    set: &DisplaySet,
    background: &MenuBackground,
    disc: &hdmv::Disc<'_>,
    budget: &mut usize,
) -> Result<Vec<MenuPage>> {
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
    // A stream model of 0 (multiplexed) carries two timeouts.
    if reader.u8()? & 0x80 == 0 {
        reader.skip(10)?;
    }
    reader.skip(3)?;
    let count = usize::from(reader.u8()?);
    if count > PAGE_LIMIT {
        return Err(Unreadable);
    }
    let mut pages = Vec::with_capacity(count);
    for _ in 0..count {
        let id = reader.u8()?;
        reader.skip(1 + 8)?;
        skip_effects(&mut reader)?;
        skip_effects(&mut reader)?;
        reader.skip(1 + 2 + 2)?;
        let palette = set.palettes.get(&reader.u8()?);
        let mut buttons = Vec::new();
        for _ in 0..reader.u8()? {
            reader.skip(2)?;
            let count = usize::from(reader.u8()?);
            if buttons.len() + count > BUTTON_LIMIT {
                return Err(Unreadable);
            }
            for _ in 0..count {
                buttons.push(button(&mut reader, set, palette, disc, budget)?);
            }
        }
        pages.push(MenuPage {
            id,
            width,
            height,
            background: background.clone(),
            buttons,
            program_chain: None,
            subpicture: None,
        });
    }
    Ok(pages)
}

/// One button: where it is, its images, and what its commands lead to.
fn button(
    reader: &mut Reader<'_>,
    set: &DisplaySet,
    palette: Option<&Box<[u8; PALETTE_BYTES]>>,
    disc: &hdmv::Disc<'_>,
    budget: &mut usize,
) -> Result<MenuButton> {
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
    Ok(MenuButton {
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
        targets: hdmv::button_targets(&commands, disc),
    })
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
    palette: Option<&Box<[u8; PALETTE_BYTES]>>,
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
    let Some(pixels) = run_length_decode(&object[7..], pixels) else {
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
/// every line is the image's width.
fn run_length_decode(mut coded: &[u8], count: usize) -> Option<Vec<u8>> {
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
