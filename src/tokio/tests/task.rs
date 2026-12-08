use std::{
    sync::{
        atomic::{AtomicU64, Ordering::SeqCst},
        Arc, Mutex,
    },
    time::Duration,
};

use tokio::time::sleep;

use crate::tokio::{PollingTaskBuilder, PollingTaskHandle};

#[tokio::test]
async fn cancel() {
    let (_counter, task) = wait_case().await;
    let _test = task.cancel().await;
}

#[tokio::test]
async fn checker_reports_running_until_cancel() {
    let (checker, task) = task_with_observable_checker().await;
    let cloned_checker = checker.clone();
    assert!(checker.is_running());
    assert!(cloned_checker.is_running());

    task.cancel().await.unwrap();

    assert!(!checker.is_running());
    assert!(!cloned_checker.is_running());
}

#[tokio::test]
async fn checker_reports_running_until_drop() {
    let (checker, task) = task_with_observable_checker().await;
    assert!(checker.is_running());

    drop(task);

    assert!(!checker.is_running());
}

async fn task_with_observable_checker() -> (crate::tokio::TaskChecker, PollingTaskHandle) {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    let task =
        PollingTaskBuilder::new().task_with_checker(Duration::from_secs(5000), move |checker| {
            let sender = sender.clone();
            async move {
                sender.send(checker).await.unwrap();
            }
        });
    let checker = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("polling task did not start")
        .expect("polling task exited without sending its checker");
    (checker, task)
}

async fn wait_case() -> (Arc<AtomicU64>, PollingTaskHandle) {
    let (counter, task) = get_task_and_timer(true);
    sleep(Duration::from_millis(50)).await;

    assert!(counter.load(SeqCst) > 1);
    (counter, task)
}

#[tokio::test]
async fn poll() {
    let _ = wait_case().await;
}

#[tokio::test]
async fn poll_no_wait() {
    let (counter, _task) = get_task_and_timer(false);
    sleep(Duration::from_millis(50)).await;

    assert!(counter.load(SeqCst) > 1);
}

fn get_task_and_timer(wait: bool) -> (Arc<AtomicU64>, PollingTaskHandle) {
    let counter = Arc::new(AtomicU64::new(0));
    let counter_clone = counter.clone();

    let mut task_builder = PollingTaskBuilder::new();

    if wait {
        task_builder = task_builder.track_for_clean_exit_within(Duration::from_millis(100));
    }

    let task = task_builder.task(Duration::from_millis(1), move || {
        let counter = counter_clone.clone();
        async move {
            counter.fetch_add(1, SeqCst);
        }
    });

    (counter, task)
}

#[tokio::test]
// This is implicitly covered through the set time tests having very large wait periods, but
// keeping a dedicated test for clarity and to make the validation explicit.
async fn early_clean_exit() {
    let counter = Arc::new(AtomicU64::new(0));
    let counter_clone = counter.clone();

    let _task = PollingTaskBuilder::new()
        .track_for_clean_exit_within(Duration::from_millis(100))
        .task(Duration::from_millis(5000), move || {
            let counter = counter_clone.clone();
            async move {
                counter.fetch_add(1, SeqCst);
            }
        });
    sleep(Duration::from_millis(50)).await;

    assert_eq!(1, counter.load(SeqCst))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_while_running_blocks() {
    let (start_tx, start_rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let start_tx = Arc::new(Mutex::new(Some(start_tx)));
    let stop_tx = Arc::new(Mutex::new(Some(stop_tx)));

    {
        let _task = PollingTaskBuilder::new()
            .track_for_clean_exit_within(Duration::from_millis(500))
            .task(Duration::from_millis(5000), move || {
                let start_tx_clone = start_tx.clone();
                let stop_tx_clone = stop_tx.clone();
                async move {
                    start_tx_clone
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap()
                        .send(())
                        .unwrap();

                    // Lazy, give enough delay to allow signal to propagate. Intentionally using the
                    // wrong sleep here.
                    std::thread::sleep(Duration::from_millis(200));
                    stop_tx_clone
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap()
                        .send(())
                        .unwrap();
                    ()
                }
            });

        // Wait until thread reports alive, then drop
        start_rx.await.unwrap();
    }

    // Background thread will still be alive, send signal to allow blocked
    stop_rx.await.unwrap();
}

#[tokio::test]
async fn long_poll_exits_early() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let (tx_exit, rx_exit) = tokio::sync::oneshot::channel();
    let tx_exit = Arc::new(Mutex::new(Some(tx_exit)));

    {
        let _task = PollingTaskBuilder::new()
            .track_for_clean_exit_within(Duration::from_millis(100))
            .task_with_checker(Duration::from_millis(5000), move |checker| {
                let tx_clone = tx.clone();
                let tx_exit_clone = tx_exit.clone();

                async move {
                    let tx = tx_clone.lock().unwrap().take();
                    if let Some(tx) = tx {
                        tx.send(true).unwrap();

                        loop {
                            if !checker.is_running() {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }

                        tx_exit_clone
                            .lock()
                            .unwrap()
                            .take()
                            .unwrap()
                            .send(true)
                            .unwrap();
                    }
                }
            });

        // Guarantee we polled at least once
        rx.await.unwrap();
    }

    // Ensure the long poll exits by signal, not by test going out of scope.
    rx_exit.await.unwrap();
}
