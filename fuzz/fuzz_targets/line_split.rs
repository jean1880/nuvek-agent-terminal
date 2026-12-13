//! An agent's output split into lines: any bytes in any chunks, never a panic, never a line
//! over the cap.
#![no_main]

use agent_core::line_split::{Line, LineSplitter};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: (u8, u8, &[u8])| {
    let (max, step, data) = input;
    let mut splitter = LineSplitter::new(usize::from(max));
    for mut chunk in data.chunks(usize::from(step).max(1)) {
        while let Some(line) = splitter.next_line(&mut chunk) {
            if let Line::Text(text) = line {
                assert!(text.len() <= usize::from(max));
            }
        }
    }
    assert!(splitter.finish().is_none_or(|t| t.len() <= usize::from(max)));
});
