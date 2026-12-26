//! Bounded parallel conversion of vector images.
//!
//! Every conversion starts an external program that keeps about one CPU busy. `inkscape` also needs
//! about 100 MiB of memory, so the number running at once has a small fixed limit.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;

/// Largest number of converters that run at the same time.
const VECTOR_WORKERS_MAX: usize = 6;

/// Returns how many converters may run at once on this machine.
#[must_use]
pub fn vector_workers() -> usize {
    workers_for(thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get))
}

fn workers_for(cpus: usize) -> usize {
    cpus.clamp(1, VECTOR_WORKERS_MAX)
}

/// Applies `convert` to every item with at most `workers` running at once.
///
/// Results are in the order of `items`, whichever conversion finishes first. The calling thread
/// takes part, so all items are converted even if no other thread can be started.
///
/// # Panics
///
/// Panics if `convert` panics.
pub fn convert_ordered<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    convert: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(items.len()));
    let work = || {
        // Each turn takes a new index, so the loop ends after at most `items.len()` turns.
        while let Some((index, item)) = {
            let index = next.fetch_add(1, Ordering::Relaxed);
            items.get(index).map(|item| (index, item))
        } {
            let result = convert(item);
            results
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((index, result));
        }
    };
    thread::scope(|scope| {
        for _ in 1..workers.min(items.len()) {
            if thread::Builder::new().spawn_scoped(scope, work).is_err() {
                break;
            }
        }
        work();
    });
    let mut results = results.into_inner().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(results.len(), items.len(), "every item has one result");
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn converts_at_the_same_time_and_keeps_the_input_order() {
        let (started, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        // The first item finishes only after the last one has started.
        let results = convert_ordered(&[1, 2, 3], 2, |item| match item {
            1 => wait
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .map_or(0, |()| 10),
            3 => {
                started.send(()).unwrap();
                30
            }
            other => other * 10,
        });
        assert_eq!(results, [10, 20, 30]);
    }

    #[test]
    fn never_exceeds_the_worker_limit() {
        let running = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let items: Vec<usize> = (0..200).collect();
        for workers in [0, 1, 3] {
            peak.store(0, Ordering::SeqCst);
            let results = convert_ordered(&items, workers, |item| {
                peak.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                thread::yield_now();
                running.fetch_sub(1, Ordering::SeqCst);
                *item
            });
            assert_eq!(results, items);
            assert!(peak.load(Ordering::SeqCst) <= workers.max(1));
        }
        assert_eq!(
            convert_ordered(&[], 3, |item: &usize| *item),
            [] as [usize; 0]
        );
    }

    #[test]
    fn worker_count_follows_the_cpus_up_to_the_limit() {
        assert_eq!(workers_for(0), 1);
        assert_eq!(workers_for(1), 1);
        assert_eq!(workers_for(4), 4);
        assert_eq!(workers_for(128), VECTOR_WORKERS_MAX);
    }
}
