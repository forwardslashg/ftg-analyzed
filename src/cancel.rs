//! A cancellation flag that async code can wait on.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

use crate::llm::LlmError;

#[derive(Clone, Default, Debug)]
pub struct Cancel(Arc<(AtomicBool, Notify)>);

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0 .0.store(true, Ordering::SeqCst);
        self.0 .1.notify_waiters();
    }
    pub fn is_cancelled(&self) -> bool {
        self.0 .0.load(Ordering::SeqCst)
    }
    /// Resolves once `cancel` was called (immediately if it already was).
    pub async fn cancelled(&self) {
        loop {
            let n = self.0 .1.notified();
            if self.is_cancelled() {
                return;
            }
            n.await;
            if self.is_cancelled() {
                return;
            }
        }
    }
    /// Run `f` unless cancelled first; cancelling drops `f` (an HTTP request
    /// in flight is closed, so Ollama stops generating).
    pub async fn run<T>(&self, f: impl Future<Output = Result<T, LlmError>>) -> Result<T, LlmError> {
        if self.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        tokio::select! {
            r = f => r,
            _ = self.cancelled() => Err(LlmError::Cancelled),
        }
    }
}
