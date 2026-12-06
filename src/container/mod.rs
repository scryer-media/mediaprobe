//! One parser per container format. Each reads through a bounded
//! [`MediaSource`](crate::source::MediaSource) and returns a
//! [`RawContainer`](crate::raw::RawContainer).

pub(crate) mod asf;
pub(crate) mod audio_only;
pub(crate) mod avi;
pub(crate) mod dv;
pub(crate) mod elementary;
pub(crate) mod flv;
pub(crate) mod mkv;
pub(crate) mod mp4;
pub(crate) mod ogg;
pub(crate) mod ps;
pub(crate) mod realmedia;
pub(crate) mod ts;

#[cfg(test)]
mod read_budget_tests;
#[cfg(test)]
mod truncation_tests;

/// Tracks a container parser reports at most. Real files carry a few dozen;
/// a header that declares more is cut here, with the probe marked
/// incomplete, so a small header cannot make the probe build and enrich
/// hundreds of thousands of tracks.
pub(crate) const MAX_TRACKS: usize = 4096;

/// The [`CONTAINER_TRUNCATED`](crate::warning::CONTAINER_TRUNCATED) warning
/// for a structure starting at `start` that declares the file reaches
/// `declared_end`, or `None` when the file is at least that long. Trailing
/// bytes past a declared end are not truncation.
pub(crate) fn truncation_warning(
    structure: crate::ExtentStructure,
    start: Option<u64>,
    declared_end: u64,
    file_length: u64,
) -> Option<crate::ProbeWarning> {
    let extent = crate::DeclaredExtent {
        structure,
        declared_end,
        file_length,
    };
    (declared_end > file_length).then(|| crate::ProbeWarning {
        code: crate::warning::CONTAINER_TRUNCATED.into(),
        message: format!(
            "The container declares content {} bytes past the end of the file",
            extent.missing_bytes()
        ),
        offset: start,
        declared_extent: Some(extent),
        ..Default::default()
    })
}
