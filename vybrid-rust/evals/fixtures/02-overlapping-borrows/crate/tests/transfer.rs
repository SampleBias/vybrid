use stockroom::{Bin, TransferError, Warehouse};

fn warehouse() -> Warehouse {
    let mut warehouse = Warehouse::new();
    warehouse.add_bin(Bin::new("A1", "WIDGET", 40, 50));
    warehouse.add_bin(Bin::new("B4", "WIDGET", 5, 20));
    warehouse.add_bin(Bin::new("C2", "GASKET", 0, 100));
    warehouse
}

#[test]
fn moves_stock_between_bins() {
    let mut warehouse = warehouse();

    let receipt = warehouse.transfer("A1", "B4", 10).unwrap();

    assert_eq!(receipt.units, 10);
    assert_eq!(warehouse.bin("A1").unwrap().quantity(), 30);
    assert_eq!(warehouse.bin("B4").unwrap().quantity(), 15);
    assert_eq!(warehouse.total("WIDGET"), 45);
}

#[test]
fn refuses_to_mix_skus() {
    let mut warehouse = warehouse();

    let error = warehouse.transfer("A1", "C2", 1).unwrap_err();

    assert_eq!(
        error,
        TransferError::SkuMismatch {
            from: "A1".to_string(),
            to: "C2".to_string()
        }
    );
}
