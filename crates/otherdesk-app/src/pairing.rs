//! Computers asking to pair: one at a time, in the order they came.
//!
//! The person compares a code, so what they compare must not change under
//! them: whoever asked first stays until that ends, and the others wait. A
//! computer the person just declined can ask again, but for a while that
//! only shows as a line on the Overview.

use std::time::{Duration, Instant};

use otherdesk_core::{Computer, DeviceId, PairingCode, Snapshot, Status};

/// How long a declined computer stays quiet.
const QUIET: Duration = Duration::from_secs(5 * 60);
/// After this many computers declined in that time, none opens the window:
/// a new identity is easy to make.
const ENOUGH: usize = 3;
/// A computer that keeps hanging up and asking again opens the window once
/// in this long.
const AGAIN: Duration = Duration::from_secs(60);
/// How long a computer asked to pair has to answer.
const ANSWER: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct Queue {
    /// Those asking now, in the order they came.
    asking: Vec<Request>,
    declined: Vec<(DeviceId, Instant)>,
    /// When each last opened the window.
    opened: Vec<(DeviceId, Instant)>,
    /// Those this computer's person asked to pair with, and when.
    wanted: Vec<(DeviceId, Instant)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Request {
    id: DeviceId,
    /// A new code is a new request, also from the same computer.
    code: PairingCode,
    quiet: bool,
}

/// A request as the dialog shows it.
pub struct Asking<'a> {
    pub computer: &'a Computer,
    pub code: PairingCode,
    pub here: bool,
    pub there: bool,
    /// How many wait behind it.
    pub behind: usize,
}

fn code_of(c: &Computer) -> Option<PairingCode> {
    match c.status {
        Status::Pairing { code, .. } => Some(code),
        _ => None,
    }
}

impl Queue {
    /// Follows who is asking. Says whether to open the window: someone the
    /// person hasn't been shown is next.
    pub fn see(&mut self, net: &Snapshot, now: Instant) -> bool {
        self.declined.retain(|(_, at)| now.duration_since(*at) < QUIET);
        self.opened.retain(|(_, at)| now.duration_since(*at) < AGAIN);
        let before = self.current();
        let asks = |r: &Request| net.computers.iter().any(|c| c.id == r.id && code_of(c) == Some(r.code));
        self.asking.retain(asks);
        for c in &net.computers {
            if let Some(code) = code_of(c)
                && !self.asking.iter().any(|r| r.id == c.id)
            {
                let declined = self.declined.iter().any(|(id, _)| *id == c.id);
                self.asking.push(Request { id: c.id, code, quiet: declined && !self.wants(c.id) });
            }
        }
        // What was asked for here ended, one way or the other.
        self.wanted.retain(|(id, at)| {
            net.computers.iter().any(|c| match c.status {
                _ if c.id != *id => false,
                Status::Connecting | Status::Pairing { .. } => true,
                Status::Found => now.duration_since(*at) < ANSWER,
                Status::Paired | Status::Connected => false,
            })
        });
        let Some(next) = self.current().filter(|next| Some(*next) != before) else { return false };
        let bothered = self.declined.len() >= ENOUGH || self.opened.iter().any(|(id, _)| *id == next.id);
        if bothered && !self.wants(next.id) {
            return false;
        }
        self.opened.push((next.id, now));
        true
    }

    fn wants(&self, id: DeviceId) -> bool {
        self.wanted.iter().any(|(wanted, _)| *wanted == id)
    }

    fn current(&self) -> Option<Request> {
        self.asking.iter().find(|r| !r.quiet).copied()
    }

    /// The request to show, until it ends.
    pub fn asking<'a>(&self, net: &'a Snapshot) -> Option<Asking<'a>> {
        let now = self.current()?;
        let computer = net.computers.iter().find(|c| c.id == now.id)?;
        let Status::Pairing { code, confirmed_here, confirmed_there } = computer.status else { return None };
        let behind = self.asking.iter().filter(|r| !r.quiet).count() - 1;
        // Never a code that isn't the one it asked with.
        (code == now.code).then_some(Asking { computer, code, here: confirmed_here, there: confirmed_there, behind })
    }

    /// Whether anyone is asking, quietly or not.
    pub fn any(&self) -> bool {
        !self.asking.is_empty()
    }

    pub fn is_quiet(&self, id: DeviceId) -> bool {
        self.asking.iter().any(|r| r.id == id && r.quiet)
    }

    /// The person wants to see a quiet one's code: it goes first.
    pub fn show(&mut self, id: DeviceId) {
        if let Some(at) = self.asking.iter().position(|r| r.id == id) {
            let request = self.asking.remove(at);
            self.asking.insert(0, Request { quiet: false, ..request });
        }
    }

    /// The person asked to pair with `id`: its answer is no bother.
    pub fn want(&mut self, id: DeviceId, now: Instant) {
        self.declined.retain(|(declined, _)| *declined != id);
        self.wanted.push((id, now));
    }

    /// The person asked to pair with whoever is at an address.
    pub fn want_anyone(&mut self) {
        self.declined.clear();
        self.opened.clear();
    }

    /// The person said no to `id`.
    pub fn decline(&mut self, id: DeviceId, now: Instant) {
        self.asking.retain(|r| r.id != id);
        let own = self.wants(id);
        self.wanted.retain(|(wanted, _)| *wanted != id);
        // Giving up on one's own request isn't turning the other away.
        if !own {
            self.declined.retain(|(declined, _)| *declined != id);
            self.declined.push((id, now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(asking: &[(u8, u32)]) -> Snapshot {
        let mut ui = crate::Ui::new();
        crate::scene_empty(&mut ui);
        let mut net = ui.net.unwrap();
        net.computers = asking
            .iter()
            .map(|&(byte, code)| {
                let status = Status::Pairing { code: PairingCode(code), confirmed_here: false, confirmed_there: false };
                // By name, as the engine sorts them: a later one can come first.
                crate::sample(&format!("PC-{byte}"), byte, "", status)
            })
            .collect();
        net
    }

    fn shown(q: &Queue, net: &Snapshot) -> Option<(u8, u32, usize)> {
        q.asking(net).map(|a| (a.computer.id.0[0], a.code.0, a.behind))
    }

    #[test]
    fn a_second_request_waits_for_the_first() {
        let (mut q, now) = (Queue::default(), Instant::now());
        let first = net(&[(5, 111)]);
        assert!(q.see(&first, now));
        // Another computer, sorted before it, asks: the code stays.
        let both = net(&[(1, 222), (5, 111)]);
        assert!(!q.see(&both, now));
        assert_eq!(shown(&q, &both), Some((5, 111, 1)));
        // The first ends: the next is shown, and opens the window.
        let second = net(&[(1, 222)]);
        assert!(q.see(&second, now));
        assert_eq!(shown(&q, &second), Some((1, 222, 0)));
        assert!(!q.see(&net(&[]), now));
        assert!(!q.any());
    }

    #[test]
    fn a_changed_code_is_never_shown_as_the_one_being_compared() {
        let (mut q, now) = (Queue::default(), Instant::now());
        assert!(q.see(&net(&[(5, 111)]), now));
        let changed = net(&[(5, 999)]);
        assert_eq!(shown(&q, &changed), None, "not before it is followed");
        // Shown as a new request, without opening the window over and over.
        assert!(!q.see(&changed, now));
        assert_eq!(shown(&q, &changed), Some((5, 999, 0)));
        assert!(!q.see(&net(&[]), now));
        assert!(q.see(&changed, now + AGAIN));
    }

    #[test]
    fn a_declined_computer_is_quiet_for_a_while() {
        let (mut q, now) = (Queue::default(), Instant::now());
        q.see(&net(&[(5, 111)]), now);
        q.decline(DeviceId([5; 32]), now);
        q.see(&net(&[]), now);
        let again = net(&[(5, 333)]);
        assert!(!q.see(&again, now + AGAIN));
        assert_eq!(shown(&q, &again), None);
        assert!(q.any() && q.is_quiet(DeviceId([5; 32])));
        q.show(DeviceId([5; 32]));
        assert_eq!(shown(&q, &again), Some((5, 333, 0)));
        // Later it asks as anyone does.
        q.decline(DeviceId([5; 32]), now);
        q.see(&net(&[]), now);
        assert!(q.see(&net(&[(5, 444)]), now + QUIET));
    }

    #[test]
    fn pressing_pair_makes_a_declined_computer_welcome() {
        let (mut q, now) = (Queue::default(), Instant::now());
        let id = DeviceId([5; 32]);
        q.see(&net(&[(5, 111)]), now);
        q.decline(id, now);
        q.see(&net(&[]), now);
        q.want(id, now);
        let answer = net(&[(5, 222)]);
        assert!(q.see(&answer, now));
        assert_eq!(shown(&q, &answer), Some((5, 222, 0)));
        // Cancelling that doesn't turn it away.
        q.decline(id, now);
        q.see(&net(&[]), now);
        assert!(q.see(&net(&[(5, 333)]), now + AGAIN));
    }

    #[test]
    fn many_declined_computers_stop_opening_the_window() {
        let (mut q, now) = (Queue::default(), Instant::now());
        for byte in 1..=3 {
            assert!(q.see(&net(&[(byte, 100)]), now), "{byte}");
            q.decline(DeviceId([byte; 32]), now);
        }
        let fourth = net(&[(4, 100)]);
        assert!(!q.see(&fourth, now));
        // Still there for whoever opens it.
        assert_eq!(shown(&q, &fourth), Some((4, 100, 0)));
    }
}
