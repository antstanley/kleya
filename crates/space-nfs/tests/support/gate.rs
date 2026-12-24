//! A gate whose answers a test sets, in place of the checks of leases.

use space_core::model::WorkspaceName;
use space_nfs::{LeaseGate, Writes};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};
use tokio::{sync::watch, time::timeout};

/// Far longer than anything here takes, so that only a hang reaches it.
const LIMIT: Duration = Duration::from_secs(30);

/// Gate that says what a test has set, and `Allowed` for every other workspace.
pub struct Switch {
    writes: Mutex<BTreeMap<WorkspaceName, Writes>>,
    holds: watch::Sender<bool>,
    /// How many changes it has held up.
    pub held: AtomicUsize,
}

impl LeaseGate for Switch {
    fn writes(&self, workspace: &WorkspaceName) -> Writes {
        let writes = self.writes.lock().unwrap();
        let writes = writes.get(workspace).copied().unwrap_or(Writes::Allowed);
        if writes == Writes::Held {
            self.held.fetch_add(1, Ordering::SeqCst);
        }
        writes
    }

    fn holds(&self) -> watch::Receiver<bool> {
        self.holds.subscribe()
    }
}

impl Default for Switch {
    fn default() -> Self {
        Self {
            writes: Mutex::default(),
            holds: watch::channel(false).0,
            held: AtomicUsize::new(0),
        }
    }
}

impl Switch {
    pub fn set(&self, workspace: &str, to: Writes) {
        let mut writes = self.writes.lock().unwrap();
        writes.insert(WorkspaceName::new(workspace).unwrap(), to);
        let holds = writes.values().any(|writes| *writes == Writes::Held);
        self.holds.send_replace(holds);
    }

    pub async fn wait_until_held(&self, count: usize) {
        let reached = async {
            while self.held.load(Ordering::SeqCst) < count {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(LIMIT, reached).await.unwrap();
    }
}
