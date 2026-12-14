use schema::ir::{self, AbsolutePath, Name};
use schema::sandbox::RESULT_MAX_BYTES;
use schema::sandbox::op::{
    CommandEnd, CommandStatus, Last, LeaseStatusReply, RunnerOutput, TransferEnd, TransferStatus,
};
use schema::sandbox::tree::Limits;
use serde_json::{Map, Value};
pub trait Bodies {
    fn start(
        &self,
        file: &ir::Label,
        def: &Name,
        keywords: &Map<String, Value>,
        context: worker::Context<'_>,
    ) -> Result<worker::Body<'_>, String>;
}

/// What a body gets from its target: one file, of at most [`RESULT_MAX_BYTES`].
pub(crate) const GOT: Limits = Limits {
    bytes: RESULT_MAX_BYTES,
    entries: 1,
};

/// What cut a call short while its body drove the target.
#[derive(Clone, Copy)]
pub(super) enum Cut {
    TimedOut,
    Stopped,
}

impl Cut {
    /// Why each of the target's methods fails once the call is cut short.
    pub(super) fn reason(self) -> String {
        match self {
            Self::TimedOut => "the call's timeout passed".to_owned(),
            Self::Stopped => "the call was stopped".to_owned(),
        }
    }
}

/// The input directory on one sandbox, reused only by its serialized calls.
#[derive(Default)]
pub(crate) enum Stdin {
    #[default]
    Unused,
    Empty,
    Staged,
}

impl Stdin {
    pub(crate) const DIR: AbsolutePath = AbsolutePath::from_static("/pumpkin/.stdin");
}

pub(super) fn copied(status: LeaseStatusReply) -> Result<(), String> {
    let Some(Last::Transfer(TransferStatus { end: Some(end), .. })) = status.last else {
        return Err("the runner's copy has no receipt".to_owned());
    };
    match end {
        TransferEnd::Moved { .. } => Ok(()),
        TransferEnd::Failed(reason) => Err(reason),
    }
}
pub(super) fn output(status: LeaseStatusReply) -> Result<RunnerOutput, String> {
    let Some(Last::Command(CommandStatus {
        end: Some(end),
        stdout,
        stderr,
        ..
    })) = status.last
    else {
        return Err("the runner's command has no receipt".to_owned());
    };
    match end {
        CommandEnd::Unstarted => Err(format!("the command did not start: {stderr}")),
        CommandEnd::Exited(_) | CommandEnd::TimedOut => Ok(RunnerOutput {
            end,
            stdout_tail: stdout,
            stderr_tail: stderr,
        }),
    }
}
