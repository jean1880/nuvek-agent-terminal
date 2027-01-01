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

/// Returns the rule a failure names, which is what it says before its first colon.
pub fn rule(why: &str) -> &str {
    why.split(':').next().unwrap_or(why)
}

/// Leaves out of `steps` all that the same rule is still broken without, and says what broke it.
pub fn fewest<T: Clone>(
    mut steps: Vec<T>,
    mut why: String,
    run: impl Fn(&[T]) -> Result<(), String>,
) -> (Vec<T>, String) {
    let mut at = 0;
    while at < steps.len() {
        let mut fewer = steps.clone();
        fewer.remove(at);
        match run(&fewer) {
            Err(still) if rule(&still) == rule(&why) => {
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
            Err(format!("lost: {}", steps.len()))
        } else if steps.contains(&3) {
            Err("another rule: broken".to_owned())
        } else {
            Ok(())
        }
    };
    let (steps, why) = fewest(vec![1, 3, 3, 4, 5, 6], "lost: 6".to_owned(), run);
    assert_eq!(steps, [3, 5]);
    assert_eq!(why, "lost: 2");
}
