//! The one decoder of DVD navigation commands.
//!
//! A command is eight bytes: its type in the top three bits, a comparison in
//! bits 4 to 6 of its second byte, and a jump, link or set after them. It is
//! decoded, never run. The layouts follow libdvdnav's `vmEval_CMD`
//! (`decoder.c`) as a behaviour reference; no code is copied.

use crate::{
    DvdBranchKind, DvdBranchTarget, DvdCompareOperator, DvdComparison, DvdOperand, DvdRegister,
};

/// A decoded command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DvdCommand {
    /// Whether the command names a comparison that decides whether it, or a
    /// part of it, runs.
    pub conditional: bool,
    pub operation: Operation,
}

/// What a command does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    NoOperation,
    /// To a line of the same block, counted from 1.
    Goto(u8),
    /// Ends the block.
    Break,
    /// Leaves for `target`, when `comparison`, if any, holds.
    Jump {
        /// [`DvdBranchKind::Jump`] or [`DvdBranchKind::Call`].
        kind: DvdBranchKind,
        target: DvdBranchTarget,
        resume_cell: Option<u8>,
        comparison: Option<DvdComparison>,
    },
    /// Links, when `comparison`, if any, holds.
    Link {
        link: Link,
        comparison: Option<DvdComparison>,
    },
    /// Sets a system register, then links.
    SetSystem {
        setting: SystemSetting,
        link: Link,
    },
    /// Sets a general register, then links.
    Set(Link),
    /// Sets and compares, then links.
    SetAndLink(Link),
    /// A command this crate does not decode.
    Unknown,
}

/// The system registers a command sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SystemSetting {
    /// The audio, subpicture and angle streams.
    Streams,
    /// The navigation timer and the chain it leads to.
    Timer,
    /// A general register's counter mode.
    RegisterMode,
    /// The highlighted button.
    Button,
    Unknown,
}

/// A link, which stays in the command's domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Link {
    /// The command has no link.
    None,
    /// A link that moves nowhere.
    Stay,
    /// The chain the current one names as its next.
    NextChain,
    /// The chain the current one names as its previous.
    PreviousChain,
    /// The chain the current one names as the one above it.
    UpChain,
    /// Resumes the title a menu was called from.
    Resume,
    /// A program chain, by its number.
    Chain(u16),
    /// A cell, program or chapter of what is playing, or a link this crate
    /// does not decode.
    Within,
}

impl DvdCommand {
    pub(super) fn decode(bytes: &[u8; 8]) -> Self {
        let operation = match bytes[0] >> 5 {
            0 => match bytes[1] & 0x0f {
                0 => Operation::NoOperation,
                1 => Operation::Goto(bytes[7]),
                2 => Operation::Break,
                _ => Operation::Unknown,
            },
            1 if bytes[0] & 0x10 != 0 => jump(bytes),
            1 => Operation::Link {
                link: link(bytes),
                comparison: comparison(
                    bytes,
                    bytes[3],
                    if bytes[1] & 0x80 != 0 {
                        DvdOperand::Value(u16::from_be_bytes([bytes[4], bytes[5]]))
                    } else {
                        DvdOperand::Register(register(bytes[5]))
                    },
                ),
            },
            2 => Operation::SetSystem {
                setting: match bytes[0] & 0x0f {
                    1 => SystemSetting::Streams,
                    2 => SystemSetting::Timer,
                    3 => SystemSetting::RegisterMode,
                    6 => SystemSetting::Button,
                    _ => SystemSetting::Unknown,
                },
                link: link(bytes),
            },
            3 => Operation::Set(link(bytes)),
            // The link subset field is always there.
            4..=6 => Operation::SetAndLink(link_subset(bytes)),
            _ => Operation::Unknown,
        };
        Self {
            conditional: compare_operator(bytes).is_some(),
            operation,
        }
    }
}

/// Whether `comparison` holds whatever its registers hold, so that its
/// command always runs.
pub(super) fn always_holds(comparison: &DvdComparison) -> bool {
    use DvdCompareOperator::{Equal, GreaterOrEqual, LessOrEqual};
    match comparison.right {
        DvdOperand::Register(right) => {
            right == comparison.left
                && matches!(comparison.operator, Equal | GreaterOrEqual | LessOrEqual)
        }
        DvdOperand::Value(value) => matches!(
            (comparison.operator, value),
            (GreaterOrEqual, 0) | (LessOrEqual, u16::MAX)
        ),
    }
}

fn jump(bytes: &[u8; 8]) -> Operation {
    let title = bytes[5] & 0x7f;
    let menu = bytes[5] & 0x0f;
    let call = bytes[1] & 0x0f == 8;
    let target = match bytes[1] & 0x0f {
        1 => DvdBranchTarget::Exit,
        2 => DvdBranchTarget::Title { title },
        3 => DvdBranchTarget::TitleSetTitle { title },
        5 => DvdBranchTarget::TitleSetChapter {
            title,
            chapter: u16::from(bytes[2] & 3) << 8 | u16::from(bytes[3]),
        },
        6 | 8 => match bytes[5] >> 6 {
            0 => DvdBranchTarget::FirstPlay,
            1 => DvdBranchTarget::ManagerMenu { menu },
            // A call states no title set: that byte is its resume cell.
            2 => DvdBranchTarget::TitleSetMenu {
                title_set: (!call && bytes[4] != 0).then_some(bytes[4]),
                menu,
            },
            _ => DvdBranchTarget::ManagerChain {
                chain: u16::from(bytes[2] & 0x7f) << 8 | u16::from(bytes[3]),
            },
        },
        _ => return Operation::Unknown,
    };
    Operation::Jump {
        kind: if call {
            DvdBranchKind::Call
        } else {
            DvdBranchKind::Jump
        },
        target,
        resume_cell: (call && bytes[4] != 0).then_some(bytes[4]),
        comparison: comparison(bytes, bytes[6], DvdOperand::Register(register(bytes[7]))),
    }
}

fn link(bytes: &[u8; 8]) -> Link {
    match bytes[1] & 0x0f {
        0 => Link::None,
        1 => link_subset(bytes),
        4 => Link::Chain(u16::from(bytes[6] & 0x7f) << 8 | u16::from(bytes[7])),
        _ => Link::Within,
    }
}

fn link_subset(bytes: &[u8; 8]) -> Link {
    match bytes[7] & 0x1f {
        0 => Link::Stay,
        10 => Link::NextChain,
        11 => Link::PreviousChain,
        12 => Link::UpChain,
        16 => Link::Resume,
        _ => Link::Within,
    }
}

fn compare_operator(bytes: &[u8; 8]) -> Option<DvdCompareOperator> {
    match (bytes[1] >> 4) & 7 {
        1 => Some(DvdCompareOperator::SharesBits),
        2 => Some(DvdCompareOperator::Equal),
        3 => Some(DvdCompareOperator::NotEqual),
        4 => Some(DvdCompareOperator::GreaterOrEqual),
        5 => Some(DvdCompareOperator::Greater),
        6 => Some(DvdCompareOperator::LessOrEqual),
        7 => Some(DvdCompareOperator::Less),
        _ => None,
    }
}

fn comparison(bytes: &[u8; 8], left: u8, right: DvdOperand) -> Option<DvdComparison> {
    compare_operator(bytes).map(|operator| DvdComparison::new(register(left), operator, right))
}

fn register(byte: u8) -> DvdRegister {
    if byte & 0x80 != 0 {
        DvdRegister::System(byte & 0x1f)
    } else {
        DvdRegister::General(byte & 0x0f)
    }
}
