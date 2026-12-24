//! What the models of shared data have in common.

use space_core::model::IrohEndpointId;

/// `SplitMix64`, so that a failing seed can be run again.
pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        usize::try_from((z ^ (z >> 31)) % bound as u64).unwrap()
    }

    /// `true` in one of `n` cases.
    pub fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    pub fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())].clone()
    }
}

/// Run `check` with every seed below `KLEYA_MODEL_SEEDS`, or `default`, from `KLEYA_MODEL_FIRST`.
/// The panic message of a failure starts with its seed.
pub fn for_seeds(default: u64, check: impl Fn(u64)) {
    let number = |name: &str| {
        std::env::var(name)
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
    };
    let first = number("KLEYA_MODEL_FIRST").unwrap_or(0);
    let seeds = number("KLEYA_MODEL_SEEDS").unwrap_or(default);
    for seed in first..first + seeds {
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(seed)));
        assert!(run.is_ok(), "seed {seed} fails");
    }
}

pub fn endpoint(host: usize) -> IrohEndpointId {
    IrohEndpointId::from_bytes([u8::try_from(host).unwrap() + 0xa1; 32])
}
