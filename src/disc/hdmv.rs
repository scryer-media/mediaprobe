//! Blu-ray HDMV navigation commands: decoding them, and following a menu
//! button's commands to what they start, without running the disc.
//!
//! Following is a bounded walk over every path the commands can take. Values
//! a command sets from constants are carried in registers along each path,
//! so a comparison of a register the button set is decided; a comparison of
//! anything else takes both branches, and a target that depends on such a
//! value is reported as computed.
//!
//! The walk follows what libbluray's `hdmv_vm.c` does. A jump or call to a
//! numbered index title goes on in that title's movie object, the general
//! purpose registers kept, since a jump keeps them. A movie object's play
//! command suspends the object until the playlist ends, and the object then
//! goes on with its next command (`_suspend_for_play_pl`,
//! `_resume_from_play_pl`); so the walk goes on past it too, and the
//! playlists one path plays one after another are reported as a run. What
//! the path does after it has played something other than a playlist (a
//! jump to a menu, a computed jump) ends the run and is not a target.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};

use crate::{MenuTarget, MenuTargetKind};

/// One twelve-byte navigation command, its fields as the specification
/// lays them out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Command {
    pub operands: u8,
    pub group: u8,
    pub sub_group: u8,
    /// Whether the destination operand is a value rather than a register.
    pub immediate_destination: bool,
    /// Whether the source operand is a value rather than a register.
    pub immediate_source: bool,
    pub branch: u8,
    pub compare: u8,
    pub set: u8,
    pub destination: u32,
    pub source: u32,
}

impl Command {
    pub(super) fn decode(bytes: &[u8; 12]) -> Self {
        Self {
            operands: bytes[0] >> 5,
            group: bytes[0] >> 3 & 0x03,
            sub_group: bytes[0] & 0x07,
            immediate_destination: bytes[1] & 0x80 != 0,
            immediate_source: bytes[1] & 0x40 != 0,
            branch: bytes[1] & 0x0f,
            compare: bytes[2] & 0x0f,
            set: bytes[3] & 0x1f,
            destination: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            source: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        }
    }
}

const GROUP_BRANCH: u8 = 0;
const GROUP_COMPARE: u8 = 1;
const GROUP_SET: u8 = 2;

const BRANCH_GOTO: u8 = 0;
const BRANCH_JUMP: u8 = 1;
const BRANCH_PLAY: u8 = 2;

const GOTO_GOTO: u8 = 1;
const GOTO_BREAK: u8 = 2;

const JUMP_OBJECT: u8 = 0;
const JUMP_TITLE: u8 = 1;
const CALL_OBJECT: u8 = 2;
const CALL_TITLE: u8 = 3;
const RESUME: u8 = 4;

const PLAY_PLAYLIST: u8 = 0;
const PLAY_PLAYLIST_AT_ITEM: u8 = 1;
const PLAY_PLAYLIST_AT_MARK: u8 = 2;
const TERMINATE_PLAYLIST: u8 = 3;
const LINK_ITEM: u8 = 4;
const LINK_MARK: u8 = 5;

const SET_SET: u8 = 0;
const SET_SYSTEM: u8 = 1;

const SYSTEM_SET_STREAM: u8 = 0x01;
const SYSTEM_SET_BUTTON_PAGE: u8 = 0x03;

/// A register operand names a player status register.
const PLAYER_REGISTER: u32 = 0x8000_0000;
/// General purpose registers a disc has.
const GENERAL_REGISTERS: u32 = 4096;

/// Steps one button's walk may take across all its paths.
const STEP_LIMIT: usize = 4096;
/// Paths one button's walk may hold open at once.
const OPEN_PATH_LIMIT: usize = 256;
/// Registers one path holds a known value for; a register set past them
/// stays unknown, so a path's state, and a step's cost, stay small.
const REGISTER_LIMIT: usize = 64;
/// Steps every button of one menu may take between them, in one pass over
/// its buttons.
pub(super) const MENU_STEP_LIMIT: usize = 1 << 20;
/// Targets one button reports.
pub(super) const TARGET_LIMIT: usize = 64;
/// Playlists one run reports.
const RUN_LIMIT: u16 = 32;

/// What a button's commands run in: the disc's movie objects and what its
/// index offers.
#[derive(Clone, Copy)]
pub(super) struct Disc<'a> {
    /// Each movie object's commands, by object number.
    pub objects: &'a [Vec<Command>],
    /// Numbered titles in the index.
    pub titles: u32,
    /// The movie object of each numbered index title, from title 1; `None`
    /// for a title that runs no movie object.
    pub title_objects: &'a [Option<usize>],
    /// The playlists known to be menus: those whose pages are always on
    /// show, not a title's pop-up menu.
    pub menus: &'a BTreeSet<u32>,
    pub top_menu: bool,
    pub first_play: bool,
    /// Steps the buttons still to be followed may take, from
    /// [`MENU_STEP_LIMIT`]; a button walked once they are spent is cut
    /// short as one past [`STEP_LIMIT`] is.
    pub steps: &'a Cell<usize>,
}

impl Disc<'_> {
    /// Whether a jump to title `title` is one the player would take.
    fn title_valid(&self, title: u32) -> bool {
        match title {
            0 => self.top_menu,
            0xffff => self.first_play,
            _ => title <= self.titles,
        }
    }

    /// The movie object a jump to numbered index title `title` goes on in.
    /// The top menu and first play are menus, not followed.
    fn title_object(&self, title: u32) -> Option<usize> {
        let at = usize::try_from(title.checked_sub(1)?).ok()?;
        self.title_objects
            .get(at)
            .copied()
            .flatten()
            .filter(|object| *object < self.objects.len())
    }
}

/// Which commands a path is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Code {
    Button,
    Object(usize),
}

/// One path through the commands.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Path {
    code: Code,
    pc: usize,
    /// General purpose registers holding a known value, by register.
    registers: Vec<(u32, u32)>,
    audio: Option<u16>,
    subtitle: Option<u16>,
    /// Whether the path took a branch it could not decide.
    computed: bool,
    /// The index title the path last jumped or called into.
    title: Option<u32>,
    /// The playlists the path has played so far, in order.
    plays: Vec<Found>,
    /// The one target the path started, when it ended on something other
    /// than a playlist.
    started: Option<Found>,
}

impl Path {
    fn register(&self, register: u32) -> Option<u32> {
        self.registers
            .binary_search_by_key(&register, |(name, _)| *name)
            .ok()
            .map(|at| self.registers[at].1)
    }

    /// Stores `value` in a general purpose register; an unknown value
    /// forgets what the register held. Player registers cannot be written.
    fn store(&mut self, register: u32, value: Option<u32>) {
        if register >= GENERAL_REGISTERS {
            return;
        }
        match (
            self.registers
                .binary_search_by_key(&register, |(name, _)| *name),
            value,
        ) {
            (Ok(at), Some(value)) => self.registers[at].1 = value,
            (Ok(at), None) => {
                self.registers.remove(at);
            }
            (Err(at), Some(value)) if self.registers.len() < REGISTER_LIMIT => {
                self.registers.insert(at, (register, value));
            }
            (Err(_), Some(_)) => {}
            (Err(_), None) => {}
        }
    }

    /// An operand's value: stated in the command, or read from a register.
    /// Player registers are not known.
    fn operand(&self, immediate: bool, value: u32) -> Option<u32> {
        if immediate {
            return Some(value);
        }
        if value & PLAYER_REGISTER != 0 || value >= GENERAL_REGISTERS {
            return None;
        }
        self.register(value)
    }

    fn target(&self, kind: MenuTargetKind, number: Option<u32>) -> MenuTarget {
        MenuTarget {
            kind,
            number,
            audio: self.audio,
            subtitle: self.subtitle,
            computed: self.computed || number.is_none(),
            title: self.title,
            ..MenuTarget::default()
        }
    }

    /// Notes a target the path starts, unless it already played something:
    /// what follows a playlist is not what the button starts. The path ends
    /// there.
    fn start(&mut self, target: MenuTarget) {
        if self.plays.is_empty() && self.started.is_none() {
            let known = target.number.is_some();
            self.started = Some(Found { target, known });
        }
    }

    /// Notes that the path plays `target`, whose own values are `known`; a
    /// repeat of the playlist it just played is the same playback.
    fn play(&mut self, target: MenuTarget, known: bool) {
        let same =
            |last: &Found| last.target.kind == target.kind && last.target.number == target.number;
        if !self.plays.last().is_some_and(same) && self.plays.len() < usize::from(RUN_LIMIT) {
            self.plays.push(Found { target, known });
        }
    }

    /// What the path ended with: its playlists, numbered in their run when
    /// there is more than one, or the one target it started.
    fn outcome(&mut self) -> Vec<Found> {
        let plays = std::mem::take(&mut self.plays);
        if plays.is_empty() {
            return self.started.take().into_iter().collect();
        }
        let run = plays.len() > 1;
        plays
            .into_iter()
            .enumerate()
            .map(|(at, found)| Found {
                target: MenuTarget {
                    sequence: run.then_some(at as u16),
                    ..found.target
                },
                ..found
            })
            .collect()
    }
}

/// A target one path reaches, and whether its own values (its number, the
/// mark it starts at) are known whatever branch led to it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Found {
    target: MenuTarget,
    known: bool,
}

/// Adds `target` once, within [`TARGET_LIMIT`].
fn add(targets: &mut Vec<MenuTarget>, target: MenuTarget) {
    if targets.len() < TARGET_LIMIT && !targets.contains(&target) {
        targets.push(target);
    }
}

/// The targets of every path. When every path ends with the same targets,
/// the branches the walk could not decide do not change where the button
/// leads, so those targets are not computed for them; the streams the paths
/// select are kept only when they agree too.
fn agreed(outcomes: Vec<Vec<Found>>, cut: bool) -> Vec<MenuTarget> {
    let place = |found: &Found| MenuTarget {
        computed: false,
        audio: None,
        subtitle: None,
        ..found.target
    };
    let same = !cut
        && outcomes.windows(2).all(|pair| {
            pair[0].len() == pair[1].len()
                && pair[0].iter().map(place).eq(pair[1].iter().map(place))
        });
    let mut targets = Vec::new();
    if same && let Some(first) = outcomes.first() {
        for (at, found) in first.iter().enumerate() {
            let streams = |pick: fn(&MenuTarget) -> Option<u16>| {
                let value = pick(&found.target);
                outcomes
                    .iter()
                    .all(|outcome| pick(&outcome[at].target) == value)
                    .then_some(value)
                    .flatten()
            };
            add(
                &mut targets,
                MenuTarget {
                    computed: !found.known,
                    audio: streams(|target| target.audio),
                    subtitle: streams(|target| target.subtitle),
                    ..found.target
                },
            );
        }
        return targets;
    }
    for found in outcomes.into_iter().flatten() {
        add(&mut targets, found.target);
    }
    targets
}

/// The two operand values a command uses; an operand the command does not
/// have reads as zero.
fn operands(path: &Path, command: &Command) -> (Option<u32>, Option<u32>) {
    let destination = if command.operands > 0 {
        path.operand(command.immediate_destination, command.destination)
    } else {
        Some(0)
    };
    let source = if command.operands > 1 {
        path.operand(command.immediate_source, command.source)
    } else {
        Some(0)
    };
    (destination, source)
}

/// What a set command computes from its destination and source values; for
/// a swap, also the source's new value.
fn arithmetic(operation: u8, destination: u32, source: u32) -> Option<u32> {
    Some(match operation {
        0x01 => source,
        0x03 => destination.saturating_add(source),
        0x04 => destination.saturating_sub(source),
        0x05 => destination.saturating_mul(source),
        0x06 => destination.checked_div(source).unwrap_or(u32::MAX),
        0x07 => destination.checked_rem(source).unwrap_or(u32::MAX),
        0x09 => destination & source,
        0x0a => destination | source,
        0x0b => destination ^ source,
        0x0c if source < 32 => destination | 1 << source,
        0x0d if source < 32 => destination & !(1 << source),
        0x0c | 0x0d => destination,
        0x0e => destination.checked_shl(source).unwrap_or(0),
        0x0f => destination.checked_shr(source).unwrap_or(0),
        // A random number, or an operation the specification does not define.
        _ => return None,
    })
}

/// Whether a comparison holds.
fn compare(operation: u8, destination: u32, source: u32) -> Option<bool> {
    Some(match operation {
        0x01 => source & !destination == 0,
        0x02 => destination == source,
        0x03 => destination != source,
        0x04 => destination >= source,
        0x05 => destination > source,
        0x06 => destination <= source,
        0x07 => destination < source,
        _ => return None,
    })
}

/// A set-stream operand read from registers: the low twelve bits of each
/// half come from the register that half names, and the flag bits stay as
/// the command states them. `None` for a half whose register is not known.
fn stream_operand(path: &Path, immediate: bool, value: u32) -> (Option<u32>, Option<u32>) {
    if immediate {
        return (Some(value >> 16 & 0x0fff), Some(value & 0x0fff));
    }
    (
        path.register(value >> 16 & 0x0fff).map(|v| v & 0x0fff),
        path.register(value & 0x0fff).map(|v| v & 0x0fff),
    )
}

/// What one button's commands can start, in the order the walk finds them,
/// with repeats left out. A movie object or numbered title a button jumps to
/// or calls is followed, not reported, unless its number is not known; the
/// playlists it then plays are what the button leads to, a run of them
/// numbered in order and ending where it comes back to a menu's playlist.
/// Branches the walk cannot decide are followed both ways; when they all
/// end the same, the button leads there for certain.
pub(super) fn button_targets(commands: &[Command], disc: &Disc<'_>) -> Vec<MenuTarget> {
    let mut outcomes: Vec<Vec<Found>> = Vec::new();
    // Each state walked, and the path that walked it.
    let mut seen = HashMap::new();
    let mut paths = 0usize;
    let mut open = vec![Path {
        code: Code::Button,
        pc: 0,
        registers: Vec::new(),
        audio: None,
        subtitle: None,
        computed: false,
        title: None,
        plays: Vec::new(),
        started: None,
    }];
    let mut steps = 0;
    while let Some(mut path) = open.pop() {
        paths += 1;
        let mut repeated = false;
        loop {
            steps += 1;
            let spent = disc.steps.get() == 0;
            disc.steps.set(disc.steps.get().saturating_sub(1));
            if steps > STEP_LIMIT || spent || outcomes.len() >= TARGET_LIMIT {
                // What is left is not followed; say so once. A run cut short
                // is not known to end where it was cut.
                let mut outcome = path.outcome();
                for found in &mut outcome {
                    found.target.computed = true;
                }
                outcomes.push(outcome);
                let mut targets = agreed(outcomes, true);
                add(
                    &mut targets,
                    MenuTarget {
                        kind: MenuTargetKind::Object,
                        computed: true,
                        ..Default::default()
                    },
                );
                return targets;
            }
            if let Some(walker) = seen.get(&path) {
                // The same state was walked before. On this path it is a
                // loop, which ends the path here; on another, what follows
                // is that path's.
                repeated = *walker != paths;
                break;
            }
            seen.insert(path.clone(), paths);
            let code = match path.code {
                Code::Button => commands,
                Code::Object(object) => &disc.objects[object],
            };
            let Some(command) = code.get(path.pc) else {
                break;
            };
            let button = path.code == Code::Button;
            let (destination, source) = operands(&path, command);
            path.pc += 1;
            match (command.group, command.sub_group) {
                (GROUP_BRANCH, BRANCH_GOTO) => match command.branch {
                    GOTO_GOTO => match destination {
                        Some(to) => path.pc = to as usize,
                        None => break,
                    },
                    GOTO_BREAK => break,
                    _ => {}
                },
                (GROUP_BRANCH, BRANCH_JUMP) => match command.branch {
                    JUMP_OBJECT | CALL_OBJECT => match destination {
                        Some(object) if (object as usize) < disc.objects.len() => {
                            path.code = Code::Object(object as usize);
                            path.pc = 0;
                        }
                        // The player refuses the jump and goes on.
                        Some(_) => {}
                        None => {
                            path.start(path.target(MenuTargetKind::Object, None));
                            break;
                        }
                    },
                    JUMP_TITLE | CALL_TITLE => match destination {
                        Some(title) if disc.title_valid(title) => {
                            if let Some(object) = disc.title_object(title) {
                                path.title = Some(title);
                                path.code = Code::Object(object);
                                path.pc = 0;
                                continue;
                            }
                            path.start(path.target(MenuTargetKind::Title, Some(title)));
                            break;
                        }
                        Some(_) => {}
                        None => {
                            path.start(path.target(MenuTargetKind::Title, None));
                            break;
                        }
                    },
                    RESUME => break,
                    _ => {}
                },
                (GROUP_BRANCH, BRANCH_PLAY) => match command.branch {
                    // A button may not change the playlist; the player goes on.
                    PLAY_PLAYLIST | PLAY_PLAYLIST_AT_ITEM | PLAY_PLAYLIST_AT_MARK if !button => {
                        // A mark the commands cannot name leaves where the
                        // playlist starts unknown.
                        let mark = (command.branch == PLAY_PLAYLIST_AT_MARK).then_some(source);
                        // An item, likewise.
                        let item = (command.branch == PLAY_PLAYLIST_AT_ITEM).then_some(source);
                        let target = MenuTarget {
                            mark: mark.flatten(),
                            item: item.flatten(),
                            ..path.target(MenuTargetKind::Playlist, destination)
                        };
                        let known = destination.is_some()
                            && mark.is_none_or(|mark| mark.is_some())
                            && item.is_none_or(|item| item.is_some());
                        let target = MenuTarget {
                            computed: target.computed || !known,
                            ..target
                        };
                        let menu = destination.is_some_and(|number| disc.menus.contains(&number));
                        // A menu's playlist plays until one of its buttons
                        // leads on: what follows it is not this run.
                        if menu && !path.plays.is_empty() {
                            break;
                        }
                        path.play(target, known);
                        // A playlist the path cannot name, or a menu, ends
                        // what it can follow.
                        if destination.is_none() || menu {
                            break;
                        }
                    }
                    // Within the menu's own playlist, or back to the object
                    // that played it: nothing this walk can name.
                    TERMINATE_PLAYLIST | LINK_ITEM | LINK_MARK if button => break,
                    _ => {}
                },
                (GROUP_COMPARE, _) => {
                    let holds = match (destination, source) {
                        (Some(destination), Some(source)) => {
                            compare(command.compare, destination, source)
                        }
                        _ => None,
                    };
                    match holds {
                        Some(true) => {}
                        Some(false) => path.pc += 1,
                        None if compare(command.compare, 0, 0).is_some() => {
                            path.computed = true;
                            if open.len() >= OPEN_PATH_LIMIT {
                                steps = STEP_LIMIT;
                                continue;
                            }
                            let mut skipped = path.clone();
                            skipped.pc += 1;
                            open.push(skipped);
                        }
                        // An undefined comparison: the player goes on.
                        None => {}
                    }
                }
                (GROUP_SET, SET_SET) => {
                    // The destination must be a register.
                    if command.immediate_destination {
                        continue;
                    }
                    if command.set == 0x02 {
                        let (to, from) = (command.destination, command.source);
                        path.store(to, source);
                        if !command.immediate_source {
                            path.store(from, destination);
                        }
                        continue;
                    }
                    let value = match (destination, source) {
                        (_, Some(source)) if command.set == 0x01 => Some(source),
                        (Some(destination), Some(source)) => {
                            arithmetic(command.set, destination, source)
                        }
                        _ => None,
                    };
                    if command.operands > 0 {
                        path.store(command.destination, value);
                    }
                }
                (GROUP_SET, SET_SYSTEM) => match command.set {
                    SYSTEM_SET_STREAM => {
                        let flags = command.destination;
                        let (audio, subtitle) = stream_operand(
                            &path,
                            command.immediate_destination,
                            command.destination,
                        );
                        if flags & 0x8000_0000 != 0 {
                            path.audio = audio.map(|value| value as u16);
                        }
                        if flags & 0x8000 != 0 {
                            path.subtitle = subtitle.map(|value| value as u16);
                        }
                    }
                    SYSTEM_SET_BUTTON_PAGE if button => {
                        // The page is the source's low byte; its top bit
                        // says the page changes.
                        if command.operands > 1 && command.source & 0x8000_0000 != 0 {
                            let page = if command.immediate_source {
                                Some(command.source & 0xff)
                            } else {
                                path.register(command.source & 0x0fff)
                                    .map(|value| value & 0xff)
                            };
                            path.start(path.target(MenuTargetKind::Page, page));
                        }
                        break;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if !repeated {
            outcomes.push(path.outcome());
        }
    }
    agreed(outcomes, false)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A command's twelve bytes.
    pub(crate) fn command(
        operands: u8,
        group: u8,
        sub_group: u8,
        option: u8,
        immediate: (bool, bool),
        destination: u32,
        source: u32,
    ) -> [u8; 12] {
        let mut bytes = [0; 12];
        bytes[0] = operands << 5 | group << 3 | sub_group;
        bytes[1] = u8::from(immediate.0) << 7 | u8::from(immediate.1) << 6;
        match group {
            GROUP_BRANCH => bytes[1] |= option,
            GROUP_COMPARE => bytes[2] = option,
            _ => bytes[3] = option,
        }
        bytes[4..8].copy_from_slice(&destination.to_be_bytes());
        bytes[8..12].copy_from_slice(&source.to_be_bytes());
        bytes
    }

    static NO_MENUS: BTreeSet<u32> = BTreeSet::new();

    fn decoded(bytes: &[[u8; 12]]) -> Vec<Command> {
        bytes.iter().map(Command::decode).collect()
    }

    fn disc(objects: &[Vec<Command>]) -> Disc<'_> {
        Disc {
            objects,
            titles: 4,
            title_objects: &[],
            menus: &NO_MENUS,
            top_menu: true,
            first_play: true,
            steps: Box::leak(Box::new(Cell::new(usize::MAX))),
        }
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
    fn decoding_reads_every_field() {
        let bytes = command(2, GROUP_SET, SET_SET, 0x01, (false, true), 7, 0x1234);
        assert_eq!(
            Command::decode(&bytes),
            Command {
                operands: 2,
                group: GROUP_SET,
                sub_group: SET_SET,
                immediate_destination: false,
                immediate_source: true,
                branch: 0,
                compare: 0,
                set: 0x01,
                destination: 7,
                source: 0x1234,
            }
        );
    }

    #[test]
    fn a_register_the_button_sets_decides_the_objects_branch() {
        // Object 0 plays playlist 10 when register 3 is 1, otherwise 20.
        let objects = vec![decoded(&[
            command(2, GROUP_COMPARE, 0, 0x02, (false, true), 3, 1),
            command(1, GROUP_BRANCH, BRANCH_GOTO, GOTO_GOTO, (true, false), 4, 0),
            command(
                1,
                GROUP_BRANCH,
                BRANCH_PLAY,
                PLAY_PLAYLIST,
                (true, false),
                20,
                0,
            ),
            // The object goes on once the playlist ends: it stops here.
            command(
                0,
                GROUP_BRANCH,
                BRANCH_GOTO,
                GOTO_BREAK,
                (false, false),
                0,
                0,
            ),
            command(
                1,
                GROUP_BRANCH,
                BRANCH_PLAY,
                PLAY_PLAYLIST,
                (true, false),
                10,
                0,
            ),
        ])];
        let button = |value: u32| {
            decoded(&[
                command(2, GROUP_SET, SET_SET, 0x01, (false, true), 3, value),
                command(
                    1,
                    GROUP_BRANCH,
                    BRANCH_JUMP,
                    JUMP_OBJECT,
                    (true, false),
                    0,
                    0,
                ),
            ])
        };
        assert_eq!(
            button_targets(&button(1), &disc(&objects)),
            [playlist(10, false)]
        );
        assert_eq!(
            button_targets(&button(2), &disc(&objects)),
            [playlist(20, false)]
        );
        // Arithmetic on the set value is carried too.
        let added = decoded(&[
            command(2, GROUP_SET, SET_SET, 0x01, (false, true), 3, 5),
            command(2, GROUP_SET, SET_SET, 0x04, (false, true), 3, 4),
            command(
                1,
                GROUP_BRANCH,
                BRANCH_JUMP,
                CALL_OBJECT,
                (true, false),
                0,
                0,
            ),
        ]);
        assert_eq!(
            button_targets(&added, &disc(&objects)),
            [playlist(10, false)]
        );
    }

    #[test]
    fn a_register_nobody_set_leaves_the_target_computed() {
        let objects = vec![decoded(&[
            command(2, GROUP_COMPARE, 0, 0x02, (false, true), 3, 1),
            command(1, GROUP_BRANCH, BRANCH_GOTO, GOTO_GOTO, (true, false), 4, 0),
            command(
                1,
                GROUP_BRANCH,
                BRANCH_PLAY,
                PLAY_PLAYLIST,
                (true, false),
                20,
                0,
            ),
            // The object goes on once the playlist ends: it stops here.
            command(
                0,
                GROUP_BRANCH,
                BRANCH_GOTO,
                GOTO_BREAK,
                (false, false),
                0,
                0,
            ),
            command(
                1,
                GROUP_BRANCH,
                BRANCH_PLAY,
                PLAY_PLAYLIST,
                (true, false),
                10,
                0,
            ),
        ])];
        let jump = decoded(&[command(
            1,
            GROUP_BRANCH,
            BRANCH_JUMP,
            JUMP_OBJECT,
            (true, false),
            0,
            0,
        )]);
        let mut targets = button_targets(&jump, &disc(&objects));
        targets.sort_by_key(|target| target.number);
        assert_eq!(targets, [playlist(10, true), playlist(20, true)]);
        // A playlist taken from an unset register has no number.
        let objects = vec![decoded(&[command(
            1,
            GROUP_BRANCH,
            BRANCH_PLAY,
            PLAY_PLAYLIST,
            (false, false),
            9,
            0,
        )])];
        assert_eq!(
            button_targets(&jump, &disc(&objects)),
            [MenuTarget {
                kind: MenuTargetKind::Playlist,
                computed: true,
                ..Default::default()
            }]
        );
    }

    #[test]
    fn titles_pages_and_streams_are_reported() {
        let button = decoded(&[
            // Audio stream 2, subtitle stream 3.
            command(
                2,
                GROUP_SET,
                SET_SYSTEM,
                SYSTEM_SET_STREAM,
                (true, true),
                0x8002_8003,
                0,
            ),
            command(
                1,
                GROUP_BRANCH,
                BRANCH_JUMP,
                JUMP_TITLE,
                (true, false),
                2,
                0,
            ),
        ]);
        assert_eq!(
            button_targets(&button, &disc(&[])),
            [MenuTarget {
                kind: MenuTargetKind::Title,
                number: Some(2),
                audio: Some(2),
                subtitle: Some(3),
                computed: false,
                ..MenuTarget::default()
            }]
        );
        let page = decoded(&[command(
            2,
            GROUP_SET,
            SET_SYSTEM,
            SYSTEM_SET_BUTTON_PAGE,
            (true, true),
            0,
            0x8000_0001,
        )]);
        assert_eq!(
            button_targets(&page, &disc(&[])),
            [MenuTarget {
                kind: MenuTargetKind::Page,
                number: Some(1),
                ..Default::default()
            }]
        );
        // A title the index does not have is refused, and the button goes on.
        let refused = decoded(&[
            command(
                1,
                GROUP_BRANCH,
                BRANCH_JUMP,
                JUMP_TITLE,
                (true, false),
                9,
                0,
            ),
            command(
                1,
                GROUP_BRANCH,
                BRANCH_JUMP,
                JUMP_TITLE,
                (true, false),
                0,
                0,
            ),
        ]);
        assert_eq!(button_targets(&refused, &disc(&[]))[0].number, Some(0),);
    }

    fn jump_title(title: u32) -> [u8; 12] {
        command(
            1,
            GROUP_BRANCH,
            BRANCH_JUMP,
            JUMP_TITLE,
            (true, false),
            title,
            0,
        )
    }

    fn jump_title_in(register: u32) -> [u8; 12] {
        command(
            1,
            GROUP_BRANCH,
            BRANCH_JUMP,
            JUMP_TITLE,
            (false, false),
            register,
            0,
        )
    }

    fn jump_object(object: u32) -> [u8; 12] {
        command(
            1,
            GROUP_BRANCH,
            BRANCH_JUMP,
            JUMP_OBJECT,
            (true, false),
            object,
            0,
        )
    }

    fn play(playlist: u32) -> [u8; 12] {
        command(
            1,
            GROUP_BRANCH,
            BRANCH_PLAY,
            PLAY_PLAYLIST,
            (true, false),
            playlist,
            0,
        )
    }

    fn set(register: u32, value: u32) -> [u8; 12] {
        command(2, GROUP_SET, SET_SET, 0x01, (false, true), register, value)
    }

    /// Runs the next command only when `register` holds `value`.
    fn when(register: u32, value: u32) -> [u8; 12] {
        command(2, GROUP_COMPARE, 0, 0x02, (false, true), register, value)
    }

    fn titled<'a>(disc: Disc<'a>, title_objects: &'a [Option<usize>]) -> Disc<'a> {
        Disc {
            title_objects,
            ..disc
        }
    }

    fn played(number: u32, title: Option<u32>, sequence: Option<u16>) -> MenuTarget {
        MenuTarget {
            title,
            sequence,
            ..playlist(number, false)
        }
    }

    #[test]
    fn an_episode_button_leads_through_its_title_to_the_playlist_it_plays() {
        // Titles 1 and 2 each play their own episode, then go back to the
        // top menu; title 3 plays the episode register 1 names.
        let objects = vec![
            decoded(&[play(1), jump_title(0)]),
            decoded(&[play(2), jump_title(0)]),
            decoded(&[when(1, 1), play(1), when(1, 2), play(2), jump_title(0)]),
        ];
        let disc = titled(disc(&objects), &[Some(0), Some(1), Some(2)]);
        assert_eq!(
            button_targets(&decoded(&[jump_title(2)]), &disc),
            [played(2, Some(2), None)]
        );
        // A register the button sets is kept across the jump to the title.
        assert_eq!(
            button_targets(&decoded(&[set(1, 2), jump_title(3)]), &disc),
            [played(2, Some(3), None)]
        );
        // Through movie objects first.
        let objects = vec![
            decoded(&[jump_object(1)]),
            decoded(&[jump_title(1)]),
            decoded(&[play(7), jump_title(0)]),
        ];
        let disc = titled(super::tests::disc(&objects), &[Some(2)]);
        assert_eq!(
            button_targets(&decoded(&[jump_object(0)]), &disc),
            [played(7, Some(1), None)]
        );
        // The top menu is a menu: it is reported, not followed.
        assert_eq!(
            button_targets(&decoded(&[jump_title(0)]), &disc)[0].kind,
            MenuTargetKind::Title
        );
    }

    #[test]
    fn a_play_all_button_reports_its_playlists_as_one_run_in_order() {
        // Title 4 plays three episodes one after another.
        let objects = vec![
            decoded(&[play(1), jump_title(0)]),
            decoded(&[play(2), jump_title(0)]),
            decoded(&[play(3), jump_title(0)]),
            decoded(&[play(1), play(2), play(3), jump_title(0)]),
        ];
        let disc = titled(disc(&objects), &[Some(0), Some(1), Some(2), Some(3)]);
        assert_eq!(
            button_targets(&decoded(&[jump_title(4)]), &disc),
            [
                played(1, Some(4), Some(0)),
                played(2, Some(4), Some(1)),
                played(3, Some(4), Some(2)),
            ]
        );
        // Each episode's title goes on to the next while register 0 says
        // play all: the button that sets it plays the run, the one that
        // clears it plays one episode.
        let objects = vec![
            decoded(&[play(1), when(0, 1), jump_title(2), jump_title(0)]),
            decoded(&[play(2), when(0, 1), jump_title(3), jump_title(0)]),
            decoded(&[play(3), jump_title(0)]),
        ];
        let disc = titled(super::tests::disc(&objects), &[Some(0), Some(1), Some(2)]);
        assert_eq!(
            button_targets(&decoded(&[set(0, 1), jump_title(1)]), &disc),
            [
                played(1, Some(1), Some(0)),
                played(2, Some(2), Some(1)),
                played(3, Some(3), Some(2)),
            ]
        );
        assert_eq!(
            button_targets(&decoded(&[set(0, 0), jump_title(2)]), &disc),
            [played(2, Some(2), None)]
        );
    }

    /// Plays `playlist` from the mark `register` holds.
    fn play_at_mark_in(playlist: u32, register: u32) -> [u8; 12] {
        command(
            2,
            GROUP_BRANCH,
            BRANCH_PLAY,
            PLAY_PLAYLIST_AT_MARK,
            (true, false),
            playlist,
            register,
        )
    }

    #[test]
    fn a_scene_button_leads_to_the_mark_its_title_plays_from() {
        // The feature's title plays from the mark register 1 holds; each
        // scene button sets it first.
        let objects = vec![decoded(&[play_at_mark_in(3, 1), jump_title(0)])];
        let disc = titled(disc(&objects), &[Some(0)]);
        assert_eq!(
            button_targets(&decoded(&[set(1, 7), jump_title(1)]), &disc),
            [MenuTarget {
                mark: Some(7),
                ..played(3, Some(1), None)
            }]
        );
        // A mark nothing set is not known.
        let target = &button_targets(&decoded(&[jump_title(1)]), &disc)[0];
        assert_eq!(
            (target.number, target.mark, target.computed),
            (Some(3), None, true)
        );
    }

    #[test]
    fn an_episode_button_leads_to_the_item_its_title_plays_from() {
        // A play-all title plays playlist 1 from the item register 7 holds;
        // each episode button sets it first.
        let item_in = |playlist: u32, register: u32| {
            command(
                2,
                GROUP_BRANCH,
                BRANCH_PLAY,
                PLAY_PLAYLIST_AT_ITEM,
                (true, false),
                playlist,
                register,
            )
        };
        let objects = vec![decoded(&[item_in(1, 7), jump_title(0)])];
        let disc = titled(disc(&objects), &[Some(0)]);
        let targets: Vec<Option<u32>> = (0..6)
            .map(|item| {
                let target = &button_targets(&decoded(&[set(7, item), jump_title(1)]), &disc)[0];
                assert_eq!(
                    (target.number, target.mark, target.computed),
                    (Some(1), None, false)
                );
                target.item
            })
            .collect();
        assert_eq!(
            targets,
            (0..6).map(Some).collect::<Vec<_>>(),
            "six buttons, six items"
        );
        // An item nothing set is not known.
        let target = &button_targets(&decoded(&[jump_title(1)]), &disc)[0];
        assert_eq!(
            (target.number, target.item, target.computed),
            (Some(1), None, true)
        );
    }

    #[test]
    fn branches_the_walk_cannot_decide_do_not_matter_when_they_meet_again() {
        // The title first sets a stream by a player setting the walk does
        // not know; either way it plays playlist 1.
        let objects = vec![decoded(&[when(9, 1), set(2, 4), play(1), jump_title(0)])];
        let disc = titled(disc(&objects), &[Some(0)]);
        assert_eq!(
            button_targets(&decoded(&[jump_title(1)]), &disc),
            [played(1, Some(1), None)]
        );
    }

    #[test]
    fn a_run_ends_where_it_comes_back_to_a_menu() {
        // Title 1 plays its episode and goes on to title 2, the episode
        // menu, whose playlist carries menu pages.
        let objects = vec![
            decoded(&[play(1), jump_title(2)]),
            decoded(&[play(5), jump_title(0)]),
        ];
        let menus = BTreeSet::from([5]);
        let disc = Disc {
            menus: &menus,
            ..titled(disc(&objects), &[Some(0), Some(1)])
        };
        assert_eq!(
            button_targets(&decoded(&[jump_title(1)]), &disc),
            [played(1, Some(1), None)]
        );
        // A button that goes straight to the menu's title leads to it.
        assert_eq!(
            button_targets(&decoded(&[jump_title(2)]), &disc),
            [played(5, Some(2), None)]
        );
    }

    #[test]
    fn a_jump_the_commands_compute_stays_unresolved() {
        let objects = vec![decoded(&[play(1), jump_title(0)])];
        let disc = titled(disc(&objects), &[Some(0)]);
        // A title from a register nothing set.
        assert_eq!(
            button_targets(&decoded(&[jump_title_in(5)]), &disc),
            [MenuTarget {
                kind: MenuTargetKind::Title,
                computed: true,
                ..Default::default()
            }]
        );
        // A title chosen by a register nothing set: both ways, computed.
        let objects = vec![
            decoded(&[play(1), jump_title(0)]),
            decoded(&[play(2), jump_title(0)]),
        ];
        let disc = titled(super::tests::disc(&objects), &[Some(0), Some(1)]);
        let mut targets =
            button_targets(&decoded(&[when(9, 1), jump_title(1), jump_title(2)]), &disc);
        targets.sort_by_key(|target| target.number);
        assert!(targets.iter().all(|target| target.computed));
        assert_eq!(
            targets
                .iter()
                .map(|target| target.number)
                .collect::<Vec<_>>(),
            [Some(1), Some(2)]
        );
    }

    #[test]
    fn registers_past_the_register_bound_stay_unknown() {
        let mut commands: Vec<[u8; 12]> = (0..200).map(|register| set(register, 1)).collect();
        commands.push(jump_title_in(10));
        assert_eq!(
            button_targets(&decoded(&commands), &disc(&[])),
            [MenuTarget {
                kind: MenuTargetKind::Title,
                number: Some(1),
                ..Default::default()
            }]
        );
        commands.pop();
        commands.push(jump_title_in(150));
        let targets = button_targets(&decoded(&commands), &disc(&[]));
        assert_eq!(targets.len(), 1);
        assert_eq!(
            (targets[0].kind, targets[0].number, targets[0].computed),
            (MenuTargetKind::Title, None, true)
        );
    }

    #[test]
    fn a_menu_s_buttons_share_one_step_budget() {
        let mut commands: Vec<[u8; 12]> = (0..10).map(|register| set(register, 1)).collect();
        commands.push(jump_title(1));
        let commands = decoded(&commands);
        let title = [MenuTarget {
            kind: MenuTargetKind::Title,
            number: Some(1),
            ..Default::default()
        }];
        let steps = Cell::new(100);
        let roomy = Disc {
            steps: &steps,
            ..disc(&[])
        };
        assert_eq!(button_targets(&commands, &roomy), title);
        // Each command was one step from the budget the buttons share.
        assert_eq!(steps.get(), 100 - 11);
        let steps = Cell::new(5);
        let spent = Disc {
            steps: &steps,
            ..disc(&[])
        };
        let cut = button_targets(&commands, &spent);
        assert_ne!(cut, title);
        assert!(cut.iter().all(|target| target.computed), "{cut:?}");
        assert_eq!(steps.get(), 0);
        // Once it is spent, every later button is cut at its first step.
        let later = button_targets(&decoded(&[jump_title(1)]), &spent);
        assert!(later.iter().all(|target| target.computed), "{later:?}");
    }

    #[test]
    fn loops_and_floods_stay_bounded() {
        // An object that jumps to itself, and a button whose unknown
        // comparisons fork on every command.
        let objects = vec![decoded(&[command(
            1,
            GROUP_BRANCH,
            BRANCH_JUMP,
            JUMP_OBJECT,
            (true, false),
            0,
            0,
        )])];
        let jump = decoded(&[command(
            1,
            GROUP_BRANCH,
            BRANCH_JUMP,
            JUMP_OBJECT,
            (true, false),
            0,
            0,
        )]);
        assert!(button_targets(&jump, &disc(&objects)).is_empty());
        let mut forks = Vec::new();
        for register in 0..2000 {
            forks.push(command(
                2,
                GROUP_COMPARE,
                0,
                0x02,
                (false, true),
                register,
                1,
            ));
            forks.push(command(
                2,
                GROUP_SET,
                SET_SET,
                0x01,
                (false, true),
                4000,
                register,
            ));
        }
        let targets = button_targets(&decoded(&forks), &disc(&objects));
        assert!(targets.len() <= TARGET_LIMIT);
    }
}
