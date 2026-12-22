//! How many connections computers that aren't paired may have here at once.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};

/// Room for so many connections, and so many from each address.
#[derive(Clone)]
pub(crate) struct Slots(Arc<Room>);

struct Room {
    most: usize,
    most_each: usize,
    taken: Mutex<HashMap<IpAddr, usize>>,
}

/// One connection's place, free again once dropped.
pub(crate) struct Slot {
    room: Arc<Room>,
    ip: IpAddr,
}

impl Room {
    fn taken(&self) -> MutexGuard<'_, HashMap<IpAddr, usize>> {
        self.taken.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Slots {
    pub fn new(most: usize, most_each: usize) -> Slots {
        Slots(Arc::new(Room { most, most_each, taken: Mutex::default() }))
    }

    /// A place for a connection from `ip`, unless they are all taken. This
    /// computer's own address stands for others too (connections over the
    /// internet reach the screen host from it): only the total counts there.
    pub fn take(&self, ip: IpAddr) -> Option<Slot> {
        let ip = ip.to_canonical();
        let mut taken = self.0.taken();
        let from_it = taken.get(&ip).copied().unwrap_or(0);
        if taken.values().sum::<usize>() >= self.0.most || (from_it >= self.0.most_each && !ip.is_loopback()) {
            return None;
        }
        taken.insert(ip, from_it + 1);
        Some(Slot { room: self.0.clone(), ip })
    }

    #[cfg(test)]
    pub fn in_use(&self) -> usize {
        self.0.taken().values().sum()
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut taken = self.room.taken();
        if let Some(n) = taken.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                taken.remove(&self.ip);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_run_out_in_total_and_for_each_address() {
        let slots = Slots::new(3, 2);
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let first = slots.take(ip("192.168.0.2")).unwrap();
        // The same computer, said the IPv6 way.
        let _second = slots.take(ip("::ffff:192.168.0.2")).unwrap();
        assert!(slots.take(ip("192.168.0.2")).is_none(), "its places are taken");
        let _other = slots.take(ip("192.168.0.3")).unwrap();
        assert!(slots.take(ip("192.168.0.4")).is_none(), "all places are taken");
        drop(first);
        assert!(slots.take(ip("192.168.0.4")).is_some());
        assert_eq!(slots.in_use(), 2);

        let own = Slots::new(3, 1);
        let _taken: Vec<_> = (0..3).map(|_| own.take(ip("127.0.0.1")).unwrap()).collect();
        assert!(own.take(ip("127.0.0.1")).is_none());
    }
}
