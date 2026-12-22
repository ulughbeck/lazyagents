//! Program Status Protocol (OSC 7501), https://www.superlogical.com/rex/docs/build/program-status
//! Only send fixed values. A terminal can surface these outside the chat.

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Idle,
    Working,
    Permission,
    Question,
    Done,
    Error,
}

pub struct ProgramStatus {
    current: Option<Status>,
    progress: Option<Progress>,
}

impl ProgramStatus {
    pub fn new() -> Self {
        let enabled = super::enabled();
        if enabled {
            Status::Idle.send();
        }
        Self {
            current: enabled.then_some(Status::Idle),
            progress: None,
        }
    }

    pub fn set(&mut self, status: Status) {
        if let Some(current) = &mut self.current {
            if *current != status {
                if super::fallback_progress() {
                    self.progress = (status == Status::Working).then(Progress::start);
                }
                status.send();
                *current = status;
            }
        }
    }
}

impl Drop for ProgramStatus {
    fn drop(&mut self) {
        self.progress.take();
        if self.current.is_some() {
            report("clear");
        }
    }
}

impl Status {
    fn send(self) {
        report(match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Permission => "blocked:kind=permission",
            Self::Question => "blocked:kind=question",
            Self::Done => "done",
            Self::Error => "error",
        });
    }
}

fn report(state: &str) {
    // The spec permits sending reports even without a query reply.
    super::emit(&format!("\x1b]7501;state={state}:app=lazyagents\x1b\\"));
}

// OSC 9;4 progress expires on some terminals. Keep it alive during slow
// turns, then stop the writer before clearing to prevent a stale indicator.
struct Progress {
    stop: std::sync::mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Progress {
    fn start() -> Self {
        use std::sync::mpsc::{channel, RecvTimeoutError};
        let (stop, rx) = channel();
        let active = "\x1b]9;4;3\x07";
        super::emit(active);
        let worker = std::thread::spawn(move || {
            while let Err(RecvTimeoutError::Timeout) =
                rx.recv_timeout(std::time::Duration::from_secs(1))
            {
                super::emit(active);
            }
        });
        Self {
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        super::emit("\x1b]9;4;0\x07");
    }
}
