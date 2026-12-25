use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

// use agent_sandbox_protocol::{
//     ToolError, ToolErrorCode,
//     guest::{ActionOutcome, ActionReceipt, BRIDGE_MAX_BYTES},
// };
use jiff::Timestamp;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_IDS: usize = 4096;
const MAX_RECEIPTS: usize = 1024;
const MAX_ID_AGE_MS: i64 = 10 * 60 * 1000;
const MAX_FUTURE_SKEW_MS: i64 = 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCode {
    InvalidInput,
    StaleFrame,
    PolicyDenied,
    GuestError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed(FailureCode),
    Cancelled,
    OutcomeUnknown,
    NotFound,
}

pub struct StoredReceipt {
    pub boot_id: Uuid,
    pub action_id: Uuid,
    pub outcome: Outcome,
}

impl StoredReceipt {
    pub fn new(boot_id: Uuid, action_id: Uuid, outcome: Outcome) -> Arc<Self> {
        Arc::new(Self {
            boot_id,
            action_id,
            outcome,
        })
    }
}

pub type CompletionRx = watch::Receiver<Option<Arc<StoredReceipt>>>;

struct Running {
    id: Uuid,
    cancel: CancellationToken,
    result: watch::Sender<Option<Arc<StoredReceipt>>>,
}

#[derive(Default)]
pub struct Actions {
    boot_id: Uuid,
    running: Option<Running>,
    finished: HashMap<Uuid, Option<Arc<StoredReceipt>>>,
    order: VecDeque<Uuid>,
    // Advancing the clock watermark prevents replay even after the wall clock
    // steps backward and expired IDs have already been discarded.
    watermark_ms: i64,
    last_prune_ms: i64,
    unconfirmed: Option<(Uuid, Arc<StoredReceipt>)>,
}

pub enum Admission {
    Started(CancellationToken, CompletionRx),
    Finished(Arc<StoredReceipt>),
}

pub enum Cancellation {
    Wait(CompletionRx),
    Finished(Arc<StoredReceipt>),
}

#[derive(Clone, Copy)]
pub enum RegistryError {
    BadId,
    InFlight,
    Capacity,
    Expired,
    Unconfirmed,
}

impl Actions {
    pub fn new(boot_id: Uuid) -> Self {
        Self {
            boot_id,
            ..Self::default()
        }
    }

    pub fn start(
        &mut self,
        id: Uuid,
        shutdown: &CancellationToken,
    ) -> Result<Admission, RegistryError> {
        self.advance();
        if !self.fresh(id)? {
            return Err(RegistryError::Expired);
        }
        if let Some(receipt) = self.known(id) {
            return receipt.map(Admission::Finished);
        }
        if self.unconfirmed.is_some() {
            return Err(RegistryError::Unconfirmed);
        }
        if self.running.is_some() {
            return Err(RegistryError::InFlight);
        }
        if self.finished.len() == MAX_IDS {
            return Err(RegistryError::Capacity);
        }
        let cancel = shutdown.child_token();
        let (result, receiver) = watch::channel(None);
        self.running = Some(Running {
            id,
            cancel: cancel.clone(),
            result,
        });
        Ok(Admission::Started(cancel, receiver))
    }

    pub fn finish(&mut self, id: Uuid, receipt: Arc<StoredReceipt>) {
        let running = self
            .running
            .take()
            .expect("only the active action can finish");
        debug_assert_eq!(running.id, id);
        if receipt.outcome == Outcome::OutcomeUnknown {
            self.unconfirmed = Some((id, receipt.clone()));
        }
        self.remember(id, receipt.clone());
        running.result.send_replace(Some(receipt));
    }

    pub fn cancel(&mut self, id: Uuid) -> Result<Cancellation, RegistryError> {
        self.advance();
        if let Some(running) = self.running.as_ref().filter(|running| running.id == id) {
            running.cancel.cancel();
            return Ok(Cancellation::Wait(running.result.subscribe()));
        }
        if let Some(receipt) = self.known(id) {
            return receipt.map(Cancellation::Finished);
        }
        if !self.fresh(id)? {
            return Ok(Cancellation::Finished(StoredReceipt::new(
                self.boot_id,
                id,
                Outcome::NotFound,
            )));
        }
        if self.finished.len() + usize::from(self.running.is_some()) == MAX_IDS {
            return Err(RegistryError::Capacity);
        }
        // Cancellation may win the race against admission. Retain the result
        // throughout the entire window in which a delayed request can arrive.
        let receipt = StoredReceipt::new(self.boot_id, id, Outcome::Cancelled);
        self.remember(id, receipt.clone());
        Ok(Cancellation::Finished(receipt))
    }

    fn known(&self, id: Uuid) -> Option<Result<Arc<StoredReceipt>, RegistryError>> {
        if let Some((_, receipt)) = self
            .unconfirmed
            .as_ref()
            .filter(|(unknown, _)| *unknown == id)
        {
            return Some(Ok(receipt.clone()));
        }
        self.finished
            .get(&id)
            .map(|receipt| receipt.clone().ok_or(RegistryError::Expired))
    }

    fn remember(&mut self, id: Uuid, receipt: Arc<StoredReceipt>) {
        while self.order.len() >= MAX_RECEIPTS {
            let oldest = self.order.pop_front().expect("nonempty receipt queue");
            if let Some(slot) = self.finished.get_mut(&oldest) {
                *slot = None;
            }
        }
        self.order.push_back(id);
        self.finished.insert(id, Some(receipt));
    }

    fn advance(&mut self) {
        self.watermark_ms = self.watermark_ms.max(Timestamp::now().as_millisecond());
        if self.watermark_ms - self.last_prune_ms < 1000 {
            return;
        }
        self.last_prune_ms = self.watermark_ms;
        let cutoff = self.watermark_ms - MAX_ID_AGE_MS;
        self.finished.retain(|id, _| id_millis(*id) >= cutoff);
        self.order.retain(|id| self.finished.contains_key(id));
    }

    fn fresh(&self, id: Uuid) -> Result<bool, RegistryError> {
        let timestamp = id_millis(id);
        if id.get_version_num() != 7 || timestamp > self.watermark_ms + MAX_FUTURE_SKEW_MS {
            return Err(RegistryError::BadId);
        }
        Ok(timestamp >= self.watermark_ms - MAX_ID_AGE_MS)
    }

    pub fn lookup(&self, id: Uuid) -> ReceiptLookup {
        if self.running.as_ref().is_some_and(|run| run.id == id) {
            return ReceiptLookup::Running;
        }
        match self.known(id) {
            Some(Ok(receipt)) => ReceiptLookup::Finished(receipt),
            Some(Err(RegistryError::Expired)) => ReceiptLookup::Evicted,
            Some(Err(_)) | None => ReceiptLookup::Unknown,
        }
    }
}

fn id_millis(id: Uuid) -> i64 {
    (id.as_u128() >> 80) as i64
}

pub enum ReceiptLookup {
    Unknown,
    Running,
    Finished(Arc<StoredReceipt>),
    Evicted,
}

#[cfg(test)]
mod tests;
