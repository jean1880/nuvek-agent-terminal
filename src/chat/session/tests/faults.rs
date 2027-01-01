use super::simulator::Step;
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
    Hang,
    LateAnswer { by_ms: u64 },
    LateReply { by_ms: u64 },
    Swap,
    StdinStops { closed: bool },
}

impl FaultKind {
    /// Whether an agent that met this can leave its turn open for good.
    pub(super) fn stalls(&self) -> bool {
        match self {
            Self::Hang | Self::StdinStops { .. } | Self::LateAnswer { .. } => true,
            Self::Exit { .. } | Self::LateReply { .. } | Self::Swap => false,
        }
    }
}

/// Numbers that follow from a seed alone.
struct Numbers(u64);

impl Numbers {
    /// Returns the next number below `end`, which is not zero.
    fn below(&mut self, end: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((mixed ^ (mixed >> 31)) % end as u64) as usize
    }

    fn of<T: Copy>(&mut self, choices: &[T]) -> T {
        choices[self.below(choices.len())]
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
    let answers = places(&|step| steps[step].expects("control_response"));
    let reads = places(&|step| !prints(step));
    let read_until = reads.last().map_or(1, |last| last + 1);

    let mut numbers = Numbers(seed);
    let count = 1 + numbers.below(3);
    (0..count)
        .map(|_| {
            let launch = numbers.of(&[0, 0, 0, 1]);
            let by_ms = numbers.of(&[0, 1, 1_000, 60_000]);
            let (step, kind) = match numbers.below(6) {
                0 => {
                    let step = numbers.below(steps.len());
                    let length = steps[step].line().len();
                    let printed = numbers.of(&[0, 1, 1]) * numbers.below(length + 1);
                    let code = numbers.of(&[None, Some(0), Some(1)]);
                    (step, FaultKind::Exit { printed, code })
                }
                1 => (numbers.below(steps.len()), FaultKind::Hang),
                2 => (numbers.of(&answers), FaultKind::LateAnswer { by_ms }),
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
