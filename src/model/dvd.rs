//! What can keep a DVD title from starting: the conditional commands before
//! its first cell.

use serde::{Deserialize, Serialize};

/// A command a DVD title runs before its first cell that leaves the title
/// when a comparison holds, such as a check that the disc's first play has
/// run.
///
/// The comparison is not evaluated. When it does not hold, the title plays
/// the cells it lists, in their order; when it holds, the player goes to
/// [`target`](Self::target) and the title does not start there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DvdEntryGuard {
    /// How the command leaves the title.
    pub kind: DvdBranchKind,
    /// Where it leads.
    pub target: DvdBranchTarget,
    /// The comparison that has to hold for the command to run.
    pub comparison: DvdComparison,
    /// The cell of the title's program chain, from 1, that a menu entered by
    /// a [`Call`](DvdBranchKind::Call) resumes at; `None` when the call names
    /// none and for the other kinds.
    pub resume_cell: Option<u8>,
}

impl DvdEntryGuard {
    #[cfg(feature = "probe")]
    pub(crate) fn new(
        kind: DvdBranchKind,
        target: DvdBranchTarget,
        comparison: DvdComparison,
        resume_cell: Option<u8>,
    ) -> Self {
        Self {
            kind,
            target,
            comparison,
            resume_cell,
        }
    }
}

/// How a DVD command leaves a title.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DvdBranchKind {
    /// A jump: the title is left for good.
    Jump,
    /// A call: the menu it enters can resume the title.
    Call,
    /// A link to another program chain of the title set.
    Link,
}

/// Where a DVD jump, call or link leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DvdBranchTarget {
    /// Playback stops.
    Exit,
    /// The disc's first play program chain.
    FirstPlay,
    /// A title of the disc, as [`DiscTitle::id`](crate::DiscTitle::id)
    /// numbers it.
    Title {
        /// The title, from 1.
        title: u8,
    },
    /// A title of the same title set.
    TitleSetTitle {
        /// The title's number in the title set, from 1.
        title: u8,
    },
    /// A chapter of a title of the same title set.
    TitleSetChapter {
        /// The title's number in the title set, from 1.
        title: u8,
        /// The chapter, from 1.
        chapter: u16,
    },
    /// A menu of the video manager.
    ManagerMenu {
        /// The menu type; 2 is the title menu.
        menu: u8,
    },
    /// A program chain of the video manager's menus.
    ManagerChain {
        /// The program chain, from 1.
        chain: u16,
    },
    /// A menu of a title set.
    TitleSetMenu {
        /// The title set; `None` for the one the command is in.
        title_set: Option<u8>,
        /// The menu type: 3 is the root menu, 4 to 7 the subpicture, audio,
        /// angle and chapter menus.
        menu: u8,
    },
    /// A program chain of another title of the same title set.
    TitleSetChain {
        /// The program chain, from 1.
        chain: u16,
    },
}

/// A comparison a DVD command makes: `left operator right`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DvdComparison {
    /// The register compared.
    pub left: DvdRegister,
    /// The comparison made.
    pub operator: DvdCompareOperator,
    /// What the register is compared with.
    pub right: DvdOperand,
}

impl DvdComparison {
    #[cfg(feature = "probe")]
    pub(crate) fn new(left: DvdRegister, operator: DvdCompareOperator, right: DvdOperand) -> Self {
        Self {
            left,
            operator,
            right,
        }
    }
}

/// The comparisons a DVD command can make.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DvdCompareOperator {
    /// The two values share a set bit.
    SharesBits,
    /// Equal.
    Equal,
    /// Not equal.
    NotEqual,
    /// Greater than or equal.
    GreaterOrEqual,
    /// Greater than.
    Greater,
    /// Less than or equal.
    LessOrEqual,
    /// Less than.
    Less,
}

/// A DVD player register.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DvdRegister {
    /// A general register, 0 to 15, which the disc's commands set.
    General(u8),
    /// A system register, 0 to 31, which the player keeps.
    System(u8),
}

/// The right side of a [`DvdComparison`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DvdOperand {
    /// A register's value.
    Register(DvdRegister),
    /// A value stated in the command.
    Value(u16),
}
