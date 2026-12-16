//! Serialize commands with queue admission for one job at a time. Never abort
//! a worker in the middle of a file write or a blocking database operation.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{watch, Mutex as AsyncMutex};

use super::FetchError;
use crate::db::JobAction;

type Slot = AsyncMutex<Option<watch::Sender<Option<JobAction>>>>;

#[derive(Default)]
pub(crate) struct Controls(Mutex<HashMap<i64, Weak<Slot>>>);

impl Controls {
    pub(crate) fn slot(&self, job_id: i64) -> Arc<Slot> {
        let mut slots = self.0.lock().expect("job controls poisoned");
        if let Some(slot) = slots.get(&job_id).and_then(Weak::upgrade) {
            return slot;
        }
        slots.retain(|_, slot| slot.strong_count() > 0);
        let slot = Arc::new(Slot::default());
        slots.insert(job_id, Arc::downgrade(&slot));
        slot
    }
}

pub(super) struct Stop(watch::Receiver<Option<JobAction>>);

impl Stop {
    pub(super) fn channel() -> (watch::Sender<Option<JobAction>>, Self) {
        let (tx, rx) = watch::channel(None);
        (tx, Self(rx))
    }

    pub(super) fn check(&self) -> Result<(), FetchError> {
        if self.0.borrow().is_some() {
            Err(FetchError::Stopped)
        } else {
            Ok(())
        }
    }

    pub(super) fn pausing(&self) -> bool {
        *self.0.borrow() == Some(JobAction::Pause)
    }

    pub(super) fn canceling(&self) -> bool {
        *self.0.borrow() == Some(JobAction::Cancel)
    }

    /// Interrupt network, retry, or read waits, including stalled origins.
    pub(super) async fn until<T>(
        &mut self,
        work: impl Future<Output = T>,
    ) -> Result<T, FetchError> {
        tokio::select! {
            biased;
            _ = self.0.changed() => Err(FetchError::Stopped),
            value = work => Ok(value),
        }
    }
}
