//! Blu-ray HDMV navigation commands: decoding them, and following a menu
//! button's commands to what they start, without running the disc.
//!
//! Following is a bounded walk over every path the commands can take. Values
//! a command sets from constants are carried in registers along each path,
//! so a comparison of a register the button set is decided; a comparison of
//! anything else takes both branches, and a target that depends on such a
//! value is reported as computed.

use std::collections::HashSet;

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
/// Targets one button reports.
pub(super) const TARGET_LIMIT: usize = 64;

/// What a button's commands run in: the disc's movie objects and what its
/// index offers.
pub(super) struct Disc<'a> {
    /// Each movie object's commands, by object number.
    pub objects: &'a [Vec<Command>],
    /// Numbered titles in the index.
    pub titles: u32,
    pub top_menu: bool,
    pub first_play: bool,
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
            (Err(at), Some(value)) => self.registers.insert(at, (register, value)),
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
            ..MenuTarget::default()
        }
    }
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
/// with repeats left out. A movie object a button jumps to or calls is
/// followed, not reported, unless its number is not known.
pub(super) fn button_targets(commands: &[Command], disc: &Disc<'_>) -> Vec<MenuTarget> {
    let mut targets = Vec::<MenuTarget>::new();
    let mut seen = HashSet::new();
    let mut open = vec![Path {
        code: Code::Button,
        pc: 0,
        registers: Vec::new(),
        audio: None,
        subtitle: None,
        computed: false,
    }];
    let mut steps = 0;
    let add = |targets: &mut Vec<MenuTarget>, target: MenuTarget| {
        if targets.len() < TARGET_LIMIT && !targets.contains(&target) {
            targets.push(target);
        }
    };
    while let Some(mut path) = open.pop() {
        loop {
            steps += 1;
            if steps > STEP_LIMIT || targets.len() >= TARGET_LIMIT {
                // What is left is not followed; say so once.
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
            if !seen.insert(path.clone()) {
                break;
            }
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
                            add(&mut targets, path.target(MenuTargetKind::Object, None));
                            break;
                        }
                    },
                    JUMP_TITLE | CALL_TITLE => match destination {
                        Some(title) if disc.title_valid(title) => {
                            add(
                                &mut targets,
                                path.target(MenuTargetKind::Title, Some(title)),
                            );
                            break;
                        }
                        Some(_) => {}
                        None => {
                            add(&mut targets, path.target(MenuTargetKind::Title, None));
                            break;
                        }
                    },
                    RESUME => break,
                    _ => {}
                },
                (GROUP_BRANCH, BRANCH_PLAY) => match command.branch {
                    // A button may not change the playlist; the player goes on.
                    PLAY_PLAYLIST | PLAY_PLAYLIST_AT_ITEM | PLAY_PLAYLIST_AT_MARK if !button => {
                        add(
                            &mut targets,
                            path.target(MenuTargetKind::Playlist, destination),
                        );
                        break;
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
                            add(&mut targets, path.target(MenuTargetKind::Page, page));
                        }
                        break;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
    targets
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

    fn decoded(bytes: &[[u8; 12]]) -> Vec<Command> {
        bytes.iter().map(Command::decode).collect()
    }

    fn disc(objects: &[Vec<Command>]) -> Disc<'_> {
        Disc {
            objects,
            titles: 4,
            top_menu: true,
            first_play: true,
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
            command(1, GROUP_BRANCH, BRANCH_GOTO, GOTO_GOTO, (true, false), 3, 0),
            command(
                1,
                GROUP_BRANCH,
                BRANCH_PLAY,
                PLAY_PLAYLIST,
                (true, false),
                20,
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
            command(1, GROUP_BRANCH, BRANCH_GOTO, GOTO_GOTO, (true, false), 3, 0),
            command(
                1,
                GROUP_BRANCH,
                BRANCH_PLAY,
                PLAY_PLAYLIST,
                (true, false),
                20,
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
