use std::collections::BTreeMap;
use std::time::Duration;

use gateway::ModelRequest;
use schema::ir::{Argv, Container, Name};
use schema::sandbox::op::OpCall;

#[derive(Clone, Debug)]
pub struct SimulationCall {
    pub grant: Name,
    pub arguments: BTreeMap<Name, String>,
    pub payload: Vec<u8>,
}

impl SimulationCall {
    pub fn submit(grant: Name, payload: Vec<u8>, finalize: bool) -> Self {
        Self {
            grant,
            arguments: BTreeMap::from([(Name::from_static("finalize"), finalize.to_string())]),
            payload,
        }
    }
}

#[derive(Default)]
pub struct AgentWork {
    pub jobs: Vec<SimulationCall>,
    pub session: Option<SessionCommand>,
}

/// Open a fresh lease, wait until ready, run one command and close it.
pub struct SessionCommand {
    pub grant: Name,
    pub container: Container,
    pub argv: Argv,
}

/// How to drive the first agent, or a set of named agents with `Work` or `Ops`.
pub enum SimulationScript<'a> {
    Direct,
    /// Wait this long after reading an output reply before sending the next call.
    Paced(Duration),
    /// Start two output calls together and wait for both replies.
    Race,
    /// Send ops without payloads before the outputs, continuing after refusals.
    /// Each delay starts at launch or when the previous reply was read.
    Ops(BTreeMap<Name, Vec<(Duration, OpCall)>>),
    /// Start each job after the previous admission. Join before the leases and outputs.
    Work {
        agents: BTreeMap<Name, AgentWork>,
        wait: Duration,
    },
    /// After the first save, request a model response and continue on success.
    Model {
        routes: crate::ModelRoutes<'a>,
        request: ModelRequest,
        /// Expected path and query and hash of the body after routing.
        upstream_path: String,
        upstream_body_sha256: [u8; 32],
        /// HTTP fragments per attempt, timed from receipt of the complete request.
        responses: Vec<Vec<(Duration, Vec<u8>)>>,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Schedule {
    pub seed: u64,
    pub fault: Option<SimulationFault>,
    pub reap: Option<ReapCrash>,
}

/// Stop the reaper after the provider has released the sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum ReapCrash {
    BeforeReceipt,
    AfterReceipt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum ModelOperation {
    Request,
    Response,
    Sync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum TreeOperation {
    LeaseLog,
    Open,
    Write,
    Readback,
    Stage,
    ReadStaged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum ListenerOperation {
    Bind,
    Unlink,
}

/// One fault, applied once at the first matching protocol boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum SimulationFault {
    DelayListenerReply(ListenerOperation, Duration),
    FailListener(ListenerOperation),
    LoseListenerReply(ListenerOperation),
    DelayModel(ModelOperation, Duration),
    DelayModelReply(ModelOperation, Duration),
    FailModel(ModelOperation),
    FailModelItem,
    LoseModelReply(ModelOperation),
    DelayTree(TreeOperation, Duration),
    DelayTreeReply(TreeOperation, Duration),
    FailTree(TreeOperation),
    LoseTreeReply(TreeOperation),
    InterruptAsset,
    /// Delay the first socket connection after the provider returns its sandbox.
    DelayAdmission(Duration),
    DelayProviderConnect(Duration),
    FailInspectionConnect(Duration),
    DelayProviderRead(Duration),
    DelayProviderUnlink(Duration),
    FailProviderUnlink,
    LoseProviderUnlinkReply,
    /// Hold the first ownership checkpoint and all subsequent journal writes.
    DelayCheckpoint(Duration),
    /// Crash after syncing the first ownership checkpoint before delivering its result.
    LoseCheckpoint,
    /// Send the output immediately after the hello, before the command starts.
    EarlyOutput,
    IncompatibleHello,
    /// Deliver Start's confirmation only after receiving the first op reply.
    DelayedLaunch,
    /// Block a Start frame before its first or last byte.
    PauseStart {
        slot: u64,
        partial: bool,
        until: Duration,
    },
    TruncateOutput,
    StallOutput,
    /// The first payload file has grown beyond the protocol limit when opened.
    OversizedFile,
    /// Hold the first accepted payload before saving its bytes.
    DelayPayload(Duration),
    /// Fail the payload sync before installing its digest.
    Payload,
    /// Delay only the acknowledgment of an already synced receipt.
    DelayAppendReply(Duration),
    /// Lose the log writer's reply after syncing the receipt.
    LoseAppendReply,
    DelayLoad(Duration),
    /// Fail the first payload read.
    Load,
    /// Lose the reader's reply after reading the bytes.
    LoseLoadReply,
    /// Exchange two stored outputs before the first load, keeping their references.
    SwapPayload,
    /// Stop gateway writes after the first model head.
    PauseGateway(Duration),
    /// Pause the first local reader to receive a head. With two scripted
    /// responses, start the second request and an inspector if the first
    /// request pauses before it needs a retry.
    PauseModel(Duration),
    /// Delay each local reply to the first sandboxctl call, including its wait.
    PauseJobReply(Duration),
    /// Exit as soon as the agent has received the first model data.
    ExitDuringModel,
    /// Send data for an already completed request while the response is streaming.
    ExtraModelData,
    /// Time out establishing the first upstream connection.
    ConnectTimeout,
    /// Write all but the last byte of the batch carrying the output receipt.
    Append,
    /// Fail the data sync of the output receipt after writing the whole batch.
    Sync,
    /// Fail to sync the verdict file before linking it.
    Publish,
    DelayVerdictFile(Duration),
    DelayVerdictDirectory(Duration),
    FailVerdictDirectory,
    /// Lose the driver after the file sync, before linking it.
    LoseVerdictFile,
    /// Lose the driver after the directory sync, before delivery.
    LoseVerdictDirectory,
    CrashAfterReply,
    /// Lose the unsynced directory entry on a machine crash.
    LoseLinkedVerdict,
    /// Only the driver dies, leaving the unsynced directory entry visible.
    CrashBeforeVerdictSync,
    CrashAfterVerdict,
    /// Short-write the first assigned ID, then let the repair succeed.
    FailAllocationWrite,
    /// Reject the ID and its repair, then crash after the live cleanup attempt.
    CrashAfterFailedRepair,
    /// Tear both writes of a staged ID, then stop before the provider resumes.
    CrashAfterTornAllocation,
    /// Stop after persisting the first ownership claim.
    CrashAfterCheckpoint,
    /// Stop after dispatching the nth launch, before delivering its reply.
    CrashAfterDispatch(usize),
    /// Keep the command spawner busy before the first dispatch.
    DelaySpawn(Duration),
    /// Fail to start the first launch command.
    FailSpawn,
    /// Fail to sync the removal of an unstarted launch's record.
    FailWithdrawalSync,
    /// Interrupt the owner on the first poll after this observation.
    InterruptAfter(Duration),
    /// Stall gateway writes and interrupt the owner at this time.
    InterruptStalled(Duration),
    /// Interrupt with a submitted receipt still waiting for its append.
    InterruptAppend,
    /// Interrupt when the agent receives the first model data.
    InterruptModel,
    /// Interrupt when a runner starts sending a tree to the lease holder.
    InterruptTransfer,
    /// Advance to the hard end on the first poll after this observation.
    HardEndAfter(Duration),
}
