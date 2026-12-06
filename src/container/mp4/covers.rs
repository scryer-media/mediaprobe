//! Cover pictures stored as iTunes-style `covr` metadata items.

use super::boxes::{for_each_mp4_box, read_box_header_from_bytes};
use crate::Attachment;

/// The most cover pictures one file reports.
pub(super) const MAX_COVERS: usize = 64;

/// Where a run of the metadata buffer was copied from: its start in the
/// buffer and its start in the file. Runs are in buffer order.
pub(super) type Segment = (usize, u64);

/// The cover pictures in `moov/udta/meta/ilst/covr` and `moov/meta/ilst/covr`,
/// each `data` box being one picture, located by its offset in the file. The
/// picture bytes are not copied. Returns the covers and whether more than
/// [`MAX_COVERS`] were present.
pub(super) fn covers(metadata: &[u8], segments: &[Segment]) -> (Vec<Attachment>, bool) {
    let mut found = Vec::new();
    let mut truncated = false;
    let base = metadata.as_ptr() as usize;
    let mut ilst = |items: &[u8]| {
        for_each_mp4_box(items, |item, payload| {
            if &item.name != b"covr" {
                return;
            }
            for_each_mp4_box(payload, |value, data| {
                if &value.name != b"data" || data.len() < 8 {
                    return;
                }
                if found.len() == MAX_COVERS {
                    truncated = true;
                    return;
                }
                // A type indicator (a zero byte, then the well-known type),
                // a locale, then the picture.
                let picture = &data[8..];
                let at = picture.as_ptr() as usize - base;
                found.push(Attachment {
                    id: found.len().to_string(),
                    name: None,
                    media_type: media_type(data[0], &data[1..4], picture).map(str::to_owned),
                    size_bytes: picture.len() as u64,
                    data_offset: file_offset(segments, at),
                });
            });
        });
    };
    let mut meta = |payload: &[u8]| {
        // `meta` is a full box in iTunes files and a plain container in
        // some QuickTime files: take the children where an `ilst` is found.
        let children = [payload.get(4..), Some(payload)]
            .into_iter()
            .flatten()
            .find(|children| {
                read_box_header_from_bytes(children).is_some_and(|header| {
                    header.size >= header.header_size as u64 && header.size <= children.len() as u64
                })
            });
        if let Some(children) = children {
            for_each_mp4_box(children, |child, items| {
                if &child.name == b"ilst" {
                    ilst(items);
                }
            });
        }
    };
    for_each_mp4_box(metadata, |top, moov| {
        if &top.name != b"moov" {
            return;
        }
        for_each_mp4_box(moov, |child, payload| match &child.name {
            b"meta" => meta(payload),
            b"udta" => for_each_mp4_box(payload, |grandchild, payload| {
                if &grandchild.name == b"meta" {
                    meta(payload);
                }
            }),
            _ => {}
        });
    });
    (found, truncated)
}

/// The media type a `data` box's well-known type names, else the one the
/// picture's first bytes show.
fn media_type(set: u8, kind: &[u8], picture: &[u8]) -> Option<&'static str> {
    let named = match (set, kind) {
        (0, [0, 0, 13]) => Some("image/jpeg"),
        (0, [0, 0, 14]) => Some("image/png"),
        (0, [0, 0, 27]) => Some("image/bmp"),
        _ => None,
    };
    named.or_else(|| {
        if picture.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some("image/jpeg")
        } else if picture.starts_with(b"\x89PNG") {
            Some("image/png")
        } else if picture.starts_with(b"BM") {
            Some("image/bmp")
        } else {
            None
        }
    })
}

/// The file offset of a position in the metadata buffer.
fn file_offset(segments: &[Segment], at: usize) -> Option<u64> {
    let index = segments
        .partition_point(|(start, _)| *start <= at)
        .checked_sub(1)?;
    let (start, file_start) = segments[index];
    file_start.checked_add((at - start) as u64)
}
