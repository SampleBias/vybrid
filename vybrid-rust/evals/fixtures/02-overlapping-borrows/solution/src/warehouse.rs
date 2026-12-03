use crate::bin::Bin;
use crate::error::TransferError;

/// Proof of a completed transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub sku: String,
    pub units: u32,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Default)]
pub struct Warehouse {
    bins: Vec<Bin>,
    journal: Vec<String>,
}

impl Warehouse {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_bin(&mut self, bin: Bin) {
        self.bins.push(bin);
    }

    pub fn bin(&self, id: &str) -> Option<&Bin> {
        self.bins.iter().find(|bin| bin.id() == id)
    }

    fn bin_mut(&mut self, id: &str) -> Option<&mut Bin> {
        self.bins.iter_mut().find(|bin| bin.id() == id)
    }

    /// One line per completed transfer, oldest first.
    pub fn journal(&self) -> &[String] {
        &self.journal
    }

    /// Units of `sku` across every bin.
    pub fn total(&self, sku: &str) -> u32 {
        self.bins
            .iter()
            .filter(|bin| bin.sku() == sku)
            .map(Bin::quantity)
            .sum()
    }

    /// Moves `units` between two bins that hold the same SKU.
    /// Nothing changes unless the whole transfer can be carried out.
    pub fn transfer(&mut self, from: &str, to: &str, units: u32) -> Result<Receipt, TransferError> {
        // Validate through shared borrows and keep only the SKU, so that no
        // reference into `self.bins` is alive once the bins are updated.
        let source = self
            .bin(from)
            .ok_or_else(|| TransferError::UnknownBin(from.to_string()))?;
        if source.quantity() < units {
            return Err(TransferError::InsufficientStock {
                bin: from.to_string(),
                available: source.quantity(),
                requested: units,
            });
        }

        let target = self
            .bin(to)
            .ok_or_else(|| TransferError::UnknownBin(to.to_string()))?;
        if target.sku() != source.sku() {
            return Err(TransferError::SkuMismatch {
                from: from.to_string(),
                to: to.to_string(),
            });
        }
        if target.free_space() < units {
            return Err(TransferError::NoSpace {
                bin: to.to_string(),
                free: target.free_space(),
                requested: units,
            });
        }
        let sku = source.sku().to_string();

        self.bin_mut(from)
            .expect("source bin was found above")
            .remove(units);
        self.bin_mut(to)
            .expect("target bin was found above")
            .add(units);
        self.journal.push(format!("{sku} x{units} {from} -> {to}"));
        Ok(Receipt {
            sku,
            units,
            from: from.to_string(),
            to: to.to_string(),
        })
    }
}
