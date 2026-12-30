//! Messages crossing the synchronous editor / process worker boundary.
use compact_str::CompactString;
use std::path::PathBuf;

/// User operations on a launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunCommand {
    /// Run the active file.
    Run,
    /// Discover tests in the active file.
    Test,
    /// Start or resume.
    Debug,
    /// Step into a call.
    Step,
    /// Step over a call.
    Next,
    /// Return to the caller.
    Out,
    /// Terminate the child group.
    Stop,
    /// Toggle the current line.
    Breakpoint,
}

/// Requested action and saved source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// Operation.
    pub command: RunCommand,
    /// Active document.
    pub path: PathBuf,
    /// One-based lines in the active document.
    pub breaks: Vec<u32>,
}

/// Bounded console event from a child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunEvent {
    /// Console line.
    pub text: CompactString,
    /// Optional navigable file and one-based line.
    pub at: Option<(PathBuf, u32)>,
    /// Debugger waiting for input.
    pub paused: bool,
    /// Final notification including exit status.
    pub finished: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Execution {
    pub breaks: std::collections::BTreeSet<(PathBuf, u32)>,
    pub active: Option<PathBuf>,
    pub paused: bool,
}
