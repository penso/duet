//! The fallback that works with any harness: approved guest messages wait
//! here until the agent reads them with the `share_inbox` tool.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
};

/// Messages kept before the oldest is dropped.
const CAPACITY: usize = 50;

#[derive(Clone, Default)]
pub(crate) struct Inbox(Arc<Mutex<VecDeque<String>>>);

impl Inbox {
    fn lock(&self) -> MutexGuard<'_, VecDeque<String>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn push(&self, message: String) {
        let mut queue = self.lock();
        if queue.len() == CAPACITY {
            queue.pop_front();
        }
        queue.push_back(message);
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
        let messages = inbox.take();
        assert_eq!(messages.len(), CAPACITY);
        assert_eq!(messages.first().map(String::as_str), Some("2"));
        assert!(inbox.take().is_empty());
    }
}
