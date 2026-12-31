// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ned_base::{BatchLimits, BatchSink, BatchSource, Closed, Merge, TryPushError, batch_channel};

#[derive(Debug, Default, PartialEq, Eq)]
struct Lines(Vec<String>);

impl Merge for Lines {
    fn merge(&mut self, later: Self) {
        self.0.extend(later.0);
    }

    fn weight(&self) -> usize {
        self.0.iter().map(String::len).sum()
    }
}

fn lines(words: &[&str]) -> Lines {
    Lines(words.iter().map(|w| (*w).to_owned()).collect())
}

fn stream(max_weight: usize) -> (BatchSink<Lines>, BatchSource<Lines>, Arc<AtomicUsize>) {
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakes);
    let (sink, source) = batch_channel(
        BatchLimits {
            in_flight: 2,
            max_weight,
        },
        Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
    );
    (sink, source, wakes)
}

#[test]
fn pushes_merge_into_the_pending_batch_up_to_the_cap() {
    let (sink, source, wakes) = stream(8);
    sink.try_push(lines(&["ab"])).unwrap();
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "a new pending batch wakes the consumer"
    );
    sink.try_push(lines(&["cd", "ef"])).unwrap();
    assert_eq!(wakes.load(Ordering::SeqCst), 1, "merging needs no new wake-up");
    assert_eq!(
        sink.try_push(lines(&["ghi"])),
        Err(TryPushError::Full(lines(&["ghi"]))),
        "6 + 3 bytes would pass the 8-byte cap"
    );
    sink.try_push(lines(&["gh"])).unwrap();

    let batch = source.take().unwrap();
    assert_eq!(*batch, lines(&["ab", "cd", "ef", "gh"]), "merges keep the order");
    assert_eq!(batch.weight(), 8);
}

#[test]
fn the_consumer_holds_at_most_in_flight_batches() {
    let (sink, source, wakes) = stream(4);
    sink.try_push(lines(&["aaaa"])).unwrap();
    let first = source.take().unwrap();
    sink.try_push(lines(&["bbbb"])).unwrap();
    let second = source.take().unwrap();
    sink.try_push(lines(&["cccc"])).unwrap();
    assert!(source.take().is_none(), "both credits are in use");
    assert!(source.has_pending());
    assert!(matches!(sink.try_push(lines(&["d"])), Err(TryPushError::Full(_))));

    let before = wakes.load(Ordering::SeqCst);
    drop(first);
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        before + 1,
        "a returned credit wakes the consumer"
    );
    let third = source.take().unwrap();
    assert_eq!(*third, lines(&["cccc"]));
    drop((second, third));
    assert!(source.is_idle());
}

#[test]
fn push_waits_at_the_cap_until_the_consumer_takes() {
    let (sink, source, _) = stream(4);
    sink.try_push(lines(&["aaaa"])).unwrap();
    for (first, next) in [("aaaa", "bbbb"), ("bbbb", "cccc"), ("cccc", "dddd")] {
        let mut push = std::pin::pin!(sink.push(lines(&[next])));
        let waker = Arc::new(Wakes::default());
        let w = std::task::Waker::from(waker.clone());
        let mut cx = std::task::Context::from_waker(&w);
        assert!(push.as_mut().poll(&mut cx).is_pending());
        assert_eq!(*source.take().unwrap(), lines(&[first]));
        assert!(waker.0.load(Ordering::SeqCst) > 0);
        assert_eq!(push.poll(&mut cx), std::task::Poll::Ready(Ok(())));
    }
    assert_eq!(*source.take().unwrap(), lines(&["dddd"]));
}

#[derive(Default)]
struct Wakes(AtomicUsize);

impl std::task::Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn a_gone_consumer_releases_waiting_producers() {
    let (sink, source, _) = stream(4);
    sink.try_push(lines(&["full"])).unwrap();
    let mut push = std::pin::pin!(sink.push(lines(&["more"])));
    let waker = Arc::new(Wakes::default());
    let w = std::task::Waker::from(waker.clone());
    let mut cx = std::task::Context::from_waker(&w);
    assert!(push.as_mut().poll(&mut cx).is_pending());
    drop(source);
    assert!(waker.0.load(Ordering::SeqCst) > 0);
    assert_eq!(push.poll(&mut cx), std::task::Poll::Ready(Err(Closed)));
}

#[tokio::test]
async fn a_reader_delivers_pending_rows_and_ends_after_the_last_producer() {
    use futures_util::FutureExt;
    let (sink, mut reader) = ned_base::batch_reader(BatchLimits::ITEMS);
    let other = sink.clone();
    assert!(reader.recv().now_or_never().is_none());
    sink.push(vec![1, 2]).await.unwrap();
    assert_eq!(reader.recv().await, Some(vec![1, 2]));
    drop(sink);
    assert!(reader.recv().now_or_never().is_none());
    other.push(vec![3]).await.unwrap();
    drop(other);
    assert_eq!(reader.recv().await, Some(vec![3]));
    assert_eq!(reader.recv().await, None);
}
