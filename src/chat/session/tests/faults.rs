use super::simulator::{is_codex, Step};
use crate::testutil::seeds::Numbers;
use serde::{Deserialize, Serialize};

/// One thing that goes wrong, at one step of one of the agent's starts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Fault {
    pub(super) launch: usize,
    pub(super) step: usize,
    pub(super) kind: FaultKind,
}

/// What goes wrong.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) enum FaultKind {
    Exit { printed: usize, code: Option<i32> },
    ExitAfter { by_ms: u64, code: Option<i32> },
    RefusedStart,
    Hang,
    LateAnswer { by_ms: u64 },
    LateReply { by_ms: u64 },
    SlowCheck { by_ms: u64 },
    Swap,
    StdinStops { closed: bool },
}

impl FaultKind {
    /// Whether an agent that met this can leave its turn open for good.
    pub(super) fn stalls(&self) -> bool {
        match self {
            Self::RefusedStart | Self::Hang | Self::StdinStops { .. } | Self::LateAnswer { .. } => {
                true
            }
            Self::Exit { .. }
            | Self::ExitAfter { .. }
            | Self::LateReply { .. }
            | Self::SlowCheck { .. }
            | Self::Swap => false,
        }
    }

    /// Whether an agent that met this is gone.
    pub(super) fn ends(&self) -> bool {
        matches!(self, Self::Exit { .. } | Self::ExitAfter { .. })
    }
}

/// Chooses one to three faults for an agent that takes `steps`.
pub(super) fn chosen(seed: u64, steps: &[Step]) -> Vec<Fault> {
    let places = |fits: &dyn Fn(usize) -> bool| -> Vec<usize> {
        (0..steps.len()).filter(|step| fits(*step)).collect()
    };
    let prints = |step: usize| matches!(steps.get(step), Some(Step::Print { .. }));
    let printed = places(&prints);
    let pairs = places(&|step| prints(step) && prints(step + 1));
    let answers = places(&|step| steps[step].expects_an_answer());
    let reads = places(&|step| !prints(step));
    let read_until = reads.last().map_or(1, |last| last + 1);

    let mut numbers = Numbers::new(seed);
    let count = 1 + numbers.below(3);
    (0..count)
        .map(|_| {
            let launch = numbers.of(&[0, 0, 0, 1]);
            let by_ms = numbers.of(&[0, 1, 1_000, 60_000]);
            let (step, kind) = match numbers.below(6) {
                0 => {
                    let anywhere = numbers.below(steps.len());
                    let asking = numbers.of(&answers);
                    let step = numbers.of(&[anywhere, asking]);
                    let length = steps[step].line().len();
                    let part = numbers.below(length + 1);
                    let printed = numbers.of(&[0, part, part, length]);
                    let code = numbers.of(&[None, Some(0), Some(1)]);
                    (step, FaultKind::Exit { printed, code })
                }
                1 => (numbers.below(steps.len()), FaultKind::Hang),
                2 => (numbers.of(&answers), FaultKind::LateAnswer { by_ms }),
                3 if is_codex(steps) => {
                    let by_ms = by_ms.min(1_500);
                    (numbers.of(&answers), FaultKind::SlowCheck { by_ms })
                }
                3 => (numbers.of(&printed), FaultKind::LateReply { by_ms }),
                4 => (numbers.of(&pairs), FaultKind::Swap),
                _ => {
                    let closed = numbers.of(&[false, true]);
                    (numbers.below(read_until), FaultKind::StdinStops { closed })
                }
            };
            Fault { launch, step, kind }
        })
        .collect()
}
