//! Run with cargo bench -p solaris-tui --bench document_suffix.
//! Timings include releasing the previous layout, but exclude input generation.
use solaris_tui::document::{DocumentRow, TextDocument};
use std::{
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};

fn row(part: usize, sequence: usize) -> DocumentRow {
    DocumentRow {
        part: part as u64,
        text: format!("hello 中文 {sequence}"),
    }
}

fn median(history: usize, tail: usize, shared: bool) -> Duration {
    let mut doc = Arc::new(TextDocument::new((0..history).map(|i| row(i, i)).collect()));
    let mut samples = Vec::new();
    for tick in 0..33 {
        let suffix = (0..tail).map(|i| row(history, i + tick)).collect();
        let previous = shared.then(|| Arc::clone(&doc));
        let start = Instant::now();
        Arc::make_mut(&mut doc).replace_suffix(history, suffix);
        black_box(&doc);
        drop(previous);
        samples.push(start.elapsed());
    }
    samples.sort_unstable();
    samples[samples.len() / 2]
}

fn main() {
    for (history, tail) in [(1000, 1), (10000, 1), (100000, 1), (10000, 1000)] {
        println!(
            "history={history} tail={tail} exclusive={:?} snapshot={:?}",
            median(history, tail, false),
            median(history, tail, true)
        );
    }
}
