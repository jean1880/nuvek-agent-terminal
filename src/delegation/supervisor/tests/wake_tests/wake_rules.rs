use super::*;
use crate::testutil::seeds::{fewest, number, Failure, Numbers};
use std::cell::Cell;

/// One thing that happens to a root and the worker it started.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Ask,
    ReadInATurn,
    WorkInATurn,
    SlowLook,
    EndSlowLooks,
}

/// Chooses three to six steps.
fn chosen(seed: u64) -> Vec<Step> {
    use Step::{Ask, EndSlowLooks, ReadInATurn, SlowLook, WorkInATurn};
    let mut numbers = Numbers::new(seed);
    let every = [
        Ask,
        Ask,
        ReadInATurn,
        WorkInATurn,
        SlowLook,
        SlowLook,
        EndSlowLooks,
    ];
    (0..3 + numbers.below(4))
        .map(|_| numbers.of(&every))
        .collect()
}

/// A root, its worker, and what the root was told so far.
struct Inbox {
    sup: Rc<Supervisor>,
    root: WorkerId,
    asking: WorkerId,
    r: Root,
    calls: u64,
    asked: usize,
    told: usize,
    wakes: usize,
    armed: Option<Rc<Cell<bool>>>,
    held: Vec<Rc<Cell<bool>>>,
}

impl Inbox {
    const CONN: ConnId = ConnId(73);

    async fn take(&mut self, step: Step) {
        match step {
            Step::Ask => {
                self.asked += 1;
                let key = format!("question-{}", self.asked);
                tell(&self.sup, &self.asking, MessageKind::Question, &key).await;
                if let Some(gate) = self.armed.take() {
                    pump_until(|| Rc::strong_count(&gate) == 3).await;
                    self.sup.state.borrow_mut().hold_wake = None;
                    self.held.push(gate);
                    return;
                }
            }
            Step::ReadInATurn => self.turn(true).await,
            Step::WorkInATurn => self.turn(false).await,
            Step::SlowLook => {
                self.armed.get_or_insert_with(|| Rc::new(Cell::new(true)));
                return;
            }
            Step::EndSlowLooks => {
                for gate in self.held.drain(..) {
                    gate.set(false);
                    pump_until(|| Rc::strong_count(&gate) == 1).await;
                }
            }
        }
        for _ in 0..2 {
            pump_until(|| self.r.idle()).await;
            look(&self.sup, &self.root).await;
        }
        pump_until(|| self.r.idle()).await;
    }

    /// Plays a turn of the user's own, in which the root reads its messages if `read`.
    async fn turn(&mut self, read: bool) {
        let before = self.r.user_turns();
        self.r.hold();
        self.r.session.send_prompt("a long task");
        pump_until(|| self.r.user_turns() > before).await;
        if read {
            self.calls += 1;
            let read = ToolRequest::Read(ReadRequest::default());
            tool(&self.sup, Self::CONN, self.calls, read).await;
            pump_until(|| unread(&self.sup, &self.root) == 0).await;
        }
        self.r.release();
    }

    /// Checks that each new wake told the root of messages it was not told of, and all it has.
    fn no_message_is_sent_twice(&mut self) -> Result<(), Failure> {
        let wakes = self.r.wakes();
        let unread = unread(&self.sup, &self.root);
        for wake in &wakes[self.wakes..] {
            let words = wake.split("[agent-terminal] ").nth(1);
            let told = words.and_then(|words| words.split(' ').next()?.parse::<u64>().ok());
            if told != Some(unread) || self.told == self.asked {
                let seen = format!("a wake told of {told:?} with {unread} unread");
                return Err(Failure::new("a message is sent twice", seen));
            }
            self.told = self.asked;
        }
        self.wakes = wakes.len();
        Ok(())
    }

    /// Checks that the root was told of every message it has not read.
    fn no_message_is_lost(&self) -> Result<(), Failure> {
        let unread = unread(&self.sup, &self.root);
        if unread > 0 && self.told < self.asked {
            let seen = format!("{unread} unread and no wake since");
            return Err(Failure::new("a message is lost", seen));
        }
        Ok(())
    }
}

/// Takes `steps` with a new root, and says which rule was broken.
fn run(steps: &[Step]) -> Result<(), Failure> {
    let mut came_to = Ok(());
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        connect(&sup, &root, Inbox::CONN).await;
        let asking = start(&sup, &root, "hold", None, "asks").await;
        let mut inbox = Inbox {
            sup: sup.clone(),
            root,
            asking,
            r,
            calls: 0,
            asked: 0,
            told: 0,
            wakes: 0,
            armed: None,
            held: Vec::new(),
        };
        for step in steps.iter().chain([&Step::EndSlowLooks]) {
            if *step == Step::Ask {
                sup.state.borrow_mut().hold_wake.clone_from(&inbox.armed);
            }
            inbox.take(*step).await;
            came_to = inbox.no_message_is_sent_twice();
            if came_to.is_err() {
                break;
            }
        }
        for gate in inbox.held.drain(..) {
            gate.set(false);
        }
        if came_to.is_ok() {
            came_to = inbox.no_message_is_lost();
        }
        inbox.r.session.shutdown(false);
        stop(&sup).await;
    });
    came_to
}

#[test]
fn a_root_is_told_once_of_each_message_in_the_order_of_each_seed() {
    let first = number("WAKE_FROM", 1);
    let count = number("WAKE_SEEDS", 40);
    assert!(count > 0, "no seeds to run: WAKE_SEEDS is 0");
    let mut failed = Vec::new();
    for seed in first..first + count {
        let steps = chosen(seed);
        if let Err(why) = run(&steps) {
            let all = steps.len();
            let (steps, why) = fewest(steps, why, run);
            let few = steps.len();
            failed.push(format!(
                "seed {seed}: {why}\n  {few} of its {all} steps: {steps:?}"
            ));
        }
    }
    assert!(
        failed.is_empty(),
        "{} of {count} seeds from {first} on failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}
