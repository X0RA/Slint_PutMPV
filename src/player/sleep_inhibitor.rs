//! Keep the display awake during playback. All platform handles are created
//! and released on one worker thread (required by the Windows backend). On
//! Linux Wayland sessions, a `zwp_idle_inhibit_manager_v1` inhibitor is also
//! bound to the Slint window's `wl_surface` on the UI thread.

#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "linux")]
use super::linux_inhibitor::KeepAwake;
#[cfg(not(target_os = "linux"))]
use keepawake::KeepAwake;
#[cfg(target_os = "linux")]
use tracing::debug;
use tracing::warn;

use crate::AppWindow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InhibitionKind {
    Display,
    #[cfg(target_os = "linux")]
    Idle,
}

pub(super) enum WorkerMessage {
    Playback(bool),
    #[cfg(target_os = "linux")]
    WaylandCoverage(bool),
}

pub struct SleepInhibitor {
    sender: Arc<Sender<WorkerMessage>>,
    #[cfg(target_os = "linux")]
    window: slint::Weak<AppWindow>,
    #[cfg(target_os = "linux")]
    desired_active: Arc<AtomicBool>,
}

impl SleepInhibitor {
    pub fn for_window(window: slint::Weak<AppWindow>) -> Self {
        #[cfg(not(target_os = "linux"))]
        let _ = window;

        let (sender, receiver) = mpsc::channel();
        let sender = Arc::new(sender);
        #[cfg(target_os = "linux")]
        super::wayland_inhibitor::attach(Arc::downgrade(&sender));

        std::thread::Builder::new()
            .name("playback-inhibitor".into())
            .spawn(move || run_worker(receiver, acquire, Duration::from_secs(5)))
            .expect("could not start playback inhibitor worker");

        Self {
            sender,
            #[cfg(target_os = "linux")]
            window,
            #[cfg(target_os = "linux")]
            desired_active: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn acquire(&self) {
        #[cfg(target_os = "linux")]
        {
            self.desired_active.store(true, Ordering::Release);
            self.sync_wayland();
        }
        let _ = self.sender.send(WorkerMessage::Playback(true));
    }

    pub fn release(&self) {
        #[cfg(target_os = "linux")]
        {
            self.desired_active.store(false, Ordering::Release);
            self.sync_wayland();
        }
        let _ = self.sender.send(WorkerMessage::Playback(false));
    }

    #[cfg(target_os = "linux")]
    fn sync_wayland(&self) {
        let desired = self.desired_active.clone();
        let _ = self.window.upgrade_in_event_loop(move |app| {
            super::wayland_inhibitor::set_active(&app, desired.load(Ordering::Acquire));
        });
    }
}

fn run_worker<T>(
    receiver: Receiver<WorkerMessage>,
    mut acquire: impl FnMut(InhibitionKind, bool) -> Option<T>,
    retry_interval: Duration,
) {
    #[cfg(target_os = "linux")]
    let mut display_covered = false;
    #[cfg(not(target_os = "linux"))]
    let display_covered = false;
    let mut active = false;
    let mut display = None;
    let mut display_attempted = false;
    #[cfg(target_os = "linux")]
    let mut idle_attempted = false;
    #[cfg(target_os = "linux")]
    let mut idle = None;
    loop {
        let display_missing = display.is_none() && !display_covered;
        #[cfg(target_os = "linux")]
        let missing = display_missing || idle.is_none();
        #[cfg(not(target_os = "linux"))]
        let missing = display_missing;
        // Wake on a timer only while a failed request actually needs retrying.
        let message = if active && missing {
            receiver.recv_timeout(retry_interval)
        } else {
            receiver.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        let first = match message {
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        for message in first.into_iter().chain(receiver.try_iter()) {
            match message {
                WorkerMessage::Playback(value) => active = value,
                #[cfg(target_os = "linux")]
                WorkerMessage::WaylandCoverage(value) => display_covered = value,
            }
        }
        if active {
            if display.is_none() && (!display_attempted || !display_covered) {
                display = acquire(
                    InhibitionKind::Display,
                    !display_attempted && !display_covered,
                );
                display_attempted = true;
            }
            // Linux's display and logind services can fail independently.
            // Keep whichever request succeeds and retry missing handles.
            #[cfg(target_os = "linux")]
            if idle.is_none() {
                idle = acquire(InhibitionKind::Idle, !idle_attempted);
                idle_attempted = true;
            }
        } else {
            #[cfg(target_os = "linux")]
            {
                idle = None;
                idle_attempted = false;
            }
            display = None;
            display_attempted = false;
        }
    }
}

#[cfg(target_os = "linux")]
fn acquire(kind: InhibitionKind, report_failure: bool) -> Option<KeepAwake> {
    match KeepAwake::acquire(kind) {
        Ok(handle) => Some(handle),
        Err(e) => {
            if report_failure {
                warn!(
                    ?kind,
                    "could not acquire playback inhibitor; will retry quietly: {e:?}"
                );
            } else {
                debug!(?kind, "playback inhibitor unavailable: {e:?}");
            }
            None
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn acquire(kind: InhibitionKind, report_failure: bool) -> Option<KeepAwake> {
    let result = keepawake::Builder::default()
        .display(kind == InhibitionKind::Display)
        .idle(true)
        .reason("Video playback")
        .app_name("PutMPV")
        .app_reverse_domain("io.github.x0ra.putmpv")
        .create();
    match result {
        Ok(handle) => Some(handle),
        Err(e) => {
            if report_failure {
                warn!(
                    ?kind,
                    "could not acquire playback inhibitor; will retry quietly: {e:?}"
                );
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    struct Handle(Sender<thread::ThreadId>);
    impl Drop for Handle {
        fn drop(&mut self) {
            self.0.send(thread::current().id()).unwrap();
        }
    }

    #[test]
    fn pause_resume_and_shutdown_release_handles_on_the_owner_thread() {
        let (commands, receiver) = mpsc::channel();
        let (created, creations) = mpsc::channel();
        let (dropped, drops) = mpsc::channel();
        let worker = thread::spawn(move || {
            run_worker(
                receiver,
                move |_, _| {
                    created.send(thread::current().id()).unwrap();
                    Some(Handle(dropped.clone()))
                },
                Duration::from_secs(5),
            )
        });
        let count = if cfg!(target_os = "linux") { 2 } else { 1 };
        for _ in 0..2 {
            commands.send(WorkerMessage::Playback(true)).unwrap();
            for _ in 0..count {
                assert_eq!(
                    creations.recv_timeout(Duration::from_secs(2)).unwrap(),
                    worker.thread().id()
                );
            }
            commands.send(WorkerMessage::Playback(false)).unwrap();
            for _ in 0..count {
                assert_eq!(
                    drops.recv_timeout(Duration::from_secs(2)).unwrap(),
                    worker.thread().id()
                );
            }
        }
        commands.send(WorkerMessage::Playback(true)).unwrap();
        for _ in 0..count {
            creations.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        drop(commands);
        for _ in 0..count {
            assert_eq!(
                drops.recv_timeout(Duration::from_secs(2)).unwrap(),
                worker.thread().id()
            );
        }
        worker.join().unwrap();
    }

    #[test]
    fn failed_display_request_is_retried_without_another_resume() {
        let (commands, receiver) = mpsc::channel();
        let (attempted, attempts) = mpsc::channel();
        let worker = thread::spawn(move || {
            run_worker(
                receiver,
                move |kind, report_failure| {
                    if kind == InhibitionKind::Display {
                        attempted.send(report_failure).unwrap();
                    }
                    None::<()>
                },
                Duration::from_millis(10),
            )
        });
        commands.send(WorkerMessage::Playback(true)).unwrap();
        assert!(attempts.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(!attempts.recv_timeout(Duration::from_secs(2)).unwrap());
        drop(commands);
        worker.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn covered_display_inhibitor_does_not_spin_retry_dbus() {
        let (commands, receiver) = mpsc::channel();
        let (attempted, attempts) = mpsc::channel();
        let worker = thread::spawn(move || {
            run_worker(
                receiver,
                move |kind, report_failure| {
                    if kind == InhibitionKind::Display {
                        attempted.send(report_failure).unwrap();
                        None
                    } else {
                        Some(())
                    }
                },
                Duration::from_millis(10),
            )
        });
        commands.send(WorkerMessage::WaylandCoverage(true)).unwrap();
        commands.send(WorkerMessage::Playback(true)).unwrap();
        // Tried once initially, then does not retry while externally covered.
        assert!(!attempts.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(attempts.recv_timeout(Duration::from_millis(60)).is_err());
        commands
            .send(WorkerMessage::WaylandCoverage(false))
            .unwrap();
        attempts.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(commands);
        worker.join().unwrap();
    }
}
