use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::Duration,
};

use crate::sync::PollingTaskBuilder;

#[test]
fn mutable_task_returns_next_interval_after_initial_delay() {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut count = 0;
    let delay = Duration::from_millis(30);
    let start = std::time::Instant::now();
    let task = PollingTaskBuilder::new()
        .initial_delay(delay)
        .wait_for_clean_exit(None)
        .try_self_updating_task_with_checker(move |checker| {
            assert!(checker.is_running());
            count += 1;
            tx.send((count, start.elapsed())).unwrap();
            if count == 1 {
                Duration::ZERO
            } else {
                Duration::from_secs(60)
            }
        })
        .unwrap();

    let (count, elapsed) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(count, 1);
    assert!(elapsed >= delay);
    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap().0, 2);
    task.cancel().unwrap();
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn update_observed_on_next_poll_with_early_exit() {
    let counter = Arc::new(AtomicU64::new(0));
    let counter_clone = counter.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Mutex::new(Some(tx));

    let _task = PollingTaskBuilder::new()
        .wait_for_clean_exit(None)
        .self_updating_task(move || {
            counter_clone.fetch_add(1, SeqCst);
            if let Some(tx) = tx.lock().unwrap().take() {
                tx.send(true).unwrap();
            }
            Duration::from_secs(5000)
        });

    rx.await.unwrap();
    assert_eq!(counter.load(SeqCst), 1);
}

#[tokio::test]
async fn slow_poll_exits_early() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Mutex::new(Some(tx));
    let (tx_exit, rx_exit) = tokio::sync::oneshot::channel();
    let tx_exit = Mutex::new(Some(tx_exit));

    {
        let _task = PollingTaskBuilder::new()
            .wait_for_clean_exit(None)
            .self_updating_task_with_checker(move |checker| {
                tx.lock().unwrap().take().unwrap().send(true).unwrap();

                loop {
                    if !checker.is_running() {
                        break;
                    }
                }

                // Prevent issues caused by cycling a second time.
                tx_exit.lock().unwrap().take().unwrap().send(true).unwrap();
                Duration::from_secs(5000)
            });

        // Guarantee we polled at least once
        rx.await.unwrap();
    }

    // Ensure the long poll exits by signal, not by test going out of scope.
    rx_exit.await.unwrap();
}
