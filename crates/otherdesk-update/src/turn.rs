//! One update at a time, in the whole program: two paired computers may ask
//! for one at once, or one while the person presses "Restart to update".

use std::sync::atomic::{AtomicBool, Ordering};

/// Whether an update is being installed.
pub(crate) struct Turns(AtomicBool);

/// The app's button, a paired computer asking the app, and one asking the
/// service's screen host all take their turn here.
pub(crate) static UPDATE: Turns = Turns::new();

impl Turns {
    pub(crate) const fn new() -> Self {
        Turns(AtomicBool::new(false))
    }

    /// The turn to update, unless another update has it. Kept until dropped.
    pub(crate) fn take(&self) -> Option<Turn<'_>> {
        let free = self.0.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok();
        // Made only when it was free: dropping one gives the turn back.
        free.then(|| Turn(&self.0))
    }
}

pub(crate) struct Turn<'a>(&'a AtomicBool);

impl Turn<'_> {
    /// Never given back: setup is running, and replaces this program.
    pub(crate) fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_update_has_the_turn() {
        let turns = Turns::new();
        let first = turns.take().unwrap();
        assert!(turns.take().is_none());
        assert!(turns.take().is_none(), "asking doesn't give it back");
        drop(first);
        turns.take().expect("given back").keep();
        assert!(turns.take().is_none(), "setup took over");
    }

    #[test]
    fn of_many_asking_at_once_one_gets_it() {
        let turns = Turns::new();
        let start = std::sync::Barrier::new(8);
        let taken: usize = std::thread::scope(|s| {
            let asking: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        turns.take().map(Turn::keep).is_some()
                    })
                })
                .collect();
            asking.into_iter().map(|t| usize::from(t.join().unwrap())).sum()
        });
        assert_eq!(taken, 1);
    }
}
