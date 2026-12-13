//! An agent's output split into lines: any bytes in any chunks, never a panic, and the same
//! lines a split of the whole input gives, each over the cap replaced by one skip.
#![no_main]

use agent_core::line_split::{Line, LineSplitter};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: (u8, u8, &[u8])| {
    let (max, step, data) = input;
    let max = usize::from(max);
    let mut splitter = LineSplitter::new(max);
    let mut got = Vec::new();
    for mut chunk in data.chunks(usize::from(step).max(1)) {
        while let Some(line) = splitter.next_line(&mut chunk) {
            got.push(line);
        }
    }
    got.extend(splitter.finish().map(Line::Text));
    // The same, done the simple way over the whole input.
    let mut lines: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
    lines.pop_if(|last| last.is_empty());
    let expected: Vec<Line> = lines
        .into_iter()
        .map(|line| {
            if line.len() > max {
                Line::TooLong
            } else {
                Line::Text(line.to_vec())
            }
        })
        .collect();
    assert_eq!(got, expected);
});
