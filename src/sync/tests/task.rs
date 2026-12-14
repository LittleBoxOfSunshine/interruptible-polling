use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    thread::sleep,
    time::Duration,
};

use crate::sync::{PollingTaskBuilder, PollingTaskHandle};

#[test]
fn handle_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PollingTaskHandle>();
}

#[test]
fn cancel() {
    let (_counter, task) = wait_case();
    let _test = task.cancel();
}

fn wait_case() -> (Arc<AtomicU64>, PollingTaskHandle) {
    let (counter, task) = get_task_and_timer(true);
    sleep(Duration::from_millis(50));

    assert!(counter.load(SeqCst) > 1);
    (counter, task)
}

#[test]
fn poll() {
    let _ = wait_case();
}

#[test]
fn poll_no_wait() {
    let (counter, _task) = get_task_and_timer(false);
    sleep(Duration::from_millis(50));

    assert!(counter.load(SeqCst) > 1);
}

fn get_task_and_timer(wait: bool) -> (Arc<AtomicU64>, PollingTaskHandle) {
    let counter = Arc::new(AtomicU64::new(0));
    let counter_clone = counter.clone();

    let mut task_builder = PollingTaskBuilder::new();

    if wait {
        task_builder = task_builder.wait_for_clean_exit(None)
    }

    let task = task_builder.task(Duration::from_millis(1), move || {
        counter_clone.fetch_add(1, SeqCst);
    });

    (counter, task)
}

#[test]
fn mutable_task_with_fallible_spawn() -> std::io::Result<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut count = 0;
    let task = PollingTaskBuilder::new()
        .wait_for_clean_exit(None)
        .try_task(Duration::from_millis(1), move || {
            count += 1;
            tx.send(count).unwrap();
        })?;

    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
    task.cancel().unwrap();
    Ok(())
}

#[test]
fn default_drop_and_cancel_do_not_wait_for_running_task() {
    for explicit_cancel in [false, true] {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (exited_tx, exited_rx) = std::sync::mpsc::channel();
        let (cancelled_tx, cancelled_rx) = std::sync::mpsc::channel();
        let task = PollingTaskBuilder::new()
            .try_task_with_checker(Duration::ZERO, move |checker| {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                exited_tx.send(checker.is_running()).unwrap();
            })
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let canceller = std::thread::spawn(move || {
            if explicit_cancel {
                task.cancel().unwrap();
            } else {
                drop(task);
            }
            cancelled_tx.send(()).unwrap();
        });

        let cancelled = cancelled_rx.recv_timeout(Duration::from_secs(1));
        release_tx.send(()).unwrap();
        canceller.join().unwrap();
        assert!(cancelled.is_ok(), "default cancellation blocked");
        assert!(!exited_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(matches!(
            started_rx.recv_timeout(Duration::from_secs(2)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ));
    }
}

#[test]
fn clean_exit_waits_for_running_task() {
    for timeout in [None, Some(Duration::from_secs(5))] {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let task = PollingTaskBuilder::new().wait_for_clean_exit(timeout).task(
            Duration::from_secs(60),
            move || {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            },
        );
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let canceller = std::thread::spawn(move || {
            drop(task);
            done_tx.send(()).unwrap();
        });
        let before_release = done_rx.recv_timeout(Duration::from_millis(50));
        release_tx.send(()).unwrap();
        assert!(matches!(
            before_release,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        canceller.join().unwrap();
    }
}

#[test]
fn cancel_reports_timeout_without_panicking_on_drop() {
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (exited_tx, exited_rx) = std::sync::mpsc::channel();
    let task = PollingTaskBuilder::new()
        .wait_for_clean_exit(Some(Duration::from_millis(20)))
        .task(Duration::from_secs(60), move || {
            started_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            exited_tx.send(()).unwrap();
        });
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let result = task.cancel();
    release_tx.send(()).unwrap();
    assert!(result.is_err());
    exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();
}

#[test]
fn worker_panic_is_not_reported_as_timeout() {
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let task = PollingTaskBuilder::new()
        .wait_for_clean_exit(Some(Duration::from_secs(2)))
        .task(Duration::from_secs(60), move || {
            started_tx.send(()).unwrap();
            panic!("worker failed");
        });
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(task.cancel().is_ok());
}

#[test]
fn initial_delay_precedes_first_poll_and_preserves_interval() {
    let (tx, rx) = std::sync::mpsc::channel();
    let delay = Duration::from_millis(40);
    let interval = Duration::from_millis(20);
    let start = std::time::Instant::now();
    let task = PollingTaskBuilder::new()
        .initial_delay(delay)
        .wait_for_clean_exit(None)
        .task(interval, move || {
            tx.send(std::time::Instant::now()).unwrap()
        });

    let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let second = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(first.duration_since(start) >= delay);
    assert!(second.duration_since(first) >= interval);
    task.cancel().unwrap();
}

#[test]
fn cancellation_interrupts_initial_delay_without_polling() {
    let (polled_tx, polled_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let task = PollingTaskBuilder::new()
        .initial_delay(Duration::from_secs(60))
        .wait_for_clean_exit(None)
        .task(Duration::from_secs(60), move || {
            polled_tx.send(()).unwrap();
        });

    let canceller = std::thread::spawn(move || {
        task.cancel().unwrap();
        done_tx.send(()).unwrap();
    });
    done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    canceller.join().unwrap();
    assert!(matches!(
        polled_rx.recv_timeout(Duration::from_secs(2)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
// This is implicitly covered through the set time tests having very large wait periods, but
// keeping a dedicated test for clarity and to make the validation explicit.
fn early_clean_exit() {
    let counter = Arc::new(AtomicU64::new(0));
    let counter_clone = counter.clone();

    let _task = PollingTaskBuilder::new().wait_for_clean_exit(None).task(
        Duration::from_millis(5000),
        move || {
            counter_clone.fetch_add(1, SeqCst);
        },
    );
    sleep(Duration::from_millis(50));

    assert_eq!(1, counter.load(SeqCst))
}

#[test]
fn drop_while_running_blocks() {
    let (start_tx, start_rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let start_tx = Mutex::new(Some(start_tx));
    let stop_tx = Mutex::new(Some(stop_tx));

    {
        let _task = PollingTaskBuilder::new().wait_for_clean_exit(None).task(
            Duration::from_millis(5000),
            move || {
                start_tx.lock().unwrap().take().unwrap().send(()).unwrap();
                // Lazy, give enough delay to allow signal to propagate.
                sleep(Duration::from_millis(200));
                stop_tx.lock().unwrap().take().unwrap().send(()).unwrap();
            },
        );

        // Wait until thread reports alive, then drop
        start_rx.blocking_recv().unwrap();
    }

    // Background thread will still be alive, send signal to allow blocked
    stop_rx.blocking_recv().unwrap();
}

#[tokio::test]
async fn long_poll_exits_early() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Mutex::new(Some(tx));
    let (tx_exit, rx_exit) = tokio::sync::oneshot::channel();
    let tx_exit = Mutex::new(Some(tx_exit));

    {
        let _task = PollingTaskBuilder::new()
            .wait_for_clean_exit(None)
            .task_with_checker(Duration::from_millis(5000), move |checker| {
                if let Some(tx) = tx.lock().unwrap().take() {
                    tx.send(true).unwrap();

                    loop {
                        if !checker.is_running() {
                            break;
                        }
                    }

                    tx_exit.lock().unwrap().take().unwrap().send(true).unwrap();
                }
            });

        // Guarantee we polled at least once
        rx.await.unwrap();
    }

    // Ensure the long poll exits by signal, not by test going out of scope.
    rx_exit.await.unwrap();
}
