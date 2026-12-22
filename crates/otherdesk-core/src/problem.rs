//! Why a computer isn't connected, or couldn't be paired with, in terms the
//! app can show.

use std::fmt;

use otherdesk_proto::PROTOCOL_VERSION;

use crate::Error;

/// What went wrong with a computer the last time it was tried
/// ([`Computer::problem`](crate::Computer::problem)). Written out
/// (`to_string`), it is the rest of a sentence, to show after a colon or a
/// dash: "it didn't answer".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// Nothing answered, anywhere it is known to be. Usual for a paired
    /// computer that is off or away.
    Unreachable,
    /// Pairing was refused, or cancelled, on that computer.
    Declined,
    /// The connection ended before both people confirmed the code.
    Interrupted,
    /// It runs an Otherdesk this one can't talk with, on another
    /// `protocol` than [`PROTOCOL_VERSION`]: update the older of the two.
    Incompatible { protocol: u16 },
    /// Another computer answered where this one was: the network gave its
    /// address away.
    DifferentComputer,
    /// It is paired, and that couldn't be saved here, and why: it won't
    /// outlast a restart. Saving is tried again meanwhile, and this goes
    /// away once it works. The only one shown while connected.
    NotSaved(String),
    /// Something else, and what.
    Failed(String),
}

impl Problem {
    pub(crate) fn of(e: &Error) -> Problem {
        match e {
            Error::Version(protocol) => Problem::Incompatible { protocol: *protocol },
            Error::DifferentComputer => Problem::DifferentComputer,
            // Not reached, or reached and gone quiet: no answer either way.
            Error::Io(_) | Error::Proto(otherdesk_proto::ProtoError::Io(_)) => Problem::Unreachable,
            e => Problem::Failed(e.to_string()),
        }
    }

    /// The one that says more, of what went wrong at two addresses of the
    /// same computer.
    pub(crate) fn or(self, other: Problem) -> Problem {
        let says = |p: &Problem| match p {
            Problem::Unreachable => 0,
            Problem::DifferentComputer => 1,
            Problem::Failed(_) => 2,
            _ => 3,
        };
        if says(&other) > says(&self) { other } else { self }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Unreachable => f.write_str("it didn't answer"),
            Problem::Declined => f.write_str("pairing was cancelled on that computer"),
            Problem::Interrupted => f.write_str("the connection ended before both confirmed the code"),
            Problem::Incompatible { protocol } if *protocol > PROTOCOL_VERSION => {
                f.write_str("it runs a newer Otherdesk: update this computer")
            }
            Problem::Incompatible { .. } => f.write_str("it runs an older Otherdesk: update that computer"),
            Problem::DifferentComputer => f.write_str("a different computer answered at its address"),
            Problem::NotSaved(why) => write!(f, "couldn't save that it is paired: {why}"),
            Problem::Failed(why) => f.write_str(why),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_that_says_more_wins() {
        let different = Problem::DifferentComputer;
        let old = Problem::Incompatible { protocol: 1 };
        assert_eq!(Problem::Unreachable.or(different.clone()), different);
        assert_eq!(different.clone().or(Problem::Unreachable), different);
        assert_eq!(different.or(old.clone()), old);
        assert!(old.to_string().contains("older"));
        assert!(Problem::Incompatible { protocol: u16::MAX }.to_string().contains("newer"));
    }
}
