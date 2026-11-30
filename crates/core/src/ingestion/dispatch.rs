//! Dispatch borrowed segment ranges. Only claiming a job uses the dispatcher lock.

use crate::{Error, segmentation::SegmentRange};
use std::{sync::Mutex, thread};

pub(crate) fn dispatch<T: Send, S>(
    segments: &[SegmentRange],
    workers: usize,
    init: impl Fn() -> S + Sync,
    build: impl Fn(&mut S, SegmentRange) -> Result<T, Error> + Sync,
) -> Result<(Vec<T>, usize), Error> {
    if segments.is_empty() {
        return Ok((Vec::new(), 0));
    }
    if workers <= 1 {
        let mut state = init();
        return Ok((
            segments
                .iter()
                .copied()
                .map(|segment| build(&mut state, segment))
                .collect::<Result<_, _>>()?,
            workers,
        ));
    }

    let mut slots: Vec<_> = (0..segments.len()).map(|_| None).collect();
    let jobs = Mutex::new(Some(segments.iter().zip(&mut slots)));
    let work = || {
        let mut state = init();
        loop {
            let job = jobs.lock().unwrap().as_mut().and_then(Iterator::next);
            let Some((&segment, slot)) = job else { break };
            let result = build(&mut state, segment);
            if result.is_err() {
                // All earlier segments have already been claimed and must finish.
                jobs.lock().unwrap().take();
            }
            *slot = Some(result);
        }
    };

    let used = thread::scope(|scope| {
        let mut used = 1;
        for _ in 1..workers {
            // If the OS limits thread creation, the existing workers drain the queue.
            if thread::Builder::new().spawn_scoped(scope, work).is_err() {
                break;
            }
            used += 1;
        }
        work();
        used
    });
    // Collection short-circuits at the earliest failed segment, before any unclaimed slots.
    let ordered = slots
        .into_iter()
        .map(|slot| slot.expect("unclaimed segment before failure"))
        .collect::<Result<_, _>>()?;
    Ok((ordered, used))
}

#[cfg(test)]
#[path = "ingestion.test.rs"]
mod tests;
