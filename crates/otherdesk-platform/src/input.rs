//! Mouse and keyboard: what a viewer window catches to send to the computer
//! it shows, and replaying that on the computer being shown.

use std::sync::Arc;

pub use otherdesk_proto::{InputEvent, MouseButton, Shortcut};

use crate::Result;

/// Where a viewer sends the input it catches. Called on the window's
/// thread, which must not wait: a slow sink makes the window lag.
pub type InputSink = Arc<dyn Fn(InputEvent) + Send + Sync>;

/// Replays input another computer sent as if it came from a mouse and
/// keyboard plugged into this one. Dropping it lets go of every key and
/// button it still holds down.
pub trait InputInjector: Send {
    fn inject(&mut self, event: &InputEvent) -> Result<()>;
    /// The monitor pointer moves are across from now on (0 to 65535 both
    /// ways); `None` for the main one.
    fn set_area(&mut self, _area: Option<crate::ScreenArea>) {}
    /// The [`Shortcut`]s it can do here, as this program runs: some need
    /// more rights than others.
    fn shortcuts(&self) -> Vec<Shortcut> {
        Vec::new()
    }
}

/// Keys and buttons held down by events so far, so they can all be let go
/// of when the input stops in the middle.
#[derive(Debug, Default, Clone)]
pub struct Held {
    keys: Vec<u32>,
    buttons: Vec<MouseButton>,
}

impl Held {
    /// Notes `event`; false for a release of something not held, which is
    /// better left out.
    pub fn track(&mut self, event: &InputEvent) -> bool {
        match *event {
            InputEvent::Key { usage, pressed } => toggle(&mut self.keys, usage, pressed),
            InputEvent::MouseButton { button, pressed } => toggle(&mut self.buttons, button, pressed),
            _ => true,
        }
    }

    /// Releases for everything held, emptying it.
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let keys = self.keys.drain(..).rev().map(|usage| InputEvent::Key { usage, pressed: false });
        let buttons = self.buttons.drain(..).map(|button| InputEvent::MouseButton { button, pressed: false });
        keys.chain(buttons).collect()
    }

    /// Whether two events are about the same key or button.
    pub fn same(a: &InputEvent, b: &InputEvent) -> bool {
        match (a, b) {
            (InputEvent::Key { usage: a, .. }, InputEvent::Key { usage: b, .. }) => a == b,
            (InputEvent::MouseButton { button: a, .. }, InputEvent::MouseButton { button: b, .. }) => a == b,
            _ => false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    pub fn has_key(&self, usage: u32) -> bool {
        self.keys.contains(&usage)
    }

    /// Whether the key or button `event` presses or lets go of is held.
    pub fn holds(&self, event: &InputEvent) -> bool {
        match event {
            InputEvent::Key { usage, .. } => self.keys.contains(usage),
            InputEvent::MouseButton { button, .. } => self.buttons.contains(button),
            _ => false,
        }
    }

    pub fn buttons(&self) -> usize {
        self.buttons.len()
    }
}

fn toggle<T: PartialEq>(held: &mut Vec<T>, item: T, pressed: bool) -> bool {
    match (held.iter().position(|h| *h == item), pressed) {
        (Some(_), true) => true, // key repeat
        (None, true) => {
            held.push(item);
            true
        }
        (Some(i), false) => {
            held.remove(i);
            true
        }
        (None, false) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_held_is_let_go_of_last_first() {
        let mut held = Held::default();
        assert!(held.track(&InputEvent::Key { usage: 0xE0, pressed: true }));
        assert!(held.track(&InputEvent::Key { usage: 0x04, pressed: true }));
        assert!(held.track(&InputEvent::Key { usage: 0x04, pressed: true }));
        assert!(held.track(&InputEvent::MouseButton { button: MouseButton::Left, pressed: true }));
        assert!(!held.track(&InputEvent::Key { usage: 0x05, pressed: false }));
        assert_eq!(
            held.release_all(),
            [
                InputEvent::Key { usage: 0x04, pressed: false },
                InputEvent::Key { usage: 0xE0, pressed: false },
                InputEvent::MouseButton { button: MouseButton::Left, pressed: false },
            ]
        );
        assert!(held.is_empty());
    }
}
