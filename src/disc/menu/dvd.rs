//! A DVD's menus: the menu program chains of the video manager and of each
//! title set, as the first cell of each shows them.
//!
//! A page is a menu program chain whose first cell carries a highlight in
//! its navigation packs: its buttons' rectangles, highlight colours and
//! commands. The subpicture the buttons are drawn from is the first
//! complete unit of the chain's subpicture stream in that cell. Each domain
//! reads one language unit: the one in the caller's menu language when the
//! domain has it, else the first, as a player does with the menu language
//! it is set to (libdvdnav `get_MENU_PGCIT` with SPRM 0).
//!
//! Each button's command is resolved without running it: a jump or link
//! to a title, a chapter or a menu program chain is named, and a target the
//! disc reaches only through a comparison or a register is marked
//! `computed`. A link to a menu program chain that shows no page, one with
//! no cells that only runs commands, leads where its pre-commands lead: the
//! first of them that jumps or links, as a player runs them in order before
//! a chain's cells (libdvdnav `vm_play`, `process_command`), marked
//! `computed` when a comparison came first.
//!
//! The layouts follow libdvdread and libdvdnav as behaviour references; no
//! code is copied.
//!
//! - The menu tables are the information file's `pgci_ut_t` at
//!   `vmgm_pgci_ut` (0xc8) or `vtsm_pgci_ut` (0xd0), its `pgci_lu_t`
//!   language units, each unit's `pgcit_t` and `pgci_srp_t` entries, and
//!   the `pgc_t` and `cell_playback_t` they point to (`ifo_types.h`,
//!   `ifoRead_PGCI_UT_at`, `ifoRead_PGCIT_internal`, `ifoRead_PGC`). A
//!   menu's entry is the chain whose whole entry id is the menu type with
//!   its entry bit set (libdvdnav `get_ID`).
//! - The subpicture stream is the first logical stream's `subp_control`
//!   entry, its 4:3 number on a 4:3 menu and its wide number on a 16:9 one,
//!   stream 0 when none is present (libdvdnav `vm_get_subp_stream`, mode
//!   0, and `vm_get_video_aspect`).
//! - The highlight is the presentation control packet's `hli_t`: `hl_gi_t`,
//!   `btn_colit_t` and the 36 `btni_t` (`nav_types.h`, `read_hli`). Button
//!   `n` is slot `n - 1`, as libdvdnav's `dvdnav_get_highlight_area` takes
//!   it, and its colour scheme is `btn_coli[btn_coln - 1]`, selected then
//!   activated. A scheme's upper half holds the four colours and its lower
//!   half the four contrasts, pixel value `v` in nibble `v` of each, as the
//!   subpicture's own colour and contrast commands lay them out
//!   (ffmpeg `decode_dvd_subtitles`).
//! - Commands are decoded as libdvdnav's `vmEval_CMD` reads them
//!   (`decoder.c`): the command type in the top three bits, a jump or link
//!   by bit 60, the link and jump operands of `eval_link_instruction`,
//!   `eval_jump_instruction` and `eval_link_subins`, and the link subset
//!   codes of `link_cmd_t` (`decoder.h`). A chain's pre-commands are its
//!   `pgc_command_tbl_t` at `command_tbl_offset` (0xe4), whose `Goto` line
//!   counts from 1 (`ifoRead_PGC_COMMAND_TBL`, `vmEval_CMD`).

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};

use super::{MENU_BYTES, PAGE_LIMIT, Result, Unreadable, charge, status};
use crate::container::ps;
use crate::disc::image::Image;
use crate::disc::navigation::{self, DvdReference, u16be, u32be};
use crate::source::{ExtentSource, MediaSource};
use crate::{
    DiscMenu, DiscMenuStatus, MenuBackground, MenuButton, MenuColours, MenuHighlight, MenuPage,
    MenuProgramChain, MenuRect, MenuSubpicture, MenuTarget, MenuTargetKind,
};

/// Links through command-only chains followed for one button.
const CHAIN_DEPTH: u8 = 8;
/// Pre-commands run for one chain, `Goto`s included.
const PRE_STEPS: usize = 64;
/// More commands than a chain's command table may hold
/// (`ifoRead_PGC_COMMAND_TBL`).
const COMMAND_LIMIT: usize = 255;

/// Bytes of one sector, and of one pack.
const SECTOR: usize = 2048;
/// Bytes of a page's first cell read in search of its highlight and its
/// subpicture.
const CELL_READ_LIMIT: u64 = 8 * 1024 * 1024;
/// Sectors read at once.
const CHUNK_SECTORS: usize = 64;
/// Title sets a disc may have.
const TITLE_SET_LIMIT: usize = 99;
/// Language units a domain may list.
const LANGUAGE_UNIT_LIMIT: usize = 99;
/// Button slots in a highlight.
const BUTTON_SLOTS: usize = 36;
/// Bytes of a program chain's fixed part.
const CHAIN_HEADER: usize = 236;
/// The smallest subpicture unit kept: its two offsets and a control
/// sequence's header.
const SUBPICTURE_MIN: usize = 10;
/// The first subpicture substream.
const SUBPICTURE_STREAM: u8 = 0x20;
/// The title number of first play.
const FIRST_PLAY: u32 = 0xffff;

/// The navigation packet that carries the presentation control information.
const NAVIGATION_STREAM: u8 = 0xbf;
const PRIVATE_STREAM: u8 = 0xbd;

/// Offsets in the presentation control information.
const PCI_VOBU_START: usize = 0x0c;
const PCI_HIGHLIGHT: usize = 0x60;
const PCI_HIGHLIGHT_START: usize = 0x62;
const PCI_BUTTON_MODE: usize = 0x6e;
const PCI_BUTTON_COUNT: usize = 0x71;
const PCI_COLOURS: usize = 0x76;
const PCI_BUTTONS: usize = 0x8e;
const BUTTON_BYTES: usize = 18;

/// One menu domain: the video manager's menus, or one title set's.
struct Domain {
    set: u8,
    vob: String,
    width: u16,
    height: u16,
    language: Option<String>,
    chains: Vec<Chain>,
    /// The first chain that is the entry of each menu, by menu.
    entries: [Option<usize>; 128],
}

/// One menu program chain, as far as a page needs it.
struct Chain {
    /// The menu it is the entry of, when it is one: its entry id without
    /// the entry bit. 2 is the title menu, 3 the root menu, 4 to 7 the
    /// subpicture, audio, angle and chapter menus; any other value names no
    /// menu a command can ask for.
    menu: Option<u8>,
    next: u16,
    previous: u16,
    up: u16,
    /// 16 entries of Y, Cr and Cb.
    palette: Vec<u8>,
    /// The subpicture substream id its menus show.
    stream: u8,
    /// The first cell's first and last sectors.
    cell: Option<(u32, u32)>,
    /// The commands the chain runs before its cells.
    pre: Vec<[u8; 8]>,
}

/// What a chain's first cell shows.
struct Shown {
    buttons: Vec<Slot>,
    /// Seconds from the cell's start to the highlight's.
    time: f64,
    subpicture: Option<Vec<u8>>,
}

/// One button as the highlight lists it.
struct Slot {
    rect: MenuRect,
    highlight: Option<MenuHighlight>,
    command: [u8; 8],
}

/// Reads the menus of the DVD in `image`.
pub(super) fn read(
    image: &Image,
    source: &mut dyn MediaSource,
    language: Option<&str>,
) -> Result<DiscMenu> {
    let mut navigation_budget = crate::disc::NAVIGATION_BUDGET;
    let vmg = image.files.get("VIDEO_TS/VIDEO_TS.IFO").ok_or(Unreadable)?;
    let vmg = crate::disc::read_navigation(source, vmg, &mut navigation_budget)?;
    let titles = navigation::dvd_titles(&vmg)?;
    let mut sets: Vec<u8> = titles.iter().map(|title| title.set).collect();
    sets.sort_unstable();
    sets.dedup();
    if sets.len() > TITLE_SET_LIMIT {
        return Err(Unreadable);
    }
    // What the chains hold is charged too: many entries may name one chain.
    let mut budget = MENU_BYTES;
    let mut domains = vec![domain(
        &vmg,
        0,
        0xc8,
        "VIDEO_TS/VIDEO_TS.VOB".into(),
        language,
        &mut budget,
    )?];
    for set in sets {
        let file = image
            .files
            .get(&format!("VIDEO_TS/VTS_{set:02}_0.IFO"))
            .ok_or(Unreadable)?;
        let vts = crate::disc::read_navigation(source, file, &mut navigation_budget)?;
        if vts.get(..12) != Some(b"DVDVIDEO-VTS") {
            return Err(Unreadable);
        }
        domains.push(domain(
            &vts,
            set,
            0xd0,
            format!("VIDEO_TS/VTS_{set:02}_0.VOB"),
            language,
            &mut budget,
        )?);
    }

    let mut found = Vec::new();
    for (at, domain) in domains.iter().enumerate() {
        let Some(file) = image.files.get(&domain.vob) else {
            continue;
        };
        let mut vob = ExtentSource::new(source, file.extents.clone())?;
        for (number, chain) in domain.chains.iter().enumerate() {
            let Some(cell) = chain.cell else {
                continue;
            };
            if let Some(shown) = shown(&mut vob, cell, chain.stream, &mut budget)? {
                if found.len() == PAGE_LIMIT {
                    return Err(Unreadable);
                }
                found.push((at, number, shown));
            }
        }
    }
    if found.is_empty() {
        return Ok(status(DiscMenuStatus::None));
    }
    let pages: HashMap<(u8, u16), u8> = found
        .iter()
        .enumerate()
        .map(|(id, (at, number, _))| ((domains[*at].set, *number as u16 + 1), id as u8))
        .collect();
    let resolver = Resolver {
        domains: &domains,
        titles: &titles,
        pages: &pages,
        depth: Cell::new(0),
    };
    let pages = found
        .into_iter()
        .enumerate()
        .map(|(id, (at, number, shown))| {
            let domain = &domains[at];
            let chain = &domain.chains[number];
            let (first, last) = chain.cell.unwrap_or_default();
            MenuPage {
                id: id as u8,
                width: domain.width,
                height: domain.height,
                background: MenuBackground {
                    clip: format!("{}#{first}-{last}", domain.vob),
                    time: shown.time,
                    frame: shown.time,
                },
                buttons: shown
                    .buttons
                    .iter()
                    .enumerate()
                    .map(|(index, slot)| MenuButton {
                        id: index as u16 + 1,
                        rect: slot.rect,
                        highlight: slot.highlight,
                        targets: resolver
                            .target(&slot.command, domain, chain)
                            .into_iter()
                            .collect(),
                        ..MenuButton::default()
                    })
                    .collect(),
                program_chain: Some(MenuProgramChain {
                    title_set: domain.set,
                    number: number as u16 + 1,
                    language: domain.language.clone(),
                }),
                subpicture: shown.subpicture.map(|data| MenuSubpicture {
                    data,
                    palette: chain.palette.clone(),
                }),
                ..MenuPage::default()
            }
        })
        .collect();
    Ok(DiscMenu {
        status: DiscMenuStatus::Available,
        pages,
    })
}

/// The menu domain of the information file `data`, whose menu program chain
/// table's sector is at `pointer`, in the language unit of `language` when
/// the table has one, else its first.
fn domain(
    data: &[u8],
    set: u8,
    pointer: usize,
    vob: String,
    language: Option<&str>,
    budget: &mut usize,
) -> Result<Domain> {
    let attributes = data.get(0x100..0x102).ok_or(Unreadable)?;
    let (width, height) = navigation::dvd_picture([attributes[0], attributes[1]]);
    let wide = (attributes[0] >> 2) & 3 == 3;
    let mut domain = Domain {
        set,
        vob,
        width,
        height,
        language: None,
        chains: Vec::new(),
        entries: [None; 128],
    };
    if u32be(data, pointer)? == 0 {
        return Ok(domain);
    }
    let table = navigation::dvd_table(data, pointer)?;
    let units = usize::from(u16be(table, 0)?);
    if units == 0 {
        return Ok(domain);
    }
    if units > LANGUAGE_UNIT_LIMIT {
        return Err(Unreadable);
    }
    let listed = table
        .get(8..8 + units * 8)
        .ok_or(Unreadable)?
        .as_chunks::<8>()
        .0;
    let wanted = language.map(str::as_bytes);
    let unit = listed
        .iter()
        .find(|unit| wanted.is_some_and(|wanted| unit[..2].eq_ignore_ascii_case(wanted)))
        .unwrap_or(&listed[0]);
    domain.language = navigation::dvd_language(&unit[..2]);
    let start = u32be(unit, 4)? as usize;
    if start < 8 + units * 8 {
        return Err(Unreadable);
    }
    let unit = table.get(start..).ok_or(Unreadable)?;
    let length = (u32be(unit, 4)? as usize)
        .checked_add(1)
        .ok_or(Unreadable)?;
    let unit = unit.get(..length).ok_or(Unreadable)?;
    let count = usize::from(u16be(unit, 0)?);
    let entries = unit.get(8..8 + count * 8).ok_or(Unreadable)?;
    for entry in entries.as_chunks::<8>().0 {
        let at = u32be(entry, 4)? as usize;
        if at < 8 + entries.len() {
            return Err(Unreadable);
        }
        let pgc = unit
            .get(at..)
            .filter(|pgc| pgc.len() >= CHAIN_HEADER)
            .ok_or(Unreadable)?;
        let chain = chain(pgc, entry[0], wide)?;
        charge(
            budget,
            size_of::<Chain>() + chain.palette.len() + chain.pre.len() * 8,
        )?;
        domain.chains.push(chain);
    }
    Ok(domain.indexed())
}

impl Domain {
    /// The domain with each menu's entry chain found once, so a command
    /// that asks for a menu finds it without a walk over the chains.
    fn indexed(mut self) -> Self {
        self.entries = [None; 128];
        for (at, chain) in self.chains.iter().enumerate() {
            if let Some(menu) = chain.menu {
                self.entries[usize::from(menu)].get_or_insert(at);
            }
        }
        self
    }
}

/// A program chain whose entry id is `entry`, on a menu that is 16:9 when
/// `wide` says so.
fn chain(pgc: &[u8], entry: u8, wide: bool) -> Result<Chain> {
    let cell_at = usize::from(u16be(pgc, 232)?);
    let cell = if pgc[3] == 0 || cell_at == 0 {
        None
    } else {
        let cell = pgc.get(cell_at..cell_at + 24).ok_or(Unreadable)?;
        let (first, last) = (u32be(cell, 8)?, u32be(cell, 20)?);
        if last < first {
            return Err(Unreadable);
        }
        Some((first, last))
    };
    let control = u32be(pgc, 28)?;
    let stream = match (control & 0x8000_0000 != 0, wide) {
        (true, false) => ((control >> 24) & 0x1f) as u8,
        (true, true) => ((control >> 16) & 0x1f) as u8,
        (false, _) => 0,
    };
    Ok(Chain {
        menu: (entry & 0x80 != 0).then_some(entry & 0x7f),
        next: u16be(pgc, 0x9c)?,
        previous: u16be(pgc, 0x9e)?,
        up: u16be(pgc, 0xa0)?,
        palette: pgc[0xa4..0xe4]
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|entry| [entry[1], entry[2], entry[3]])
            .collect(),
        stream: SUBPICTURE_STREAM + stream,
        cell,
        pre: pre_commands(pgc)?,
    })
}

/// The pre-commands of the program chain `pgc`; none when it has no command
/// table or the table holds more than a chain may.
fn pre_commands(pgc: &[u8]) -> Result<Vec<[u8; 8]>> {
    let at = usize::from(u16be(pgc, 0xe4)?);
    if at == 0 {
        return Ok(Vec::new());
    }
    let table = pgc.get(at..at + 8).ok_or(Unreadable)?;
    let counts = [u16be(table, 0)?, u16be(table, 2)?, u16be(table, 4)?].map(usize::from);
    if counts.iter().sum::<usize>() >= COMMAND_LIMIT {
        return Ok(Vec::new());
    }
    let commands = pgc.get(at + 8..at + 8 + counts[0] * 8).ok_or(Unreadable)?;
    Ok(commands.as_chunks::<8>().0.to_vec())
}

/// What the cell from sector `first` to `last` of `vob` shows: its first
/// highlight and the first complete unit of subpicture `stream`, within
/// [`CELL_READ_LIMIT`]. `None` when it shows no buttons.
fn shown(
    vob: &mut ExtentSource<'_>,
    (first, last): (u32, u32),
    stream: u8,
    budget: &mut usize,
) -> Result<Option<Shown>> {
    let start = u64::from(first) * SECTOR as u64;
    let length = vob.len();
    if start >= length {
        return Ok(None);
    }
    let end = (u64::from(last) + 1) * SECTOR as u64;
    let mut left = end.min(length).min(start + CELL_READ_LIMIT) - start;
    vob.seek(SeekFrom::Start(start))?;
    let mut cell_start = None;
    let mut highlight = None;
    let mut pending = Vec::new();
    let mut subpicture = None;
    let mut chunk = vec![0; CHUNK_SECTORS * SECTOR];
    while left >= SECTOR as u64 && (highlight.is_none() || subpicture.is_none()) {
        let take = (left.min(chunk.len() as u64) as usize) / SECTOR * SECTOR;
        vob.read_exact(&mut chunk[..take])?;
        left -= take as u64;
        for sector in chunk[..take].as_chunks::<SECTOR>().0 {
            for (id, packet) in packets(sector) {
                match id {
                    NAVIGATION_STREAM if packet.first() == Some(&0) => {
                        let pci = &packet[1..];
                        if cell_start.is_none() {
                            cell_start = u32be(pci, PCI_VOBU_START).ok();
                        }
                        if highlight.is_none() {
                            highlight = buttons(pci).map(|buttons| (buttons, pci_time(pci)));
                        }
                    }
                    PRIVATE_STREAM if subpicture.is_none() => {
                        let Some(pes) = ps::pes_payload(packet) else {
                            continue;
                        };
                        if let [id, fragment @ ..] = pes.payload
                            && *id == stream
                        {
                            subpicture = assemble(&mut pending, fragment, budget)?;
                        }
                    }
                    _ => {}
                }
            }
            if highlight.is_some() && subpicture.is_some() {
                break;
            }
        }
    }
    let Some((buttons, shown_at)) = highlight else {
        return Ok(None);
    };
    let time = match (cell_start, shown_at) {
        (Some(start), Some(at)) if at > start => f64::from(at - start) / 90_000.0,
        _ => 0.0,
    };
    Ok(Some(Shown {
        buttons,
        time,
        subpicture,
    }))
}

/// The packets of one pack: each stream id with what follows its length.
/// A sector that is not an MPEG-2 pack yields none.
fn packets(sector: &[u8; SECTOR]) -> impl Iterator<Item = (u8, &[u8])> {
    let valid = sector[..4] == [0, 0, 1, 0xba] && sector[4] >> 6 == 1;
    let mut at = if valid {
        14 + usize::from(sector[13] & 7)
    } else {
        SECTOR
    };
    std::iter::from_fn(move || {
        let header = sector.get(at..at + 6)?;
        if header[..3] != [0, 0, 1] {
            return None;
        }
        let length = usize::from(u16::from_be_bytes([header[4], header[5]]));
        let packet = sector.get(at + 6..at + 6 + length)?;
        at += 6 + length;
        Some((header[3], packet))
    })
}

/// When the highlight starts, as a 90 kHz time.
fn pci_time(pci: &[u8]) -> Option<u32> {
    u32be(pci, PCI_HIGHLIGHT_START).ok()
}

/// The buttons of a presentation control packet's highlight; `None` when it
/// has no highlight or no buttons. With buttons in groups, the first group
/// is read.
fn buttons(pci: &[u8]) -> Option<Vec<Slot>> {
    let slots = pci.get(..PCI_BUTTONS + BUTTON_SLOTS * BUTTON_BYTES)?;
    if u16be(slots, PCI_HIGHLIGHT).ok()? & 3 == 0 {
        return None;
    }
    let groups = usize::from((u16be(slots, PCI_BUTTON_MODE).ok()? >> 12) & 3).max(1);
    let count = usize::from(slots[PCI_BUTTON_COUNT]).min(BUTTON_SLOTS / groups);
    if count == 0 {
        return None;
    }
    let colours: Vec<u32> = slots[PCI_COLOURS..PCI_BUTTONS]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| u32::from_be_bytes(*bytes))
        .collect();
    let scheme = |value: u32| MenuColours {
        colours: std::array::from_fn(|v| ((value >> (16 + 4 * v)) & 0xf) as u8),
        contrasts: std::array::from_fn(|v| ((value >> (4 * v)) & 0xf) as u8),
    };
    let buttons = slots[PCI_BUTTONS..]
        .as_chunks::<BUTTON_BYTES>()
        .0
        .iter()
        .take(count)
        .map(|b| {
            let x_start = u16::from(b[0] & 0x3f) << 4 | u16::from(b[1] >> 4);
            let x_end = u16::from(b[1] & 3) << 8 | u16::from(b[2]);
            let y_start = u16::from(b[3] & 0x3f) << 4 | u16::from(b[4] >> 4);
            let y_end = u16::from(b[4] & 3) << 8 | u16::from(b[5]);
            let scheme_at = usize::from(b[0] >> 6);
            Slot {
                rect: MenuRect {
                    x: x_start,
                    y: y_start,
                    width: (x_end + 1).saturating_sub(x_start),
                    height: (y_end + 1).saturating_sub(y_start),
                },
                highlight: (scheme_at != 0).then(|| MenuHighlight {
                    selected: scheme(colours[(scheme_at - 1) * 2]),
                    activated: scheme(colours[(scheme_at - 1) * 2 + 1]),
                }),
                command: b[10..18].try_into().unwrap(),
            }
        })
        .collect();
    Some(buttons)
}

/// Adds a fragment of a subpicture unit; the unit once it is complete. A
/// unit is as long as its first two bytes say; one shorter than
/// [`SUBPICTURE_MIN`] is dropped.
fn assemble(pending: &mut Vec<u8>, fragment: &[u8], budget: &mut usize) -> Result<Option<Vec<u8>>> {
    let header = if pending.is_empty() {
        fragment
    } else {
        pending.as_slice()
    };
    let [high, low, ..] = *header else {
        return Ok(None);
    };
    let size = usize::from(u16::from_be_bytes([high, low]));
    if pending.is_empty() {
        if size < SUBPICTURE_MIN {
            return Ok(None);
        }
        charge(budget, size)?;
        pending.reserve_exact(size);
    }
    let wanted = size - pending.len();
    pending.extend_from_slice(&fragment[..fragment.len().min(wanted)]);
    if pending.len() < size {
        return Ok(None);
    }
    Ok(Some(std::mem::take(pending)))
}

/// Resolves button commands against the disc's titles and menus.
struct Resolver<'a> {
    domains: &'a [Domain],
    titles: &'a [DvdReference],
    pages: &'a HashMap<(u8, u16), u8>,
    /// Command-only chains being followed, within [`CHAIN_DEPTH`].
    depth: Cell<u8>,
}

impl Resolver<'_> {
    /// What `command`, a button's command in `chain` of `domain`, leads to.
    fn target(&self, command: &[u8; 8], domain: &Domain, chain: &Chain) -> Option<MenuTarget> {
        let kind = command[0] >> 5;
        let sub = command[1] & 0x0f;
        match kind {
            1 => {
                let computed = (command[1] >> 4) & 7 != 0;
                let target = if command[0] & 0x10 != 0 {
                    self.jump(command, sub, domain)
                } else {
                    self.link(command, sub, domain, chain)
                };
                target.map(|target| MenuTarget {
                    computed: target.computed || computed,
                    ..target
                })
            }
            // A link after a system or register setting, with or without a
            // comparison: the full link field.
            2 | 3 => self.link(command, sub, domain, chain).map(computed),
            // A comparison or setting and then a link subset.
            4..=6 => self.link(command, 1, domain, chain).map(computed),
            _ => None,
        }
    }

    fn jump(&self, command: &[u8; 8], sub: u8, domain: &Domain) -> Option<MenuTarget> {
        let title = command[5] & 0x7f;
        match sub {
            // JumpTT
            2 => Some(target(MenuTargetKind::Title, Some(u32::from(title)))),
            // JumpVTS_TT
            3 => Some(target(MenuTargetKind::Title, self.title(domain.set, title))),
            // JumpVTS_PTT
            5 => Some(MenuTarget {
                chapter: Some(u32::from(command[2] & 3) << 8 | u32::from(command[3])),
                ..target(MenuTargetKind::Chapter, self.title(domain.set, title))
            }),
            // JumpSS, CallSS
            6 | 8 => Some(match command[5] >> 6 {
                0 => target(MenuTargetKind::Title, Some(FIRST_PLAY)),
                1 => self.menu(0, command[5] & 0x0f),
                2 => {
                    let set = match (sub, command[4]) {
                        (8, _) | (_, 0) => domain.set,
                        (_, set) => set,
                    };
                    self.menu(set, command[5] & 0x0f)
                }
                _ => self.chain(0, u16::from(command[2] & 0x7f) << 8 | u16::from(command[3])),
            }),
            _ => None,
        }
    }

    fn link(
        &self,
        command: &[u8; 8],
        sub: u8,
        domain: &Domain,
        chain: &Chain,
    ) -> Option<MenuTarget> {
        match sub {
            // LinkSubset: only a link out of the chain leads anywhere new.
            1 => match command[7] & 0x1f {
                10 => self.neighbour(domain.set, chain.next),
                11 => self.neighbour(domain.set, chain.previous),
                12 => self.neighbour(domain.set, chain.up),
                // Resume the title playback was in.
                16 => Some(MenuTarget {
                    computed: true,
                    ..target(MenuTargetKind::Title, None)
                }),
                _ => None,
            },
            // LinkPGCN
            4 => Some(self.chain(
                domain.set,
                u16::from(command[6] & 0x7f) << 8 | u16::from(command[7]),
            )),
            _ => None,
        }
    }

    fn neighbour(&self, set: u8, number: u16) -> Option<MenuTarget> {
        (number != 0).then(|| self.chain(set, number))
    }

    /// The disc's number for title `title` of title set `set`.
    fn title(&self, set: u8, title: u8) -> Option<u32> {
        self.titles
            .iter()
            .position(|reference| reference.set == set && reference.title == title)
            .map(|at| at as u32 + 1)
    }

    /// Menu `menu` of the domain of title set `set`.
    fn menu(&self, set: u8, menu: u8) -> MenuTarget {
        let number = self
            .domains
            .iter()
            .find(|domain| domain.set == set)
            .and_then(|domain| domain.entries.get(usize::from(menu)).copied().flatten());
        match number {
            Some(at) => self.chain(set, at as u16 + 1),
            None => MenuTarget {
                title_set: Some(set),
                computed: false,
                ..target(MenuTargetKind::Menu, None)
            },
        }
    }

    /// Menu program chain `number` of the domain of title set `set`: a page
    /// when one was read for it, else where a chain without cells leads.
    fn chain(&self, set: u8, number: u16) -> MenuTarget {
        if let Some(page) = self.pages.get(&(set, number)) {
            return target(MenuTargetKind::Page, Some(u32::from(*page)));
        }
        let domain = self.domains.iter().find(|domain| domain.set == set);
        let chain = domain.and_then(|domain| {
            usize::from(number)
                .checked_sub(1)
                .and_then(|at| domain.chains.get(at))
        });
        if let (Some(domain), Some(chain)) = (domain, chain)
            && chain.cell.is_none()
            && let Some(target) = self.pre(domain, chain)
        {
            return target;
        }
        MenuTarget {
            title_set: Some(set),
            computed: false,
            ..target(
                MenuTargetKind::Menu,
                chain.is_some().then_some(u32::from(number)),
            )
        }
    }

    /// Where the pre-commands of `chain` lead: the first of them that jumps
    /// or links, computed when a comparison could have skipped or changed
    /// the way there. `None` when none does or the chains run too deep.
    fn pre(&self, domain: &Domain, chain: &Chain) -> Option<MenuTarget> {
        let depth = self.depth.get();
        if depth >= CHAIN_DEPTH {
            return Some(MenuTarget {
                computed: true,
                ..target(MenuTargetKind::Menu, None)
            });
        }
        self.depth.set(depth + 1);
        let mut found = None;
        let mut compared = false;
        let mut line = 0;
        for _ in 0..PRE_STEPS {
            let Some(command) = chain.pre.get(line) else {
                break;
            };
            line += 1;
            let conditional = (command[1] >> 4) & 7 != 0;
            if command[0] >> 5 == 0 {
                // Special commands: a Goto moves to its line, a Break ends
                // the commands; a conditional one may or may not.
                match (command[1] & 0x0f, conditional) {
                    (1, false) => line = usize::from(command[7]).saturating_sub(1),
                    (2, false) => break,
                    (1 | 2, true) => compared = true,
                    _ => {}
                }
                continue;
            }
            if let Some(target) = self.target(command, domain, chain) {
                found = Some(MenuTarget {
                    computed: target.computed || compared,
                    ..target
                });
                break;
            }
        }
        self.depth.set(depth);
        found
    }
}

fn target(kind: MenuTargetKind, number: Option<u32>) -> MenuTarget {
    MenuTarget {
        kind,
        number,
        computed: number.is_none(),
        ..MenuTarget::default()
    }
}

fn computed(target: MenuTarget) -> MenuTarget {
    MenuTarget {
        computed: true,
        ..target
    }
}

#[cfg(test)]
mod tests;
