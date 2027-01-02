use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;

#[test]
fn querying_does_not_cancel_or_reserve() {
    let boot = Uuid::now_v7();
    let id = Uuid::now_v7();
    let mut actions = Actions::new(boot);
    let shutdown = CancellationToken::new();

    assert!(matches!(actions.lookup(id), ReceiptLookup::Unknown));
    let Ok(Admission::Started(token, rx)) = actions.start(id, &shutdown) else {
        panic!("lookup consumed the action ID");
    };
    assert!(rx.borrow().is_none());
    assert!(matches!(actions.lookup(id), ReceiptLookup::Running));
    assert!(!token.is_cancelled());

    let receipt = StoredReceipt::new(boot, id, Outcome::Succeeded);
    actions.finish(id, receipt.clone());
    let ReceiptLookup::Finished(found) = actions.lookup(id) else {
        panic!("missing receipt");
    };
    assert!(Arc::ptr_eq(&found, &receipt));
    assert_eq!(found.boot_id, boot);
    assert_eq!(found.action_id, id);
    assert_eq!(found.outcome, Outcome::Succeeded);
    assert!(matches!(
        actions.start(id, &shutdown),
        Ok(Admission::Finished(_))
    ));
}

#[test]
fn cancel_before_start_blocks_late_delivery() {
    let mut actions = Actions::new(Uuid::now_v7());
    let id = Uuid::now_v7();
    let Ok(Cancellation::Finished(cancelled)) = actions.cancel(id) else {
        panic!("cancel before start finishes the id");
    };
    assert_eq!(cancelled.outcome, Outcome::Cancelled);
    let Ok(Admission::Finished(finished)) = actions.start(id, &CancellationToken::new()) else {
        panic!("late start returns the cancelled receipt");
    };
    assert_eq!(finished.action_id, id);
}

#[test]
fn evicted_body_still_occupies_the_id() {
    let mut actions = Actions::new(Uuid::now_v7());
    let id = Uuid::now_v7();
    actions.finished.insert(id, None);
    assert!(matches!(actions.lookup(id), ReceiptLookup::Evicted));
    let result = actions.start(id, &CancellationToken::new());
    assert!(matches!(result, Err(RegistryError::Expired)));
}

#[test]
fn unknown_outcome_blocks_next_action() {
    let boot = Uuid::now_v7();
    let mut actions = Actions::new(boot);
    let id = Uuid::now_v7();
    let shutdown = CancellationToken::new();
    assert!(matches!(
        actions.start(id, &shutdown),
        Ok(Admission::Started(..))
    ));
    actions.finish(id, StoredReceipt::new(boot, id, Outcome::Unknown));
    assert!(matches!(
        actions.start(Uuid::now_v7(), &shutdown),
        Err(RegistryError::Unconfirmed)
    ));
}

#[test]
fn eviction_keeps_the_id_reserved() {
    let mut actions = Actions::new(Uuid::now_v7());
    let first = Uuid::now_v7();
    assert!(actions.cancel(first).is_ok());
    for _ in 0..MAX_RECEIPTS {
        assert!(actions.cancel(Uuid::now_v7()).is_ok());
    }
    assert!(matches!(actions.lookup(first), ReceiptLookup::Evicted));
    assert!(matches!(
        actions.start(first, &CancellationToken::new()),
        Err(RegistryError::Expired)
    ));
}
