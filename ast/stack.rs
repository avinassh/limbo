//! Stack checks for the recursive passes over a statement.
//!
//! A pass that recurses once for each level of a statement takes a [Guard] at
//! each level. The first guard on a thread sets the reserve: the stack that
//! must stay free to return an error. The guards inside it keep the same
//! reserve. Thus a statement that a pass parses inside another statement,
//! such as a policy condition that the translator reads back, keeps the
//! reserve of the outer statement.

/// The message of the error that a check of the stack gives.
pub const LIMIT_EXCEEDED: &str = "stack depth limit exceeded";

// The reserve of the outermost live Guard of this thread, or 0 when no Guard is
// alive. A Guard restores the value that it found when it drops, and guards are
// local variables, so the value is 0 again when a pass returns. Thus no value
// goes from one statement, session or database to the next. It keeps no memory.
#[cfg(feature = "stacker")]
// ast-grep-ignore: no-thread-local
thread_local! {
    static RESERVE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The check of the stack for one level of a recursive pass. Dropping the guard
/// ends the level.
#[must_use]
pub struct Guard {
    /// The reserve before this guard, or `None` when the stack was not measured.
    #[cfg(feature = "stacker")]
    previous: Option<usize>,
    // Drop must restore the reserve on the same thread.
    #[cfg(feature = "stacker")]
    thread: std::marker::PhantomData<*const ()>,
}

impl Guard {
    /// Fails with [LIMIT_EXCEEDED] when less stack than the reserve is left.
    /// The check passes when the stack cannot be measured.
    #[cfg(feature = "stacker")]
    pub fn enter() -> Result<Self, &'static str> {
        let previous = match left_and_reserve() {
            Some((left, reserve)) => {
                if left < reserve {
                    return Err(LIMIT_EXCEEDED);
                }
                Some(RESERVE.replace(reserve))
            }
            None => None,
        };
        Ok(Self {
            previous,
            thread: std::marker::PhantomData,
        })
    }

    /// Without the `stacker` feature, the check always passes.
    #[cfg(not(feature = "stacker"))]
    #[inline]
    pub fn enter() -> Result<Self, &'static str> {
        Ok(Self {})
    }
}

#[cfg(feature = "stacker")]
impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous {
            RESERVE.set(previous);
        }
    }
}

/// The stack that a check on this thread keeps free now, or `None` when the
/// stack cannot be measured. Code that checks the stack itself, such as the
/// Protobuf decoder of the PostgreSQL parser, uses it to stop at the same point
/// as a [Guard].
#[cfg(feature = "stacker")]
pub fn reserve() -> Option<usize> {
    left_and_reserve().map(|(_, reserve)| reserve)
}

/// The stack that is left now and the [reserve], from one reading of the stack.
#[cfg(feature = "stacker")]
fn left_and_reserve() -> Option<(usize, usize)> {
    // A reading of 0 means that the code runs on a stack that stacker does
    // not know, such as the stack of a task in a test scheduler.
    let left = stacker::remaining_stack().filter(|left| *left != 0)?;
    let reserve = match RESERVE.get() {
        // Leave enough room to return an error between two checks. A fixed
        // 256 KiB would refuse even SELECT 1 on a thread with a 128 KiB stack.
        0 => (left / 4).clamp(24 * 1024, 256 * 1024),
        reserve => reserve,
    };
    Some((left, reserve))
}

#[cfg(all(test, feature = "stacker"))]
mod tests {
    use super::*;

    /// Takes a guard and 1 KiB of stack at each level, until a check fails.
    /// Returns the depth of the failure.
    fn recurse(depth: usize) -> usize {
        let before = RESERVE.get();
        let Ok(_guard) = Guard::enter() else {
            // A failed check keeps the reserve of the caller.
            assert_eq!(RESERVE.get(), before);
            return depth;
        };
        let reserve = RESERVE.get();
        let frame = std::hint::black_box([0u8; 1024]);
        let failed_at = recurse(depth + 1);
        // The guards of the deeper levels restored the reserve of this level.
        assert_eq!(RESERVE.get(), reserve);
        std::hint::black_box(&frame);
        failed_at
    }

    #[test]
    fn a_deep_pass_stops_with_an_error_and_restores_the_reserve() {
        let depth = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                // Without a reading, every check passes and nothing stops the recursion.
                reserve()?;
                let depth = recurse(0);
                assert_eq!(RESERVE.get(), 0);
                Some(depth)
            })
            .unwrap()
            .join()
            .unwrap();
        if let Some(depth) = depth {
            // A debug build needs about 2.4 KiB for each level, so 256 KiB less
            // a reserve of 64 KiB has room for more than 50 levels.
            assert!(depth > 50, "stopped at depth {depth}");
        }
    }
}
