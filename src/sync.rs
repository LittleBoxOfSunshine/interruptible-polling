use std::{
    io,
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{Receiver, RecvTimeoutError},
    },
    thread,
    time::Duration,
};

use crate::error::CancelPollingTaskTimeout;

struct SharedState {
    active: Mutex<bool>,
    signal: Arc<Condvar>,
}

impl SharedState {
    fn wait(&self, duration: Duration) -> bool {
        let (active, _) = self
            .signal
            .wait_timeout_while(self.active.lock().unwrap(), duration, |active| *active)
            .unwrap();
        *active
    }
}

#[must_use = "Dropping this handle will cancel the background task"]
/// When [`PollingTaskHandle`] is dropped, the background thread is signaled to perform a clean exit
/// at the first available opportunity. If the thread is currently sleeping, this will occur almost
/// immediately. If the closure is still running, it will happen immediately after the closure
/// finishes. By default, cancellation only signals shutdown and does not wait for the closure.
/// Waiting for completion is opt-in via [`PollingTaskBuilder::wait_for_clean_exit`].
///
/// The handle is [`Send`] and [`Sync`], so it can be stored directly in a shared owner such as
/// an [`Arc`] without an external mutex. Cancellation still consumes the handle; sharing it does
/// not provide cancellation through shared references. When owned through an `Arc`, dropping the
/// last strong reference cancels the task.
///
/// If the handle is configured to track exit with timeout and a timeout occurs, the drop will panic!
///
/// Any tracking is blocking, including when activated at drop time.
pub struct PollingTaskHandle {
    receiver: Mutex<Receiver<()>>,
    shared_state: Arc<SharedState>,
    wait_for_clean_exit: bool,
    timeout: Option<Duration>,
}

impl PollingTaskHandle {
    /// Cancel the task now, allowing the caller to decide how to handle timeout errors instead of
    /// panicking at drop time. Like dropping the handle, this only waits if configured with
    /// [`PollingTaskBuilder::wait_for_clean_exit`].
    pub fn cancel(mut self) -> Result<(), CancelPollingTaskTimeout> {
        self.cancel_impl()
    }

    fn cancel_impl(&mut self) -> Result<(), CancelPollingTaskTimeout> {
        let was_active = {
            let mut active = self.shared_state.active.lock().unwrap();
            std::mem::replace(&mut *active, false)
        };
        if was_active {
            self.shared_state.signal.notify_one();

            if self.wait_for_clean_exit {
                // The wrapper provides Sync; get_mut uses exclusive borrowing instead of locking.
                let receiver = self.receiver.get_mut().unwrap();
                match self.timeout {
                    None => {
                        // Disconnection also means the worker has exited (possibly by panicking).
                        let _ = receiver.recv();
                    }
                    Some(timeout) => {
                        if let Err(RecvTimeoutError::Timeout) = receiver.recv_timeout(timeout) {
                            return Err(CancelPollingTaskTimeout);
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

impl Drop for PollingTaskHandle {
    fn drop(&mut self) {
        self.cancel_impl()
            .expect("Polling thread didn't signal exit within timeout");
    }
}

#[derive(Clone)]
/// Allows the polling task to check if a request to exit was received mid-execution. The task
/// abstraction handles the signal promptly by interrupting sleeps, but it can't safely interrupt
/// your arbitrary lambda. If the lambda is long-running / iterative in some way, it should check
/// if the task is still running as needed to decrease cancellation latency.
pub struct TaskChecker<'a> {
    shared_state: &'a Arc<SharedState>,
}

impl<'a> TaskChecker<'a> {
    fn new(shared_state: &'a Arc<SharedState>) -> Self {
        Self { shared_state }
    }

    /// Checks if the polling task is still in a running state. Returns false when the owner has
    /// requested a clean exit. This should be checked periodically through iterative work. When
    /// false is returned, exit your closure as soon as possible.
    pub fn is_running(&self) -> bool {
        self.shared_state.active.lock().unwrap().to_owned()
    }
}

/// Configures a background polling thread with mutable callbacks.
///
/// Tasks execute immediately by default, then wait for their interval after each invocation.
/// Use [`Self::initial_delay`] to wait before the first invocation as well.
/// Cancellation is nonblocking unless [`Self::wait_for_clean_exit`] is enabled.
///
/// Each task constructor has a `try_` counterpart returning [`io::Result`] on thread spawn
/// failure. The original constructors panic on spawn failure, like [`thread::spawn`].
#[derive(Default)]
pub struct PollingTaskBuilder {
    wait_for_clean_exit: bool,
    timeout: Option<Duration>,
    initial_delay: Duration,
}

impl PollingTaskBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Waits before the first invocation. The default is zero (execute immediately).
    /// This delay is independent of subsequent intervals and is interrupted by cancellation.
    /// For self-updating tasks, it supplies the delay before the task returns its first interval.
    pub fn initial_delay(mut self, delay: Duration) -> Self {
        self.initial_delay = delay;
        self
    }

    /// Configures the final handle to track the exit of the background task when cancelled or
    /// dropped. See [`PollingTaskHandle`] for full details. Specifying a timeout is optional.
    /// Either way the operation in the handle is blocking.
    pub fn wait_for_clean_exit(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self.wait_for_clean_exit = true;
        self
    }

    fn try_into_polling_task_handle<F>(self, mut task: F) -> io::Result<PollingTaskHandle>
    where
        F: FnMut(&TaskChecker) -> Duration + Send + 'static,
    {
        let (sender, receiver) = std::sync::mpsc::channel();
        let signal = Arc::new(Condvar::new());
        let shared_state = Arc::new(SharedState {
            active: Mutex::new(true),
            signal: signal.clone(),
        });
        let shared_state_clone = shared_state.clone();

        thread::Builder::new().spawn(move || {
            let checker = TaskChecker::new(&shared_state_clone);
            let mut delay = self.initial_delay;
            while shared_state_clone.wait(delay) {
                delay = task(&checker);
            }

            // If owning thread is down, there's nothing we need to signal.
            let _ = sender.send(());
        })?;

        Ok(PollingTaskHandle {
            receiver: Mutex::new(receiver),
            shared_state,
            wait_for_clean_exit: self.wait_for_clean_exit,
            timeout: self.timeout,
        })
    }

    /// General purpose RAII polling task that executes a closure with a given frequency.
    pub fn task<F>(self, interval: Duration, task: F) -> PollingTaskHandle
    where
        F: FnMut() + Send + 'static,
    {
        self.try_task(interval, task)
            .expect("Failed to spawn polling thread")
    }

    /// Fallible version of [`Self::task`]. Returns the OS error if the thread cannot be spawned.
    pub fn try_task<F>(self, interval: Duration, mut task: F) -> io::Result<PollingTaskHandle>
    where
        F: FnMut() + Send + 'static,
    {
        self.try_task_with_checker(interval, move |_| task())
    }

    /// General purpose RAII polling task that executes a closure capable of early exiting with a
    /// given frequency. If your task is long-running or has iterations (say updating 10 cache
    /// entries sequentially), you can assert the managed task is still active to early exit during
    /// a clean exit.
    pub fn task_with_checker<F>(self, interval: Duration, task: F) -> PollingTaskHandle
    where
        F: FnMut(&TaskChecker) + Send + 'static,
    {
        self.try_task_with_checker(interval, task)
            .expect("Failed to spawn polling thread")
    }

    /// Fallible version of [`Self::task_with_checker`].
    /// Returns the OS error if the thread cannot be spawned.
    pub fn try_task_with_checker<F>(
        self,
        interval: Duration,
        mut task: F,
    ) -> io::Result<PollingTaskHandle>
    where
        F: FnMut(&TaskChecker) + Send + 'static,
    {
        self.try_into_polling_task_handle(move |checker| {
            task(checker);
            interval
        })
    }

    /// Executes a closure with a given frequency where the closure knows the next interval period.
    /// An example would be a polling thread monitoring for updates to a config file that includes a
    /// setting for how often to poll the file.
    pub fn self_updating_task<F>(self, task: F) -> PollingTaskHandle
    where
        F: FnMut() -> Duration + Send + 'static,
    {
        self.try_self_updating_task(task)
            .expect("Failed to spawn polling thread")
    }

    /// Fallible version of [`Self::self_updating_task`].
    /// Returns the OS error if the thread cannot be spawned.
    pub fn try_self_updating_task<F>(self, mut task: F) -> io::Result<PollingTaskHandle>
    where
        F: FnMut() -> Duration + Send + 'static,
    {
        self.try_self_updating_task_with_checker(move |_| task())
    }

    /// Executes a closure with a given frequency where the closure knows the next interval period.
    /// An example would be a polling thread monitoring for updates to a config file that includes a
    /// setting for how often to poll the file.
    ///
    /// If your task is long-running or has iterations (say updating 10 cache
    /// entries sequentially), you can assert the managed task is still active to early exit during
    /// a clean exit.
    pub fn self_updating_task_with_checker<F>(self, task: F) -> PollingTaskHandle
    where
        F: FnMut(&TaskChecker) -> Duration + Send + 'static,
    {
        self.try_self_updating_task_with_checker(task)
            .expect("Failed to spawn polling thread")
    }

    /// Fallible version of [`Self::self_updating_task_with_checker`].
    /// Returns the OS error if the thread cannot be spawned.
    pub fn try_self_updating_task_with_checker<F>(self, task: F) -> io::Result<PollingTaskHandle>
    where
        F: FnMut(&TaskChecker) -> Duration + Send + 'static,
    {
        self.try_into_polling_task_handle(task)
    }

    /// Executes a closure with a remotely sourced, potentially variable interval rate. The interval
    /// rate is retrieved from the given closure on every iteration.
    pub fn variable_task<D, F>(self, interval_fetcher: D, task: F) -> PollingTaskHandle
    where
        D: FnMut() -> Duration + Send + 'static,
        F: FnMut() + Send + 'static,
    {
        self.try_variable_task(interval_fetcher, task)
            .expect("Failed to spawn polling thread")
    }

    /// Fallible version of [`Self::variable_task`].
    /// Returns the OS error if the thread cannot be spawned.
    pub fn try_variable_task<D, F>(
        self,
        interval_fetcher: D,
        mut task: F,
    ) -> io::Result<PollingTaskHandle>
    where
        D: FnMut() -> Duration + Send + 'static,
        F: FnMut() + Send + 'static,
    {
        self.try_variable_task_with_checker(interval_fetcher, move |_| task())
    }

    /// Executes a closure with a remotely sourced, potentially variable interval rate. The interval
    /// rate is retrieved from the given closure on every iteration.
    ///
    /// If your task is long-running or has iterations (say updating 10 cache
    /// entries sequentially), you can assert the managed task is still active to early exit during
    /// a clean exit.
    pub fn variable_task_with_checker<D, F>(self, interval_fetcher: D, task: F) -> PollingTaskHandle
    where
        D: FnMut() -> Duration + Send + 'static,
        F: FnMut(&TaskChecker) + Send + 'static,
    {
        self.try_variable_task_with_checker(interval_fetcher, task)
            .expect("Failed to spawn polling thread")
    }

    /// Fallible version of [`Self::variable_task_with_checker`].
    /// Returns the OS error if the thread cannot be spawned.
    pub fn try_variable_task_with_checker<D, F>(
        self,
        mut interval_fetcher: D,
        mut task: F,
    ) -> io::Result<PollingTaskHandle>
    where
        D: FnMut() -> Duration + Send + 'static,
        F: FnMut(&TaskChecker) + Send + 'static,
    {
        self.try_into_polling_task_handle(move |checker| {
            task(checker);
            interval_fetcher()
        })
    }
}

/// General purpose RAII polling task that executes a closure with a given frequency.
pub fn fire_and_forget_polling_task<F>(interval: Duration, mut task: F)
where
    F: FnMut() + Send + 'static,
{
    thread::spawn(move || {
        loop {
            task();

            // There's no need to support a fast exit here, because there is no handle head for this
            // thread. Instead, we rely on that rust will kill the thread when the exe exits. This is
            // safe, because if a clean exit was needed the other offerings of the crate would be used.
            thread::sleep(interval);
        }
    });
}

/// Executes a closure with a given frequency where the closure knows the next interval period.
/// An example would be a polling thread monitoring for updates to a config file that includes a
/// setting for how often to poll the file.
pub fn self_updating_fire_and_forget_polling_task<F>(mut task: F)
where
    F: FnMut() -> Duration + Send + 'static,
{
    thread::spawn(move || {
        loop {
            thread::sleep(task());
        }
    });
}

/// Executes a closure with a remotely sourced, potentially variable interval rate. The interval
/// rate is retrieved from the given closure on every iteration.
pub fn variable_fire_and_forget_polling_task<D, F>(mut interval_fetcher: D, mut task: F)
where
    D: FnMut() -> Duration + Send + 'static,
    F: FnMut() + Send + 'static,
{
    thread::spawn(move || {
        loop {
            task();

            thread::sleep(interval_fetcher());
        }
    });
}

#[cfg(test)]
mod tests {
    mod fire_and_forget;
    mod self_updating_task;
    mod task;
    mod variable_task;
}
