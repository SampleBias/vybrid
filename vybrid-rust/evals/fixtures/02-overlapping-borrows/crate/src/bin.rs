/// A storage location that holds units of a single SKU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bin {
    id: String,
    sku: String,
    quantity: u32,
    capacity: u32,
}

impl Bin {
    /// Creates a bin. The starting quantity is capped at the capacity.
    pub fn new(id: &str, sku: &str, quantity: u32, capacity: u32) -> Self {
        Self {
            id: id.to_string(),
            sku: sku.to_string(),
            quantity: quantity.min(capacity),
            capacity,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn sku(&self) -> &str {
        &self.sku
    }

    pub fn quantity(&self) -> u32 {
        self.quantity
    }

    /// Units that still fit into the bin.
    pub fn free_space(&self) -> u32 {
        self.capacity - self.quantity
    }

    pub(crate) fn add(&mut self, units: u32) {
        self.quantity += units;
    }

    pub(crate) fn remove(&mut self, units: u32) {
        self.quantity -= units;
    }
}
