//! Troubles in the log, said once.

use std::fmt::Display;

/// What the log says of something tried again and again: when it starts to
/// fail, fails for another reason or works again. A trouble that stays
/// would fill the log otherwise.
#[derive(Default)]
pub(crate) struct Told(Option<String>);

impl Told {
    pub(crate) const fn new() -> Self {
        Told(None)
    }

    /// Says how trying to `what` went, if that is news.
    pub(crate) fn say(&mut self, what: &str, failed: Option<impl Display>) {
        if let Some(line) = self.news(what, failed) {
            eprintln!("otherdesk: {line}");
        }
    }

    fn news(&mut self, what: &str, failed: Option<impl Display>) -> Option<String> {
        let now = failed.map(|e| format!("can't {what}: {e}"));
        if now == self.0 {
            return None;
        }
        self.0 = now;
        Some(self.0.clone().unwrap_or_else(|| format!("can {what} again")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trouble_is_said_as_it_starts_changes_and_ends() {
        let mut told = Told::new();
        let mut news = |failed: Option<&str>| told.news("read it", failed);
        assert_eq!(news(None), None, "it works, as it should");
        assert_eq!(news(Some("it's in use")).as_deref(), Some("can't read it: it's in use"));
        assert_eq!(news(Some("it's in use")), None);
        assert_eq!(news(Some("it's damaged")).as_deref(), Some("can't read it: it's damaged"));
        assert_eq!(news(None).as_deref(), Some("can read it again"));
        assert_eq!(news(None), None);
    }
}
