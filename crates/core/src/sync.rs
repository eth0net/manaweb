//! What a replace counts with, shared by the syncs that resolve against the
//! card cache.

/// Rows of one arm allowed to reach nothing before the sync is refused.
/// Wide by a long way against the live tables — `docs/products.md`.
const ALLOWED_MISSING: f64 = 0.01;

/// Below this many rows of an arm the share above means little: one miss is
/// already over it, so only an empty sync is refused.
const ENOUGH_READ: i64 = 100;

/// One arm's own tally, each arm reaching its rows by a different join.
///
/// Counted apart because one share over all of them hides the small arms:
/// board entries outnumber exact printings by two orders of magnitude, so the
/// whole of the latter can fail inside a share the former passes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Arm {
    pub read: i64,
    pub missing: i64,
}

impl Arm {
    /// One row read, and whether it reached what it named.
    pub(crate) fn saw(&mut self, reached: bool) {
        self.read += 1;
        if !reached {
            self.missing += 1;
        }
    }

    /// Rows that landed, which is what the cache holds of this arm.
    #[must_use]
    pub fn placed(self) -> i64 {
        self.read - self.missing
    }

    /// Whether this arm lost more than a sync should publish.
    #[expect(
        clippy::cast_precision_loss,
        reason = "a build of 2^53 rows is not the one being read"
    )]
    pub(crate) fn lost(self) -> bool {
        self.read >= ENOUGH_READ && self.missing as f64 > self.read as f64 * ALLOWED_MISSING
    }
}

#[cfg(test)]
mod tests {
    use super::{Arm, ENOUGH_READ};

    #[test]
    fn a_hundredth_of_an_arm_reaching_nothing_is_allowed() {
        let mut arm = Arm {
            read: ENOUGH_READ,
            missing: ENOUGH_READ / 100,
        };
        assert!(!arm.lost());

        arm.missing += 1;
        assert!(arm.lost());
    }

    /// Below that many rows one miss is already over the share, so it says
    /// nothing and the guard holds off.
    #[test]
    fn a_small_arm_is_judged_on_being_empty_alone() {
        let arm = Arm {
            read: ENOUGH_READ - 1,
            missing: ENOUGH_READ - 1,
        };
        assert!(!arm.lost());
    }

    #[test]
    fn what_landed_is_what_was_read_less_what_went() {
        let arm = Arm {
            read: 10,
            missing: 3,
        };
        assert_eq!(arm.placed(), 7);
    }
}
