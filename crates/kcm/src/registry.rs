//! One informer per watched resource, shared by every controller that asks for it.
//!
//! A resource is its list path plus field selector. The first request spawns the
//! informer; later requests get the same one, so the apiserver sees one LIST and one
//! WATCH however many controllers read it. A resource has exactly one cached shape:
//! controllers needing different fields of the same resource must share a projection
//! holding the union, and asking for a second shape is a bug that fails loudly.

use crate::{
    informer::{Config, Informer, Object, WatchClient},
    narrow::NarrowNs,
};
use politeia::HyperApiClient;
use std::{
    any::{type_name, Any},
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;

struct Entry {
    shape: &'static str,
    informer: Box<dyn Any + Send + Sync>,
}

pub struct Registry {
    client: WatchClient,
    informers: Mutex<HashMap<String, Entry>>,
    dead_tx: mpsc::UnboundedSender<String>,
    dead_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>,
}

impl Registry {
    pub fn new(client: Arc<HyperApiClient>) -> Self {
        let (dead_tx, dead_rx) = mpsc::unbounded_channel();
        Registry {
            client: WatchClient::new(client),
            informers: Mutex::default(),
            dead_tx,
            dead_rx: tokio::sync::Mutex::new(dead_rx),
        }
    }

    /// The shared informer for `cfg`'s resource, started on first use. Must run inside the
    /// runtime that will drive it.
    pub fn informer<T: Object>(&self, cfg: Config) -> Arc<Informer<T>> {
        let key = cfg.key();
        let mut all = self.informers.lock().unwrap();
        let Some(e) = all.get(&key) else {
            let inf = Arc::new(Informer::<T>::spawn(self.client.clone(), cfg));
            let (stopped, dead_tx) = (inf.stopped(), self.dead_tx.clone());
            tokio::spawn(async move {
                let _ = dead_tx.send(stopped.await);
            });
            all.insert(
                key,
                Entry {
                    shape: type_name::<T>(),
                    informer: Box::new(inf.clone()),
                },
            );
            return inf;
        };
        let (found, shape) = (
            e.informer.downcast_ref::<Arc<Informer<T>>>().cloned(),
            e.shape,
        );
        drop(all);
        found.unwrap_or_else(|| {
            panic!(
                "{key} is already cached as {shape}, not {}: share one projection per resource",
                type_name::<T>()
            )
        })
    }

    /// Resolves when any informer started through this registry has ended or panicked. Every
    /// controller reading it is then on a frozen cache, so the process must exit.
    pub async fn wait_informer_death(&self) -> String {
        self.dead_rx
            .lock()
            .await
            .recv()
            .await
            .expect("registry holds a sender")
    }

    pub fn namespaces(&self) -> Arc<Informer<NarrowNs>> {
        self.informer(Config::new("/api/v1/namespaces"))
    }

    /// How many distinct informers (and so watches) this process runs.
    pub fn len(&self) -> usize {
        self.informers.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
