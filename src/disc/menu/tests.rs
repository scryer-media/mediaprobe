//! Menus authored here, byte by byte: the index, movie objects, a playlist
//! and a clip whose graphics stream carries the menu.

use super::*;
use crate::disc::fixtures::MemoryFolder;
use crate::disc::fixtures::authored_image::mpls;
use crate::disc::hdmv::tests::command;
use crate::{MenuTarget, MenuTargetKind};

/// What an index entry runs.
#[derive(Clone, Copy)]
enum Entry {
    Nothing,
    Object(u16),
    Java,
}

fn entry(entry: Entry) -> [u8; 12] {
    let mut bytes = [0; 12];
    match entry {
        Entry::Nothing => {}
        Entry::Object(object) => {
            bytes[0] = 0x40;
            bytes[4] = 0x40;
            bytes[6..8].copy_from_slice(&object.to_be_bytes());
        }
        Entry::Java => {
            bytes[0] = 0x80;
            bytes[4] = 0xc0;
            bytes[6..11].copy_from_slice(b"00000");
        }
    }
    bytes
}

fn index(first_play: Entry, top_menu: Entry, titles: &[Entry]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend(entry(first_play));
    body.extend(entry(top_menu));
    body.extend((titles.len() as u16).to_be_bytes());
    for title in titles {
        body.extend(entry(*title));
    }
    let mut bytes = b"INDX0200".to_vec();
    bytes.extend(40_u32.to_be_bytes());
    bytes.resize(40, 0);
    bytes.extend((body.len() as u32).to_be_bytes());
    bytes.extend(body);
    bytes
}

fn movie_objects(objects: &[Vec<[u8; 12]>]) -> Vec<u8> {
    let mut body = vec![0, 0, 0, 0];
    body.extend((objects.len() as u16).to_be_bytes());
    for commands in objects {
        body.extend([0, 0]);
        body.extend((commands.len() as u16).to_be_bytes());
        for command in commands {
            body.extend(command);
        }
    }
    let mut bytes = b"MOBJ0200".to_vec();
    bytes.resize(40, 0);
    bytes.extend((body.len() as u32).to_be_bytes());
    bytes.extend(body);
    bytes
}

fn segment(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![kind];
    bytes.extend((body.len() as u16).to_be_bytes());
    bytes.extend(body);
    bytes
}

fn palette(id: u8, entries: &[(u8, [u8; 4])]) -> Vec<u8> {
    let mut body = vec![id, 0];
    for (entry, colour) in entries {
        body.push(*entry);
        body.extend(colour);
    }
    segment(SEGMENT_PALETTE, &body)
}

/// An object's data: its length, size and coded pixels.
fn object_data(width: u16, height: u16, coded: &[u8]) -> Vec<u8> {
    let mut data = ((4 + coded.len()) as u32).to_be_bytes()[1..].to_vec();
    data.extend(width.to_be_bytes());
    data.extend(height.to_be_bytes());
    data.extend(coded);
    data
}

/// An object in `fragments` segments of about equal size.
fn object(id: u16, data: &[u8], fragments: usize) -> Vec<Vec<u8>> {
    let size = data.len().div_ceil(fragments);
    let parts: Vec<&[u8]> = data.chunks(size).collect();
    parts
        .iter()
        .enumerate()
        .map(|(index, part)| {
            let mut body = id.to_be_bytes().to_vec();
            body.push(0);
            body.push(u8::from(index == 0) << 7 | u8::from(index + 1 == parts.len()) << 6);
            body.extend(*part);
            segment(SEGMENT_OBJECT, &body)
        })
        .collect()
}

/// A run of `count` pixels of `colour`, as one code.
fn run(count: u16, colour: u8) -> Vec<u8> {
    let long = count > 63;
    let mut flags = 0x80 | if long { 0x40 } else { 0 };
    if long {
        flags |= (count >> 8) as u8;
        vec![0, flags, count as u8, colour]
    } else {
        flags |= count as u8;
        vec![0, flags, colour]
    }
}

/// `height` lines of `width` pixels of `colour`, each ended.
fn solid(width: u16, height: u16, colour: u8) -> Vec<u8> {
    let mut coded = Vec::new();
    for _ in 0..height {
        let mut left = width;
        while left > 0 {
            let count = left.min(16_383);
            coded.extend(run(count, colour));
            left -= count;
        }
        coded.extend([0, 0]);
    }
    coded
}

struct Button {
    id: u16,
    at: (u16, u16),
    normal: u16,
    selected: u16,
    activated: u16,
    auto_action: bool,
    commands: Vec<[u8; 12]>,
}

fn button(id: u16, normal: u16, selected: u16, commands: Vec<[u8; 12]>) -> Button {
    Button {
        id,
        at: (100 * id, 200),
        normal,
        selected,
        activated: NO_OBJECT,
        auto_action: false,
        commands,
    }
}

fn button_bytes(button: &Button) -> Vec<u8> {
    let mut bytes = button.id.to_be_bytes().to_vec();
    bytes.extend([0, 0, u8::from(button.auto_action) << 7]);
    bytes.extend(button.at.0.to_be_bytes());
    bytes.extend(button.at.1.to_be_bytes());
    bytes.extend([0; 8]);
    bytes.extend(button.normal.to_be_bytes());
    bytes.extend(button.normal.to_be_bytes());
    bytes.extend([0, 0xff]);
    bytes.extend(button.selected.to_be_bytes());
    bytes.extend(button.selected.to_be_bytes());
    bytes.extend([0, 0xff]);
    bytes.extend(button.activated.to_be_bytes());
    bytes.extend(button.activated.to_be_bytes());
    bytes.extend((button.commands.len() as u16).to_be_bytes());
    for command in &button.commands {
        bytes.extend(command);
    }
    bytes
}

/// A composition of pages, each a page id, palette id and groups of
/// buttons, with the length field it states for what follows it.
fn composition(pages: &[(u8, u8, Vec<Vec<Button>>)]) -> Vec<u8> {
    modelled_composition(0x80, pages)
}

/// A composition whose stream and user interface model byte is `models`.
fn modelled_composition(models: u8, pages: &[(u8, u8, Vec<Vec<Button>>)]) -> Vec<u8> {
    let mut body = vec![models, 0, 0, 0, pages.len() as u8];
    for (id, palette, groups) in pages {
        body.extend([*id, 0]);
        body.extend([0; 8]);
        // No in or out effects.
        body.extend([0, 0, 0, 0]);
        body.extend([0x10, 0, 0, 0, 0, *palette, groups.len() as u8]);
        for group in groups {
            body.extend([0, 0, group.len() as u8]);
            for button in group {
                body.extend(button_bytes(button));
            }
        }
    }
    let mut header = vec![];
    header.extend(1920_u16.to_be_bytes());
    header.extend(1080_u16.to_be_bytes());
    header.extend([0x10, 0, 0, 0x80, 0xc0]);
    header.extend(&(body.len() as u32).to_be_bytes()[1..]);
    header.extend(body);
    segment(SEGMENT_COMPOSITION, &header)
}

fn end() -> Vec<u8> {
    segment(SEGMENT_END, &[])
}

fn pes(payload: &[u8], pts: u64) -> Vec<u8> {
    let mut bytes = vec![0, 0, 1, 0xbd];
    bytes.extend(((3 + 5 + payload.len()) as u16).to_be_bytes());
    bytes.extend([0x80, 0x80, 5]);
    bytes.extend([
        0x21 | (pts >> 29 & 0x0e) as u8,
        (pts >> 22) as u8,
        (pts >> 14 & 0xfe) as u8 | 1,
        (pts >> 7) as u8,
        (pts << 1 & 0xfe) as u8 | 1,
    ]);
    bytes.extend(payload);
    bytes
}

/// A clip: null packets, then each segment in its own PES packet on `pid`.
fn clip(pid: u16, segments: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut put = |pid: u16, start: bool, continuity: u8, payload: &[u8]| {
        let mut packet = [0xff_u8; 192];
        packet[..4].fill(0);
        packet[4] = 0x47;
        packet[5] = u8::from(start) << 6 | (pid >> 8) as u8;
        packet[6] = pid as u8;
        let stuffing = 184 - payload.len();
        if stuffing == 0 {
            packet[7] = 0x10 | continuity;
        } else {
            packet[7] = 0x30 | continuity;
            packet[8] = (stuffing - 1) as u8;
            if stuffing > 1 {
                packet[9] = 0;
            }
        }
        packet[8 + stuffing..].copy_from_slice(payload);
        bytes.extend(packet);
    };
    for continuity in 0..16 {
        put(0x1fff, false, continuity, &[0xff; 184]);
    }
    let mut continuity = 0;
    for (index, segment) in segments.iter().enumerate() {
        let pes = pes(segment, 180_000 + index as u64);
        for (part, chunk) in pes.chunks(184).enumerate() {
            put(pid, part == 0, continuity, chunk);
            continuity = (continuity + 1) & 0x0f;
        }
    }
    bytes
}

const SET: u8 = 2;
const BRANCH: u8 = 0;
const COMPARE: u8 = 1;

/// Object 0 plays the menu, playlist 2. Object 1 plays playlist 10 when
/// register 3 is 1 and playlist 20 otherwise.
fn objects() -> Vec<u8> {
    movie_objects(&[
        vec![command(1, BRANCH, 2, 0, (true, false), 2, 0)],
        vec![
            command(2, COMPARE, 0, 0x02, (false, true), 3, 1),
            command(1, BRANCH, 0, 1, (true, false), 4, 0),
            command(1, BRANCH, 2, 0, (true, false), 20, 0),
            // Break: the object stops once the playlist ends.
            command(0, BRANCH, 0, 2, (false, false), 0, 0),
            command(1, BRANCH, 2, 0, (true, false), 10, 0),
        ],
    ])
}

/// A page with three buttons: one sets register 3 and jumps to object 1,
/// one jumps there without setting it, one goes to page 1.
fn menu_segments() -> Vec<Vec<u8>> {
    let jump = command(1, BRANCH, 1, 0, (true, false), 1, 0);
    let mut segments = vec![composition(&[
        (
            0,
            0,
            vec![vec![
                Button {
                    activated: 1,
                    ..button(
                        1,
                        1,
                        2,
                        vec![command(2, SET, 0, 0x01, (false, true), 3, 1), jump],
                    )
                },
                button(2, 0xffff, 0xffff, vec![jump]),
                button(
                    3,
                    0xffff,
                    0xffff,
                    vec![command(2, SET, 1, 0x03, (true, true), 0, 0x8000_0001)],
                ),
            ]],
        ),
        (1, 0, Vec::new()),
    ])];
    segments.push(palette(
        0,
        &[(1, [235, 128, 128, 255]), (2, [16, 128, 128, 128])],
    ));
    segments.extend(object(1, &object_data(4, 2, &solid(4, 2, 1)), 1));
    // The selected image arrives in two fragments.
    segments.extend(object(2, &object_data(4, 2, &solid(4, 2, 2)), 2));
    segments.push(end());
    segments
}

fn disc(index: Vec<u8>, objects: Vec<u8>, clip: Vec<u8>) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("BDMV/index.bdmv", index),
        ("BDMV/MovieObject.bdmv", objects),
        (
            "BDMV/PLAYLIST/00002.mpls",
            mpls(&[("00002", 45_000, 900_000)]),
        ),
        ("BDMV/STREAM/00002.m2ts", clip),
    ]
}

fn menu_disc() -> Vec<(&'static str, Vec<u8>)> {
    disc(
        index(Entry::Nothing, Entry::Object(0), &[Entry::Object(1)]),
        objects(),
        clip(0x1400, &menu_segments()),
    )
}

fn read(files: &[(&str, Vec<u8>)]) -> DiscMenu {
    crate::read_disc_menu(&mut MemoryFolder::new(files))
}

fn playlist(number: u32, computed: bool) -> MenuTarget {
    MenuTarget {
        kind: MenuTargetKind::Playlist,
        number: Some(number),
        computed,
        ..Default::default()
    }
}

#[test]
fn a_button_that_sets_a_register_and_jumps_resolves_to_its_playlist() {
    let menu = read(&menu_disc());
    assert_eq!(menu.status, DiscMenuStatus::Available);
    assert_eq!(menu.pages.len(), 2);
    let page = &menu.pages[0];
    assert_eq!((page.id, page.width, page.height), (0, 1920, 1080));
    // The composition is presented two seconds in; the play item starts at
    // one second.
    assert_eq!(page.background.clip, "BDMV/STREAM/00002.M2TS");
    assert!(
        (page.background.time - 1.0).abs() < 1e-6,
        "{}",
        page.background.time
    );
    // The frame behind it is midway from then to the play item's end, 19
    // seconds after its start.
    assert!(
        (page.background.frame - 10.0).abs() < 1e-6,
        "{}",
        page.background.frame
    );
    assert_eq!(page.buttons.len(), 3);
    let first = &page.buttons[0];
    assert_eq!(first.id, 1);
    assert_eq!(
        first.rect,
        MenuRect {
            x: 100,
            y: 200,
            width: 4,
            height: 2
        }
    );
    assert_eq!(first.targets, [playlist(10, false)]);
    let image = first.image.as_ref().unwrap();
    assert_eq!((image.width, image.height), (4, 2));
    assert_eq!(image.pixels, [1; 8]);
    assert_eq!(image.palette.len(), 1024);
    assert_eq!(image.palette[4..8], [235, 128, 128, 255]);
    let selected = first.selected_image.as_ref().unwrap();
    assert_eq!(selected.pixels, [2; 8]);
    assert_eq!(first.activated_image.as_ref(), Some(image));
    assert_eq!(page.buttons[1].activated_image, None);
    assert_eq!(
        page.buttons[2].targets,
        [MenuTarget {
            kind: MenuTargetKind::Page,
            number: Some(1),
            ..Default::default()
        }]
    );
    assert!(menu.pages[1].buttons.is_empty());
}

#[test]
fn a_register_the_button_does_not_set_shows_computed() {
    let menu = read(&menu_disc());
    let second = &menu.pages[0].buttons[1];
    assert_eq!(second.image, None);
    assert_eq!(second.rect.width, 0);
    let mut targets = second.targets.clone();
    targets.sort_by_key(|target| target.number);
    assert_eq!(targets, [playlist(10, true), playlist(20, true)]);
}

#[test]
fn a_java_disc_reports_java() {
    for (first_play, top_menu, titles) in [
        (Entry::Nothing, Entry::Java, vec![Entry::Object(1)]),
        (Entry::Java, Entry::Object(0), vec![]),
        (
            Entry::Nothing,
            Entry::Object(0),
            vec![Entry::Object(1), Entry::Java],
        ),
    ] {
        let files = disc(
            index(first_play, top_menu, &titles),
            objects(),
            clip(0x1400, &menu_segments()),
        );
        assert_eq!(read(&files).status, DiscMenuStatus::Java);
    }
}

#[test]
fn graphics_in_a_subpath_clip_are_found() {
    let mut playlist = mpls(&[("00002", 45_000, 900_000)]);
    // One subpath that plays clip 00003.
    let mut item = b"00003M2TS".to_vec();
    item.resize(20, 0);
    let mut path = vec![0, 3, 0, 0, 0, 1];
    path.extend((item.len() as u16).to_be_bytes());
    path.extend(item);
    playlist[48..50].copy_from_slice(&1_u16.to_be_bytes());
    let list = u32::from_be_bytes(playlist[40..44].try_into().unwrap());
    playlist[40..44].copy_from_slice(&(list + 4 + path.len() as u32).to_be_bytes());
    playlist.extend((path.len() as u32).to_be_bytes());
    playlist.extend(path);
    let mut files = menu_disc();
    files[2].1 = playlist;
    files[3].1 = clip(0x1400, &[]);
    files.push(("BDMV/STREAM/00003.m2ts", clip(0x1401, &menu_segments())));
    let menu = read(&files);
    assert_eq!(menu.status, DiscMenuStatus::Available);
    assert_eq!(menu.pages[0].background.clip, "BDMV/STREAM/00002.M2TS");
    assert_eq!(menu.pages[0].buttons[0].targets, [playlist_target()]);
}

fn playlist_target() -> MenuTarget {
    playlist(10, false)
}

#[test]
fn a_disc_without_a_menu_reports_none() {
    assert_eq!(
        read(&[("BDMV/PLAYLIST/00001.mpls", vec![0; 8])]).status,
        DiscMenuStatus::None
    );
    let mut files = menu_disc();
    files[3].1 = clip(0x1400, &[]);
    assert_eq!(read(&files).status, DiscMenuStatus::None);
    // Graphics on a packet id outside the interactive range are not a menu.
    files[3].1 = clip(0x1200, &menu_segments());
    assert_eq!(read(&files).status, DiscMenuStatus::None);
    let files = disc(
        index(Entry::Nothing, Entry::Nothing, &[Entry::Object(1)]),
        objects(),
        clip(0x1400, &menu_segments()),
    );
    assert_eq!(read(&files).status, DiscMenuStatus::None);
}

#[test]
fn malformed_and_oversized_menus_stay_within_bounds() {
    let with_segments = |segments: Vec<Vec<u8>>| {
        let mut files = menu_disc();
        files[3].1 = clip(0x1400, &segments);
        read(&files)
    };
    // A composition whose length field disagrees with its bytes.
    let mut segments = menu_segments();
    segments[0][14] ^= 1;
    assert_eq!(with_segments(segments).status, DiscMenuStatus::Unreadable);
    // A composition cut short.
    let mut segments = menu_segments();
    let cut = segments[0].len() - 20;
    segments[0].truncate(cut);
    let length = (cut - 3) as u16;
    segments[0][1..3].copy_from_slice(&length.to_be_bytes());
    assert_eq!(with_segments(segments).status, DiscMenuStatus::Unreadable);
    // More buttons on a page than the bound.
    let groups: Vec<Vec<Button>> = (0..3)
        .map(|group| {
            (0..200)
                .map(|n| button(group * 200 + n, 0xffff, 0xffff, Vec::new()))
                .collect()
        })
        .collect();
    let segments = vec![composition(&[(0, 0, groups)]), end()];
    assert_eq!(with_segments(segments).status, DiscMenuStatus::Unreadable);
    // An image past the size bound, and one whose pixels overrun, are left
    // out; the menu stands.
    let mut segments = menu_segments();
    segments.splice(
        2..3,
        object(1, &object_data(5000, 2, &solid(5000, 2, 1)), 1),
    );
    let menu = with_segments(segments);
    assert_eq!(menu.status, DiscMenuStatus::Available);
    assert_eq!(menu.pages[0].buttons[0].image, None);
    let mut segments = menu_segments();
    segments.splice(2..3, object(1, &object_data(4, 2, &solid(4, 3, 1)), 1));
    assert_eq!(with_segments(segments).pages[0].buttons[0].image, None);
    // Images of the largest size, enough of them to pass what one menu may
    // hold.
    let large = object(1, &object_data(4096, 4096, &solid(4096, 4096, 1)), 4);
    let buttons = (0..4).map(|n| button(n, 1, 1, Vec::new())).collect();
    let mut segments = vec![composition(&[(0, 0, vec![buttons])])];
    segments.extend(large);
    segments.push(end());
    assert_eq!(with_segments(segments).status, DiscMenuStatus::Unreadable);
    // An encrypted clip.
    let mut files = menu_disc();
    files[3].1[7] |= 0xc0;
    assert_eq!(read(&files).status, DiscMenuStatus::Unreadable);
    // Noise where the clip and movie objects should be.
    let noise: Vec<u8> = (0..64 * 192_u32)
        .map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let mut files = menu_disc();
    files[3].1 = noise.clone();
    assert_eq!(read(&files).status, DiscMenuStatus::Unreadable);
    files[1].1 = noise;
    assert_eq!(read(&files).status, DiscMenuStatus::Unreadable);
}

#[test]
fn run_length_codes_decode_as_the_specification_lays_them_out() {
    // One pixel of colour 5, three of colour 0 in a short code, seventy of
    // colour 9 in a long code, and a line end.
    let mut coded = vec![5, 0, 3];
    coded.extend(run(70, 9));
    coded.extend([0, 0]);
    let mut expected = vec![5, 0, 0, 0];
    expected.extend([9; 70]);
    assert_eq!(run_length_decode(&coded, 74, 1), Some(expected));
    assert_eq!(run_length_decode(&coded, 75, 1), None);
    assert_eq!(run_length_decode(&coded, 73, 1), None);
    assert_eq!(run_length_decode(&[0], 1, 1), None);
}

/// Moves to index title `title`.
fn jump_title(title: u32) -> [u8; 12] {
    command(1, BRANCH, 1, 1, (true, false), title, 0)
}

/// Plays playlist `playlist`.
fn play(playlist: u32) -> [u8; 12] {
    command(1, BRANCH, 2, 0, (true, false), playlist, 0)
}

/// A playlist of clip `clip`.
fn one_clip_playlist(clip: &str) -> Vec<u8> {
    mpls(&[(clip, 45_000, 900_000)])
}

#[test]
fn the_titles_a_page_leads_to_add_the_pages_their_playlists_carry() {
    // The top menu (object 0) plays playlist 2, whose page's button jumps
    // to title 2. Title 2 (object 2) plays playlist 3, whose clip has a
    // page of its own that goes to its page 4, which it does not have, and
    // back to the top menu. Title 1 (object 1) is never led to.
    let top = vec![
        composition(&[
            (
                0,
                0,
                vec![vec![
                    button(1, 0xffff, 0xffff, vec![jump_title(2)]),
                    button(
                        2,
                        0xffff,
                        0xffff,
                        vec![command(2, SET, 1, 0x03, (true, true), 0, 0x8000_0001)],
                    ),
                ]],
            ),
            (1, 0, Vec::new()),
        ]),
        end(),
    ];
    let extras = vec![
        composition(&[(
            0,
            0,
            vec![vec![
                button(
                    1,
                    0xffff,
                    0xffff,
                    vec![command(2, SET, 1, 0x03, (true, true), 0, 0x8000_0004)],
                ),
                button(2, 0xffff, 0xffff, vec![jump_title(0)]),
            ]],
        )]),
        end(),
    ];
    let mut files = disc(
        index(
            Entry::Nothing,
            Entry::Object(0),
            &[Entry::Object(1), Entry::Object(2)],
        ),
        movie_objects(&[vec![play(2)], vec![play(9)], vec![play(3)]]),
        clip(0x1400, &top),
    );
    files.push(("BDMV/PLAYLIST/00003.mpls", one_clip_playlist("00003")));
    files.push(("BDMV/STREAM/00003.m2ts", clip(0x1400, &extras)));
    files.push(("BDMV/PLAYLIST/00009.mpls", one_clip_playlist("00009")));
    files.push(("BDMV/STREAM/00009.m2ts", clip(0x1400, &menu_segments())));
    let menu = read(&files);
    assert_eq!(menu.status, DiscMenuStatus::Available);
    let named: Vec<_> = menu
        .pages
        .iter()
        .map(|page| {
            (
                page.id,
                page.playlist,
                page.graphics_page,
                page.titles.clone(),
            )
        })
        .collect();
    assert_eq!(
        named,
        [
            (0, Some(2), Some(0), vec![TOP_MENU]),
            (1, Some(2), Some(1), vec![TOP_MENU]),
            (2, Some(3), Some(0), vec![2]),
        ]
    );
    // The jump to title 2 goes on in its movie object, to the playlist it
    // plays.
    assert_eq!(
        menu.pages[0].buttons[0].targets,
        [MenuTarget {
            kind: MenuTargetKind::Playlist,
            number: Some(3),
            title: Some(2),
            ..Default::default()
        }]
    );
    assert_eq!(
        menu.pages[0].buttons[1].targets,
        [MenuTarget {
            kind: MenuTargetKind::Page,
            number: Some(1),
            ..Default::default()
        }]
    );
    // A page the playlist's graphics do not hold is named by none.
    assert_eq!(
        menu.pages[2].buttons[0].targets,
        [MenuTarget {
            kind: MenuTargetKind::Page,
            number: None,
            computed: true,
            ..Default::default()
        }]
    );
    assert_eq!(
        menu.pages[2].buttons[1].targets,
        [MenuTarget {
            kind: MenuTargetKind::Title,
            number: Some(0),
            ..Default::default()
        }]
    );
}

#[test]
fn an_auto_action_button_says_so() {
    let mut pass = button(0, 0xffff, 0xffff, vec![jump_title(1)]);
    pass.auto_action = true;
    let segments = vec![
        composition(&[
            (0, 0, vec![vec![pass]]),
            (1, 0, vec![vec![button(1, 0xffff, 0xffff, Vec::new())]]),
        ]),
        end(),
    ];
    let mut files = menu_disc();
    files[3].1 = clip(0x1400, &segments);
    let menu = read(&files);
    assert!(menu.pages[0].buttons[0].auto_action);
    assert!(!menu.pages[1].buttons[0].auto_action);
}

#[test]
fn scrambled_clips_are_unreadable_and_clips_without_graphics_are_no_menu() {
    // An aligned unit whose extra header marks it encrypted, the rest of
    // its packets scrambled past their first bytes.
    let mut files = menu_disc();
    let scrambled = &mut files[3].1;
    scrambled[0] |= 0xc0;
    for packet in scrambled.chunks_mut(192).skip(1).take(31) {
        for (at, byte) in packet.iter_mut().enumerate() {
            *byte = (at as u8).wrapping_mul(37) ^ 0x5a;
        }
    }
    assert_eq!(read(&files).status, DiscMenuStatus::Unreadable);
    // A decrypted copy that keeps the indicator on every aligned unit still
    // parses, so it is read.
    let mut files = menu_disc();
    assert!(files[3].1.len() > 192);
    for unit in files[3].1.chunks_mut(32 * 192) {
        unit[0] |= 0xc0;
    }
    assert_eq!(read(&files).status, DiscMenuStatus::Available);
    // A clip that is a transport stream with no interactive graphics.
    let mut files = menu_disc();
    files[3].1 = clip(0x1011, &menu_segments());
    assert_eq!(read(&files).status, DiscMenuStatus::None);
}

#[test]
fn a_play_item_whose_stream_table_has_no_menu_graphics_is_not_read() {
    // The play item's stream table declares no interactive graphics, so its
    // clip is passed over even though it carries a display set.
    let mut playlist = mpls(&[("00002", 45_000, 900_000)]);
    let item = 50;
    assert_eq!(playlist[item..item + 2], 32_u16.to_be_bytes());
    playlist[item..item + 2].copy_from_slice(&48_u16.to_be_bytes());
    let mut table = 14_u16.to_be_bytes().to_vec();
    table.resize(16, 0);
    playlist.splice(item + 2 + 32..item + 2 + 32, table);
    let list = u32::from_be_bytes(playlist[40..44].try_into().unwrap());
    playlist[40..44].copy_from_slice(&(list + 16).to_be_bytes());
    let mut files = menu_disc();
    files[2].1 = playlist;
    assert_eq!(read(&files).status, DiscMenuStatus::None);
}

#[test]
fn graphics_a_stream_table_declares_in_a_missing_clip_are_unreadable() {
    // Navigation files alone: the play item's table declares interactive
    // graphics, but the clip is not in the folder.
    let mut playlist = mpls(&[("00002", 45_000, 900_000)]);
    let item = 50;
    playlist[item..item + 2].copy_from_slice(&(32_u16 + 16 + 16).to_be_bytes());
    let mut table = 30_u16.to_be_bytes().to_vec();
    table.extend([0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    // One interactive graphics stream on pid 0x1400, in English.
    table.extend([9, 1]);
    table.extend(0x1400_u16.to_be_bytes());
    table.extend([0; 6]);
    table.extend([5, 0x91]);
    table.extend(b"eng");
    table.push(0);
    playlist.splice(item + 2 + 32..item + 2 + 32, table);
    let list = u32::from_be_bytes(playlist[40..44].try_into().unwrap());
    playlist[40..44].copy_from_slice(&(list + 32).to_be_bytes());
    let mut files = menu_disc();
    files[2].1 = playlist.clone();
    files.truncate(3);
    assert_eq!(read(&files).status, DiscMenuStatus::Unreadable);
    // With the clip there, the graphics are read.
    let mut files = menu_disc();
    files[2].1 = playlist;
    assert_eq!(read(&files).status, DiscMenuStatus::Available);
}

#[test]
fn line_ends_past_an_image_s_lines_are_refused_before_they_cost_work() {
    // Two lines of four pixels, each ended.
    let coded = solid(4, 2, 1);
    assert_eq!(run_length_decode(&coded, 8, 2), Some(vec![1; 8]));
    assert_eq!(run_length_decode(&coded, 8, 1), None);
    // One pixel and a flood of codes that place none: refused at the first
    // line end past the image's one line, whatever the coded length.
    let mut flood = vec![1];
    flood.extend([0, 0].repeat(1 << 20));
    assert_eq!(run_length_decode(&flood, 1, 1), None);
    // A long code whose run is zero is a line end too.
    assert_eq!(run_length_decode(&[1, 0, 0x40, 0, 0, 0], 1, 1), None);
    assert_eq!(run_length_decode(&[1, 0, 0x40, 0], 1, 1), Some(vec![1]));
}

#[test]
fn a_page_past_the_page_bound_is_never_named_by_a_wrapped_number() {
    let page = |id: u8, to: Option<u32>| MenuPage {
        id,
        buttons: vec![MenuButton {
            targets: to
                .map(|number| MenuTarget {
                    kind: MenuTargetKind::Page,
                    number: Some(number),
                    ..MenuTarget::default()
                })
                .into_iter()
                .collect(),
            ..MenuButton::default()
        }],
        ..MenuPage::default()
    };
    let group = |playlist: u32, pages: Vec<MenuPage>| Group {
        playlist,
        titles: vec![0],
        commands: vec![Vec::new(); pages.len()],
        pages,
    };
    // 255 pages, then a group whose first page (number 255) leads to its
    // own page 2, which falls past the bound as number 257.
    let first = group(1, (0..255).map(|id| page(id, None)).collect());
    let second = group(2, vec![page(0, Some(2)), page(1, Some(0)), page(2, None)]);
    let pages = number_pages(vec![first, second]);
    assert_eq!(pages.len(), PAGE_LIMIT);
    let last = &pages[PAGE_LIMIT - 1];
    assert_eq!((last.id, last.playlist), (255, Some(2)));
    let target = &last.buttons[0].targets[0];
    assert_eq!((target.number, target.computed), (None, true));
}

#[test]
fn graphics_segments_cut_at_every_length_never_panic() {
    for whole in menu_segments() {
        for cut in 0..whole.len() {
            let mut set = DisplaySet::default();
            let mut budget = MENU_BYTES;
            // Each segment's length field states what is left of it.
            let mut part = whole[..cut].to_vec();
            if cut >= 3 {
                part[1..3].copy_from_slice(&((cut - 3) as u16).to_be_bytes());
            }
            for segment in [whole[..cut].to_vec(), part] {
                let pes = Pes {
                    pts: Some(0),
                    payload: segment,
                };
                let _ = set.segment(pes, &mut budget);
            }
        }
    }
}

#[test]
fn a_composition_cut_at_every_length_is_refused_without_a_panic() {
    let segments = menu_segments();
    let whole = &segments[0];
    let disc_objects = Vec::new();
    let titles = Vec::new();
    let menus = BTreeSet::new();
    let steps = Cell::new(hdmv::MENU_STEP_LIMIT);
    let disc = hdmv::Disc {
        objects: &disc_objects,
        titles: 0,
        title_objects: &titles,
        menus: &menus,
        top_menu: true,
        first_play: false,
        steps: &steps,
    };
    let mut set = DisplaySet::default();
    let mut budget = MENU_BYTES;
    for segment in &segments {
        let pes = Pes {
            pts: Some(0),
            payload: segment.clone(),
        };
        set.segment(pes, &mut budget).unwrap();
    }
    assert!(pages(&set, &MenuBackground::default(), &disc, &mut budget).is_ok());
    // The composition's body starts after its segment header (3 bytes) and
    // its fixed fields (12 bytes, the last three its length).
    for cut in 15..whole.len() {
        let mut composition = whole[..cut].to_vec();
        composition[12..15].copy_from_slice(&((cut - 15) as u32).to_be_bytes()[1..]);
        set.composition = Some(composition);
        let read = pages(&set, &MenuBackground::default(), &disc, &mut budget);
        assert!(read.is_err(), "cut at {cut}");
    }
}

/// Play item `item` of a playlist, with a stream table of its own.
struct Item {
    clip: &'static str,
    /// Where the table places an interactive graphics stream: outer `None`
    /// for none, inner `None` for the item's own clip, or a subpath.
    graphics: Option<Option<u8>>,
}

/// A playlist whose items each have a stream table, and whose subpaths each
/// play one clip.
fn tabled_playlist(items: &[Item], subpaths: &[&str]) -> Vec<u8> {
    let mut list = vec![0, 0];
    list.extend((items.len() as u16).to_be_bytes());
    list.extend((subpaths.len() as u16).to_be_bytes());
    for item in items {
        let mut table = vec![0; 14];
        if let Some(place) = item.graphics {
            table[5] = 1;
            let mut entry = match place {
                None => vec![1, 0x14, 0x00],
                Some(subpath) => vec![2, subpath, 0, 0x14, 0x00],
            };
            entry.resize(9, 0);
            table.push(9);
            table.extend(entry);
            table.extend([5, 0x91]);
            table.extend(b"eng");
            table.push(0);
        }
        let mut bytes = item.clip.as_bytes().to_vec();
        bytes.extend(b"M2TS");
        bytes.extend([0, 1, 0]);
        bytes.extend(45_000_u32.to_be_bytes());
        bytes.extend(900_000_u32.to_be_bytes());
        bytes.resize(32, 0);
        bytes.extend((table.len() as u16).to_be_bytes());
        bytes.extend(table);
        list.extend((bytes.len() as u16).to_be_bytes());
        list.extend(bytes);
    }
    for clip in subpaths {
        let mut item = clip.as_bytes().to_vec();
        item.extend(b"M2TS");
        item.resize(20, 0);
        // An interactive graphics subpath of one item.
        let mut path = vec![0, 3, 0, 0, 0, 1];
        path.extend((item.len() as u16).to_be_bytes());
        path.extend(item);
        list.extend((path.len() as u32).to_be_bytes());
        list.extend(path);
    }
    let mut bytes = b"MPLS0200".to_vec();
    bytes.extend(40_u32.to_be_bytes());
    bytes.resize(40, 0);
    bytes.extend((list.len() as u32).to_be_bytes());
    bytes.extend(list);
    bytes
}

/// Reads the menu, and the clips opened to do it.
fn read_clips(files: &[(&str, Vec<u8>)]) -> (DiscMenu, Vec<String>) {
    let mut folder = MemoryFolder::new(files);
    let menu = crate::read_disc_menu(&mut folder);
    (menu, folder.clips_read())
}

#[test]
fn a_play_item_is_judged_by_its_own_stream_table() {
    // Three items, two distinct tables: the first two items share the one
    // without graphics, and the last item's places them in its own clip.
    let mut files = menu_disc();
    files[2].1 = tabled_playlist(
        &[
            Item {
                clip: "00004",
                graphics: None,
            },
            Item {
                clip: "00005",
                graphics: None,
            },
            Item {
                clip: "00002",
                graphics: Some(None),
            },
        ],
        &[],
    );
    files.push(("BDMV/STREAM/00004.m2ts", clip(0x1011, &[])));
    files.push(("BDMV/STREAM/00005.m2ts", clip(0x1011, &[])));
    let (menu, clips) = read_clips(&files);
    assert_eq!(menu.status, DiscMenuStatus::Available);
    assert_eq!(clips, ["bdmv/stream/00002.m2ts"]);
}

#[test]
fn graphics_a_stream_table_places_in_a_subpath_leave_the_main_clips_unread() {
    let items = || {
        ["00004", "00005"].map(|clip| Item {
            clip,
            graphics: Some(Some(1)),
        })
    };
    let mut files = menu_disc();
    // The subpath the tables do not name is not read either.
    files[2].1 = tabled_playlist(&items(), &["00006", "00002"]);
    let feature = clip(0x1011, &[]).repeat(400);
    files.push(("BDMV/STREAM/00004.m2ts", feature.clone()));
    files.push(("BDMV/STREAM/00005.m2ts", feature));
    files.push(("BDMV/STREAM/00006.m2ts", clip(0x1011, &[])));
    let (menu, clips) = read_clips(&files);
    assert_eq!(menu.status, DiscMenuStatus::Available);
    assert_eq!(menu.pages[0].background.clip, "BDMV/STREAM/00004.M2TS");
    assert_eq!(clips, ["bdmv/stream/00002.m2ts"]);
    // The feature need not be there, as while a disc is still being copied.
    files.truncate(4);
    assert_eq!(read(&files).status, DiscMenuStatus::Available);
    // The subpath's clip must be, and so must the subpath.
    let mut missing = files.clone();
    missing.truncate(3);
    assert_eq!(read(&missing).status, DiscMenuStatus::Unreadable);
    files[2].1 = tabled_playlist(&items(), &["00002"]);
    assert_eq!(read(&files).status, DiscMenuStatus::Unreadable);
}

#[test]
fn a_title_s_pop_up_menu_does_not_change_where_a_menu_s_buttons_lead() {
    // The top menu's buttons: title 1 plays playlist 3 and then 4; title 2
    // plays 4 alone. Playlist 4 has graphics of its own, or none.
    let top = vec![
        composition(&[(
            0,
            0,
            vec![vec![
                button(1, 0xffff, 0xffff, vec![jump_title(1)]),
                button(2, 0xffff, 0xffff, vec![jump_title(2)]),
            ]],
        )]),
        end(),
    ];
    let with = |graphics: &[Vec<u8>]| {
        let mut files = disc(
            index(
                Entry::Nothing,
                Entry::Object(0),
                &[Entry::Object(1), Entry::Object(2)],
            ),
            movie_objects(&[vec![play(2)], vec![play(3), play(4)], vec![play(4)]]),
            clip(0x1400, &top),
        );
        files.push(("BDMV/PLAYLIST/00003.mpls", one_clip_playlist("00003")));
        files.push(("BDMV/STREAM/00003.m2ts", clip(0x1011, &[])));
        files.push(("BDMV/PLAYLIST/00004.mpls", one_clip_playlist("00004")));
        files.push(("BDMV/STREAM/00004.m2ts", clip(0x1400, graphics)));
        read(&files)
    };
    let numbers = |menu: &DiscMenu, button: usize| -> Vec<Option<u32>> {
        let targets = &menu.pages[0].buttons[button].targets;
        targets.iter().map(|target| target.number).collect()
    };
    let own = |models: u8| {
        let back = button(1, 0xffff, 0xffff, vec![jump_title(0)]);
        [
            modelled_composition(models, &[(0, 0, vec![vec![back]])]),
            end(),
        ]
    };

    let without = with(&[]);
    assert_eq!(without.pages.len(), 1);
    assert_eq!(numbers(&without, 0), [Some(3), Some(4)]);
    assert_eq!(numbers(&without, 1), [Some(4)]);

    let pop_up = with(&own(0xc0));
    assert_eq!(
        pop_up.pages.iter().map(|p| p.pop_up).collect::<Vec<_>>(),
        [false, true]
    );
    assert_eq!(pop_up.pages[1].playlist, Some(4));
    assert_eq!(pop_up.pages[0], without.pages[0]);

    // Pages always on show make the playlist a menu, where a run ends.
    let menu = with(&own(0x80));
    assert!(menu.pages.iter().all(|page| !page.pop_up));
    assert_eq!(numbers(&menu, 0), [Some(3)]);
    assert_eq!(numbers(&menu, 1), [Some(4)]);
}
