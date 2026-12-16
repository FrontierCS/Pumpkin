use std::time::Duration;

use runtime::{ReapCrash, Schedule, Simulation, SimulationFault as Fault};

use super::daemon::Scenario;
use super::{Batch, Case, Platform, Workload, cloud, record};

impl Case {
    pub(super) fn faults(b: &[u8], workload: Workload, length: usize) -> (Scenario, Option<Fault>) {
        let mut scenario = Scenario::draw(b[17]);
        let cloud = cloud::Cloud::recovery(b[31]).is_some();
        let stop_on_launch = matches!(scenario, Scenario::Clean) && b[25] >= 236 && cloud;
        if workload.agents == 2
            && matches!(scenario, Scenario::Clean)
            && (216..236).contains(&b[25])
        {
            return (
                scenario,
                Some(Fault::InterruptStalled(Duration::from_millis(15))),
            );
        }
        if workload.agents == 2 && stop_on_launch {
            return (
                scenario,
                Some(Fault::InterruptAfter(Duration::from_millis(1))),
            );
        }
        if workload.agents == 3 && stop_on_launch {
            return (scenario, Some(Fault::CrashAfterDispatch(2)));
        }
        // Target one complete request, including runs where the judge's deletion
        // will also fail. Record failures stop the run before that second cut.
        let fault = if workload.agents == 1
            && !workload.missing_workspace
            && length <= workload.limit
        {
            match (b[25], scenario) {
                (212..=219, Scenario::Clean) => Some(Fault::InterruptAppend),
                (220..=227, Scenario::Clean) => Some(Fault::InterruptModel),
                (228..=235, Scenario::Clean) => Some(Fault::InterruptTransfer),
                (0..=15, Scenario::Clean | Scenario::FinalDelete) => Some(Fault::TruncateOutput),
                (16..=31, Scenario::Clean | Scenario::FinalDelete) => Some(Fault::StallOutput),
                (32..=35, Scenario::Clean) => Some(Fault::Payload),
                (36..=39, Scenario::Clean) => Some(Fault::LoseAppendReply),
                (40..=47, Scenario::Clean) => Some(Fault::Append),
                (48..=63, Scenario::Clean) => Some(Fault::Sync),
                (64..=79, Scenario::Clean) => Some(Fault::CrashAfterReply),
                (80..=95, Scenario::Clean) => Some(Fault::Publish),
                (96..=111, Scenario::Clean | Scenario::FinalDelete) => Some(Fault::EarlyOutput),
                (112..=127, Scenario::Clean | Scenario::FinalDelete) => {
                    Some(Fault::IncompatibleHello)
                }
                (152..=175, Scenario::Clean) if workload.deadline == 1 && cloud => {
                    Some(Fault::FailWithdrawalSync)
                }
                (128..=151, Scenario::Clean) if workload.deadline == 1 && cloud => {
                    Some(Fault::FailSpawn)
                }
                (176..=193, Scenario::Clean) => Some(Fault::LoseLinkedVerdict),
                (194..=211, Scenario::Clean) => Some(Fault::CrashAfterVerdict),
                (236..=241, Scenario::Clean) if cloud => Some(Fault::CrashAfterDispatch(1)),
                (236..=247, Scenario::Clean) => Some(Fault::CrashAfterCheckpoint),
                (248..=251, Scenario::Clean) if cloud => Some(Fault::CrashAfterFailedRepair),
                (252.., Scenario::Clean) if cloud => Some(Fault::FailAllocationWrite),
                (draw, _) if workload.deadline > 10 => scenario.delayed(draw),
                _ => None,
            }
        } else if workload.agents == 1 && stop_on_launch {
            Some(Fault::CrashAfterTornAllocation)
        } else {
            None
        };
        (scenario, fault)
    }

    pub(super) fn schedule(&self) -> Schedule {
        // An unresolved local checkpoint never reaches a confirmed delete.
        let reap = match self.fault {
            // The next sweep must now use the recovered ID even if deletion
            // erased the provider's only link between that ID and the launch.
            Some(Fault::CrashAfterFailedRepair | Fault::CrashAfterTornAllocation) => {
                Some(ReapCrash::BeforeReceipt)
            }
            Some(Fault::CrashAfterReply | Fault::CrashAfterVerdict | Fault::LoseLinkedVerdict) => {
                match self.driver_seed & 3 {
                    1 => Some(ReapCrash::BeforeReceipt),
                    2 => Some(ReapCrash::AfterReceipt),
                    _ => None,
                }
            }
            _ => None,
        };
        Schedule {
            seed: self.driver_seed,
            fault: self.fault,
            reap,
        }
    }

    pub(super) fn check_recovery(&self, report: &Simulation, fault: Fault, batch: &mut Batch) {
        let service = match self.platform {
            Platform::Containerd(..) => "Containerd",
            Platform::Cloud(cloud) => cloud.name(),
        };
        let pending = matches!(self.platform, Platform::Containerd(..))
            && fault == Fault::CrashAfterCheckpoint;
        let reap = self.schedule().reap;
        let slot = if matches!(
            fault,
            Fault::CrashAfterReply
                | Fault::CrashAfterFailedRepair
                | Fault::CrashAfterTornAllocation
        ) {
            0
        } else {
            self.judge().slot
        };
        record::recovery(report, fault, pending, reap.map(|at| (at, slot)));
        *batch
            .recovered
            .entry(format!("{service}({fault:?})"))
            .or_default() += 1;
        batch.restarts += 1;
        if let Some(at) = reap {
            *batch
                .interrupted_reaps
                .entry(format!("{service}({at:?})"))
                .or_default() += 1;
            batch.restarts += 1;
        }
    }
}
