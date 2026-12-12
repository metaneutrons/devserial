//! The terminal view of a port, as the monitor and the window see it.
//!
//! The daemon keeps the screen; a surface only shows it and passes keys on.
//! Both surfaces go through this one link, so they read the screen the same
//! way and send keys in the same order. The screen is fetched by long poll
//! while the view is shown, and not at all while it is hidden.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use crate::ipc::IpcClient;
use crate::protocol::{RequestPayload, ResponsePayload};
use crate::terminal::{TermClient, TermClientKind, TermInput, TermScreen, TermView};

/// How long one poll waits for the screen to change before it asks again.
///
/// A poll that ends without a change still brings back who holds the
/// keyboard, which can change without any output.
const POLL_WAIT_MS: u64 = 1000;
/// The least time between two polls, so a device that never stops writing
/// does not turn the view into a busy loop.
const POLL_GAP: Duration = Duration::from_millis(30);
/// How long the link waits after a failed poll, or while the view is hidden.
const IDLE_GAP: Duration = Duration::from_millis(200);

/// What the key queue carries out, in order.
#[derive(Debug)]
enum Job {
    Input(Vec<TermInput>),
    Take,
    Release,
}

/// The terminal of one port, as a surface uses it.
pub struct TermLink {
    port: String,
    ipc: Arc<IpcClient>,
    runtime: tokio::runtime::Handle,
    client: TermClient,
    screen: watch::Receiver<Option<TermScreen>>,
    active: Arc<AtomicBool>,
    jobs: mpsc::UnboundedSender<Job>,
    error: Arc<Mutex<Option<String>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for TermLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TermLink")
            .field("client", &self.client)
            .field("active", &self.active.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl TermLink {
    /// Start the link for `port`, inactive until a view is shown.
    #[must_use]
    pub fn start(
        port: &str,
        ipc: &Arc<IpcClient>,
        runtime: &tokio::runtime::Handle,
        kind: TermClientKind,
    ) -> Self {
        let client = TermClient::this_process(kind);
        let active = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let (screen_tx, screen) = watch::channel(None);
        let (jobs, job_rx) = mpsc::unbounded_channel();
        let poller = runtime.spawn(poll_screen(
            port.to_string(),
            Arc::clone(ipc),
            Arc::clone(&active),
            screen_tx,
        ));
        let sender = runtime.spawn(send_jobs(
            port.to_string(),
            Arc::clone(ipc),
            client.clone(),
            job_rx,
            Arc::clone(&error),
        ));
        Self {
            port: port.to_string(),
            ipc: Arc::clone(ipc),
            runtime: runtime.clone(),
            client,
            screen,
            active,
            jobs,
            error,
            tasks: vec![poller, sender],
        }
    }

    /// Who this surface is to the daemon.
    #[must_use]
    pub const fn client(&self) -> &TermClient {
        &self.client
    }

    /// The screen as last fetched, `None` before the first answer.
    #[must_use]
    pub fn screen(&self) -> Option<TermScreen> {
        self.screen.borrow().clone()
    }

    /// Watch on the screen, for a surface that redraws when it changes.
    #[must_use]
    pub fn watch(&self) -> watch::Receiver<Option<TermScreen>> {
        self.screen.clone()
    }

    /// Show or hide the view. Hiding it lets go of the keyboard.
    pub fn set_active(&self, active: bool) {
        let was = self.active.swap(active, Ordering::Relaxed);
        if was && !active {
            self.release();
        }
    }

    /// Whether the view is shown.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Type into the terminal. Keys go out in the order they were given.
    pub fn send(&self, input: Vec<TermInput>) {
        if !input.is_empty() {
            let _ = self.jobs.send(Job::Input(input));
        }
    }

    /// Take the keyboard over from whoever holds it.
    pub fn take(&self) {
        let _ = self.jobs.send(Job::Take);
    }

    /// Let go of the keyboard.
    pub fn release(&self) {
        let _ = self.jobs.send(Job::Release);
    }

    /// Hide the view and let go of the keyboard before returning.
    ///
    /// For a surface that is closing: the queue would not get to it before
    /// the process ends. Must not be called from inside the runtime.
    pub fn finish(&self) {
        let was = self.active.swap(false, Ordering::Relaxed);
        if !was {
            return;
        }
        let request = RequestPayload::TermRelease {
            port: self.port.clone(),
            client: self.client.id.clone(),
        };
        let ipc = Arc::clone(&self.ipc);
        let _ = self.runtime.block_on(async move {
            tokio::time::timeout(Duration::from_secs(1), ipc.send(request)).await
        });
    }

    /// The last refusal or failure, once. A surface shows it in its status bar.
    #[must_use]
    pub fn take_error(&self) -> Option<String> {
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Whether this surface holds the keyboard on the last fetched screen.
    #[must_use]
    pub fn holds_keyboard(&self) -> bool {
        self.screen.borrow().as_ref().is_some_and(|screen| {
            screen
                .keyboard
                .as_ref()
                .is_some_and(|holder| holder.client.id == self.client.id)
        })
    }

    /// One line on the keyboard for a status bar.
    #[must_use]
    pub fn keyboard_label(&self) -> String {
        keyboard_label(self.screen.borrow().as_ref(), &self.client)
    }
}

impl Drop for TermLink {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// One line on the keyboard of `screen` as `me` sees it.
#[must_use]
pub fn keyboard_label(screen: Option<&TermScreen>, me: &TermClient) -> String {
    match screen.and_then(|screen| screen.keyboard.as_ref()) {
        None => "keyboard: free".to_string(),
        Some(holder) if holder.client.id == me.id => "keyboard: yours".to_string(),
        Some(holder) => holder.describe(),
    }
}

async fn poll_screen(
    port: String,
    ipc: Arc<IpcClient>,
    active: Arc<AtomicBool>,
    screen: watch::Sender<Option<TermScreen>>,
) {
    let mut seen: Option<u64> = None;
    loop {
        if screen.is_closed() {
            return;
        }
        if !active.load(Ordering::Relaxed) {
            // The next view starts from a fresh screen, not from a wait on
            // the one shown last time.
            seen = None;
            tokio::time::sleep(IDLE_GAP).await;
            continue;
        }
        let view = TermView {
            styles: true,
            history: 0,
            after_generation: seen,
            wait_ms: seen.map(|_| POLL_WAIT_MS),
        };
        let request = RequestPayload::TermScreen {
            port: port.clone(),
            view,
        };
        if let Ok(ResponsePayload::Terminal(now)) = ipc.send(request).await {
            seen = Some(now.generation);
            screen.send_if_modified(|current| {
                if current.as_ref() == Some(&now) {
                    false
                } else {
                    *current = Some(now);
                    true
                }
            });
            tokio::time::sleep(POLL_GAP).await;
        } else {
            seen = None;
            tokio::time::sleep(IDLE_GAP).await;
        }
    }
}

async fn send_jobs(
    port: String,
    ipc: Arc<IpcClient>,
    client: TermClient,
    mut jobs: mpsc::UnboundedReceiver<Job>,
    error: Arc<Mutex<Option<String>>>,
) {
    while let Some(job) = jobs.recv().await {
        let request = match job {
            Job::Input(mut input) => {
                // Keys typed while the last request was on its way go out
                // together, which keeps a fast typist from queueing up.
                while let Ok(Job::Input(more)) = jobs.try_recv().map_err(|_| ()) {
                    input.extend(more);
                }
                RequestPayload::TermKeys {
                    port: port.clone(),
                    client: client.clone(),
                    input,
                    take: false,
                }
            }
            Job::Take => RequestPayload::TermKeys {
                port: port.clone(),
                client: client.clone(),
                input: Vec::new(),
                take: true,
            },
            Job::Release => RequestPayload::TermRelease {
                port: port.clone(),
                client: client.id.clone(),
            },
        };
        if let Err(e) = ipc.send(request).await {
            *error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(e.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::KeyboardHolder;

    fn screen_held_by(id: &str) -> TermScreen {
        let terminal = crate::terminal::Terminal::new(crate::terminal::TerminalConfig::default());
        let mut screen = terminal.snapshot(&TermView::default());
        screen.keyboard = Some(KeyboardHolder {
            client: TermClient {
                id: id.to_string(),
                kind: TermClientKind::Mcp,
            },
            idle_ms: 0,
            expires_in_ms: 30_000,
        });
        screen
    }

    #[test]
    fn the_label_tells_mine_from_someone_elses() {
        let me = TermClient {
            id: "tui-1".to_string(),
            kind: TermClientKind::Tui,
        };
        assert_eq!(keyboard_label(None, &me), "keyboard: free");
        assert_eq!(
            keyboard_label(Some(&screen_held_by("tui-1")), &me),
            "keyboard: yours"
        );
        assert_eq!(
            keyboard_label(Some(&screen_held_by("mcp-2")), &me),
            "keyboard: MCP agent (mcp-2), free in 30 s"
        );
    }
}
