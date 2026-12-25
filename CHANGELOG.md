# Changelog

All notable changes to this project are documented in this file. Each heading
is a released version.

## 0.6.0 - 2026-12-24

- Breaking: `DiscTitle` gains `dvd_entry_guards`. Code that builds the struct
  with a literal must set the new field or end the literal with
  `..Default::default()`.
- A DVD title whose pre-commands leave it only when a comparison holds, such
  as a check that the disc's first play has run, is no longer held with
  `dvd_pgc_commands`. Its cells, chapters and duration are listed, and
  `dvd_entry_guards` names each such command as a `DvdEntryGuard`: whether it
  jumps, calls or links, where it leads, the comparison it makes and the cell
  a call resumes at. A title is still held when the command always runs,
  leads back into the title, or stands before a later program chain of the
  title.
- `ANALYSIS_REVISION` is 5, so stored analyses from earlier versions are
  recognized as out of date.

## 0.5.0 - 2026-12-22

- Breaking: `DiscSegment` gains `dvd_cell`, and `DiscTitle` gains
  `subpicture_palette` and `part_of`. Code that builds either struct with a
  literal must set the new fields or end the literal with
  `..Default::default()`.
- `DiscReader` lists and reads the files of an ISO 9660 or UDF disc image or
  device through one seekable reader. It builds the inventory once,
  `files` yields each path with its length, `read_at` reads a file's bytes
  on request, and `volume_label` gives the volume's label. Give `open` the
  medium's capacity, since a device's file length can be zero; zero asks the
  reader for its length. The inventory is bounded to 256 MiB of metadata
  and 262,144 reads and seeks (`io::ErrorKind::FileTooLarge`).
- New feature `disc-reader` builds `DiscReader` alone, without the parser
  and with no added dependency. `probe` includes it.
- `read_disc_menu` reads the HDMV menu of a Blu-ray folder as a `DiscMenu`:
  its pages, each button's place, its normal and selected images (palette
  and decoded index bytes), and the `MenuTarget`s its commands lead to.
  Commands are followed through the movie objects, not run; a register a
  button sets is carried into the objects it jumps to, and a target that
  depends on any other value is marked `computed`. A disc whose index runs
  a Java object reports `java`, one without a menu `none`, and malformed,
  encrypted or oversized input `unreadable`. A read is bounded to 512 MiB,
  256 pages, 512 buttons a page, 4096 by 4096 pixels an image and 64 MiB
  held for one menu. Only the clips a playlist's stream tables say carry
  menu graphics are read, so a menu can be read before a title's own clips
  are there. A title's pop-up menu is listed too, its pages marked
  `pop_up`. Available with `probe`.
- `read_disc_menu` and `read_disc_menu_in` read a DVD's menus too: each menu
  program chain whose first cell shows a highlight is a page, with its
  buttons' places, highlight colours and the `MenuTarget`s their commands
  lead to, the first complete subpicture unit and the chain's palette, and
  the language unit of the caller's menu language when a domain has one. A
  link to a chain without cells leads where its pre-commands lead. The
  64 MiB a menu may hold covers a DVD's chains as well, and the buttons of
  one menu take at most 1,048,576 command steps between them.
- DVD titles are no longer held for commands that leave their cells as
  authored; DVD program streams are read past navigation packets, sampled
  from a title's first cell, and report cell sectors and the subpicture
  palette.

## 0.4.1 - 2026-12-18

- `packets` reads the sample index of an MP4 or QuickTime file and yields
  one `Packet` per sample in file order: its stream, decode and
  presentation timestamps, duration, key flag and where its bytes are.
  Payloads are read on request with `Packets::read_data`. It is held to the
  limits in `PacketOptions`, which bound memory, not to the probe's read
  budget. Edit lists are reported with each `PacketStream` and are not
  applied.
- `PacketIndex` builds the same packets from `ftyp` and `moov` bytes already
  in hand, with no source to read.
- `PacketPush` takes the file's bytes as they are fed and hands each
  packet's bytes on through `PushEvent`, forward only. It also reads a
  fragmented movie, each `moof` in memory within the same limit.
- Failures are `PacketError`, with stable reason codes in `packet_errors`.
  Content that is not MP4 or QuickTime is refused with
  `PACKETS_UNSUPPORTED_FORMAT`.

## 0.4.0 - 2026-12-15

- **Breaking:** `StreamMetadata` has two new public fields, `picture_scan`
  and `object_audio`, so code that builds it with a struct literal must set
  them or end it with `..Default::default()`.
- `StreamMetadata::picture_scan` (`PictureScan`) counts how the coded
  pictures the probe already reads from an H.264, HEVC or MPEG-1/2 video
  track are scanned: pictures read, progressive, interlaced, and
  `undecided()`, with the first stated field order. H.264 is read from each
  picture's slice header and picture timing SEI as FFmpeg's decoder flags a
  frame interlaced, except that a field picture is always interlaced and a
  two-field frame with no `ct_type` and no adaptive frame/field macroblocks
  is undecided until a repeated field shows pulldown. HEVC is read from
  picture timing SEI and the sequence's field and source flags; MPEG-2 from
  each picture coding extension, so soft telecine is progressive.
- `field_order` for those codecs follows the pictures when they settle it:
  `progressive` when every picture read is progressive, the interlaced order
  when some are interlaced and none progressive. Otherwise it stays what
  the sequence header or container declares. An H.264 sequence that allows
  field coding (`frame_mbs_only_flag` 0) but codes progressive frames now
  reads `progressive`.
- A disc title's `field_order` and `picture_scan` are merged over its
  clips; clips that differ only in them no longer mark the title as
  changing format.
- `StreamMetadata::object_audio` (`ObjectAudio`) types the object-based
  audio the payload parsers find: `DolbyAtmos` for E-AC-3 with joint object
  coding and TrueHD with Atmos, `DtsX` for DTS:X and IMAX Enhanced DTS:X.
  `None` when none was found or the payload was not read.

## 0.3.0 - 2026-12-15

- **Breaking:** `DiscTitle` and `DiscMetadata` have new public fields, so
  code that builds either with a struct literal must set them.
- `DiscMetadata::clips` (`DiscClip`, `DiscClipProgram`, `DiscClipStream`)
  reports, once per disc, the streams each Blu-ray clip a title plays
  declares in its clip information: for each program, the source packet it
  starts at and each stream's packet id, coding type and codec. A clip is
  found by its path, which equals `DiscSegment::path`. A clip that is
  missing, or whose clip information is missing or cannot be read, is not
  listed.
- `DiscTitle::extension_data` (`DiscExtensionEntry`) lists the `id1` and
  `id2` of each entry in a Blu-ray playlist's extension data, known or not.
  What an entry holds is not read. Extension data that runs past its bounds
  lists nothing and sets `DiscTitle::extension_data_unreadable`; the
  playlist itself still reads.
- `DiscSegment::sequence_id` is documented as the play item's system time
  clock id on Blu-ray.
- `DiscPlayItem` reports each Blu-ray play item's raw IN and OUT times in
  45 kHz ticks (`in_time_45k`, `out_time_45k`) and, where the clip
  information establishes it, the bytes of the clip it plays
  (`byte_offset`, `byte_length`, whole 192-byte source packets from access
  point to access point), the clip program they start in (`program`) and
  whether they run into a later one (`crosses_programs`). Where no range is
  established these are `None`.
- `DiscClipStream` reports the raw format and rate codes of audio and of
  MPEG-1, MPEG-2, H.264 and VC-1 video (`format_code`, `rate_code`), and
  for audio the channels and sampling rate those codes name (`channels`,
  `sample_rate`).
- `DiscClip::pmt_order` lists the packet ids in the order the clip's
  program map table lists them, read from the bytes title inspection
  already reads. It is empty for a clip no inspected title plays.
- Blu-ray playlists with the same clips and times are aliases of one title
  (`DiscTitle::aliases`) only when they also have the same joins, stream
  tables, subpaths, angle count, chapters and extension data. A playlist
  that offers other audio, subtitles or subpaths over the same timeline is
  now its own title, with its own stream table.

## 0.2.4 - 2026-12-09

- `DiscMetadata::movie_objects` (`DiscMovieObject`) reports what each object
  in a Blu-ray `MovieObject.bdmv` can start: the playlists its play commands
  name, the index titles and movie objects its jump and call commands name,
  and whether any such command takes its target from a register. The
  commands are read, not run. The list is empty when the file is missing or
  cannot be read.

## 0.2.3 - 2026-12-08

- A Blu-ray title reports how its playlist plays each clip:
  `DiscTitle::play_items` (`DiscPlayItem`) holds each item's connection
  condition and stream table, `DiscTitle::stream_tables` (`DiscStreamTable`,
  `DiscTableStream`) the video, audio, subtitle and menu streams the playlist
  offers with their packet ids, codecs and languages, and
  `DiscTitle::subpaths` (`DiscSubpath`) the paths played beside the main
  clips. A playlist whose stream table or subpaths overrun their bounds is
  malformed.
- `DiscMetadata::index` (`DiscIndex`, `DiscIndexEntry`) reports what
  `index.bdmv` starts first, its top menu and its numbered titles: the movie
  or Java object each runs and whether it is marked interactive. It is `None`
  when the index is missing or cannot be read.

## 0.2.2 - 2026-12-08

- `probe_disc_folder` probes a disc stored as a folder of files (a `BDMV` or
  `VIDEO_TS` tree) through a caller-supplied `DiscFolder`, which lists
  directories (`DiscFolderEntry`) and reads files by offset. The result is
  what `probe_disc` returns for an image of the same disc, with
  `container_format` `disc_folder` and `filesystem` `folder`. Only the disc's
  own directories are listed, names are matched in any letter case, and a
  file is read only when a title needs it.
- Requires `serde_json` 1.0.157 and `serde` 1.0.230.

## 0.2.1 - 2026-12-06

- A file shorter than its container declares raises a `container_truncated`
  warning. `ProbeWarning::declared_extent` (`DeclaredExtent`) names the
  structure (`ExtentStructure`), its declared end and the file length.
  Matroska checks a known-size Segment and its SeekHead targets; MP4 checks
  top-level boxes after `moov` and the self-contained sample tables; AVI
  checks the RIFF size, `movi` and `idx1`. The probe's status is unchanged,
  and an MP4 or AVI file cut short after its headers is now probed instead
  of failing as malformed.

## 0.2.0 - 2026-12-05

- MPEG-TS: SCTE 35 splice data, ID3 and other data streams are no longer
  reported as audio or video. The Blu-ray stream types `0x82`-`0x86`, `0xA1`
  and `0xA2` (DTS, TrueHD, E-AC-3) name their codec only on a Blu-ray
  (`HDMV`) program; elsewhere such a stream is kept only when the payload
  probe finds a frame of that codec, and a private or unregistered stream
  that the probe cannot identify is left out. TrueHD streams report their
  channels and sample rate from the major sync. Registration descriptors
  (`HEVC`, `VC-1`, `AC-3`, `EAC3`, `DTS1`-`DTS3`, `Opus`, `BSSD`) identify
  stream types that do not name a codec. Blu-ray LPCM and SMPTE 302M
  (`Codec::S302m`, new) streams report their channels, sample rate and
  sample size from the PES header.
- Tracks left out of `streams` are listed as `stream_not_reported` warnings,
  and MP4 chapter text tracks as `chapter_text_stream_not_reported`.
  `ProbeWarning` gains `container_index` and `container_track_type`
  (`ContainerTrackType`: the Matroska TrackType, MP4 handler or TS
  stream_type).
- `StreamMetadata` gains `container_index`, the track's position among all
  of the container's tracks in file order (Matroska, MP4/QuickTime and TS),
  and `id_source` (`StreamIdSource`), which tells a container id from a
  positional one. An MP4 track without a usable id now takes its `track_ID`.
- The selected video skips cover art in Motion JPEG, PNG and GIF when the
  file has other video, and prefers a known video codec over an unidentified
  one. Matroska and MP4 deep probes and durations follow the same choice.
  GIF is a recognised video codec.
- `HdrCapabilities::hdr10plus_examined` says whether the stream's frames were
  read for HDR10+ metadata, so an absent `hdr10plus` can be told from one
  that was never looked for.
- `caption::CEA_608` and `caption::CEA_708` name the values of
  `CaptionService::standard`.
- MP4/QuickTime cover pictures (`covr` items in `moov/udta/meta/ilst` or
  `moov/meta/ilst`) are reported as `attachments`, at most 64, each with
  its size, media type (JPEG, PNG or BMP) and position in the file.
  `Attachment` gains `data_offset`, which Matroska attachments also fill.
- QuickTime closed caption tracks (`c608`, `c708`) report their codec:
  `Codec::Eia608` (`eia_608`) and `Codec::Eia708` (`eia_708`), both new.
- Matroska video reports `rotation_degrees` from a rectangular Projection's
  ProjectionPoseRoll, in the same sense and range as the MP4 track matrix.
  The `rotation_degrees` documentation now states that sense:
  counter-clockwise, in [-180, 180).
- MPEG-TS Opus streams report their channel count from the Opus audio
  descriptor (DVB extension descriptor `0x80`, channel_config_code 0 to 8),
  and a sample rate of 48 kHz.
- `ANALYSIS_REVISION` is 4, so stored analyses from earlier versions are
  refreshed.

## 0.1.0 - 2026-11-24

- Adds the parser: `probe`, `probe_path`, `probe_source` and `probe_disc`
  read the container, streams, codecs, HDR and Dolby Vision signalling,
  languages, chapters, attachments and tags of MKV/WebM, MP4/MOV, MPEG-TS and
  M2TS, MPEG program streams, AVI, ASF/WMV, Ogg, FLV, RealMedia, DV and
  elementary streams, and the titles of DVD and Blu-ray images, within a
  byte and I/O budget set by `ProbeOptions`.
- Adds `diagnostics::diagnose_file`, a structural diagnosis of one file.
- The result types serialize with serde. With `default-features = false`
  the crate is the result types alone, without the parser.
- Not yet published to crates.io.

## 0.0.1 - 2026-11-24

- Reserves the crate name. There is no API yet.
