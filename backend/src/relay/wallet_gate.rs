//! Queue *before* checkout. Only the database decides cross-node ownership.
//! A narrow second lane lets the next bill prepare its own ledger row while
//! the first commits. Neither a busy wallet nor a cancelled waiter owns a pool slot.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};

static WALLETS: LazyLock<Mutex<HashMap<String, Weak<Semaphore>>>> =
    LazyLock::new(Default::default);
static ACTIVE: Semaphore = Semaphore::const_new(16);

pub(crate) struct Permit {
    _node: SemaphorePermit<'static>,
    _wallet: OwnedSemaphorePermit,
}

pub(crate) async fn enter(user_id: &str) -> Permit {
    let started = Instant::now();
    let lane = {
        let mut map = WALLETS.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= 1024 {
            map.retain(|_, lane| lane.strong_count() != 0);
        }
        match map.get(user_id).and_then(Weak::upgrade) {
            Some(lane) => lane,
            None => {
                let lane = Arc::new(Semaphore::new(2));
                map.insert(user_id.to_owned(), Arc::downgrade(&lane));
                lane
            }
        }
    };
    let wallet = lane.acquire_owned().await.expect("permanent wallet semaphore");
    let node = ACTIVE.acquire().await.expect("permanent node semaphore");
    let elapsed = started.elapsed().as_millis();
    if elapsed >= 1000 {
        tracing::warn!("[WalletGate] queued_ms={}", elapsed);
    }
    Permit { _node: node, _wallet: wallet }
}
