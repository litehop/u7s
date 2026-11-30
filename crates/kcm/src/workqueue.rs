//! Deduplicating key queue: a key added while it is already waiting is
//! collapsed into one sync, and a key added while it is being synced is
//! queued again, so the sync always sees the latest state.

use std::{
    collections::HashSet,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;

pub const RETRY: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct Queue {
    tx: mpsc::UnboundedSender<String>,
    waiting: Arc<Mutex<HashSet<String>>>,
}

pub struct Receiver {
    rx: mpsc::UnboundedReceiver<String>,
}

pub fn queue() -> (Queue, Receiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        Queue {
            tx,
            waiting: Arc::default(),
        },
        Receiver { rx },
    )
}

impl Queue {
    pub fn add(&self, key: impl Into<String>) {
        let key = key.into();
        if self.waiting.lock().unwrap().insert(key.clone()) {
            let _ = self.tx.send(key);
        }
    }

    pub fn add_after(&self, key: String, delay: Duration) {
        let q = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            q.add(key);
        });
    }
}

/// Syncs keys one at a time; a failed key is retried after a delay.
pub async fn run<F, Fut>(q: Queue, mut rx: Receiver, retry: Duration, sync: F)
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    while let Some(key) = rx.rx.recv().await {
        q.waiting.lock().unwrap().remove(&key);
        if let Err(e) = sync(key.clone()).await {
            tracing::warn!("sync {key} failed, retrying: {e}");
            q.add_after(key, retry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    #[tokio::test]
    async fn keys_added_while_waiting_collapse_into_one_sync() {
        let (q, rx) = queue();
        for _ in 0..5 {
            q.add("ns-a");
        }
        q.add("ns-b");
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let task = tokio::spawn(run(q, rx, RETRY, move |k| {
            let s = s.clone();
            async move {
                s.lock().unwrap().push(k);
                Ok(())
            }
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        task.abort();
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["ns-a", "ns-b"],
            "a burst of events for one namespace must not cause a sync (and an API write) per event"
        );
    }

    #[tokio::test]
    async fn key_added_during_its_own_sync_is_synced_again() {
        let (q, rx) = queue();
        q.add("ns");
        let runs = Arc::new(AtomicUsize::new(0));
        let (r, q2) = (runs.clone(), q.clone());
        let task = tokio::spawn(run(q, rx, Duration::ZERO, move |_| {
            let (r, q2) = (r.clone(), q2.clone());
            async move {
                if r.fetch_add(1, SeqCst) == 0 {
                    q2.add("ns");
                }
                Ok(())
            }
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        task.abort();
        assert_eq!(
            runs.load(SeqCst),
            2,
            "an event that lands mid-sync describes state the running sync may have missed"
        );
    }

    #[tokio::test]
    async fn failed_key_is_retried() {
        let (q, rx) = queue();
        q.add("ns");
        let runs = Arc::new(AtomicUsize::new(0));
        let r = runs.clone();
        let task = tokio::spawn(run(q, rx, Duration::from_millis(50), move |_| {
            let r = r.clone();
            async move {
                if r.fetch_add(1, SeqCst) == 0 {
                    Err("apiserver down".into())
                } else {
                    Ok(())
                }
            }
        }));
        tokio::time::sleep(Duration::from_millis(300)).await;
        task.abort();
        assert_eq!(
            runs.load(SeqCst),
            2,
            "a transient API error must not leave a namespace without its CA ConfigMap"
        );
    }
}
