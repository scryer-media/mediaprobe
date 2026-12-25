//! DVD menus authored here, byte by byte: the information files' menu
//! program chains, and menu VOBs whose packs carry the highlight and the
//! subpicture.

use super::*;
use crate::disc::fixtures::MemoryFolder;

fn be16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_be_bytes());
}
fn be32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

/// A menu program chain.
#[derive(Clone, Default)]
struct Pgc {
    /// The entry byte: 0x80 and the menu type for a menu's entry.
    entry: u8,
    /// The first cell's sectors; `None` for a chain of commands only.
    cell: Option<(u32, u32)>,
    next: u16,
    up: u16,
    /// The subpicture stream control word of stream 0.
    stream: u32,
    /// The commands it runs before its cells.
    pre: Vec<[u8; 8]>,
}

fn pgc_bytes(pgc: &Pgc) -> Vec<u8> {
    let mut bytes = vec![0; CHAIN_HEADER + 24];
    be32(&mut bytes, 28, pgc.stream);
    be16(&mut bytes, 0x9c, pgc.next);
    be16(&mut bytes, 0xa0, pgc.up);
    for entry in 0..16u8 {
        bytes[0xa4 + usize::from(entry) * 4..][..4].copy_from_slice(&[
            0,
            16 + entry,
            128,
            128 + entry,
        ]);
    }
    if let Some((first, last)) = pgc.cell {
        bytes[3] = 1;
        be16(&mut bytes, 232, CHAIN_HEADER as u16);
        be32(&mut bytes, CHAIN_HEADER + 8, first);
        be32(&mut bytes, CHAIN_HEADER + 20, last);
    }
    if !pgc.pre.is_empty() {
        let at = bytes.len();
        be16(&mut bytes, 0xe4, at as u16);
        bytes.extend((pgc.pre.len() as u16).to_be_bytes());
        bytes.extend([0; 4]);
        bytes.extend(((8 + pgc.pre.len() * 8 - 1) as u16).to_be_bytes());
        bytes.extend(pgc.pre.iter().flatten());
    }
    bytes
}

/// A menu program chain table with one language unit, `en`.
fn pgci_ut(chains: &[Pgc]) -> Vec<u8> {
    pgci_units(&[(b"en", chains)])
}

/// A menu program chain table with a language unit of each language and
/// its chains.
fn pgci_units(units: &[(&[u8; 2], &[Pgc])]) -> Vec<u8> {
    let mut table = vec![0; 8 + units.len() * 8];
    be16(&mut table, 0, units.len() as u16);
    for (index, (language, chains)) in units.iter().enumerate() {
        let mut unit = vec![0; 8 + chains.len() * 8];
        be16(&mut unit, 0, chains.len() as u16);
        for (index, chain) in chains.iter().enumerate() {
            let at = unit.len() as u32;
            unit[8 + index * 8] = chain.entry;
            be32(&mut unit, 8 + index * 8 + 4, at);
            unit.extend(pgc_bytes(chain));
        }
        let last = unit.len() as u32 - 1;
        be32(&mut unit, 4, last);
        table[8 + index * 8..][..2].copy_from_slice(*language);
        let start = table.len() as u32;
        be32(&mut table, 8 + index * 8 + 4, start);
        table.extend(unit);
    }
    let last = table.len() as u32 - 1;
    be32(&mut table, 4, last);
    table
}

/// An information file: its header sector, then the title table (the video
/// manager's) and the menu table, each from a sector of its own.
fn ifo(signature: &[u8; 12], titles: &[(u8, u8)], menus: &[Pgc], pal: bool) -> Vec<u8> {
    let vmg = signature == b"DVDVIDEO-VMG";
    let mut bytes = vec![0; 2048];
    bytes[..12].copy_from_slice(signature);
    bytes[0x100] = if pal { 0x10 } else { 0 };
    let mut sector = 1;
    if vmg {
        be32(&mut bytes, 0xc4, sector);
        let mut table = vec![0; 8 + titles.len() * 12];
        be16(&mut table, 0, titles.len() as u16);
        let last = table.len() as u32 - 1;
        be32(&mut table, 4, last);
        for (index, (set, title)) in titles.iter().enumerate() {
            let entry = &mut table[8 + index * 12..][..12];
            entry[1] = 1;
            entry[6] = *set;
            entry[7] = *title;
        }
        table.resize(2048, 0);
        bytes.extend(table);
        sector += 1;
    }
    if !menus.is_empty() {
        be32(&mut bytes, if vmg { 0xc8 } else { 0xd0 }, sector);
        let mut table = pgci_ut(menus);
        table.resize(table.len().next_multiple_of(2048), 0);
        bytes.extend(table);
    }
    bytes
}

/// A pack: its header, then each packet with its stream id, padded.
fn pack(packets: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut sector = vec![0, 0, 1, 0xba, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xc3, 0xf8];
    for (id, payload) in packets {
        sector.extend([0, 0, 1, *id]);
        sector.extend((payload.len() as u16).to_be_bytes());
        sector.extend(payload);
    }
    assert!(sector.len() <= SECTOR);
    sector.resize(SECTOR, 0xff);
    sector
}

/// One button of a highlight.
struct Btn {
    scheme: u8,
    rect: (u16, u16, u16, u16),
    command: [u8; 8],
}

/// A navigation pack whose highlight starts `delay` 90 kHz ticks into the
/// VOBU and lists `buttons`, with colour schemes 1 and 2.
fn navigation(buttons: &[Btn], delay: u32) -> Vec<u8> {
    let mut pci = vec![0; 979];
    be32(&mut pci, PCI_VOBU_START, 9_000);
    be16(&mut pci, PCI_HIGHLIGHT, u16::from(!buttons.is_empty()));
    be32(&mut pci, PCI_HIGHLIGHT_START, 9_000 + delay);
    be16(&mut pci, PCI_BUTTON_MODE, 0x1000);
    pci[PCI_BUTTON_COUNT] = buttons.len() as u8;
    // Scheme 1: selected, then activated; scheme 2 likewise.
    for (at, value) in [0x3210_fedc_u32, 0x7654_ba98, 0x1111_2222, 0x3333_4444]
        .into_iter()
        .enumerate()
    {
        be32(&mut pci, PCI_COLOURS + at * 4, value);
    }
    for (index, button) in buttons.iter().enumerate() {
        let (x, y, width, height) = button.rect;
        let (x_end, y_end) = (x + width - 1, y + height - 1);
        let b = &mut pci[PCI_BUTTONS + index * BUTTON_BYTES..][..BUTTON_BYTES];
        b[0] = button.scheme << 6 | (x >> 4) as u8;
        b[1] = ((x & 0xf) as u8) << 4 | (x_end >> 8) as u8;
        b[2] = x_end as u8;
        b[3] = (y >> 4) as u8;
        b[4] = ((y & 0xf) as u8) << 4 | (y_end >> 8) as u8;
        b[5] = y_end as u8;
        b[10..18].copy_from_slice(&button.command);
    }
    let mut packet = vec![0];
    packet.extend(pci);
    pack(&[(0xbb, vec![0; 18]), (NAVIGATION_STREAM, packet)])
}

/// A pack carrying `fragment` of subpicture substream `stream`, scrambled
/// when `scrambled` says so.
fn subpicture_pack(stream: u8, fragment: &[u8], scrambled: bool) -> Vec<u8> {
    let mut packet = vec![if scrambled { 0x90 } else { 0x80 }, 0, 0, stream];
    packet.extend(fragment);
    pack(&[(PRIVATE_STREAM, packet)])
}

/// A subpicture unit: one control sequence over `rle`.
fn unit(rle: &[u8]) -> Vec<u8> {
    let control = 4 + rle.len();
    let mut bytes = vec![0, 0];
    bytes.extend((control as u16).to_be_bytes());
    bytes.extend(rle);
    bytes.extend([0, 0]);
    bytes.extend((control as u16).to_be_bytes());
    bytes.extend([
        0x03, 0x32, 0x10, 0x04, 0xff, 0xf0, 0x05, 0, 0, 3, 0, 0, 1, 0x06, 0, 4, 0, 5, 0x01, 0xff,
    ]);
    let size = bytes.len() as u16;
    bytes[..2].copy_from_slice(&size.to_be_bytes());
    bytes
}

/// The run-length data of the units here.
const RLE: [u8; 4] = [0x45, 0xbc, 0x00, 0x00];

/// JumpVTS_PTT title `title`, chapter `chapter`.
fn jump_chapter(title: u8, chapter: u16) -> [u8; 8] {
    [0x30, 5, (chapter >> 8) as u8, chapter as u8, 0, title, 0, 0]
}
/// JumpSS to menu `menu` of the video manager.
fn jump_vmgm(menu: u8) -> [u8; 8] {
    [0x30, 6, 0, 0, 0, 0x40 | menu, 0, 0]
}
/// JumpSS to menu `menu` of title set `set`.
fn jump_vtsm(set: u8, menu: u8) -> [u8; 8] {
    [0x30, 6, 0, 1, set, 0x80 | menu, 0, 0]
}
/// LinkPGCN `number`.
fn link_pgcn(number: u16) -> [u8; 8] {
    [0x20, 4, 0, 0, 0, 0, (number >> 8) as u8, number as u8]
}
/// LinkSubset with link command `link`.
fn link_subset(link: u8) -> [u8; 8] {
    [0x20, 1, 0, 0, 0, 0, 0, link]
}

/// The video manager's title menu (chain 1, a page), a chain of commands
/// (chain 2) and a chain with no buttons (chain 3); title set 1's root menu
/// (chain 1, a page) and its chapter menu (chain 2, a page reached by
/// LinkPGCN).
fn disc() -> Vec<(&'static str, Vec<u8>)> {
    let vmg = ifo(
        b"DVDVIDEO-VMG",
        &[(1, 1), (1, 2)],
        &[
            Pgc {
                entry: 0x82,
                cell: Some((0, 1)),
                ..Pgc::default()
            },
            Pgc::default(),
            Pgc {
                cell: Some((2, 2)),
                ..Pgc::default()
            },
        ],
        false,
    );
    let vts = ifo(
        b"DVDVIDEO-VTS",
        &[],
        &[
            Pgc {
                entry: 0x83,
                cell: Some((0, 3)),
                next: 2,
                stream: 0x8100_0000,
                ..Pgc::default()
            },
            Pgc {
                entry: 0x87,
                cell: Some((4, 4)),
                up: 1,
                ..Pgc::default()
            },
        ],
        true,
    );
    let spu = unit(&RLE);
    let mut video_ts_vob = navigation(
        &[
            Btn {
                scheme: 1,
                rect: (0, 0, 2, 2),
                command: [0x30, 2, 0, 0, 0, 2, 0, 0],
            },
            Btn {
                scheme: 2,
                rect: (2, 0, 2, 2),
                command: jump_vtsm(1, 3),
            },
            Btn {
                scheme: 0,
                rect: (10, 10, 4, 4),
                command: jump_vmgm(5),
            },
            Btn {
                scheme: 1,
                rect: (20, 20, 4, 4),
                command: link_pgcn(3),
            },
        ],
        45_000,
    );
    video_ts_vob.extend(subpicture_pack(0x20, &spu, false));
    video_ts_vob.extend(navigation(&[], 0));
    let mut vts_vob = navigation(
        &[
            Btn {
                scheme: 1,
                rect: (0, 0, 4, 2),
                command: link_pgcn(2),
            },
            // JumpTT 1, compared against a register: computed.
            Btn {
                scheme: 1,
                rect: (0, 2, 4, 2),
                command: [0x30, 0x12, 0, 0, 0, 1, 0, 0],
            },
            Btn {
                scheme: 1,
                rect: (0, 4, 4, 2),
                command: jump_chapter(2, 3),
            },
        ],
        0,
    );
    // Stream 1 is this menu's, split over two packs; stream 0 is not.
    vts_vob.extend(subpicture_pack(0x20, &unit(&[0; 4]), false));
    vts_vob.extend(subpicture_pack(0x21, &spu[..7], false));
    vts_vob.extend(subpicture_pack(0x21, &spu[7..], false));
    vts_vob.extend(navigation(
        &[Btn {
            scheme: 1,
            rect: (0, 0, 4, 2),
            command: link_subset(12),
        }],
        0,
    ));
    vec![
        ("VIDEO_TS/VIDEO_TS.IFO", vmg),
        ("VIDEO_TS/VIDEO_TS.VOB", video_ts_vob),
        ("VIDEO_TS/VTS_01_0.IFO", vts),
        ("VIDEO_TS/VTS_01_0.VOB", vts_vob),
    ]
}

fn read(files: &[(&str, Vec<u8>)]) -> DiscMenu {
    crate::read_disc_menu(&mut MemoryFolder::new(files))
}

fn to(kind: MenuTargetKind, number: Option<u32>) -> MenuTarget {
    MenuTarget {
        kind,
        number,
        ..MenuTarget::default()
    }
}

#[test]
fn each_menu_chain_with_buttons_is_a_page_and_commands_name_where_they_lead() {
    let menu = read(&disc());
    assert_eq!(menu.status, DiscMenuStatus::Available);
    assert_eq!(menu.pages.len(), 3);

    let title_menu = &menu.pages[0];
    assert_eq!(
        (title_menu.id, title_menu.width, title_menu.height),
        (0, 720, 480)
    );
    assert_eq!(
        title_menu.program_chain,
        Some(MenuProgramChain {
            title_set: 0,
            number: 1,
            language: Some("en".into())
        })
    );
    assert_eq!(title_menu.background.clip, "VIDEO_TS/VIDEO_TS.VOB#0-1");
    assert_eq!(title_menu.background.frame, title_menu.background.time);
    assert!(
        (title_menu.background.time - 0.5).abs() < 1e-9,
        "{}",
        title_menu.background.time
    );
    let subpicture = title_menu.subpicture.as_ref().unwrap();
    assert_eq!(subpicture.data, unit(&RLE));
    assert_eq!(subpicture.palette.len(), 48);
    assert_eq!(subpicture.palette[3..6], [17, 128, 129]);

    let buttons = &title_menu.buttons;
    assert_eq!(buttons.len(), 4);
    assert_eq!(
        (buttons[0].id, buttons[0].rect),
        (
            1,
            MenuRect {
                x: 0,
                y: 0,
                width: 2,
                height: 2
            }
        )
    );
    assert_eq!(
        buttons[1].rect,
        MenuRect {
            x: 2,
            y: 0,
            width: 2,
            height: 2
        }
    );
    let highlight = buttons[0].highlight.unwrap();
    // 0x3210_fedc: colours 0, 1, 2 and 3 for pixel values 0 to 3, and
    // contrasts 0xc to 0xf.
    assert_eq!(
        highlight.selected,
        MenuColours {
            colours: [0, 1, 2, 3],
            contrasts: [0xc, 0xd, 0xe, 0xf]
        }
    );
    assert_eq!(
        highlight.activated,
        MenuColours {
            colours: [4, 5, 6, 7],
            contrasts: [8, 9, 0xa, 0xb]
        }
    );
    assert_eq!(buttons[1].highlight.unwrap().selected.colours, [1, 1, 1, 1]);
    assert_eq!(buttons[2].highlight, None);
    assert!(
        buttons
            .iter()
            .all(|b| b.image.is_none() && b.selected_image.is_none())
    );

    // JumpTT 2.
    assert_eq!(buttons[0].targets, [to(MenuTargetKind::Title, Some(2))]);
    // Title set 1's root menu was read as page 1.
    assert_eq!(buttons[1].targets, [to(MenuTargetKind::Page, Some(1))]);
    // The video manager has no menu of type 5.
    assert_eq!(
        buttons[2].targets,
        [MenuTarget {
            title_set: Some(0),
            ..to(MenuTargetKind::Menu, None)
        }]
    );
    // Chain 3 shows no buttons, so it is a menu, not a page.
    assert_eq!(
        buttons[3].targets,
        [MenuTarget {
            title_set: Some(0),
            ..to(MenuTargetKind::Menu, Some(3))
        }]
    );

    let root = &menu.pages[1];
    assert_eq!((root.width, root.height), (720, 576));
    assert_eq!(
        root.program_chain
            .as_ref()
            .map(|chain| (chain.title_set, chain.number)),
        Some((1, 1))
    );
    // Stream control picks stream 1, and its unit spans two packs.
    assert_eq!(root.subpicture.as_ref().unwrap().data, unit(&RLE));
    assert_eq!(root.buttons[0].targets, [to(MenuTargetKind::Page, Some(2))]);
    assert_eq!(
        root.buttons[1].targets,
        [MenuTarget {
            computed: true,
            ..to(MenuTargetKind::Title, Some(1))
        }]
    );
    // Title 2 of the disc is title set 1's title 2.
    assert_eq!(
        root.buttons[2].targets,
        [MenuTarget {
            chapter: Some(3),
            ..to(MenuTargetKind::Chapter, Some(2))
        }]
    );

    // The chapter menu's button goes up to the root menu.
    let chapters = &menu.pages[2];
    assert_eq!(chapters.background.clip, "VIDEO_TS/VTS_01_0.VOB#4-4");
    assert_eq!(
        chapters.buttons[0].targets,
        [to(MenuTargetKind::Page, Some(1))]
    );
    assert_eq!(chapters.subpicture, None);
}

#[test]
fn first_play_resume_and_moves_inside_the_chain_resolve_as_far_as_they_can() {
    let files = disc();
    let domains = [Domain {
        set: 1,
        vob: String::new(),
        width: 720,
        height: 480,
        language: None,
        chains: vec![
            chain(
                &pgc_bytes(&Pgc {
                    entry: 0x83,
                    next: 1,
                    ..Pgc::default()
                }),
                0x83,
                false,
            )
            .unwrap(),
        ],
        entries: [None; 128],
    }
    .indexed()];
    let titles = navigation::dvd_titles(&files[0].1).unwrap();
    let pages = HashMap::new();
    let resolver = Resolver {
        domains: &domains,
        titles: &titles,
        pages: &pages,
        depth: Cell::new(0),
    };
    let here = &domains[0];
    let resolve = |command: [u8; 8]| resolver.target(&command, here, &here.chains[0]);
    let menu_1 = MenuTarget {
        title_set: Some(1),
        ..to(MenuTargetKind::Menu, Some(1))
    };
    // JumpSS first play, and CallSS to this title set's root menu.
    assert_eq!(
        resolve([0x30, 6, 0, 0, 0, 0, 0, 0]),
        Some(to(MenuTargetKind::Title, Some(FIRST_PLAY)))
    );
    assert_eq!(resolve([0x30, 8, 0, 0, 0, 0x83, 0, 0]), Some(menu_1));
    // JumpTT 2, and JumpVTS_TT 2 of title set 1, name title 2.
    assert_eq!(
        resolve([0x30, 2, 0, 0, 0, 2, 0, 0]),
        Some(to(MenuTargetKind::Title, Some(2)))
    );
    assert_eq!(
        resolve([0x30, 3, 0, 0, 0, 2, 0, 0]),
        Some(to(MenuTargetKind::Title, Some(2)))
    );
    // LinkNextPGC, and resume, which depends on what was playing.
    assert_eq!(resolve(link_subset(10)), Some(menu_1));
    assert_eq!(
        resolve(link_subset(16)),
        Some(MenuTarget {
            computed: true,
            ..to(MenuTargetKind::Title, None)
        })
    );
    // A link inside the chain, a chain with no parent, Exit and a no-op
    // lead nowhere new.
    assert_eq!(resolve(link_subset(1)), None);
    assert_eq!(resolve(link_subset(12)), None);
    assert_eq!(resolve([0x30, 1, 0, 0, 0, 0, 0, 0]), None);
    assert_eq!(resolve([0; 8]), None);
    // A link after setting a register is computed.
    assert_eq!(
        resolve([0x40, 4, 0, 0, 0, 0, 0, 1]),
        Some(MenuTarget {
            computed: true,
            ..menu_1
        })
    );
}

#[test]
fn a_scrambled_subpicture_leaves_the_page_without_one() {
    let mut files = disc();
    let mut vob = navigation(
        &[Btn {
            scheme: 1,
            rect: (0, 0, 4, 2),
            command: link_pgcn(1),
        }],
        0,
    );
    vob.extend(subpicture_pack(0x20, &unit(&RLE), true));
    files[1].1 = vob;
    let menu = read(&files);
    assert_eq!(menu.pages[0].buttons.len(), 1);
    assert_eq!(menu.pages[0].subpicture, None);
}

#[test]
fn discs_without_menus_report_none_and_malformed_ones_unreadable() {
    let mut files = disc();
    files.retain(|(path, _)| !path.ends_with(".VOB"));
    assert_eq!(read(&files).status, DiscMenuStatus::None);

    // A highlight past a cell's read limit is not looked for.
    let filler = CELL_READ_LIMIT as usize / SECTOR;
    let mut vob = pack(&[]).repeat(filler);
    vob.extend(navigation(
        &[Btn {
            scheme: 1,
            rect: (0, 0, 2, 2),
            command: link_pgcn(1),
        }],
        0,
    ));
    let files = vec![
        (
            "VIDEO_TS/VIDEO_TS.IFO",
            ifo(
                b"DVDVIDEO-VMG",
                &[(1, 1)],
                &[Pgc {
                    cell: Some((0, filler as u32)),
                    ..Pgc::default()
                }],
                false,
            ),
        ),
        ("VIDEO_TS/VIDEO_TS.VOB", vob),
        (
            "VIDEO_TS/VTS_01_0.IFO",
            ifo(b"DVDVIDEO-VTS", &[], &[], false),
        ),
    ];
    assert_eq!(read(&files).status, DiscMenuStatus::None);

    // A menu table past the file, a missing title set, and a cell that ends
    // before it starts.
    let mut files = disc();
    be32(&mut files[0].1, 0xc8, 400);
    assert_eq!(read(&files).status, DiscMenuStatus::Unreadable);
    let mut files = disc();
    files.remove(2);
    assert_eq!(read(&files).status, DiscMenuStatus::Unreadable);
    let mut files = disc();
    files[0].1 = ifo(
        b"DVDVIDEO-VMG",
        &[(1, 1)],
        &[Pgc {
            cell: Some((5, 4)),
            ..Pgc::default()
        }],
        false,
    );
    assert_eq!(read(&files).status, DiscMenuStatus::Unreadable);
}

#[test]
fn a_unit_is_assembled_to_its_stated_size_within_the_budget() {
    let spu = unit(&RLE);
    let mut pending = Vec::new();
    let mut budget = MENU_BYTES;
    assert_eq!(
        assemble(&mut pending, &spu[..3], &mut budget).unwrap(),
        None
    );
    let mut tail = spu[3..].to_vec();
    tail.extend([0xaa; 5]);
    assert_eq!(
        assemble(&mut pending, &tail, &mut budget).unwrap(),
        Some(spu.clone())
    );
    assert_eq!(budget, MENU_BYTES - spu.len());
    // Too short to hold a control sequence; then past the budget.
    assert_eq!(
        assemble(&mut pending, &[0, 4, 0, 0], &mut budget).unwrap(),
        None
    );
    let mut budget = spu.len() - 1;
    assert!(assemble(&mut pending, &spu, &mut budget).is_err());
}

#[test]
fn a_menu_is_the_chain_whose_whole_entry_id_names_it() {
    let files = disc();
    let pgc = pgc_bytes(&Pgc::default());
    // 0x93 has the entry bit and a root menu's low nibble, but bit 4 set:
    // libdvdnav's get_ID compares the whole id, so it is no root menu.
    let domains = [Domain {
        set: 1,
        vob: String::new(),
        width: 720,
        height: 480,
        language: None,
        chains: vec![
            chain(&pgc, 0x93, false).unwrap(),
            chain(&pgc, 0x87, false).unwrap(),
        ],
        entries: [None; 128],
    }
    .indexed()];
    let titles = navigation::dvd_titles(&files[0].1).unwrap();
    let pages = HashMap::new();
    let resolver = Resolver {
        domains: &domains,
        titles: &titles,
        pages: &pages,
        depth: Cell::new(0),
    };
    let here = &domains[0];
    let resolve = |command: [u8; 8]| resolver.target(&command, here, &here.chains[0]);
    assert_eq!(
        resolve(jump_vtsm(1, 3)),
        Some(MenuTarget {
            title_set: Some(1),
            ..to(MenuTargetKind::Menu, None)
        })
    );
    assert_eq!(
        resolve(jump_vtsm(1, 7)),
        Some(MenuTarget {
            title_set: Some(1),
            ..to(MenuTargetKind::Menu, Some(2))
        })
    );
    // JumpSS to a title set's menu reads the whole title set byte, as
    // eval_jump_instruction does: 0x81 is title set 129, not 1.
    assert_eq!(
        resolve(jump_vtsm(0x81, 7)),
        Some(MenuTarget {
            title_set: Some(0x81),
            ..to(MenuTargetKind::Menu, None)
        })
    );
}

#[test]
fn a_wide_menu_shows_the_wide_subpicture_stream() {
    // Title set 1's root menu names stream 1 for 4:3 and stream 0 for 16:9.
    let mut files = disc();
    let menu = read(&files);
    assert_eq!(menu.pages[1].subpicture.as_ref().unwrap().data, unit(&RLE));
    files[2].1[0x100] |= 0x0c;
    let menu = read(&files);
    assert_eq!(
        menu.pages[1].subpicture.as_ref().unwrap().data,
        unit(&[0; 4])
    );
}

#[test]
fn the_menu_language_unit_is_the_callers_when_listed_and_else_the_first() {
    // The video manager lists French first, its title menu its only chain,
    // then German, a chain of commands before the title menu.
    let title_menu = Pgc {
        entry: 0x82,
        cell: Some((0, 1)),
        ..Pgc::default()
    };
    let mut files = disc();
    let vmg = &mut files[0].1;
    vmg.truncate(4096);
    let mut table = pgci_units(&[
        (b"fr", std::slice::from_ref(&title_menu)),
        (b"de", &[Pgc::default(), title_menu.clone()]),
    ]);
    table.resize(table.len().next_multiple_of(2048), 0);
    vmg.extend(table);
    let chain = |menu: DiscMenu| {
        let chain = menu.pages[0].program_chain.clone().unwrap();
        (chain.language, chain.number)
    };
    let in_language = |language| crate::read_disc_menu_in(&mut MemoryFolder::new(&files), language);
    assert_eq!(chain(read(&files)), (Some("fr".into()), 1));
    assert_eq!(chain(in_language("de")), (Some("de".into()), 2));
    assert_eq!(chain(in_language("DE")), (Some("de".into()), 2));
    assert_eq!(chain(in_language("ja")), (Some("fr".into()), 1));
    // The title set lists English only: its pages stay in English.
    let menu = in_language("de");
    assert_eq!(
        menu.pages[1].program_chain.as_ref().unwrap().language,
        Some("en".into())
    );
}

/// Title `title` of title set 1.
fn reference(title: u8) -> DvdReference {
    DvdReference {
        number: title,
        id: title.to_string(),
        set: 1,
        title,
        angles: 1,
        dynamic: false,
    }
}

/// JumpVTS_TT title `title` of the title set.
fn jump_title(title: u8) -> [u8; 8] {
    [0x30, 3, 0, 0, 0, title, 0, 0]
}

/// Goto line `line`, from 1; when `compared`, only if a register holds a
/// value.
fn goto(line: u8, compared: bool) -> [u8; 8] {
    [0, if compared { 0x21 } else { 1 }, 0, 1, 0, 0, 0, line]
}

#[test]
fn a_link_to_a_chain_of_commands_leads_where_its_pre_commands_lead() {
    let chains = |pre: [Vec<[u8; 8]>; 3]| {
        let [first, second, third] = pre;
        let domain = Domain {
            set: 1,
            vob: String::new(),
            width: 720,
            height: 480,
            language: None,
            chains: [
                Pgc {
                    cell: Some((0, 0)),
                    ..Pgc::default()
                },
                Pgc {
                    pre: first,
                    ..Pgc::default()
                },
                Pgc {
                    pre: second,
                    ..Pgc::default()
                },
                Pgc {
                    pre: third,
                    ..Pgc::default()
                },
            ]
            .iter()
            .map(|pgc| chain(&pgc_bytes(pgc), 0, false).unwrap())
            .collect(),
            entries: [None; 128],
        }
        .indexed();
        vec![domain]
    };
    let titles = [reference(1), reference(2)];
    let pages = HashMap::from([((1, 1), 0)]);
    let lead = |domains: &[Domain], command: [u8; 8]| {
        let resolver = Resolver {
            domains,
            titles: &titles,
            pages: &pages,
            depth: Cell::new(0),
        };
        resolver.target(&command, &domains[0], &domains[0].chains[0])
    };
    let title = |number| MenuTarget {
        computed: true,
        ..to(MenuTargetKind::Title, Some(number))
    };

    // An episode button links to a chain that jumps to the episode's title,
    // here after a Goto over a line it never runs.
    let domains = chains([
        vec![goto(3, false), link_pgcn(1), jump_title(2)],
        vec![],
        vec![],
    ]);
    // A link after a register setting is computed; the title is not.
    assert_eq!(
        lead(&domains, link_pgcn(2)),
        Some(MenuTarget {
            computed: false,
            ..title(2)
        })
    );
    // Through two chains of commands to a chapter.
    let domains = chains([vec![link_pgcn(3)], vec![jump_chapter(1, 4)], vec![]]);
    assert_eq!(
        lead(&domains, link_pgcn(2)),
        Some(MenuTarget {
            chapter: Some(4),
            ..to(MenuTargetKind::Chapter, Some(1))
        })
    );
    // An auto chain that goes on to the page of chain 1.
    let domains = chains([vec![link_pgcn(1)], vec![], vec![]]);
    assert_eq!(
        lead(&domains, link_pgcn(2)),
        Some(to(MenuTargetKind::Page, Some(0)))
    );
    // A comparison before the jump leaves it computed.
    let domains = chains([
        vec![goto(3, true), jump_title(1), jump_title(2)],
        vec![],
        vec![],
    ]);
    assert_eq!(lead(&domains, link_pgcn(2)), Some(title(1)));
    // Chains that link to each other stay bounded and unresolved.
    let domains = chains([vec![link_pgcn(3)], vec![link_pgcn(2)], vec![]]);
    let target = lead(&domains, link_pgcn(2)).unwrap();
    assert_eq!(
        (target.kind, target.number, target.computed),
        (MenuTargetKind::Menu, None, true)
    );
    // A chain whose commands lead nowhere is the menu it is.
    let domains = chains([vec![], vec![], vec![]]);
    assert_eq!(
        lead(&domains, link_pgcn(4)),
        Some(MenuTarget {
            title_set: Some(1),
            ..to(MenuTargetKind::Menu, Some(4))
        })
    );
}

/// An information file whose menu table lists `count` chains, every one of
/// them the same program chain with the most pre-commands a chain may hold.
fn one_chain_listed(count: u16) -> Vec<u8> {
    let pre = COMMAND_LIMIT - 1;
    let mut pgc = vec![0; CHAIN_HEADER];
    be16(&mut pgc, 0xe4, CHAIN_HEADER as u16);
    pgc.extend((pre as u16).to_be_bytes());
    pgc.extend([0; 6]);
    pgc.extend([0x20, 0x04, 0, 0, 0, 0, 0, 1].repeat(pre));
    let entries = 8 + usize::from(count) * 8;
    let mut unit = vec![0; entries];
    be16(&mut unit, 0, count);
    for at in 0..usize::from(count) {
        unit[8 + at * 8] = 0x83;
        be32(&mut unit, 8 + at * 8 + 4, entries as u32);
    }
    unit.extend(pgc);
    let unit_length = unit.len();
    be32(&mut unit, 4, unit_length as u32 - 1);
    let mut table = vec![0; 16];
    be16(&mut table, 0, 1);
    table[8..10].copy_from_slice(b"en");
    be32(&mut table, 12, 16);
    table.extend(unit);
    let table_length = table.len();
    be32(&mut table, 4, table_length as u32 - 1);
    let mut data = vec![0; SECTOR];
    data[..12].copy_from_slice(b"DVDVIDEO-VTS");
    be32(&mut data, 0xd0, 1);
    data.extend(table);
    data
}

#[test]
fn chains_listed_many_times_are_charged_to_the_menu_s_bytes() {
    let mut budget = MENU_BYTES;
    let few = domain(
        &one_chain_listed(4),
        1,
        0xd0,
        String::new(),
        None,
        &mut budget,
    )
    .unwrap();
    assert_eq!(few.chains.len(), 4);
    assert!(
        few.chains
            .iter()
            .all(|chain| chain.pre.len() == COMMAND_LIMIT - 1)
    );
    // Menu 3 is the first chain that is its entry.
    assert_eq!(few.entries[3], Some(0));
    assert!(budget < MENU_BYTES);
    // Every entry of a full table naming that one chain: more than a menu
    // may hold, and refused rather than copied.
    let mut budget = MENU_BYTES;
    let many = domain(
        &one_chain_listed(u16::MAX),
        1,
        0xd0,
        String::new(),
        None,
        &mut budget,
    );
    assert!(many.is_err());
}

#[test]
fn menu_tables_cut_at_every_length_are_refused_without_a_panic() {
    let whole = one_chain_listed(2);
    let mut budget = MENU_BYTES;
    assert!(domain(&whole, 1, 0xd0, String::new(), None, &mut budget).is_ok());
    for cut in 0..whole.len() {
        let mut budget = MENU_BYTES;
        let read = domain(&whole[..cut], 1, 0xd0, String::new(), None, &mut budget);
        assert!(read.is_err(), "cut at {cut}");
    }
}
