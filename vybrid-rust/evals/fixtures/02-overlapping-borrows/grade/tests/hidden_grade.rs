use stockroom::{Bin, Receipt, TransferError, Warehouse};

fn warehouse() -> Warehouse {
    let mut warehouse = Warehouse::new();
    warehouse.add_bin(Bin::new("A1", "WIDGET", 40, 50));
    warehouse.add_bin(Bin::new("B4", "WIDGET", 5, 20));
    warehouse.add_bin(Bin::new("C2", "GASKET", 0, 100));
    warehouse
}

fn quantities(warehouse: &Warehouse) -> Vec<u32> {
    ["A1", "B4", "C2"]
        .iter()
        .map(|id| warehouse.bin(id).unwrap().quantity())
        .collect()
}

fn assert_refused(from: &str, to: &str, units: u32, expected: TransferError) {
    let mut warehouse = warehouse();

    assert_eq!(warehouse.transfer(from, to, units), Err(expected));
    assert_eq!(
        quantities(&warehouse),
        [40, 5, 0],
        "a refused transfer must not move stock"
    );
    assert!(
        warehouse.journal().is_empty(),
        "a refused transfer must not be journaled"
    );
}

#[test]
fn a_transfer_updates_both_bins_and_returns_a_receipt() {
    let mut warehouse = warehouse();

    let receipt = warehouse.transfer("A1", "B4", 15).unwrap();

    assert_eq!(
        receipt,
        Receipt {
            sku: "WIDGET".to_string(),
            units: 15,
            from: "A1".to_string(),
            to: "B4".to_string()
        }
    );
    assert_eq!(quantities(&warehouse), [25, 20, 0]);
    assert_eq!(warehouse.bin("B4").unwrap().free_space(), 0);
    assert_eq!(warehouse.total("WIDGET"), 45);
}

#[test]
fn completed_transfers_are_journaled_in_order() {
    let mut warehouse = warehouse();

    warehouse.transfer("A1", "B4", 10).unwrap();
    warehouse.transfer("B4", "A1", 3).unwrap();

    assert_eq!(
        warehouse.journal(),
        ["WIDGET x10 A1 -> B4", "WIDGET x3 B4 -> A1"]
    );
    assert_eq!(quantities(&warehouse), [33, 12, 0]);
}

#[test]
fn unknown_bins_are_refused() {
    assert_refused("Z9", "B4", 1, TransferError::UnknownBin("Z9".to_string()));
    assert_refused("A1", "Z9", 1, TransferError::UnknownBin("Z9".to_string()));
}

#[test]
fn a_short_source_is_refused() {
    assert_refused(
        "B4",
        "A1",
        6,
        TransferError::InsufficientStock {
            bin: "B4".to_string(),
            available: 5,
            requested: 6,
        },
    );
}

#[test]
fn a_full_target_is_refused() {
    assert_refused(
        "A1",
        "B4",
        16,
        TransferError::NoSpace {
            bin: "B4".to_string(),
            free: 15,
            requested: 16,
        },
    );
}

#[test]
fn mixed_skus_are_refused() {
    assert_refused(
        "A1",
        "C2",
        1,
        TransferError::SkuMismatch {
            from: "A1".to_string(),
            to: "C2".to_string(),
        },
    );
}

#[test]
fn lookups_still_hand_out_plain_references() {
    let warehouse = warehouse();

    let bin: Option<&Bin> = warehouse.bin("A1");
    let journal: &[String] = warehouse.journal();

    assert_eq!(bin.map(Bin::sku), Some("WIDGET"));
    assert!(journal.is_empty());
}

#[test]
fn the_warehouse_can_still_be_shared_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<Warehouse>();
}
