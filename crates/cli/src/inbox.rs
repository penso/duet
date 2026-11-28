//! The fallback that works with any harness: approved guest messages wait
//! here until the agent reads them with the `share_inbox` tool.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use tokio::sync::Notify;

/// Messages kept before the oldest is dropped.
const CAPACITY: usize = 50;

#[derive(Clone, Default)]
pub(crate) struct Inbox(Arc<Shared>);

#[derive(Default)]
struct Shared {
    queue: Mutex<VecDeque<String>>,
    arrived: Notify,
}

impl Inbox {
    fn lock(&self) -> MutexGuard<'_, VecDeque<String>> {
        self.0
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn push(&self, message: String) {
        let mut queue = self.lock();
        if queue.len() == CAPACITY {
            queue.pop_front();
        }
        queue.push_back(message);
        drop(queue);
        self.0.arrived.notify_waiters();
    }

    /// Wait until a message is waiting or `timeout` passes; whether one is.
    pub(crate) async fn wait(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.0.arrived.notified();
            tokio::pin!(notified);
            // Register before checking, so a push in between is not missed.
            notified.as_mut().enable();
            if !self.lock().is_empty() {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return false;
            }
        }
    }

    /// How many messages wait.
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }

    /// Every waiting message, oldest first, emptying the inbox.
    pub(crate) fn take(&self) -> Vec<String> {
        self.lock().drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_messages_in_order() {
        let inbox = Inbox::default();
        for i in 0..CAPACITY + 2 {
            inbox.push(i.to_string());
        }
        assert_eq!(inbox.len(), CAPACITY);
        let messages = inbox.take();
        assert_eq!(messages.len(), CAPACITY);
        assert_eq!(inbox.len(), 0);
        assert_eq!(messages.first().map(String::as_str), Some("2"));
        assert!(inbox.take().is_empty());
    }

    #[tokio::test]
    async fn wait_wakes_on_a_message_and_times_out() {
        let inbox = Inbox::default();
        assert!(!inbox.wait(Duration::from_millis(20)).await);
        let waiting = tokio::spawn({
            let inbox = inbox.clone();
            async move { inbox.wait(Duration::from_secs(5)).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        inbox.push("hi".into());
        assert!(matches!(waiting.await, Ok(true)));
        assert!(inbox.wait(Duration::from_secs(5)).await, "already waiting");
    }
}
