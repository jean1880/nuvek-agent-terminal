/// Numbers that follow from a seed alone.
pub struct Numbers(u64);

impl Numbers {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Returns the next number below `end`, which is not zero.
    pub fn below(&mut self, end: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((mixed ^ (mixed >> 31)) % end as u64) as usize
    }

    /// Returns one of `choices`, which is not empty.
    pub fn of<T: Copy>(&mut self, choices: &[T]) -> T {
        choices[self.below(choices.len())]
    }
}

/// Reads a number from the environment.
pub fn number(name: &str, otherwise: u64) -> u64 {
    match std::env::var(name) {
        Ok(text) => text.parse().unwrap_or_else(|_| panic!("{name}={text}")),
        Err(_) => otherwise,
    }
}

/// What went wrong in a run: a name that no other failure has, and what it was seen on.
#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub name: String,
    pub detail: String,
}

impl Failure {
    pub fn new(name: &str, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            detail: detail.into(),
        }
    }

    /// Returns the failure a panic is, named after what it said and where.
    pub fn of_panic(info: &std::panic::PanicHookInfo) -> Self {
        if let Some(failure) = info.payload().downcast_ref::<Self>() {
            return failure.clone();
        }
        let said = info.payload_as_str().unwrap_or("no message");
        let place = info.location().map(ToString::to_string).unwrap_or_default();
        Self::new(&format!("a panic at {place}, {said}"), "")
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if self.detail.is_empty() {
            return f.write_str(&self.name);
        }
        write!(f, "{}: {}", self.name, self.detail)
    }
}

/// Leaves out of `steps` all that the same failure still comes without, and says what it was then.
pub fn fewest<T: Clone>(
    mut steps: Vec<T>,
    mut why: Failure,
    run: impl Fn(&[T]) -> Result<(), Failure>,
) -> (Vec<T>, Failure) {
    let mut at = 0;
    while at < steps.len() {
        let mut fewer = steps.clone();
        fewer.remove(at);
        match run(&fewer) {
            Err(still) if still.name == why.name => {
                (steps, why) = (fewer, still);
                at = 0;
            }
            _ => at += 1,
        }
    }
    (steps, why)
}

#[test]
fn a_failing_list_is_reduced_to_what_breaks_the_same_rule() {
    let run = |steps: &[u32]| {
        if steps.contains(&3) && steps.contains(&5) {
            Err(Failure::new("lost", steps.len().to_string()))
        } else if steps.contains(&3) {
            Err(Failure::new("another rule", "broken"))
        } else {
            Ok(())
        }
    };
    let (steps, why) = fewest(vec![1, 3, 3, 4, 5, 6], Failure::new("lost", "6"), run);
    assert_eq!(steps, [3, 5]);
    assert_eq!(why, Failure::new("lost", "2"));
}

#[test]
fn a_list_is_not_reduced_to_one_that_fails_an_equal_check_for_another_reason() {
    static LAST: std::sync::Mutex<Option<Failure>> = std::sync::Mutex::new(None);
    std::panic::set_hook(Box::new(|info| {
        *LAST.lock().expect("the last panic") = Some(Failure::of_panic(info));
    }));
    let run = |steps: &[u32]| {
        let checks = || {
            assert_eq!(steps.iter().find(|s| **s == 1), None, "the first thing");
            assert_eq!(steps.iter().find(|s| **s == 2), None, "the second thing");
        };
        std::panic::catch_unwind(checks).map_err(|_| {
            LAST.lock()
                .expect("the last panic")
                .take()
                .expect("a panic")
        })
    };
    let why = run(&[1, 2]).expect_err("the first thing");
    let (steps, why) = fewest(vec![1, 2], why, run);
    let _ = std::panic::take_hook();
    assert_eq!(steps, [1]);
    assert!(why.name.contains("the first thing"), "{why}");
}
