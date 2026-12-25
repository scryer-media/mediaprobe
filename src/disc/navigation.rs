use std::collections::{HashMap, HashSet};

use crate::{
    Chapter, DiscExtensionEntry, DiscIndex, DiscIndexEntry, DiscMovieObject, DiscPlayItem,
    DiscSegment, DiscStreamTable, DiscSubpath, DiscTableStream, DiscTitle, DiscTitlePart,
    DvdBranchKind, DvdBranchTarget, DvdComparison, DvdEntryGuard, ProbeReport, ProbeStatus,
    ProbeWarning, StreamKind,
};

use super::dvd_command::{DvdCommand, Link, Operation, SystemSetting, always_holds};
use super::hdmv::Command;
use super::image::ImageError;
use crate::warning;

type Result<T> = std::result::Result<T, ImageError>;
fn bounded(data: &[u8], at: usize, length: usize) -> Result<&[u8]> {
    let end = at
        .checked_add(length)
        .ok_or(ImageError::Malformed("navigation offset overflow"))?;
    data.get(at..end)
        .ok_or(ImageError::Malformed("navigation field outside section"))
}
pub(super) fn u16be(data: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_be_bytes(
        bounded(data, at, 2)?.try_into().unwrap(),
    ))
}
pub(super) fn u32be(data: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(
        bounded(data, at, 4)?.try_into().unwrap(),
    ))
}
fn section(data: &[u8], at: usize) -> Result<&[u8]> {
    let length = u32be(data, at)? as usize;
    bounded(
        data,
        at.checked_add(4)
            .ok_or(ImageError::Malformed("navigation section overflow"))?,
        length,
    )
}
pub(super) fn dvd_table(data: &[u8], pointer: usize) -> Result<&[u8]> {
    let at = (u32be(data, pointer)? as usize)
        .checked_mul(2048)
        .filter(|at| *at >= 2048)
        .ok_or(ImageError::Malformed("DVD table sector offset"))?;
    let header = bounded(data, at, 8)?;
    let length = (u32be(header, 4)? as usize)
        .checked_add(1)
        .filter(|length| *length >= 8)
        .ok_or(ImageError::Malformed("DVD table length"))?;
    bounded(data, at, length)
}
pub(super) fn warning(report: &mut ProbeReport, code: &str, message: &str) {
    report.warnings.push(ProbeWarning {
        code: code.into(),
        message: message.into(),
        ..Default::default()
    });
}

pub(super) fn playlist(data: &[u8], id: String) -> Result<DiscTitle> {
    playlist_with_parts(data, id, 0).map(|(title, _)| title)
}

/// A playlist's title, and at most `max_parts` titles made from its play
/// items, as [`DiscTitlePart`](crate::DiscTitlePart) describes: each item
/// the playlist plays among two or more, that is a clip range it plays
/// once, at one angle. Whether a playlist of its own plays that range alone
/// is the caller's to judge, with every playlist read.
pub(super) fn playlist_with_parts(
    data: &[u8],
    id: String,
    max_parts: usize,
) -> Result<(DiscTitle, Vec<DiscTitle>)> {
    if data.get(..4) != Some(b"MPLS")
        || !matches!(data.get(4..8), Some(b"0100" | b"0200" | b"0300"))
    {
        return Err(ImageError::Unsupported(
            "Blu-ray playlist signature or version",
        ));
    }
    let list = section(data, u32be(data, 8)? as usize)?;
    let count = usize::from(u16be(list, 2)?);
    if count == 0 || count > 4096 {
        return Err(ImageError::Unsupported("Blu-ray play item count"));
    }
    let mut title = DiscTitle {
        id,
        angle_count: 1,
        report: ProbeReport {
            status: ProbeStatus::Incomplete,
            ..Default::default()
        },
        ..Default::default()
    };
    if u16be(list, 4)? != 0 {
        warning(
            &mut title.report,
            warning::BLURAY_SUBPATHS,
            "Supplementary Blu-ray subpaths are inventoried only through primary playback streams",
        );
    }
    let mut at = 6;
    // Every play item takes at least 34 bytes, so a short list cannot reserve
    // room for items it does not hold.
    let mut starts = Vec::with_capacity(count.min(list.len().saturating_sub(at) / 34));
    let mut duration = 0.0;
    let mut tables: HashMap<DiscStreamTable, u32> = HashMap::new();
    // Per item: whether it plays more than one angle, and whether it holds.
    let mut angled = Vec::with_capacity(starts.capacity());
    let mut stills = Vec::with_capacity(starts.capacity());
    for _ in 0..count {
        let length = usize::from(u16be(list, at)?);
        let item = list
            .get(at + 2..at + 2 + length)
            .filter(|item| item.len() >= 32)
            .ok_or(ImageError::Malformed("short Blu-ray play item"))?;
        at += 2 + length;
        let clip = std::str::from_utf8(&item[..5])
            .map_err(|_| ImageError::Malformed("invalid Blu-ray clip ID"))?;
        if !clip.bytes().all(|byte| byte.is_ascii_digit()) || &item[5..9] != b"M2TS" {
            return Err(ImageError::Unsupported("Blu-ray clip identifier"));
        }
        let input = u32be(item, 12)?;
        let output = u32be(item, 16)?;
        if output <= input {
            return Err(ImageError::Malformed("Blu-ray play item has invalid trim"));
        }
        stills.push(item[29] != 0);
        if item[29] != 0 {
            title.report.status = ProbeStatus::Unsupported;
            warning(
                &mut title.report,
                warning::BLURAY_STILL,
                "Playlist contains a still or interactive hold",
            );
        }
        // The stream table follows the fixed fields and any angle inventory.
        let mut table_at = 32;
        if item[10] & 0x10 != 0 {
            let angles = *item
                .get(32)
                .ok_or(ImageError::Malformed("missing Blu-ray angle count"))?;
            if angles == 0 || 34 + usize::from(angles - 1) * 10 > item.len() {
                return Err(ImageError::Malformed("short Blu-ray angle inventory"));
            }
            title.angle_count = title.angle_count.max(u32::from(angles));
            table_at = 34 + usize::from(angles - 1) * 10;
            angled.push(angles > 1);
        } else {
            angled.push(false);
        }
        let stream_table = match stream_table(item, table_at)? {
            Some(table) => Some(match tables.get(&table) {
                Some(index) => *index,
                None => {
                    // At most one table per play item, and those fit `u32`.
                    let index = title.stream_tables.len() as u32;
                    title.stream_tables.push(table.clone());
                    tables.insert(table, index);
                    index
                }
            }),
            None => None,
        };
        title.play_items.push(DiscPlayItem {
            connection_condition: item[10] & 0x0f,
            stream_table,
            in_time_45k: input,
            out_time_45k: output,
            ..Default::default()
        });
        starts.push(duration);
        duration += f64::from(output - input) / 45_000.0;
        title.segments.push(DiscSegment {
            path: format!("BDMV/STREAM/{clip}.M2TS"),
            in_seconds: f64::from(input) / 45_000.0,
            out_seconds: f64::from(output) / 45_000.0,
            angle: 1,
            sequence_id: Some(item[11]),
            dvd_cell: None,
        });
    }
    title.duration_seconds = Some(duration);
    title.subpaths = subpaths(list, at, usize::from(u16be(list, 4)?))?;
    // Each item's chapters, from the item's start.
    let mut item_chapters: Vec<Vec<Chapter>> = vec![Vec::new(); title.segments.len()];
    let mark_at = u32be(data, 12)? as usize;
    if mark_at != 0 {
        let marks = section(data, mark_at)?;
        let count = usize::from(u16be(marks, 0)?);
        if count > 8192 || 2 + count * 14 > marks.len() {
            return Err(ImageError::Malformed("Blu-ray mark table bounds"));
        }
        for (index, mark) in marks[2..2 + count * 14]
            .as_chunks::<14>()
            .0
            .iter()
            .enumerate()
        {
            let reference = usize::from(u16be(mark, 2)?);
            let segment = title.segments.get(reference).ok_or(ImageError::Malformed(
                "Blu-ray mark references missing play item",
            ))?;
            let time = f64::from(u32be(mark, 4)?) / 45_000.0;
            if time < segment.in_seconds || time > segment.out_seconds {
                return Err(ImageError::Malformed("Blu-ray mark outside play item"));
            }
            if mark[1] == 1 {
                item_chapters[reference].push(Chapter {
                    id: index.to_string(),
                    start_seconds: time - segment.in_seconds,
                    ..Default::default()
                });
                title.chapters.push(Chapter {
                    id: index.to_string(),
                    start_seconds: starts[reference] + time - segment.in_seconds,
                    ..Default::default()
                });
            }
        }
        title
            .chapters
            .sort_by(|a, b| a.start_seconds.total_cmp(&b.start_seconds));
        for index in 0..title.chapters.len() {
            title.chapters[index].end_seconds = Some(
                title
                    .chapters
                    .get(index + 1)
                    .map_or(duration, |chapter| chapter.start_seconds),
            );
        }
    }
    // The layout rests on one reference, so extension data that does not
    // fit its bounds is reported as unreadable and never fails the playlist.
    match extension_data(data) {
        Ok(entries) => title.extension_data = entries,
        Err(_) => title.extension_data_unreadable = true,
    }
    let parts = parts(&title, &angled, &stills, item_chapters, max_parts);
    Ok((title, parts))
}

/// The titles [`playlist_with_parts`] makes of `title`'s play items.
fn parts(
    title: &DiscTitle,
    angled: &[bool],
    stills: &[bool],
    mut item_chapters: Vec<Vec<Chapter>>,
    max_parts: usize,
) -> Vec<DiscTitle> {
    let items = title.play_items.len();
    if items < 2 || max_parts == 0 {
        return Vec::new();
    }
    let mut plays: HashMap<&str, usize> = HashMap::with_capacity(items);
    for segment in &title.segments {
        *plays.entry(segment.path.as_str()).or_default() += 1;
    }
    let mut parts = Vec::new();
    for (index, (item, segment)) in title.play_items.iter().zip(&title.segments).enumerate() {
        if parts.len() >= max_parts {
            break;
        }
        if angled[index] || plays[segment.path.as_str()] != 1 {
            continue;
        }
        let length = f64::from(item.out_time_45k - item.in_time_45k) / 45_000.0;
        let mut chapters = std::mem::take(&mut item_chapters[index]);
        for at in 0..chapters.len() {
            chapters[at].end_seconds = Some(
                chapters
                    .get(at + 1)
                    .map_or(length, |chapter| chapter.start_seconds),
            );
        }
        // A subpath that plays one clip throughout plays beside every item;
        // one that plays a clip per item, this item's.
        let subpaths: Vec<DiscSubpath> = title
            .subpaths
            .iter()
            .filter_map(|path| match path.clips.as_slice() {
                [_] => Some(path.clone()),
                clips if clips.len() == items => Some(DiscSubpath {
                    kind: path.kind,
                    clips: vec![clips[index].clone()],
                }),
                _ => None,
            })
            .collect();
        let mut report = ProbeReport {
            status: ProbeStatus::Incomplete,
            ..Default::default()
        };
        if !subpaths.is_empty() {
            warning(
                &mut report,
                warning::BLURAY_SUBPATHS,
                "Supplementary Blu-ray subpaths are inventoried only through primary playback streams",
            );
        }
        if stills[index] {
            report.status = ProbeStatus::Unsupported;
            warning(
                &mut report,
                warning::BLURAY_STILL,
                "Playlist contains a still or interactive hold",
            );
        }
        let stream_tables: Vec<DiscStreamTable> = item
            .stream_table
            .and_then(|table| title.stream_tables.get(table as usize))
            .cloned()
            .into_iter()
            .collect();
        parts.push(DiscTitle {
            id: format!("{}.{}", title.id, index + 1),
            duration_seconds: Some(length),
            angle_count: 1,
            segments: vec![segment.clone()],
            play_items: vec![DiscPlayItem {
                stream_table: item.stream_table.map(|_| 0),
                ..item.clone()
            }],
            stream_tables,
            subpaths,
            extension_data: title.extension_data.clone(),
            extension_data_unreadable: title.extension_data_unreadable,
            chapters,
            report,
            part_of: Some(DiscTitlePart {
                title_id: title.id.clone(),
                item: index as u32,
            }),
            ..Default::default()
        });
    }
    parts
}

/// The entries a playlist's ExtensionData block lists, by identifier.
///
/// The header's third address points at the block: its length, a data
/// address, three padding bytes and an entry count, then twelve bytes per
/// entry: two identifiers, where the entry's data starts counted from the
/// block's length field, and how long it is. An address of zero is no
/// block; an empty block lists nothing. What an entry holds is not read, so
/// an unknown identifier is listed like any other. A header too short to
/// hold the address, or a block, entry table or entry that runs past its
/// bounds, is an error, which the caller reports as unreadable.
fn extension_data(data: &[u8]) -> Result<Vec<DiscExtensionEntry>> {
    let at = u32be(data, 16)? as usize;
    if at == 0 {
        return Ok(Vec::new());
    }
    let block = section(data, at)?;
    if block.is_empty() {
        return Ok(Vec::new());
    }
    let count = usize::from(bounded(block, 7, 1)?[0]);
    let table = bounded(block, 8, count * 12)?;
    let mut entries = Vec::with_capacity(count);
    for entry in table.as_chunks::<12>().0 {
        let start = u32be(entry, 4)? as usize;
        let length = u32be(entry, 8)? as usize;
        // The entry's data lies inside the block, whose offsets count the
        // four-byte length field.
        if start
            .checked_add(length)
            .is_none_or(|end| end > 4 + block.len())
        {
            return Err(ImageError::Malformed(
                "Blu-ray extension entry outside its block",
            ));
        }
        entries.push(DiscExtensionEntry {
            id1: u16be(entry, 0)?,
            id2: u16be(entry, 2)?,
        });
    }
    Ok(entries)
}

/// The stream table of a play item, which starts at `at`; `None` when the
/// item ends before it or the table is empty.
fn stream_table(item: &[u8], at: usize) -> Result<Option<DiscStreamTable>> {
    if item.len() < at + 2 {
        return Ok(None);
    }
    let body = bounded(item, at + 2, usize::from(u16be(item, at)?))?;
    if body.is_empty() {
        return Ok(None);
    }
    // Two reserved bytes, seven counts, five reserved bytes, then the entries.
    let counts = bounded(body, 2, 7)?;
    let mut at = 14;
    let mut category = |count: u8| -> Result<Vec<DiscTableStream>> {
        // An entry takes at least four bytes.
        let mut streams =
            Vec::with_capacity(usize::from(count).min(body.len().saturating_sub(at) / 4));
        for _ in 0..count {
            let entry = bounded(body, at + 1, usize::from(bounded(body, at, 1)?[0]))?;
            at += 1 + entry.len();
            let attributes = bounded(body, at + 1, usize::from(bounded(body, at, 1)?[0]))?;
            at += 1 + attributes.len();
            // Where the stream lives: 1 is the play item's clip, 2 and 3 are
            // subpaths, which name the subpath before the packet id.
            let (subpath, pid_at) = match bounded(entry, 0, 1)?[0] {
                1 => (None, Some(1)),
                2 => (Some(bounded(entry, 1, 1)?[0]), Some(3)),
                3 => (Some(bounded(entry, 1, 1)?[0]), Some(2)),
                _ => (None, None),
            };
            let coding_type = bounded(attributes, 0, 1)?[0];
            let codec = super::clip_info::coding_type(coding_type);
            // Audio states a format byte before its language and text
            // subtitles a character code; graphics state the language first.
            let language_at = match codec {
                Some((StreamKind::Audio, _)) => Some(2),
                Some((StreamKind::Subtitle, _)) if coding_type == 0x92 => Some(2),
                Some((StreamKind::Subtitle, _)) => Some(1),
                _ => None,
            };
            streams.push(DiscTableStream {
                pid: pid_at.map(|at| u16be(entry, at)).transpose()?,
                coding_type,
                codec: codec.map(|(_, codec)| codec.into()),
                language: language_at
                    .and_then(|at| attributes.get(at..at + 3))
                    .and_then(table_language),
                subpath,
            });
        }
        Ok(streams)
    };
    Ok(Some(DiscStreamTable {
        video: category(counts[0])?,
        audio: category(counts[1])?,
        subtitles: category(counts[2])?,
        menus: category(counts[3])?,
        secondary_audio_count: counts[4],
        secondary_video_count: counts[5],
        pip_subtitle_count: counts[6],
    }))
}

/// A stream table language as a lower-case code; `None` when it is absent,
/// undetermined or not letters.
fn table_language(language: &[u8]) -> Option<String> {
    if !language.iter().all(u8::is_ascii_alphabetic) {
        return None;
    }
    let language = std::str::from_utf8(language).ok()?.to_ascii_lowercase();
    (language != "und").then_some(language)
}

/// The `count` subpaths that follow a playlist's play items at `at`.
fn subpaths(list: &[u8], mut at: usize, count: usize) -> Result<Vec<DiscSubpath>> {
    // A subpath takes at least ten bytes.
    let mut paths = Vec::with_capacity(count.min(list.len().saturating_sub(at) / 10));
    let mut clip_budget = 4096_usize;
    for _ in 0..count {
        let path = section(list, at)?;
        at += 4 + path.len();
        let mut clips = Vec::new();
        let mut item_at = 6;
        for _ in 0..bounded(path, 5, 1)?[0] {
            let item = bounded(path, item_at + 2, usize::from(u16be(path, item_at)?))?;
            item_at += 2 + item.len();
            clips.push(clip_path(bounded(item, 0, 9)?)?);
            // The last flag bit marks further clips, listed after the fixed
            // fields behind a count that includes the first clip.
            if bounded(item, 12, 1)?[0] & 1 != 0 {
                let further = usize::from(bounded(item, 28, 1)?[0]).saturating_sub(1);
                for index in 0..further {
                    clips.push(clip_path(bounded(item, 30 + index * 10, 9)?)?);
                }
            }
            clip_budget = clip_budget
                .checked_sub(clips.len())
                .ok_or(ImageError::Unsupported("Blu-ray subpath clip count"))?;
        }
        paths.push(DiscSubpath {
            kind: bounded(path, 1, 1)?[0],
            clips,
        });
    }
    Ok(paths)
}

/// The image path of the clip a nine-byte clip reference names.
fn clip_path(reference: &[u8]) -> Result<String> {
    let clip = std::str::from_utf8(&reference[..5])
        .map_err(|_| ImageError::Malformed("invalid Blu-ray clip ID"))?;
    if !clip.bytes().all(|byte| byte.is_ascii_digit()) || &reference[5..9] != b"M2TS" {
        return Err(ImageError::Unsupported("Blu-ray clip identifier"));
    }
    Ok(format!("BDMV/STREAM/{clip}.M2TS"))
}

/// A Blu-ray `index.bdmv`: what the disc starts with and its titles.
pub(super) fn index(data: &[u8]) -> Result<DiscIndex> {
    if data.get(..4) != Some(b"INDX")
        || !matches!(data.get(4..8), Some(b"0100" | b"0200" | b"0300"))
    {
        return Err(ImageError::Unsupported(
            "Blu-ray index signature or version",
        ));
    }
    let body = section(data, u32be(data, 8)? as usize)?;
    let count = usize::from(u16be(body, 24)?);
    let mut titles = Vec::with_capacity(count.min(body.len().saturating_sub(26) / 12));
    for index in 0..count {
        titles.push(index_entry(bounded(body, 26 + index * 12, 12)?).unwrap_or_default());
    }
    Ok(DiscIndex {
        first_play: index_entry(bounded(body, 0, 12)?),
        top_menu: index_entry(bounded(body, 12, 12)?),
        titles,
    })
}

/// One twelve-byte index entry; `None` when it names neither kind of object.
fn index_entry(entry: &[u8]) -> Option<DiscIndexEntry> {
    let playback = entry[4] >> 6;
    match entry[0] >> 6 {
        1 => Some(DiscIndexEntry {
            movie_object: Some(u16::from_be_bytes([entry[6], entry[7]])),
            java_object: None,
            interactive: playback == 1,
        }),
        2 => Some(DiscIndexEntry {
            movie_object: None,
            java_object: std::str::from_utf8(&entry[6..11])
                .ok()
                .filter(|name| name.bytes().all(|byte| byte.is_ascii_digit()))
                .map(str::to_owned),
            interactive: playback == 3,
        }),
        _ => None,
    }
}

/// The most targets of one kind a movie object reports.
const MOVIE_OBJECT_TARGETS: usize = 4096;

/// A Blu-ray `MovieObject.bdmv`: what each object's commands can start.
///
/// The commands are read, not run. `budget` is the number of targets the
/// caller still accepts across the disc.
pub(super) fn movie_objects(data: &[u8], budget: &mut usize) -> Result<Vec<DiscMovieObject>> {
    let all = movie_object_commands(data)?;
    let mut objects = Vec::with_capacity(all.len());
    for commands in &all {
        let mut object = DiscMovieObject::default();
        let mut seen = HashSet::new();
        for command in commands {
            // Only the branch group starts anything.
            if command.group != 0 {
                continue;
            }
            let (kind, targets) = match (command.sub_group, command.branch) {
                // Jump to or call a movie object.
                (1, 0 | 2) => (0_u8, &mut object.objects),
                // Jump to or call an index title.
                (1, 1 | 3) => (1, &mut object.titles),
                // Play a playlist: from its start, at a play item, at a mark.
                (2, 0..=2) => (2, &mut object.playlists),
                _ => continue,
            };
            // The target is the first operand: stated in the command, or
            // held in a register the command names.
            if command.operands == 0 || !command.immediate_destination {
                object.computed_targets = true;
                continue;
            }
            let target = command.destination;
            if !seen.insert((kind, target)) {
                continue;
            }
            if targets.len() >= MOVIE_OBJECT_TARGETS {
                return Err(ImageError::Unsupported("Blu-ray movie object target count"));
            }
            *budget = budget.checked_sub(1).ok_or(ImageError::Budget)?;
            targets.push(target);
        }
        objects.push(object);
    }
    Ok(objects)
}

/// A Blu-ray `MovieObject.bdmv`: each object's commands, decoded one by one,
/// in the order [`DiscIndexEntry`] numbers the objects.
pub(super) fn movie_object_commands(data: &[u8]) -> Result<Vec<Vec<Command>>> {
    if data.get(..4) != Some(b"MOBJ")
        || !matches!(data.get(4..8), Some(b"0100" | b"0200" | b"0300"))
    {
        return Err(ImageError::Unsupported(
            "Blu-ray movie object signature or version",
        ));
    }
    let body = section(data, 40)?;
    let count = usize::from(u16be(body, 4)?);
    // Every object takes at least four bytes, so a short file cannot reserve
    // room for objects it does not hold.
    let mut objects = Vec::with_capacity(count.min(body.len().saturating_sub(6) / 4));
    let mut at = 6;
    for _ in 0..count {
        let commands = usize::from(u16be(body, at + 2)?);
        at += 4;
        let bytes = bounded(body, at, commands * 12)?;
        at += bytes.len();
        objects.push(
            bytes
                .as_chunks::<12>()
                .0
                .iter()
                .map(Command::decode)
                .collect(),
        );
    }
    Ok(objects)
}

#[derive(Debug)]
pub(super) struct DvdReference {
    pub id: String,
    /// The title's number on the disc, from 1.
    pub number: u8,
    pub set: u8,
    pub title: u8,
    pub angles: u8,
    pub dynamic: bool,
}
pub(super) fn dvd_titles(data: &[u8]) -> Result<Vec<DvdReference>> {
    if data.get(..12) != Some(b"DVDVIDEO-VMG") {
        return Err(ImageError::Malformed("DVD VMG signature"));
    }
    let table = dvd_table(data, 0xc4)?;
    let count = usize::from(u16be(table, 0)?);
    if count == 0 || count > 99 {
        return Err(ImageError::Malformed("DVD title count"));
    }
    let table = bounded(table, 8, count * 12)?;
    table
        .as_chunks::<12>()
        .0
        .iter()
        .enumerate()
        .map(|(index, title)| {
            if title[6] == 0
                || title[6] > 99
                || title[7] == 0
                || title[7] > 99
                || !(1..=9).contains(&title[1])
            {
                return Err(ImageError::Malformed("DVD title reference"));
            }
            Ok(DvdReference {
                id: (index + 1).to_string(),
                number: u8::try_from(index + 1)
                    .map_err(|_| ImageError::Malformed("DVD title count"))?,
                set: title[6],
                title: title[7],
                angles: title[1],
                dynamic: title[0] & 0x40 != 0,
            })
        })
        .collect()
}

#[derive(Debug, Clone)]
pub(super) struct DvdCell {
    pub first_sector: u32,
    pub last_sector: u32,
}

/// The most program chains one DVD title is read through, and the most
/// cells it plays across them. Far past what an authored title uses; they
/// bound the work and the memory a hostile table can ask for.
const MAX_DVD_TITLE_CHAINS: usize = 999;
const MAX_DVD_TITLE_CELLS: usize = 4096;

/// `title` held for `code`: it lists no cells.
fn dvd_held(mut title: DiscTitle, code: &str, message: &str) -> Result<(DiscTitle, Vec<DvdCell>)> {
    title.segments.clear();
    title.report.status = ProbeStatus::Unsupported;
    warning(&mut title.report, code, message);
    Ok((title, vec![]))
}

/// Program chain `id` of the title set's chain table `table`, which lists
/// `pgc_count`: from its offset to the next chain's, at least its fixed
/// part. `ends` holds the table's chain offsets, sorted; it is filled, and
/// every offset checked, on the first call.
fn dvd_chain<'a>(
    table: &'a [u8],
    pgc_count: usize,
    id: u16,
    ends: &mut Vec<usize>,
) -> Result<&'a [u8]> {
    if id == 0 || usize::from(id) > pgc_count {
        return Err(ImageError::Malformed("DVD missing PGC"));
    }
    let entries = bounded(table, 8, pgc_count * 8)?;
    let pgc_at = u32be(entries, (usize::from(id) - 1) * 8 + 4)? as usize;
    if ends.is_empty() {
        for entry in entries.as_chunks::<8>().0 {
            let offset = u32be(entry, 4)? as usize;
            if offset < 8 + entries.len() || offset >= table.len() {
                ends.clear();
                return Err(ImageError::Malformed("DVD PGC reference bounds"));
            }
            ends.push(offset);
        }
        ends.sort_unstable();
    }
    let pgc_end = ends
        .get(ends.partition_point(|offset| *offset <= pgc_at))
        .copied()
        .unwrap_or(table.len());
    table
        .get(pgc_at..pgc_end)
        .filter(|pgc| pgc.len() >= 236)
        .ok_or(ImageError::Malformed("short DVD PGC"))
}

/// The title `reference` names in its title set's information file `data`,
/// with the cells it plays in order. A title whose parts run through
/// several program chains is one title when its structure alone gives the
/// play order: each chain's next link names the chain the following parts
/// are in, the last links to none of them, no chain is entered twice, no
/// command can reorder the cells or cut them short, there are no angles, and
/// the chains share their streams and palette. The first chain plays from the
/// first part's program, each later one from its first program. Anything
/// else is held with its warning code and lists no cells.
pub(super) fn dvd_title(
    data: &[u8],
    reference: &DvdReference,
) -> Result<(DiscTitle, Vec<DvdCell>)> {
    if data.get(..12) != Some(b"DVDVIDEO-VTS") {
        return Err(ImageError::Malformed("DVD VTS signature"));
    }
    let mut title = DiscTitle {
        id: reference.id.clone(),
        angle_count: u32::from(reference.angles),
        report: ProbeReport {
            status: ProbeStatus::Incomplete,
            ..Default::default()
        },
        ..Default::default()
    };
    if reference.dynamic {
        title.report.status = ProbeStatus::Unsupported;
        warning(
            &mut title.report,
            warning::DVD_DYNAMIC_NAVIGATION,
            "Title requires DVD navigation execution",
        );
        return Ok((title, vec![]));
    }
    let ptt = dvd_table(data, 0xc8)?;
    let title_count = usize::from(u16be(ptt, 0)?);
    if reference.title == 0 || title_count > 99 || usize::from(reference.title) > title_count {
        return Err(ImageError::Malformed("DVD title has no PTT entry"));
    }
    let offsets = bounded(ptt, 8, title_count * 4)?;
    let start = u32be(offsets, (usize::from(reference.title) - 1) * 4)? as usize;
    let end = if usize::from(reference.title) < title_count {
        u32be(offsets, usize::from(reference.title) * 4)? as usize
    } else {
        ptt.len()
    };
    let parts = ptt
        .get(start..end)
        .filter(|parts| start >= 8 + offsets.len() && !parts.is_empty() && parts.len() % 4 == 0)
        .ok_or(ImageError::Malformed("DVD PTT references"))?;
    // The chains the parts name, in the parts' order: each a run of
    // consecutive parts in one chain. Parts that return to a chain they
    // left play it twice or out of the order its links give.
    let mut runs: Vec<(u16, std::ops::Range<usize>)> = Vec::new();
    let mut named = std::collections::BTreeSet::new();
    for (index, part) in parts.as_chunks::<4>().0.iter().enumerate() {
        let id = u16be(part, 0)?;
        match runs.last_mut() {
            Some((last, range)) if *last == id => range.end = index + 1,
            _ => {
                if runs.len() >= MAX_DVD_TITLE_CHAINS {
                    return Err(ImageError::Malformed("DVD title chain count"));
                }
                if !named.insert(id) {
                    return dvd_held(
                        title,
                        warning::DVD_PGC_REVISITED,
                        "Title returns to a program chain it has left",
                    );
                }
                runs.push((id, index..index + 1));
            }
        }
    }
    let chained = runs.len() > 1;
    if chained && reference.angles != 1 {
        return dvd_held(
            title,
            warning::DVD_PGC_CHAIN_ANGLES,
            "Title of several program chains has angles",
        );
    }
    let table = dvd_table(data, 0xcc)?;
    let pgc_count = usize::from(u16be(table, 0)?);
    let mut ends = Vec::new();
    let mut chains = Vec::with_capacity(runs.len());
    for (id, _) in &runs {
        chains.push(dvd_chain(table, pgc_count, *id, &mut ends)?);
    }
    let first = *chains
        .first()
        .ok_or(ImageError::Malformed("DVD PTT references"))?;
    if chained {
        // Each chain links on to the next the parts name: the chains play
        // in the parts' order and no command chooses it.
        for (pair, ids) in chains.windows(2).zip(runs.windows(2)) {
            if u16be(pair[0], 0x9c)? != ids[1].0 {
                return dvd_held(
                    title,
                    warning::DVD_MULTIPLE_PGCS,
                    "Title's program chains are not linked in the order its parts list them",
                );
            }
        }
        let last = chains.last().copied().unwrap_or(first);
        if named.contains(&u16be(last, 0x9c)?) {
            return dvd_held(
                title,
                warning::DVD_PGC_LOOP,
                "Title's last program chain links back into the title",
            );
        }
        // One stream list and one subtitle palette describe the title.
        if chains
            .iter()
            .any(|pgc| pgc[12..156] != first[12..156] || pgc[0xa4..0xe4] != first[0xa4..0xe4])
        {
            return dvd_held(
                title,
                warning::DVD_PGC_STREAMS_DIFFER,
                "Title's program chains differ in their streams or subtitle colours",
            );
        }
    }
    let mut duration = 0.0;
    let mut selected = Vec::new();
    let mut commands_held = false;
    let mut guards = Vec::new();
    let entry = DvdEntry {
        reference,
        chains: &named,
        table,
        chain_count: pgc_count,
    };
    for (position, ((_, run), pgc)) in runs.iter().zip(&chains).enumerate() {
        let pgc = *pgc;
        let parts = &parts[run.start * 4..run.end * 4];
        if pgc[163] != 0 || pgc[162] != 0 {
            return dvd_held(
                title,
                warning::DVD_INTERACTIVE_PGC,
                "PGC uses a still or non-sequential playback mode",
            );
        }
        let program_at = usize::from(u16be(pgc, 230)?);
        let cell_at = usize::from(u16be(pgc, 232)?);
        let programs = bounded(pgc, program_at, usize::from(pgc[2]))?;
        let cells = bounded(pgc, cell_at, usize::from(pgc[3]) * 24)?;
        let mut regions = vec![(program_at, programs.len()), (cell_at, cells.len())];
        let positions_at = usize::from(u16be(pgc, 234)?);
        let mut positions: &[u8] = &[];
        if positions_at != 0 {
            positions = bounded(pgc, positions_at, usize::from(pgc[3]) * 4)?;
            regions.push((positions_at, positions.len()));
        }
        if programs.is_empty()
            || programs.iter().any(|cell| *cell == 0 || *cell > pgc[3])
            || programs.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(ImageError::Malformed(
                "DVD program ordering or cell reference",
            ));
        }
        // The title starts at its first part's program; a chain it links on
        // to plays from its own first program.
        let first_program = if position == 0 { u16be(parts, 2)? } else { 1 };
        let first_cell = programs
            .get(
                usize::from(first_program)
                    .checked_sub(1)
                    .ok_or(ImageError::Malformed("zero DVD starting program"))?,
            )
            .copied()
            .ok_or(ImageError::Malformed("DVD starting program outside chain"))?;
        let mut previous_program = None;
        for part in parts.as_chunks::<4>().0 {
            let program = u16be(part, 2)?;
            if program == 0
                || usize::from(program) > programs.len()
                || previous_program.is_some_and(|previous| previous >= program)
            {
                return Err(ImageError::Malformed(
                    "DVD chapter programs are not sequential",
                ));
            }
            previous_program = Some(program);
        }
        let command_at = usize::from(u16be(pgc, 228)?);
        if command_at != 0 {
            let header = bounded(pgc, command_at, 8)?;
            let pre = usize::from(u16be(header, 0)?);
            let post = usize::from(u16be(header, 2)?);
            let cell = usize::from(u16be(header, 4)?);
            let count = pre + post + cell;
            if count > 255 {
                return Err(ImageError::Malformed("DVD command count exceeds 255"));
            }
            let commands = bounded(pgc, command_at, 8 + count * 8)?;
            regions.push((command_at, commands.len()));
            let commands = commands[8..].as_chunks::<8>().0;
            let pre_block = if position == 0 {
                DvdCommandBlock::Entry(&entry)
            } else {
                DvdCommandBlock::Between
            };
            let post_block = if position + 1 == runs.len() {
                DvdCommandBlock::Post
            } else {
                DvdCommandBlock::Between
            };
            let entry_guards = dvd_commands_keep_cells(&commands[..pre], pre_block);
            if let Some(found) = entry_guards
                && dvd_commands_keep_cells(&commands[pre..pre + post], post_block).is_some()
                && commands[pre + post..]
                    .iter()
                    .all(|command| *command == [0; 8])
            {
                guards.extend(found);
            } else {
                title.report.status = ProbeStatus::Unsupported;
                if !commands_held {
                    commands_held = true;
                    warning(
                        &mut title.report,
                        warning::DVD_PGC_COMMANDS,
                        "Playback commands require DVD navigation interpretation",
                    );
                }
            }
        }
        regions.sort_unstable();
        let mut region_end = 236;
        for (start, length) in regions {
            if start < region_end {
                return Err(ImageError::Malformed("overlapping DVD PGC structures"));
            }
            region_end = start + length;
        }
        // Where each of the chain's cells starts on the title's timeline.
        let mut cell_starts = Vec::new();
        let mut in_angle_block = false;
        for (index, cell) in cells.as_chunks::<24>().0.iter().enumerate() {
            cell_starts.push(duration);
            if index + 1 < usize::from(first_cell) {
                continue;
            }
            let block_type = (cell[0] >> 4) & 3;
            let block_mode = cell[0] >> 6;
            if chained && block_type != 0 {
                return dvd_held(
                    title,
                    warning::DVD_PGC_CHAIN_ANGLES,
                    "Title of several program chains has angles",
                );
            }
            if block_type == 1 {
                if block_mode == 1 {
                    in_angle_block = true;
                } else if in_angle_block && matches!(block_mode, 2 | 3) {
                    if block_mode == 3 {
                        in_angle_block = false;
                    }
                    continue;
                } else {
                    return Err(ImageError::Malformed("DVD angle cell sequence"));
                }
            } else if block_type != 0 || in_angle_block {
                return Err(ImageError::Malformed("DVD cell block type"));
            }
            if selected.len() >= MAX_DVD_TITLE_CELLS {
                return Err(ImageError::Malformed("DVD title cell count"));
            }
            if cell[0] & 4 != 0 {
                title.report.status = ProbeStatus::Unsupported;
                warning(
                    &mut title.report,
                    warning::DVD_INTERLEAVED_ANGLE,
                    "Interleaved angle units require NAV packet mapping",
                );
            }
            if cell[2] != 0 || cell[3] != 0 || cell[1] & 0x40 != 0 {
                title.report.status = ProbeStatus::Unsupported;
                warning(
                    &mut title.report,
                    warning::DVD_CELL_NAVIGATION,
                    "Cell requires a command or interactive still",
                );
            }
            let first_sector = u32be(cell, 8)?;
            let last_unit_sector = u32be(cell, 16)?;
            let last_sector = u32be(cell, 20)?;
            if last_sector < first_sector {
                return Err(ImageError::Malformed("DVD cell sector ordering"));
            }
            let seconds = dvd_time(&cell[4..8])?;
            title.segments.push(DiscSegment {
                path: format!(
                    "VIDEO_TS/VTS_{:02}_TITLE.VOB#{}-{}",
                    reference.set, first_sector, last_sector
                ),
                in_seconds: 0.0,
                out_seconds: seconds,
                angle: 1,
                sequence_id: None,
                dvd_cell: Some(crate::DvdCell {
                    first_sector,
                    last_sector,
                    last_unit_sector,
                    vob_id: positions
                        .get(index * 4..index * 4 + 2)
                        .map_or(0, |id| u16::from_be_bytes([id[0], id[1]])),
                    cell_id: positions.get(index * 4 + 3).copied().unwrap_or(0),
                    seamless: cell[0] & 0x08 != 0,
                    stc_discontinuity: cell[0] & 0x02 != 0,
                    start_90k: None,
                    end_90k: None,
                }),
            });
            duration += seconds;
            selected.push(DvdCell {
                first_sector,
                last_sector,
            });
        }
        if in_angle_block {
            return Err(ImageError::Malformed("unfinished DVD angle block"));
        }
        for part in parts.as_chunks::<4>().0 {
            let program = usize::from(u16be(part, 2)?);
            let cell = *programs
                .get(
                    program
                        .checked_sub(1)
                        .ok_or(ImageError::Malformed("zero DVD program reference"))?,
                )
                .ok_or(ImageError::Malformed("DVD chapter program reference"))?;
            let start = *cell_starts
                .get(
                    usize::from(cell)
                        .checked_sub(1)
                        .ok_or(ImageError::Malformed("zero DVD cell reference"))?,
                )
                .ok_or(ImageError::Malformed("DVD chapter cell reference"))?;
            title.chapters.push(Chapter {
                id: (title.chapters.len() + 1).to_string(),
                start_seconds: start,
                ..Default::default()
            });
        }
    }
    if title.report.status != ProbeStatus::Unsupported {
        title.dvd_entry_guards = guards;
    }
    // The chains share their streams and palette (checked above).
    let pgc = first;
    title.duration_seconds = Some(duration);
    title.subpicture_palette = pgc[0xa4..0xe4]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|colour| u32::from_be_bytes(*colour) & 0x00ff_ffff)
        .collect();
    title.streams = dvd_streams(data, pgc)?;
    for index in 0..title.chapters.len() {
        title.chapters[index].end_seconds = Some(
            title
                .chapters
                .get(index + 1)
                .map_or(duration, |chapter| chapter.start_seconds),
        );
    }
    Ok((title, selected))
}

/// Where a program chain's commands run.
#[derive(Clone, Copy)]
enum DvdCommandBlock<'a> {
    /// Before the title's first cell.
    Entry(&'a DvdEntry<'a>),
    /// Between two of the title's chains.
    Between,
    /// After the title's last cell.
    Post,
}

/// What tells a branch out of a title from one that stays in it.
struct DvdEntry<'a> {
    reference: &'a DvdReference,
    /// The title's program chains.
    chains: &'a std::collections::BTreeSet<u16>,
    /// The title set's program chain table.
    table: &'a [u8],
    chain_count: usize,
}

impl DvdEntry<'_> {
    /// Whether `target` is certain to be outside the title. A chain is when
    /// the title set's table says it belongs to another title.
    fn leaves(&self, target: DvdBranchTarget) -> bool {
        match target {
            DvdBranchTarget::Exit
            | DvdBranchTarget::FirstPlay
            | DvdBranchTarget::ManagerMenu { .. }
            | DvdBranchTarget::ManagerChain { .. }
            | DvdBranchTarget::TitleSetMenu { .. } => true,
            DvdBranchTarget::Title { title } => title != self.reference.number,
            DvdBranchTarget::TitleSetTitle { title }
            | DvdBranchTarget::TitleSetChapter { title, .. } => title != self.reference.title,
            DvdBranchTarget::TitleSetChain { chain } => {
                let owner = usize::from(chain)
                    .checked_sub(1)
                    .filter(|index| *index < self.chain_count)
                    .and_then(|index| self.table.get(8 + index * 8))
                    .map(|entry| entry & 0x7f);
                !self.chains.contains(&chain)
                    && owner.is_some_and(|title| title != 0 && title != self.reference.title)
            }
        }
    }

    /// The guard a branch before the title's first cell is; `None` when it
    /// always runs or may stay in the title.
    fn guard(
        &self,
        kind: DvdBranchKind,
        target: DvdBranchTarget,
        comparison: Option<DvdComparison>,
        resume_cell: Option<u8>,
    ) -> Option<DvdEntryGuard> {
        let comparison = comparison.filter(|comparison| !always_holds(comparison))?;
        self.leaves(target)
            .then(|| DvdEntryGuard::new(kind, target, comparison, resume_cell))
    }
}

/// The entry guards among `commands` when they leave the title's cells and
/// their order as authored; `None` when they may not. Register sets, stream
/// selection, no-ops, breaks and forward gotos inside the block are kept in
/// any block. A jump or call is kept after the last cell, which has played by
/// then. Before the first cell, a jump, call or chain link is kept as a guard
/// when it is conditional and leaves the title: it can only keep the title
/// from starting. Between two chains the same command would cut the title
/// short, so none is kept there. Every other link is held in any block. No
/// condition is evaluated, and one guard is judged apart from the next.
fn dvd_commands_keep_cells(
    commands: &[[u8; 8]],
    block: DvdCommandBlock<'_>,
) -> Option<Vec<DvdEntryGuard>> {
    let mut guards = Vec::new();
    for (at, bytes) in commands.iter().enumerate() {
        let kept = match DvdCommand::decode(bytes).operation {
            Operation::NoOperation | Operation::Break => true,
            // Lines count from 1, so the next one is two past the index.
            Operation::Goto(line) => (at + 2..=commands.len()).contains(&usize::from(line)),
            Operation::Jump {
                kind,
                target,
                resume_cell,
                comparison,
            } => match block {
                DvdCommandBlock::Entry(entry) => {
                    guards.push(entry.guard(kind, target, comparison, resume_cell)?);
                    true
                }
                DvdCommandBlock::Between => false,
                DvdCommandBlock::Post => true,
            },
            Operation::Link {
                link: Link::Chain(chain),
                comparison,
            } => match block {
                DvdCommandBlock::Entry(entry) => {
                    let target = DvdBranchTarget::TitleSetChain { chain };
                    guards.push(entry.guard(DvdBranchKind::Link, target, comparison, None)?);
                    true
                }
                DvdCommandBlock::Between | DvdCommandBlock::Post => false,
            },
            Operation::Link { .. } | Operation::Unknown => false,
            // A timer leaves the title while its cells play. Link bits
            // without a link are not a form this reads.
            Operation::SetSystem { setting, link } => {
                matches!(
                    setting,
                    SystemSetting::Streams | SystemSetting::RegisterMode | SystemSetting::Button
                ) && link == Link::None
                    && bytes[7] & 0x1f == 0
            }
            Operation::Set(link) => link == Link::None,
            Operation::SetAndLink(link) => link == Link::Stay,
        };
        if !kept {
            return None;
        }
    }
    Some(guards)
}

fn dvd_streams(data: &[u8], pgc: &[u8]) -> Result<Vec<crate::StreamDetail>> {
    use crate::{Provenance, Rational, StreamDetail, StreamKind};
    let attributes = data
        .get(0x200..0x318)
        .ok_or(ImageError::Malformed("short DVD stream attributes"))?;
    let mut streams = Vec::new();
    let (width, height) = dvd_picture([attributes[0], attributes[1]]);
    let mut video = StreamDetail {
        kind: StreamKind::Video,
        codec: match attributes[0] >> 6 {
            0 => Some("mpeg1video".into()),
            1 => Some("mpeg2video".into()),
            _ => None,
        },
        width: Some(width.into()),
        height: Some(height.into()),
        ..Default::default()
    };
    video.metadata.id = Some("00e0".into());
    video.metadata.id_source = Some(crate::StreamIdSource::Container);
    video.metadata.display_aspect_ratio = match (attributes[0] >> 2) & 3 {
        0 => Rational::new(4, 3),
        3 => Rational::new(16, 9),
        _ => None,
    };
    streams.push(video);
    let audio_count = usize::from(attributes[3]);
    if audio_count > 8 {
        return Err(ImageError::Malformed("DVD audio stream count"));
    }
    for index in 0..audio_count {
        let control = u16be(pgc, 12 + index * 2)?;
        if control & 0x8000 == 0 {
            continue;
        }
        let attr = &attributes[4 + index * 8..12 + index * 8];
        let format = attr[0] >> 5;
        let number = (control >> 8) & 7;
        let (codec, id) = match format {
            0 => ("ac3", 0xbd80 + number),
            2 | 3 => ("mp2", 0x00c0 + number),
            4 => ("pcm_dvd", 0xbda0 + number),
            6 => ("dts", 0xbd88 + number),
            _ => continue,
        };
        let language = ((attr[0] >> 2) & 3 == 1)
            .then(|| dvd_language(&attr[2..4]))
            .flatten();
        let mut stream = StreamDetail {
            kind: StreamKind::Audio,
            codec: Some(codec.into()),
            channels: Some(i32::from(attr[1] & 7) + 1),
            language: language.clone(),
            ..Default::default()
        };
        stream.metadata.id = Some(format!("{id:04x}"));
        stream.metadata.id_source = Some(crate::StreamIdSource::Container);
        stream.metadata.original_language = language;
        stream.metadata.language_provenance = if stream.language.is_some() {
            Provenance::Container
        } else {
            Provenance::Unknown
        };
        stream.metadata.sample_rate = match (attr[1] >> 4) & 3 {
            0 => Some(48_000),
            1 => Some(96_000),
            _ => None,
        };
        if format == 4 {
            stream.metadata.sample_bit_depth = match attr[1] >> 6 {
                0 => Some(16),
                1 => Some(20),
                2 => Some(24),
                _ => None,
            };
        }
        stream.metadata.disposition.commentary = match attr[5] {
            1 | 2 => Some(false),
            3 | 4 => Some(true),
            _ => None,
        };
        stream.metadata.disposition.visual_impaired = match attr[5] {
            1 | 3 | 4 => Some(false),
            2 => Some(true),
            _ => None,
        };
        streams.push(stream);
    }
    let count = usize::from(attributes[0x55]);
    if count > 32 {
        return Err(ImageError::Malformed("DVD subtitle stream count"));
    }
    for index in 0..count {
        let control = u32be(pgc, 28 + index * 4)?;
        if control & 0x8000_0000 == 0 {
            continue;
        }
        let attr = &attributes[0x56 + index * 6..0x5c + index * 6];
        let language = (attr[0] & 3 == 1)
            .then(|| dvd_language(&attr[2..4]))
            .flatten();
        let shifts: &[u32] = if (attributes[0] >> 2) & 3 == 3 {
            &[16, 8, 0]
        } else {
            &[24]
        };
        for shift in shifts {
            let id = format!("{:04x}", 0xbd20 + ((control >> shift) & 31));
            if streams
                .iter()
                .any(|stream| stream.metadata.id.as_ref() == Some(&id))
            {
                continue;
            }
            let mut stream = StreamDetail {
                kind: StreamKind::Subtitle,
                codec: Some("dvd_subtitle".into()),
                language: language.clone(),
                ..Default::default()
            };
            stream.metadata.id = Some(id);
            stream.metadata.id_source = Some(crate::StreamIdSource::Container);
            stream.metadata.original_language = language.clone();
            stream.metadata.language_provenance = if language.is_some() {
                Provenance::Container
            } else {
                Provenance::Unknown
            };
            if attr[5] != 0 {
                stream.metadata.disposition.forced = Some(attr[5] == 9);
                stream.metadata.disposition.hearing_impaired = Some(matches!(attr[5], 5..=7));
                stream.metadata.disposition.commentary = Some(matches!(attr[5], 13..=15));
            }
            streams.push(stream);
        }
    }
    Ok(streams)
}
/// The picture size the two bytes of video attributes give.
pub(super) fn dvd_picture(attributes: [u8; 2]) -> (u16, u16) {
    let pal = (attributes[0] >> 4) & 3 == 1;
    let picture = (attributes[1] >> 2) & 3;
    let width = match picture {
        0 => 720,
        1 => 704,
        _ => 352,
    };
    let height = match (pal, picture == 3) {
        (true, true) => 288,
        (true, false) => 576,
        (false, true) => 240,
        (false, false) => 480,
    };
    (width, height)
}
pub(super) fn dvd_language(bytes: &[u8]) -> Option<String> {
    bytes
        .iter()
        .all(u8::is_ascii_alphabetic)
        .then(|| String::from_utf8_lossy(bytes).to_ascii_lowercase())
}
fn dvd_time(data: &[u8]) -> Result<f64> {
    fn bcd(value: u8) -> Result<u32> {
        if value & 15 > 9 || value >> 4 > 9 {
            return Err(ImageError::Malformed("DVD BCD time"));
        }
        Ok(u32::from(value >> 4) * 10 + u32::from(value & 15))
    }
    let hours = bcd(data[0])?;
    let minutes = bcd(data[1])?;
    let seconds = bcd(data[2])?;
    let frames = bcd(data[3] & 63)?;
    // The time is a frame count: whole seconds of the nominal rate, then
    // frames. At NTSC the nominal rate is 30, so the count is of
    // 30000/1001 frames and the clock runs 1001/1000 slow: an hour of
    // BCD time is 3603.6 s of video.
    let (nominal, frame_seconds) = match data[3] >> 6 {
        1 => (25, 1.0 / 25.0),
        3 => (30, 1001.0 / 30000.0),
        0 if frames == 0 => (1, 1.0),
        _ => return Err(ImageError::Malformed("DVD time frame rate")),
    };
    if minutes >= 60 || seconds >= 60 || frames >= nominal {
        return Err(ImageError::Malformed("DVD time range"));
    }
    let whole = hours * 3600 + minutes * 60 + seconds;
    Ok(f64::from(whole * nominal + frames) * frame_seconds)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dvd_time_preserves_fractional_frames_and_rejects_invalid_bcd() {
        // NTSC counts 30 frames a second of 30000/1001 each.
        assert!(
            (dvd_time(&[0x01, 0x23, 0x45, 0xc1]).unwrap()
                - (5025.0 * 30.0 + 1.0) * 1001.0 / 30000.0)
                .abs()
                < 1e-8
        );
        assert!((dvd_time(&[0x01, 0, 0, 0xc0]).unwrap() - 3603.6).abs() < 1e-8);
        // PAL is exact.
        assert!(
            (dvd_time(&[0x01, 0, 0, 0x60 | 0x24]).unwrap() - (3600.0 + 24.0 / 25.0)).abs() < 1e-8
        );
        assert!(dvd_time(&[0, 0, 0, 0x40 | 0x25]).is_err());
        assert!(dvd_time(&[0, 0x6a, 0, 0]).is_err());
    }
    #[test]
    fn playlist_rejects_unbounded_and_truncated_tables() {
        let mut bytes = b"MPLS0200".to_vec();
        bytes.extend_from_slice(&u32::MAX.to_be_bytes());
        bytes.resize(40, 0);
        assert!(playlist(&bytes, "1".into()).is_err());
    }

    /// One stream table entry: where the stream lives, then its attributes.
    fn entry(place: &[u8], attributes: &[u8]) -> Vec<u8> {
        let mut bytes = vec![place.len() as u8];
        bytes.extend_from_slice(place);
        bytes.push(attributes.len() as u8);
        bytes.extend_from_slice(attributes);
        bytes
    }
    /// A stream table: its length, the counts, then the entries as given.
    fn table(counts: [u8; 7], entries: &[Vec<u8>]) -> Vec<u8> {
        let mut body = vec![0, 0];
        body.extend_from_slice(&counts);
        body.extend_from_slice(&[0; 5]);
        body.extend(entries.concat());
        let mut bytes = (body.len() as u16).to_be_bytes().to_vec();
        bytes.extend(body);
        bytes
    }
    /// A play item of one second, with `tail` after its fixed fields.
    fn item(clip: &str, flags: u8, tail: &[u8]) -> Vec<u8> {
        let mut item = vec![0; 32];
        item[..5].copy_from_slice(clip.as_bytes());
        item[5..9].copy_from_slice(b"M2TS");
        item[10] = flags;
        item[16..20].copy_from_slice(&45_000_u32.to_be_bytes());
        item.extend_from_slice(tail);
        let mut bytes = (item.len() as u16).to_be_bytes().to_vec();
        bytes.extend(item);
        bytes
    }
    /// A sub play item naming `clips`, the first in the fixed fields.
    fn sub_item(clips: &[&str]) -> Vec<u8> {
        let mut item = vec![0; 28];
        item[..5].copy_from_slice(clips[0].as_bytes());
        item[5..9].copy_from_slice(b"M2TS");
        if clips.len() > 1 {
            item[12] = 1;
            item.extend_from_slice(&[clips.len() as u8, 0]);
            for clip in &clips[1..] {
                item.extend_from_slice(clip.as_bytes());
                item.extend_from_slice(b"M2TS");
                item.push(0);
            }
        }
        let mut bytes = (item.len() as u16).to_be_bytes().to_vec();
        bytes.extend(item);
        bytes
    }
    fn subpath(kind: u8, items: &[Vec<u8>]) -> Vec<u8> {
        let mut path = vec![0, kind, 0, 0, 0, items.len() as u8];
        path.extend(items.concat());
        let mut bytes = (path.len() as u32).to_be_bytes().to_vec();
        bytes.extend(path);
        bytes
    }
    fn mpls(items: &[Vec<u8>], subpaths: &[Vec<u8>]) -> Vec<u8> {
        let mut list = vec![0, 0];
        list.extend_from_slice(&(items.len() as u16).to_be_bytes());
        list.extend_from_slice(&(subpaths.len() as u16).to_be_bytes());
        list.extend(items.concat());
        list.extend(subpaths.concat());
        let mut bytes = b"MPLS0200".to_vec();
        bytes.extend_from_slice(&40_u32.to_be_bytes());
        bytes.resize(40, 0);
        bytes.extend_from_slice(&(list.len() as u32).to_be_bytes());
        bytes.extend(list);
        bytes
    }
    fn stream(
        pid: Option<u16>,
        coding_type: u8,
        codec: Option<&str>,
        language: Option<&str>,
        subpath: Option<u8>,
    ) -> DiscTableStream {
        DiscTableStream {
            pid,
            coding_type,
            codec: codec.map(str::to_owned),
            language: language.map(str::to_owned),
            subpath,
        }
    }
    /// A table with every entry shape, its audio carried on `audio_pid`.
    fn full_table(audio_pid: u16) -> Vec<u8> {
        let [high, low] = audio_pid.to_be_bytes();
        table(
            [1, 3, 3, 1, 4, 5, 6],
            &[
                entry(&[1, 0x10, 0x11], &[0x1b, 0x61]),
                entry(&[1, high, low], &[0x81, 0x61, b'e', b'n', b'g']),
                // A longer entry than its fields need is skipped by length.
                entry(
                    &[1, 0x11, 0x01, 0, 0, 0],
                    &[0x83, 0x61, b'J', b'P', b'N', 0],
                ),
                entry(&[1, 0x11, 0x02], &[0x99, 0x61, b'e', b'n', b'g']),
                entry(&[1, 0x12, 0x00], &[0x90, b'u', b'n', b'd']),
                entry(&[2, 4, 0, 0x12, 0x01], &[0x92, 1, b'f', b'r', b'a']),
                entry(&[3, 5, 0x12, 0x02], &[0x90, 0, 0, 0]),
                entry(&[0], &[0x91, b'e', b'n', b'g']),
            ],
        )
    }

    /// `mpls` with a mark table: entry marks at (item, 45 kHz tick).
    fn marked(mut bytes: Vec<u8>, marks: &[(u16, u32)]) -> Vec<u8> {
        let at = bytes.len() as u32;
        bytes[12..16].copy_from_slice(&at.to_be_bytes());
        let mut table = (marks.len() as u16).to_be_bytes().to_vec();
        for (item, time) in marks {
            let mut mark = vec![0, 1];
            mark.extend_from_slice(&item.to_be_bytes());
            mark.extend_from_slice(&time.to_be_bytes());
            mark.resize(14, 0);
            table.extend(mark);
        }
        bytes.extend_from_slice(&(table.len() as u32).to_be_bytes());
        bytes.extend(table);
        bytes
    }

    #[test]
    fn a_play_all_lists_a_title_for_each_item_it_plays_once() {
        let mut angled = vec![2, 0];
        angled.extend_from_slice(b"00009M2TS\0");
        angled.extend(full_table(0x1100));
        let bytes = marked(
            mpls(
                &[
                    item("00013", 1, &full_table(0x1100)),
                    item("00014", 1, &full_table(0x1105)),
                    // Played twice, so neither play is a title.
                    item("00099", 1, &[]),
                    item("00099", 1, &[]),
                    item("00015", 0x11, &angled),
                    item("00016", 5, &full_table(0x1100)),
                ],
                &[
                    subpath(3, &[sub_item(&["00021"])]),
                    subpath(
                        8,
                        &["00031", "00032", "00033", "00034", "00035", "00036"]
                            .map(|clip| sub_item(&[clip])),
                    ),
                    subpath(5, &[sub_item(&["00041", "00042"])]),
                ],
            ),
            &[(0, 0), (0, 22_500), (1, 9_000), (5, 0)],
        );
        let (title, parts) = playlist_with_parts(&bytes, "00001".into(), 16).unwrap();
        assert_eq!(
            title.chapters.len(),
            4,
            "the playlist keeps its own chapters"
        );
        let ids: Vec<&str> = parts.iter().map(|part| part.id.as_str()).collect();
        assert_eq!(ids, ["00001.1", "00001.2", "00001.6"]);
        let provenance: Vec<(&str, u32)> = parts
            .iter()
            .map(|part| {
                let part_of = part.part_of.as_ref().unwrap();
                (part_of.title_id.as_str(), part_of.item)
            })
            .collect();
        assert_eq!(provenance, [("00001", 0), ("00001", 1), ("00001", 5)]);
        let second = &parts[1];
        assert_eq!(second.segments, [title.segments[1].clone()]);
        assert_eq!(second.duration_seconds, Some(1.0));
        assert_eq!(second.angle_count, 1);
        assert_eq!(second.stream_tables, [title.stream_tables[1].clone()]);
        assert_eq!(second.play_items[0].stream_table, Some(0));
        assert_eq!(second.play_items[0].connection_condition, 1);
        assert_eq!(parts[2].play_items[0].connection_condition, 5);
        // Each part's own chapters, from its start.
        let chapters = |part: &DiscTitle| -> Vec<(String, f64, Option<f64>)> {
            part.chapters
                .iter()
                .map(|chapter| {
                    (
                        chapter.id.clone(),
                        chapter.start_seconds,
                        chapter.end_seconds,
                    )
                })
                .collect()
        };
        assert_eq!(
            chapters(&parts[0]),
            [("0".into(), 0.0, Some(0.5)), ("1".into(), 0.5, Some(1.0))]
        );
        assert_eq!(chapters(&parts[1]), [("2".into(), 0.2, Some(1.0))]);
        // The popup menu's one clip plays beside every item; the
        // per-item path, its own clip; the two-clip path, neither.
        assert_eq!(
            second.subpaths,
            [
                DiscSubpath {
                    kind: 3,
                    clips: vec!["BDMV/STREAM/00021.M2TS".into()]
                },
                DiscSubpath {
                    kind: 8,
                    clips: vec!["BDMV/STREAM/00032.M2TS".into()]
                },
            ]
        );
        assert!(
            second
                .report
                .warnings
                .iter()
                .any(|warning| warning.code == warning::BLURAY_SUBPATHS)
        );
        // Bounded.
        let (_, two) = playlist_with_parts(&bytes, "00001".into(), 2).unwrap();
        assert_eq!(two.len(), 2);
        assert!(
            playlist_with_parts(&bytes, "00001".into(), 0)
                .unwrap()
                .1
                .is_empty()
        );
    }

    #[test]
    fn a_one_item_playlist_or_a_chapter_split_lists_no_parts() {
        let one = marked(
            mpls(&[item("00013", 1, &[])], &[]),
            &[(0, 0), (0, 9_000), (0, 18_000)],
        );
        assert!(
            playlist_with_parts(&one, "00002".into(), 16)
                .unwrap()
                .1
                .is_empty()
        );
    }

    #[test]
    fn a_playlist_reports_each_items_join_and_stream_table() {
        let mut angled = vec![2, 0];
        angled.extend_from_slice(b"00009M2TS\0");
        angled.extend(full_table(0x1100));
        let title = playlist(
            &mpls(
                &[
                    item("00001", 1, &full_table(0x1100)),
                    item("00002", 6, &full_table(0x1100)),
                    item("00003", 5, &full_table(0x1105)),
                    item("00004", 0x11, &angled),
                    item("00005", 1, &[]),
                    item("00006", 1, &[0, 0]),
                ],
                &[],
            ),
            "00001".into(),
        )
        .unwrap();
        assert_eq!(
            title.play_items,
            [
                (1, Some(0)),
                (6, Some(0)),
                (5, Some(1)),
                (1, Some(0)),
                (1, None),
                (1, None)
            ]
            .map(|(connection_condition, stream_table)| DiscPlayItem {
                connection_condition,
                stream_table,
                out_time_45k: 45_000,
                ..Default::default()
            })
        );
        assert_eq!(title.play_items.len(), title.segments.len());
        assert_eq!(title.angle_count, 2);
        assert_eq!(title.stream_tables.len(), 2);
        assert_eq!(
            title.stream_tables[0],
            DiscStreamTable {
                video: vec![stream(Some(0x1011), 0x1b, Some("h264"), None, None)],
                audio: vec![
                    stream(Some(0x1100), 0x81, Some("ac3"), Some("eng"), None),
                    stream(Some(0x1101), 0x83, Some("truehd"), Some("jpn"), None),
                    stream(Some(0x1102), 0x99, None, None, None),
                ],
                subtitles: vec![
                    stream(Some(0x1200), 0x90, Some("hdmv_pgs_subtitle"), None, None),
                    stream(
                        Some(0x1201),
                        0x92,
                        Some("hdmv_text_subtitle"),
                        Some("fra"),
                        Some(4)
                    ),
                    stream(Some(0x1202), 0x90, Some("hdmv_pgs_subtitle"), None, Some(5)),
                ],
                menus: vec![stream(
                    None,
                    0x91,
                    Some("hdmv_interactive_graphics"),
                    Some("eng"),
                    None
                )],
                secondary_audio_count: 4,
                secondary_video_count: 5,
                pip_subtitle_count: 6,
            }
        );
        assert_eq!(title.stream_tables[1].audio[0].pid, Some(0x1105));
        assert!(title.subpaths.is_empty());
    }

    #[test]
    fn a_stream_table_that_overruns_its_item_is_malformed() {
        let read = |tail: &[u8]| playlist(&mpls(&[item("00001", 1, tail)], &[]), "1".into());
        let whole = table(
            [1, 0, 0, 0, 0, 0, 0],
            &[entry(&[1, 0x10, 0x11], &[0x1b, 0x61])],
        );
        assert!(read(&whole).is_ok());
        // Every shorter table that still claims its full length.
        for cut in 2..whole.len() {
            assert!(read(&whole[..cut]).is_err(), "cut at {cut}");
        }
        for (name, broken) in [
            (
                "more streams than entries",
                table([2, 0, 0, 0, 0, 0, 0], &[entry(&[1, 0x10, 0x11], &[0x1b])]),
            ),
            (
                "no place",
                table([1, 0, 0, 0, 0, 0, 0], &[entry(&[], &[0x1b])]),
            ),
            (
                "no packet id",
                table([1, 0, 0, 0, 0, 0, 0], &[entry(&[1, 0x10], &[0x1b])]),
            ),
            (
                "no subpath packet id",
                table([0, 1, 0, 0, 0, 0, 0], &[entry(&[2, 4, 0, 0x12], &[0x81])]),
            ),
            (
                "no coding type",
                table([1, 0, 0, 0, 0, 0, 0], &[entry(&[1, 0x10, 0x11], &[])]),
            ),
            ("counts cut short", vec![0, 5, 0, 0, 1, 0, 0]),
        ] {
            assert!(read(&broken).is_err(), "{name}");
        }
        // A language field cut short is no language, not an error.
        let short = table(
            [0, 1, 0, 0, 0, 0, 0],
            &[entry(&[1, 0x11, 0x00], &[0x81, 0x61, b'e'])],
        );
        assert_eq!(
            read(&short).unwrap().stream_tables[0].audio[0].language,
            None
        );
    }

    #[test]
    fn a_playlist_reports_its_subpaths_and_their_clips() {
        let items = [item("00001", 1, &[])];
        let title = playlist(
            &mpls(
                &items,
                &[
                    subpath(7, &[sub_item(&["00010"])]),
                    subpath(
                        5,
                        &[sub_item(&["00011", "00012", "00013"]), sub_item(&["00014"])],
                    ),
                    subpath(3, &[]),
                ],
            ),
            "1".into(),
        )
        .unwrap();
        let clip = |id: &str| format!("BDMV/STREAM/{id}.M2TS");
        assert_eq!(
            title.subpaths,
            [
                DiscSubpath {
                    kind: 7,
                    clips: vec![clip("00010")]
                },
                DiscSubpath {
                    kind: 5,
                    clips: ["00011", "00012", "00013", "00014"].map(clip).to_vec()
                },
                DiscSubpath {
                    kind: 3,
                    clips: Vec::new()
                },
            ]
        );
        assert!(
            title
                .report
                .warnings
                .iter()
                .any(|warning| warning.code == warning::BLURAY_SUBPATHS)
        );
        let whole = mpls(&items, &[subpath(5, &[sub_item(&["00011", "00012"])])]);
        for cut in 1..=40 {
            let mut bytes = whole[..whole.len() - cut].to_vec();
            let length = (bytes.len() - 44) as u32;
            bytes[40..44].copy_from_slice(&length.to_be_bytes());
            assert!(playlist(&bytes, "1".into()).is_err(), "cut {cut} bytes");
        }
        for clips in [&["0001x"][..], &["00011", "abcde"][..]] {
            assert!(
                playlist(&mpls(&items, &[subpath(5, &[sub_item(clips)])]), "1".into()).is_err()
            );
        }
        let many: Vec<String> = (0..255).map(|index| format!("{index:05}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let crowded: Vec<Vec<u8>> = (0..17).map(|_| subpath(5, &[sub_item(&many)])).collect();
        assert!(playlist(&mpls(&items, &crowded), "1".into()).is_err());
    }

    /// Two play items over the same clips and times, each with `tail`, and
    /// the playlist's `subpaths`.
    fn shared_timeline(id: &str, tail: &[u8], subpaths: &[Vec<u8>]) -> DiscTitle {
        playlist(
            &mpls(&[item("00001", 1, tail), item("00002", 1, tail)], subpaths),
            id.into(),
        )
        .unwrap()
    }
    fn folded(mut titles: Vec<DiscTitle>) -> Vec<DiscTitle> {
        super::super::deduplicate_titles(&mut titles);
        titles
    }
    fn identities(titles: &[DiscTitle]) -> Vec<(&str, Vec<&str>)> {
        titles
            .iter()
            .map(|title| {
                (
                    title.id.as_str(),
                    title.aliases.iter().map(String::as_str).collect(),
                )
            })
            .collect()
    }
    /// One AC-3 track, and a table that offers TrueHD before that AC-3 track.
    fn audio_tables() -> (Vec<u8>, Vec<u8>) {
        let video = entry(&[1, 0x10, 0x11], &[0x1b, 0x61]);
        let ac3 = entry(&[1, 0x11, 0x00], &[0x81, 0x61, b'e', b'n', b'g']);
        let truehd = entry(&[1, 0x11, 0x01], &[0x83, 0x61, b'e', b'n', b'g']);
        (
            table([1, 1, 0, 0, 0, 0, 0], &[video.clone(), ac3.clone()]),
            table([1, 2, 0, 0, 0, 0, 0], &[video, truehd, ac3]),
        )
    }

    #[test]
    fn playlists_with_one_timeline_and_the_same_tables_fold() {
        let (single, _) = audio_tables();
        let titles = folded(vec![
            shared_timeline("00800", &single, &[]),
            shared_timeline("00004", &single, &[]),
        ]);
        assert_eq!(identities(&titles), [("00004", vec!["00800"])]);
        assert_eq!(titles[0].stream_tables.len(), 1);
        assert_eq!(titles[0].stream_tables[0].audio.len(), 1);
    }

    #[test]
    fn playlists_with_one_timeline_and_other_audio_stay_two_titles() {
        let (single, both) = audio_tables();
        let titles = folded(vec![
            shared_timeline("00800", &both, &[]),
            shared_timeline("00004", &single, &[]),
        ]);
        assert_eq!(identities(&titles), [("00004", vec![]), ("00800", vec![])]);
        let audio = |title: &DiscTitle| {
            title.stream_tables[0]
                .audio
                .iter()
                .map(|stream| (stream.pid, stream.codec.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(audio(&titles[0]), [(Some(0x1100), Some("ac3".into()))]);
        assert_eq!(
            audio(&titles[1]),
            [
                (Some(0x1101), Some("truehd".into())),
                (Some(0x1100), Some("ac3".into()))
            ]
        );
        for title in &titles {
            assert!(
                title
                    .play_items
                    .iter()
                    .all(|item| item.stream_table == Some(0))
            );
        }

        // A difference in one play item's table is enough.
        let mut mixed = shared_timeline("00800", &single, &[]);
        mixed
            .stream_tables
            .push(shared_timeline("x", &both, &[]).stream_tables[0].clone());
        mixed.play_items[1].stream_table = Some(1);
        let titles = folded(vec![shared_timeline("00004", &single, &[]), mixed]);
        assert_eq!(identities(&titles), [("00004", vec![]), ("00800", vec![])]);
    }

    #[test]
    fn playlists_with_one_timeline_and_other_subpaths_stay_two_titles() {
        let (single, _) = audio_tables();
        let outside = |clip| subpath(5, &[sub_item(&[clip])]);
        let titles = folded(vec![
            shared_timeline("00001", &single, &[]),
            shared_timeline("00002", &single, &[outside("00010")]),
            shared_timeline("00003", &single, &[outside("00011")]),
            shared_timeline("00004", &single, &[subpath(7, &[sub_item(&["00010"])])]),
            shared_timeline("00005", &single, &[outside("00010")]),
        ]);
        assert_eq!(
            identities(&titles),
            [
                ("00001", vec![]),
                ("00002", vec!["00005"]),
                ("00003", vec![]),
                ("00004", vec![]),
            ]
        );
        assert!(titles[0].subpaths.is_empty());
        assert_eq!(titles[1].subpaths[0].clips, ["BDMV/STREAM/00010.M2TS"]);
        assert_eq!(titles[2].subpaths[0].clips, ["BDMV/STREAM/00011.M2TS"]);
        assert_eq!(titles[3].subpaths[0].kind, 7);
    }

    #[test]
    fn any_other_difference_a_consumer_can_see_keeps_titles_apart() {
        let (single, _) = audio_tables();
        let base = shared_timeline("00001", &single, &[]);
        type Change = (&'static str, fn(&mut DiscTitle));
        let changes: [Change; 8] = [
            ("angle count", |title| title.angle_count = 2),
            ("join", |title| title.play_items[1].connection_condition = 5),
            ("raw out time", |title| {
                title.play_items[0].out_time_45k += 1
            }),
            ("secondary audio", |title| {
                title.stream_tables[0].secondary_audio_count = 1
            }),
            ("language", |title| {
                title.stream_tables[0].audio[0].language = Some("fra".into())
            }),
            ("chapters", |title| {
                title.chapters.push(Chapter {
                    id: "1".into(),
                    start_seconds: 0.0,
                    ..Default::default()
                })
            }),
            ("extension data", |title| {
                title
                    .extension_data
                    .push(DiscExtensionEntry { id1: 2, id2: 1 })
            }),
            ("unreadable extension data", |title| {
                title.extension_data_unreadable = true
            }),
        ];
        for (name, change) in changes {
            let mut other = base.clone();
            other.id = "00002".into();
            change(&mut other);
            let titles = folded(vec![base.clone(), other]);
            assert_eq!(
                identities(&titles),
                [("00001", vec![]), ("00002", vec![])],
                "{name}"
            );
        }
    }

    /// An ExtensionData block: its length, the data address and padding,
    /// the count, the entries `(id1, id2, start, length)` and then `data`.
    fn extension_block(count: u8, entries: &[(u16, u16, u32, u32)], data: &[u8]) -> Vec<u8> {
        let mut block = vec![0; 7];
        block.push(count);
        for (id1, id2, start, length) in entries {
            block.extend_from_slice(&id1.to_be_bytes());
            block.extend_from_slice(&id2.to_be_bytes());
            block.extend_from_slice(&start.to_be_bytes());
            block.extend_from_slice(&length.to_be_bytes());
        }
        block.extend_from_slice(data);
        let mut bytes = (block.len() as u32).to_be_bytes().to_vec();
        bytes.extend(block);
        bytes
    }
    /// `playlist` with `block` appended and named by the header.
    fn with_extension(mut playlist: Vec<u8>, block: &[u8]) -> Vec<u8> {
        let at = playlist.len() as u32;
        playlist[16..20].copy_from_slice(&at.to_be_bytes());
        playlist.extend_from_slice(block);
        playlist
    }
    /// A block listing `ids`, each with four bytes of data after the table.
    fn listing(ids: &[(u16, u16)]) -> Vec<u8> {
        let table_end = 4 + 8 + 12 * ids.len() as u32;
        let entries: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(index, (id1, id2))| (*id1, *id2, table_end + 4 * index as u32, 4))
            .collect();
        extension_block(ids.len() as u8, &entries, &vec![0xee; 4 * ids.len()])
    }
    fn plain() -> Vec<u8> {
        mpls(&[item("00001", 1, &[])], &[])
    }
    /// The extension ids a playlist lists; its extension data is readable.
    fn extension_ids(bytes: &[u8]) -> Vec<(u16, u16)> {
        let title = playlist(bytes, "1".into()).unwrap();
        assert!(!title.extension_data_unreadable);
        title
            .extension_data
            .iter()
            .map(|entry| (entry.id1, entry.id2))
            .collect()
    }
    /// Asserts the playlist's extension data is reported as unreadable and
    /// that it otherwise reads as it would with no extension data at all.
    fn assert_unreadable(bytes: &[u8], case: &str) {
        let title = playlist(bytes, "1".into()).unwrap_or_else(|error| panic!("{case}: {error}"));
        assert!(title.extension_data_unreadable, "{case}");
        assert!(title.extension_data.is_empty(), "{case}");
        let mut without = bytes.to_vec();
        without[16..20].fill(0);
        let mut expected = playlist(&without, "1".into()).unwrap();
        expected.extension_data_unreadable = true;
        assert_eq!(title, expected, "{case}");
    }

    #[test]
    fn a_playlist_lists_its_extension_entries_known_or_not() {
        assert_eq!(extension_ids(&plain()), []);
        // Picture-in-picture, a stream table, subpaths, static metadata and
        // identifiers no reference names, in the block's order with repeats.
        let ids = [
            (1, 1),
            (2, 1),
            (2, 2),
            (3, 5),
            (0xffff, 0x1234),
            (0, 0),
            (2, 1),
        ];
        assert_eq!(extension_ids(&with_extension(plain(), &listing(&ids))), ids);
        // An empty block, and a block that lists nothing.
        assert_eq!(
            extension_ids(&with_extension(plain(), &0_u32.to_be_bytes())),
            []
        );
        assert_eq!(extension_ids(&with_extension(plain(), &listing(&[]))), []);
        // Entries without data, at the block's start or its very end.
        let block = extension_block(2, &[(1, 1, 0, 0), (2, 2, 4 + 8 + 24, 0)], &[]);
        assert_eq!(block.len(), 4 + 8 + 24);
        assert_eq!(
            extension_ids(&with_extension(plain(), &block)),
            [(1, 1), (2, 2)]
        );
        // The most a count byte can declare.
        let many: Vec<(u16, u16)> = (0..255).map(|id| (id, id + 1)).collect();
        assert_eq!(
            extension_ids(&with_extension(plain(), &listing(&many))),
            many
        );
        // A header too short to hold the address cannot be read.
        assert!(extension_data(&plain()[..19]).is_err());
        assert!(extension_data(b"MPLS0200").is_err());
    }

    #[test]
    fn extension_data_that_overruns_its_bounds_is_unreadable_not_fatal() {
        let block = listing(&[(1, 1), (3, 5)]);
        let whole = with_extension(plain(), &block);
        assert_eq!(extension_ids(&whole), [(1, 1), (3, 5)]);
        let start = plain().len();
        // The file cut anywhere inside the block.
        for cut in start..whole.len() {
            assert_unreadable(&whole[..cut], &format!("cut at {cut}"));
        }
        // The block cut anywhere while its length still matches it: the
        // count, the entry table or an entry's data no longer fit.
        for length in 1..block.len() - 4 {
            let mut cut = block[..4 + length].to_vec();
            cut[..4].copy_from_slice(&(length as u32).to_be_bytes());
            assert_unreadable(
                &with_extension(plain(), &cut),
                &format!("block of {length} bytes"),
            );
        }
        for (name, broken) in [
            (
                "more entries than the table holds",
                extension_block(255, &[(1, 1, 0, 0)], &[]),
            ),
            (
                "data past the block",
                // The block is 24 bytes with its length field.
                extension_block(1, &[(1, 1, 24, 1)], &[]),
            ),
            (
                "data at the largest start",
                extension_block(1, &[(1, 1, u32::MAX, 0)], &[]),
            ),
            (
                "data of the largest length",
                extension_block(1, &[(1, 1, 20, u32::MAX)], &[]),
            ),
            (
                "the largest start and length",
                extension_block(1, &[(1, 1, u32::MAX, u32::MAX)], &[]),
            ),
        ] {
            assert_unreadable(&with_extension(plain(), &broken), name);
        }
        // An address past the end of the file.
        let mut beyond = plain();
        beyond[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_unreadable(&beyond, "address past the file");
        // A block whose length runs past the file.
        let mut long = block.clone();
        long[..4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_unreadable(&with_extension(plain(), &long), "block past the file");
        // A playlist that cannot be read still fails for its own reasons.
        let mut broken = with_extension(plain(), &long);
        broken[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(playlist(&broken, "1".into()).is_err());
    }

    #[test]
    fn a_play_item_reports_its_clock_sequence() {
        let mut first = item("00001", 1, &[]);
        let mut second = item("00002", 1, &[]);
        // The clock id follows the two length bytes, the clip name and the
        // flags.
        first[2 + 11] = 0;
        second[2 + 11] = 7;
        let title = playlist(&mpls(&[first, second], &[]), "1".into()).unwrap();
        assert_eq!(
            title
                .segments
                .iter()
                .map(|segment| segment.sequence_id)
                .collect::<Vec<_>>(),
            [Some(0), Some(7)]
        );
    }

    #[test]
    fn a_play_item_reports_its_raw_in_and_out_ticks() {
        let mut first = item("00001", 1, &[]);
        let mut second = item("00002", 1, &[]);
        // IN and OUT follow the clock id; the second pair is the largest a
        // playlist can hold.
        first[2 + 12..2 + 16].copy_from_slice(&27_000_u32.to_be_bytes());
        first[2 + 16..2 + 20].copy_from_slice(&135_001_u32.to_be_bytes());
        second[2 + 12..2 + 16].copy_from_slice(&(u32::MAX - 1).to_be_bytes());
        second[2 + 16..2 + 20].copy_from_slice(&u32::MAX.to_be_bytes());
        let title = playlist(&mpls(&[first, second], &[]), "1".into()).unwrap();
        assert_eq!(
            title
                .play_items
                .iter()
                .map(|item| (item.in_time_45k, item.out_time_45k))
                .collect::<Vec<_>>(),
            [(27_000, 135_001), (u32::MAX - 1, u32::MAX)]
        );
        // Navigation alone establishes no byte range.
        assert!(
            title
                .play_items
                .iter()
                .all(|item| item.byte_offset.is_none()
                    && item.byte_length.is_none()
                    && item.program.is_none()
                    && item.crosses_programs.is_none())
        );

        // A truncated item, or one whose OUT is not after its IN, fails the
        // playlist rather than reporting a guess.
        let mut short = item("00001", 1, &[]);
        short.truncate(2 + 18);
        short[..2].copy_from_slice(&18_u16.to_be_bytes());
        assert!(playlist(&mpls(&[short], &[]), "1".into()).is_err());
        let mut reversed = item("00001", 1, &[]);
        reversed[2 + 12..2 + 16].copy_from_slice(&45_000_u32.to_be_bytes());
        assert!(playlist(&mpls(&[reversed], &[]), "1".into()).is_err());
    }

    fn index_bytes(entries: &[[u8; 12]], count: u16) -> Vec<u8> {
        let mut body = entries[0].to_vec();
        body.extend_from_slice(&entries[1]);
        body.extend_from_slice(&count.to_be_bytes());
        body.extend(entries[2..].concat());
        let mut bytes = b"INDX0200".to_vec();
        bytes.extend_from_slice(&40_u32.to_be_bytes());
        bytes.resize(40, 0);
        bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
        bytes.extend(body);
        bytes
    }
    fn movie(object: u16, playback: u8) -> [u8; 12] {
        let mut entry = [0; 12];
        entry[0] = 0x40;
        entry[4] = playback << 6;
        entry[6..8].copy_from_slice(&object.to_be_bytes());
        entry
    }
    fn java(name: &[u8; 5], playback: u8) -> [u8; 12] {
        let mut entry = [0; 12];
        entry[0] = 0x80;
        entry[4] = playback << 6;
        entry[6..11].copy_from_slice(name);
        entry
    }

    /// One twelve-byte command of the branch group.
    fn branch(sub_group: u8, option: u8, immediate: bool, target: u32) -> [u8; 12] {
        let mut command = [0; 12];
        command[0] = 1 << 5 | sub_group;
        command[1] = u8::from(immediate) << 7 | option;
        command[4..8].copy_from_slice(&target.to_be_bytes());
        command
    }
    fn movie_object_bytes(objects: &[Vec<[u8; 12]>], count: u16) -> Vec<u8> {
        let mut body = vec![0; 4];
        body.extend_from_slice(&count.to_be_bytes());
        for commands in objects {
            body.extend_from_slice(&[0x80, 0]);
            body.extend_from_slice(&(commands.len() as u16).to_be_bytes());
            body.extend(commands.concat());
        }
        let mut bytes = b"MOBJ0200".to_vec();
        bytes.resize(40, 0);
        bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
        bytes.extend(body);
        bytes
    }

    #[test]
    fn a_movie_object_reports_the_targets_its_commands_name() {
        // A command of the compare group whose bytes would read as a play.
        let mut compare = branch(2, 0, true, 9);
        compare[0] |= 1 << 3;
        // A set-group command likewise.
        let mut set = branch(2, 0, true, 9);
        set[0] |= 2 << 3;
        let objects = [
            vec![
                branch(2, 0, true, 800),
                branch(2, 1, true, 801),
                branch(2, 2, true, 800),
                branch(2, 2, true, 802),
                // Terminate playlist, link to a play item, link to a mark.
                branch(2, 3, true, 7),
                branch(2, 4, true, 7),
                branch(2, 5, true, 7),
                compare,
                set,
                // No operation, go to, break.
                branch(0, 0, true, 3),
                branch(0, 1, true, 3),
                branch(0, 2, true, 3),
            ],
            vec![
                branch(1, 0, true, 4),
                branch(1, 1, true, 1),
                branch(1, 2, true, 5),
                branch(1, 3, true, 0xffff),
                branch(1, 3, true, 0),
                branch(1, 1, true, 1),
                // Resume.
                branch(1, 4, true, 6),
            ],
            // The playlist comes from a register.
            vec![branch(2, 0, false, 2), branch(2, 0, true, 5)],
            // A play command with no operand.
            vec![{
                let mut command = branch(2, 0, true, 5);
                command[0] &= 0x1f;
                command
            }],
            vec![],
        ];
        let mut budget = 100;
        assert_eq!(
            movie_objects(&movie_object_bytes(&objects, 5), &mut budget).unwrap(),
            [
                DiscMovieObject {
                    playlists: vec![800, 801, 802],
                    ..Default::default()
                },
                DiscMovieObject {
                    titles: vec![1, 0xffff, 0],
                    objects: vec![4, 5],
                    ..Default::default()
                },
                DiscMovieObject {
                    playlists: vec![5],
                    computed_targets: true,
                    ..Default::default()
                },
                DiscMovieObject {
                    computed_targets: true,
                    ..Default::default()
                },
                DiscMovieObject::default(),
            ]
        );
        // One for each distinct target.
        assert_eq!(budget, 100 - 9);
    }

    #[test]
    fn a_movie_object_file_that_is_cut_short_unknown_or_too_large_is_refused() {
        let bytes = movie_object_bytes(&[vec![branch(2, 0, true, 1), branch(2, 0, true, 2)]], 1);
        let mut budget = 100;
        assert_eq!(movie_objects(&bytes, &mut budget).unwrap().len(), 1);
        for length in 0..bytes.len() {
            assert!(
                movie_objects(&bytes[..length], &mut 100).is_err(),
                "{length} bytes"
            );
        }
        // More objects declared than the file holds.
        let declared = movie_object_bytes(&[vec![]], 2);
        assert!(matches!(
            movie_objects(&declared, &mut 100),
            Err(ImageError::Malformed(_))
        ));
        let mut unknown = bytes.clone();
        unknown[..4].copy_from_slice(b"MOBX");
        assert!(matches!(
            movie_objects(&unknown, &mut 100),
            Err(ImageError::Unsupported(_))
        ));
        let mut version = bytes.clone();
        version[4..8].copy_from_slice(b"0400");
        assert!(matches!(
            movie_objects(&version, &mut 100),
            Err(ImageError::Unsupported(_))
        ));
        assert!(matches!(
            movie_objects(&bytes, &mut 1),
            Err(ImageError::Budget)
        ));
        let many: Vec<[u8; 12]> = (0..=MOVIE_OBJECT_TARGETS as u32)
            .map(|playlist| branch(2, 0, true, playlist))
            .collect();
        assert!(matches!(
            movie_objects(&movie_object_bytes(&[many], 1), &mut 100_000),
            Err(ImageError::Unsupported(_))
        ));
    }

    #[test]
    fn an_index_reports_what_each_entry_starts() {
        let hdmv = |movie_object, interactive| DiscIndexEntry {
            movie_object: Some(movie_object),
            java_object: None,
            interactive,
        };
        let bdj = |name: Option<&str>, interactive| DiscIndexEntry {
            movie_object: None,
            java_object: name.map(str::to_owned),
            interactive,
        };
        let entries = [
            movie(0, 0),
            java(b"00001", 3),
            // The access type shares the first byte with the object type.
            {
                let mut entry = movie(7, 0);
                entry[0] |= 0x30;
                entry
            },
            movie(0xffff, 1),
            java(b"00002", 2),
            java(b"0000x", 2),
            [0; 12],
            [0xc0; 12],
        ];
        assert_eq!(
            index(&index_bytes(&entries, 6)).unwrap(),
            DiscIndex {
                first_play: Some(hdmv(0, false)),
                top_menu: Some(bdj(Some("00001"), true)),
                titles: vec![
                    hdmv(7, false),
                    hdmv(0xffff, true),
                    bdj(Some("00002"), false),
                    bdj(None, false),
                    DiscIndexEntry::default(),
                    DiscIndexEntry::default(),
                ],
            }
        );
        let empty = index(&index_bytes(&[[0; 12], [0; 12]], 0)).unwrap();
        assert_eq!(empty, DiscIndex::default());
    }

    #[test]
    fn a_playlist_cut_short_or_lying_about_its_counts_is_refused_without_a_panic() {
        let mut angled = vec![2, 0];
        angled.extend_from_slice(b"00009M2TS\0");
        angled.extend(full_table(0x1100));
        let whole = mpls(
            &[
                item("00001", 0x10, &angled),
                item("00002", 0, &full_table(0x1101)),
            ],
            &[subpath(5, &[sub_item(&["00003", "00004"])])],
        );
        assert!(playlist(&whole, "1".into()).is_ok());
        for cut in 0..whole.len() {
            assert!(playlist(&whole[..cut], "1".into()).is_err(), "cut at {cut}");
        }
        // The list's play item and subpath counts at their largest, over a
        // list that holds one item.
        let one = mpls(&[item("00001", 0, &[])], &[]);
        for (at, count) in [(46, 2_u16), (46, 4096), (46, u16::MAX), (48, u16::MAX)] {
            let mut lying = one.clone();
            lying[at..at + 2].copy_from_slice(&count.to_be_bytes());
            assert!(playlist(&lying, "1".into()).is_err(), "{at} = {count}");
        }
        // Every stream table count at its largest, over an empty table.
        let full = mpls(&[item("00001", 0, &table([0xff; 7], &[]))], &[]);
        assert!(playlist(&full, "1".into()).is_err());
        // Section addresses and lengths past the end of the file.
        for at in [8, 12, 16] {
            let mut far = one.clone();
            far[at..at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
            // A far mark or extension address fails or leaves the playlist
            // without what it points to; it never panics.
            let _ = playlist(&far, "1".into());
        }
        let mut long = one.clone();
        long[40..44].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(playlist(&long, "1".into()).is_err());
    }

    #[test]
    fn an_index_that_is_cut_short_or_unknown_is_refused() {
        let whole = index_bytes(&[movie(0, 0), movie(1, 0), movie(2, 0)], 1);
        assert!(index(&whole).is_ok());
        for cut in 0..whole.len() {
            assert!(index(&whole[..cut]).is_err(), "cut at {cut}");
        }
        // More titles counted than the section holds.
        assert!(index(&index_bytes(&[movie(0, 0), movie(1, 0), movie(2, 0)], 2)).is_err());
        assert!(index(&index_bytes(&[movie(0, 0), movie(1, 0)], u16::MAX)).is_err());
        let mut other = whole.clone();
        other[..4].copy_from_slice(b"MOBJ");
        assert!(index(&other).is_err());
        other = whole;
        other[4..8].copy_from_slice(b"0400");
        assert!(index(&other).is_err());
    }
}
