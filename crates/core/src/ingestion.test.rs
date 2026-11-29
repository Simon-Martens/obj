use std::{
    sync::{Mutex, mpsc},
    time::Duration,
};

use crate::{Error, NumberError, segmentation};

#[test]
fn a_slow_first_segment_keeps_its_output_position() {
    let segments = segmentation::layout(5, 1).unwrap();
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let (ordered, workers) = super::dispatch(
        &segments,
        2,
        || (),
        |_, segment| {
            match segment.index() {
                0 => wait
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap(),
                // SegmentRange 1 must already have finished on the other worker.
                2 => release.send(()).unwrap(),
                _ => {}
            }
            Ok(segment.index())
        },
    )
    .unwrap();
    assert_eq!(workers, 2);
    assert_eq!(ordered, [0, 1, 2, 3, 4]);
}

#[test]
fn dispatch_joins_claimed_jobs_and_returns_the_earliest_failure() {
    let segments = segmentation::layout(5, 1).unwrap();
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let result = super::dispatch(
        &segments,
        2,
        || (),
        |_, segment| match segment.index() {
            0 => {
                wait.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                Err(Error::Number(NumberError::ExponentOutOfRange))
            }
            1 => Ok(()),
            2 => {
                release.send(()).unwrap();
                Err(Error::Number(NumberError::CoefficientTooLong))
            }
            _ => panic!("claimed a new segment after failure"),
        },
    );
    assert_eq!(result, Err(Error::Number(NumberError::ExponentOutOfRange)));
}
