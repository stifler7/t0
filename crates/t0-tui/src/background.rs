use crate::actions;
use anyhow::{Result, anyhow};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use t0_orch::OrchEngine;
use t0_store::Store;
use t0_terminal::TerminalBackend;

pub const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Returns the Mint Braille spinner frame for an in-flight background job.
pub fn spinner_frame(started: Instant) -> char {
    let idx = (started.elapsed().as_millis() / 100) as usize % SPINNER_FRAMES.len();
    SPINNER_FRAMES[idx]
}

/// Callback provided by `t0-cli` to render a pairing QR and token-free address on demand.
pub type PairingProvider = Arc<dyn Fn() -> Result<(String, String)> + Send + Sync>;

/// Pairing payload delivered to the UI. `qr` is redacted in `Debug` so secrets never hit logs.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingDisplay {
    pub qr: String,
    pub addr: String,
}

impl fmt::Debug for PairingDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingDisplay")
            .field("qr", &"[REDACTED]")
            .field("addr", &self.addr)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BgJob {
    Cli {
        args: Vec<String>,
    },
    Shell {
        command: String,
    },
    Bot {
        name: String,
    },
    Quotas,
    Diff {
        dispatch_id: String,
    },
    Pair,
    ReviewLoop {
        run_id: String,
        name: String,
        spec: String,
        rounds: u32,
    },
    Comment {
        dispatch_id: String,
        file_path: String,
        line_num: Option<i64>,
        severity: String,
        body: String,
        send_to_pane: bool,
    },
}

impl BgJob {
    pub fn label(&self) -> String {
        match self {
            Self::Cli { args } => {
                if args.is_empty() {
                    "t0".to_string()
                } else {
                    format!("t0 {}", args.join(" "))
                }
            }
            Self::Shell { command } => format!("!{command}"),
            Self::Bot { name } => format!("t0 bot run {name}"),
            Self::Quotas => "Refreshing quotas".to_string(),
            Self::Diff { dispatch_id } => format!("Loading diff {dispatch_id}"),
            Self::Pair => "Generating pairing QR".to_string(),
            Self::ReviewLoop { name, rounds, .. } => {
                format!("Creating review loop {name} ({rounds}r)")
            }
            Self::Comment { dispatch_id, .. } => format!("Posting review on {dispatch_id}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BgOutput {
    Command {
        label: String,
        ok: bool,
        output: String,
        switch_to_cli: bool,
    },
    Diff {
        dispatch_id: String,
        payload: actions::DiffPayload,
    },
    Pairing(PairingDisplay),
    ReviewCreated {
        count: usize,
    },
    CommentSaved {
        delivered: bool,
    },
    UsageRefreshed,
}

#[derive(Debug)]
pub struct BgResult {
    pub label: String,
    pub outcome: Result<BgOutput>,
}

#[derive(Debug, Clone)]
pub struct PendingBgJob {
    pub label: String,
    pub started: Instant,
}

pub(crate) struct BgTask {
    pub job: BgJob,
    pub work_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    pub db_path: PathBuf,
    pub store: Option<Arc<Store>>,
    pub backend: Arc<dyn TerminalBackend>,
    pub pairing_provider: Option<PairingProvider>,
}

struct DropSignal(mpsc::SyncSender<()>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        let _ = self.0.try_send(());
    }
}

pub struct BackgroundWorker {
    job_tx: Option<mpsc::SyncSender<BgTask>>,
    result_rx: mpsc::Receiver<BgResult>,
    done_rx: Option<mpsc::Receiver<()>>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl BackgroundWorker {
    pub fn spawn() -> Self {
        let (job_tx, job_rx) = mpsc::sync_channel::<BgTask>(1);
        let (result_tx, result_rx) = mpsc::channel::<BgResult>();
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);

        let handle = thread::spawn(move || {
            let _done = DropSignal(done_tx);
            while let Ok(task) = job_rx.recv() {
                if cancel_worker.load(Ordering::Relaxed) {
                    break;
                }
                let label = task.job.label();
                let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    execute_task(task, &cancel_worker)
                })) {
                    Ok(res) => res,
                    Err(_) => Err(anyhow!("background task panicked")),
                };
                if cancel_worker.load(Ordering::Relaxed) {
                    break;
                }
                if result_tx.send(BgResult { label, outcome }).is_err() {
                    break;
                }
            }
        });

        Self {
            job_tx: Some(job_tx),
            result_rx,
            done_rx: Some(done_rx),
            cancel,
            handle: Some(handle),
        }
    }

    pub(crate) fn submit(&self, task: BgTask) -> Result<()> {
        let Some(ref tx) = self.job_tx else {
            return Err(anyhow!("background worker is shut down"));
        };
        match tx.try_send(task) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                Err(anyhow!("another background action is already in progress"))
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                Err(anyhow!("background worker disconnected"))
            }
        }
    }

    /// Drains all currently available results, reporting whether the result channel disconnected.
    pub fn drain_results(&self) -> (Vec<BgResult>, bool) {
        let mut out = Vec::new();
        let mut disconnected = false;
        loop {
            match self.result_rx.try_recv() {
                Ok(res) => out.push(res),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        (out, disconnected)
    }

    pub fn shutdown(&mut self) {
        self.shutdown_timeout(Duration::from_millis(500));
    }

    pub fn shutdown_timeout(&mut self, timeout: Duration) {
        self.cancel.store(true, Ordering::Relaxed);
        self.job_tx.take();
        let Some(handle) = self.handle.take() else {
            return;
        };
        if let Some(done_rx) = self.done_rx.take() {
            match done_rx.recv_timeout(timeout) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = handle.join();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Detach stuck worker thread instead of blocking exit indefinitely.
                }
            }
        }
    }
}

impl Drop for BackgroundWorker {
    fn drop(&mut self) {
        self.shutdown_timeout(Duration::from_millis(250));
    }
}

fn open_task_store(task: &BgTask) -> Option<Arc<Store>> {
    if let Some(ref store) = task.store {
        return Some(Arc::clone(store));
    }
    if !task.db_path.as_os_str().is_empty() && task.db_path.exists() {
        return Store::open(&task.db_path).ok().map(Arc::new);
    }
    None
}

fn execute_task(task: BgTask, cancel: &AtomicBool) -> Result<BgOutput> {
    if cancel.load(Ordering::Relaxed) {
        return Err(anyhow!("cancelled"));
    }
    let label = task.job.label();
    match task.job {
        BgJob::Cli { ref args } => {
            let (ok, output) = actions::run_t0_subcommand_with_cancel(
                args,
                &task.work_dir,
                task.config_path.as_deref(),
                Some(cancel),
            )?;
            Ok(BgOutput::Command {
                label,
                ok,
                output,
                switch_to_cli: true,
            })
        }
        BgJob::Shell { ref command } => {
            let (ok, output) =
                actions::run_shell_command_with_cancel(command, &task.work_dir, Some(cancel))?;
            Ok(BgOutput::Command {
                label,
                ok,
                output,
                switch_to_cli: true,
            })
        }
        BgJob::Bot { ref name } => {
            let args = vec!["bot".into(), "run".into(), name.clone()];
            let (ok, output) = actions::run_t0_subcommand_with_cancel(
                &args,
                &task.work_dir,
                task.config_path.as_deref(),
                Some(cancel),
            )?;
            Ok(BgOutput::Command {
                label,
                ok,
                output,
                switch_to_cli: false,
            })
        }
        BgJob::Quotas => {
            let args = vec!["usage".into(), "--quotas".into()];
            let (ok, output) = actions::run_t0_subcommand_with_cancel(
                &args,
                &task.work_dir,
                task.config_path.as_deref(),
                Some(cancel),
            )?;
            if ok {
                Ok(BgOutput::UsageRefreshed)
            } else {
                Ok(BgOutput::Command {
                    label: "t0 usage --quotas".to_string(),
                    ok: false,
                    output,
                    switch_to_cli: false,
                })
            }
        }
        BgJob::Diff { ref dispatch_id } => {
            let store = open_task_store(&task);
            let payload = actions::load_dispatch_diff_payload(store.as_deref(), dispatch_id)?;
            Ok(BgOutput::Diff {
                dispatch_id: dispatch_id.clone(),
                payload,
            })
        }
        BgJob::Pair => {
            let Some(ref provider) = task.pairing_provider else {
                return Err(anyhow!("Mobile pairing service unavailable"));
            };
            let (qr, addr) = provider()?;
            Ok(BgOutput::Pairing(PairingDisplay { qr, addr }))
        }
        BgJob::ReviewLoop {
            ref run_id,
            ref name,
            ref spec,
            rounds,
        } => {
            let store = open_task_store(&task).ok_or_else(|| anyhow!("store is unavailable"))?;
            let engine = OrchEngine::new(&store, task.backend.as_ref());
            let tasks = engine.create_review_loop(run_id, name, spec, None, None, rounds)?;
            Ok(BgOutput::ReviewCreated { count: tasks.len() })
        }
        BgJob::Comment {
            ref dispatch_id,
            ref file_path,
            line_num,
            ref severity,
            ref body,
            send_to_pane,
        } => {
            let store = open_task_store(&task).ok_or_else(|| anyhow!("store is unavailable"))?;
            let engine = OrchEngine::new(&store, task.backend.as_ref());
            let (_rec, delivered) = engine.comment_dispatch_with_delivery(
                dispatch_id,
                file_path,
                line_num,
                severity,
                body,
                send_to_pane,
            )?;
            Ok(BgOutput::CommentSaved { delivered })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_display_redacts_qr_in_debug_output() {
        let display = PairingDisplay {
            qr: "SECRET_TOKEN_QR_DATA".into(),
            addr: "http://100.64.0.1:7420/".into(),
        };
        let dbg = format!("{display:?}");
        assert!(!dbg.contains("SECRET_TOKEN_QR_DATA"), "dbg={dbg}");
        assert!(dbg.contains("[REDACTED]"), "dbg={dbg}");
        assert!(dbg.contains("100.64.0.1:7420"), "dbg={dbg}");
    }

    #[test]
    fn worker_shutdown_and_disconnection_do_not_deadlock() {
        let mut worker = BackgroundWorker::spawn();
        worker.shutdown();
        let (_items, disconnected) = worker.drain_results();
        assert!(disconnected);
    }

    struct DummyBackend;
    impl TerminalBackend for DummyBackend {
        fn name(&self) -> &'static str {
            "dummy"
        }
        fn capabilities(&self) -> t0_terminal::Capabilities {
            t0_terminal::Capabilities {
                can_list: false,
                can_spawn: false,
                can_read: false,
                can_send: false,
                can_focus: false,
                can_kill: false,
            }
        }
        fn self_pane_id(&self) -> Option<String> {
            None
        }
        fn list_panes(&self) -> Result<Vec<t0_terminal::PaneInfo>> {
            Ok(Vec::new())
        }
        fn get_text(&self, _: &str, _: Option<i32>, _: bool) -> Result<String> {
            Ok(String::new())
        }
        fn send_text(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn spawn_tab(&self, _: &std::path::Path, _: &[String]) -> Result<Option<String>> {
            Ok(None)
        }
        fn split_pane(
            &self,
            _: Option<&str>,
            _: t0_terminal::SplitDirection,
            _: u8,
            _: &std::path::Path,
            _: &[String],
        ) -> Result<Option<String>> {
            Ok(None)
        }
        fn focus_pane(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn kill_pane(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn worker_isolates_task_panics_and_stays_alive_for_next_job() {
        let worker = BackgroundWorker::spawn();
        let panic_provider: PairingProvider = Arc::new(|| panic!("boom-secret-payload"));
        worker
            .submit(BgTask {
                job: BgJob::Pair,
                work_dir: std::env::temp_dir(),
                config_path: None,
                db_path: PathBuf::new(),
                store: None,
                backend: Arc::new(DummyBackend),
                pairing_provider: Some(panic_provider),
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let first = loop {
            let (mut items, _) = worker.drain_results();
            if let Some(item) = items.pop() {
                break item;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for panic result"
            );
            thread::sleep(Duration::from_millis(10));
        };
        let err_msg = first.outcome.unwrap_err().to_string();
        assert_eq!(err_msg, "background task panicked");

        // Worker thread is still alive and serves the next job.
        let ok_provider: PairingProvider =
            Arc::new(|| Ok(("QR".into(), "http://100.64.0.1:7420".into())));
        worker
            .submit(BgTask {
                job: BgJob::Pair,
                work_dir: std::env::temp_dir(),
                config_path: None,
                db_path: PathBuf::new(),
                store: None,
                backend: Arc::new(DummyBackend),
                pairing_provider: Some(ok_provider),
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let second = loop {
            let (mut items, disconnected) = worker.drain_results();
            assert!(!disconnected);
            if let Some(item) = items.pop() {
                break item;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for second job"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(matches!(second.outcome, Ok(BgOutput::Pairing(_))));
    }

    #[test]
    fn worker_cancels_running_shell_job_and_shuts_down_promptly() {
        let mut worker = BackgroundWorker::spawn();
        #[cfg(windows)]
        let sleep_cmd = "Start-Sleep -Seconds 15".to_string();
        #[cfg(not(windows))]
        let sleep_cmd = "sleep 15".to_string();

        worker
            .submit(BgTask {
                job: BgJob::Shell { command: sleep_cmd },
                work_dir: std::env::temp_dir(),
                config_path: None,
                db_path: PathBuf::new(),
                store: None,
                backend: Arc::new(DummyBackend),
                pairing_provider: None,
            })
            .unwrap();

        thread::sleep(Duration::from_millis(150));
        let start = Instant::now();
        worker.shutdown_timeout(Duration::from_secs(3));
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "shutdown took too long: {:?}",
            start.elapsed()
        );
        let (_items, disconnected) = worker.drain_results();
        assert!(disconnected);
    }
}
