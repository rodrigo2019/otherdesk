//! Agreeing on the code two people compare to pair their computers.
//!
//! Both ends of one handshake compute the same hash, while a machine in the
//! middle would run two handshakes with two different hashes. What people
//! compare is only 6 digits of that, though, so neither side may be able to
//! try out what the code will be before it is bound to its part of it. This
//! is what Bluetooth calls Numeric Comparison does about it (Core
//! Specification 5.4, Vol 3, Part H, 2.3.5.6.2, "Authentication stage 1 –
//! Just Works or Numeric Comparison"), with the handshake hash standing for
//! both computers' public keys:
//!
//! 1. Each side picks a random nonce, a new one for every connection.
//! 2. The side that was dialed sends a commitment: a hash over the handshake
//!    hash and its nonce.
//! 3. The side that dialed sends its nonce.
//! 4. The side that was dialed sends its nonce, and the side that dialed
//!    checks it against the commitment.
//! 5. Both draw the code from the handshake hash and both nonces.
//!
//! The dialed side's nonce is settled before it sees the other one, and the
//! dialing side sends its own before it sees the dialed side's. So whoever is
//! in the middle has one guess in a million, once per attempt that people
//! compare. There is no code until all of it is done: [`agree`] is the only
//! way to get one, and anything out of place ends the connection.

use std::fmt;

use otherdesk_proto::{MAX_STRANGER_FRAME_BYTES, Message, read_message_within, write_message};
use sha2::{Digest, Sha256};
use snow::resolvers::{CryptoResolver, DefaultResolver};

use crate::secure::Channel;
use crate::{Error, Result};

/// What each hash is for, so that one is never taken for the other. All that
/// follows them has a fixed length.
const COMMITMENT: &[u8] = b"otherdesk/17 pairing commitment";
const CODE: &[u8] = b"otherdesk/17 pairing code";

type Nonce = [u8; 32];

/// The 6-digit code both screens show while pairing, e.g. `482 913`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PairingCode(pub u32);

impl fmt::Display for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:03} {:03}", self.0 / 1000, self.0 % 1000)
    }
}

fn commitment(handshake: &[u8; 32], dialed_side: &Nonce) -> [u8; 32] {
    Sha256::new().chain_update(COMMITMENT).chain_update(handshake).chain_update(dialed_side).finalize().into()
}

fn code(handshake: &[u8; 32], dialing_side: &Nonce, dialed_side: &Nonce) -> PairingCode {
    let hash = Sha256::new()
        .chain_update(CODE)
        .chain_update(handshake)
        .chain_update(dialing_side)
        .chain_update(dialed_side)
        .finalize();
    let n = u32::from_be_bytes(hash[..4].try_into().expect("a hash is longer than 4 bytes"));
    PairingCode(n % 1_000_000)
}

fn nonce() -> Result<Nonce> {
    let mut nonce = [0; 32];
    let mut random = DefaultResolver.resolve_rng().ok_or(Error::Handshake("no source of random numbers"))?;
    random.try_fill_bytes(&mut nonce)?;
    Ok(nonce)
}

/// Runs the exchange on a connection where both sides said hello and nothing
/// else, as the side that `dialed` or the one that was. The code comes out
/// only once everything checked out; after an error the connection is of no
/// more use.
pub(crate) fn agree(ch: &mut Channel, dialed: bool) -> Result<PairingCode> {
    let ours = nonce()?;
    if dialed {
        let Message::PairCommit(committed) = next(ch)? else { return Err(Error::Protocol) };
        write_message(&mut ch.writer, &Message::PairNonce(ours))?;
        let Message::PairNonce(theirs) = next(ch)? else { return Err(Error::Protocol) };
        if commitment(&ch.handshake, &theirs) != committed {
            return Err(Error::Handshake("the pairing code could not be checked; try again"));
        }
        Ok(code(&ch.handshake, &ours, &theirs))
    } else {
        write_message(&mut ch.writer, &Message::PairCommit(commitment(&ch.handshake, &ours)))?;
        let Message::PairNonce(theirs) = next(ch)? else { return Err(Error::Protocol) };
        write_message(&mut ch.writer, &Message::PairNonce(ours))?;
        Ok(code(&ch.handshake, &theirs, &ours))
    }
}

fn next(ch: &mut Channel) -> Result<Message> {
    Ok(read_message_within(&mut ch.reader, || MAX_STRANGER_FRAME_BYTES)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::secure;
    use otherdesk_proto::read_message;
    use std::net::{TcpListener, TcpStream};
    use std::thread::JoinHandle;

    /// Both ends of a new connection: of who dialed, and of who was dialed.
    fn channels() -> (Channel, Channel) {
        let homes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let [a, b] = homes.each_ref().map(|h| Identity::load_or_create(h.path(), "desk".into()).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let there = std::thread::spawn(move || secure::accept(listener.accept().unwrap().0, &b).unwrap());
        (secure::connect(TcpStream::connect(at).unwrap(), &a).unwrap(), there.join().unwrap())
    }

    /// [`agree`] on a thread, hanging up when it is over.
    fn agreeing(mut ch: Channel, dialed: bool) -> JoinHandle<Result<PairingCode>> {
        std::thread::spawn(move || {
            let agreed = agree(&mut ch, dialed);
            ch.writer.shutdown();
            agreed
        })
    }

    fn say(ch: &mut Channel, msg: Message) {
        write_message(&mut ch.writer, &msg).unwrap();
    }

    fn hear(ch: &mut Channel) -> Message {
        read_message(&mut ch.reader).unwrap()
    }

    #[test]
    fn both_sides_agree_on_a_code_and_never_on_the_same_again() {
        let codes: Vec<PairingCode> = (0..4)
            .map(|_| {
                let (here, there) = channels();
                let (here, there) = (agreeing(here, true), agreeing(there, false));
                let code = here.join().unwrap().unwrap();
                assert_eq!(code, there.join().unwrap().unwrap());
                code
            })
            .collect();
        assert!(codes.iter().any(|c| *c != codes[0]), "{codes:?}");
    }

    /// The code depends on each thing it is drawn from, and so does the
    /// commitment. The values are fixed: every computer has to work out the
    /// same ones.
    #[test]
    fn the_code_covers_the_handshake_and_both_nonces() {
        let (h, a, b) = ([1; 32], [2; 32], [3; 32]);
        let drawn = code(&h, &a, &b);
        assert_eq!(drawn, PairingCode(981_501));
        for other in [code(&[9; 32], &a, &b), code(&h, &[9; 32], &b), code(&h, &a, &[9; 32]), code(&h, &b, &a)] {
            assert_ne!(drawn, other);
        }
        assert_ne!(commitment(&h, &b), commitment(&[9; 32], &b));
        assert_ne!(commitment(&h, &b), commitment(&h, &a));
        assert_eq!(PairingCode(4_213).to_string(), "004 213");
    }

    #[test]
    fn the_dialed_side_commits_first_and_reveals_last() {
        let (mut here, there) = channels();
        let handshake = here.handshake;
        let dialed = agreeing(there, false);
        let Message::PairCommit(committed) = hear(&mut here) else { panic!("not a commitment") };
        // Nothing more until it has the other nonce.
        here.reader.tcp().set_read_timeout(Some(std::time::Duration::from_millis(300))).unwrap();
        assert!(read_message(&mut here.reader).is_err());
        assert!(!dialed.is_finished());
        here.reader.tcp().set_read_timeout(None).unwrap();
        say(&mut here, Message::PairNonce([5; 32]));
        let Message::PairNonce(theirs) = hear(&mut here) else { panic!("not a nonce") };
        assert_eq!(commitment(&handshake, &theirs), committed);
        assert_eq!(dialed.join().unwrap().unwrap(), code(&handshake, &[5; 32], &theirs));
    }

    #[test]
    fn the_dialing_side_says_nothing_before_the_commitment() {
        let (here, mut there) = channels();
        let handshake = there.handshake;
        let dialing = agreeing(here, true);
        there.reader.tcp().set_read_timeout(Some(std::time::Duration::from_millis(300))).unwrap();
        assert!(read_message(&mut there.reader).is_err());
        there.reader.tcp().set_read_timeout(None).unwrap();
        say(&mut there, Message::PairCommit(commitment(&handshake, &[6; 32])));
        let Message::PairNonce(theirs) = hear(&mut there) else { panic!("not a nonce") };
        assert!(!dialing.is_finished(), "no code before the commitment is checked");
        say(&mut there, Message::PairNonce([6; 32]));
        assert_eq!(dialing.join().unwrap().unwrap(), code(&handshake, &theirs, &[6; 32]));
    }

    /// Plays the dialed side against the real dialing one: it commits to
    /// what `commit` makes of the handshake hash, then reveals `reveal`.
    fn dialed_by(commit: impl FnOnce(&[u8; 32]) -> [u8; 32], reveal: Nonce) -> Result<PairingCode> {
        let (here, mut there) = channels();
        let dialing = agreeing(here, true);
        let committed = commit(&there.handshake);
        say(&mut there, Message::PairCommit(committed));
        assert!(matches!(hear(&mut there), Message::PairNonce(_)));
        say(&mut there, Message::PairNonce(reveal));
        dialing.join().unwrap()
    }

    #[test]
    fn a_nonce_other_than_the_one_committed_to_gives_no_code() {
        assert!(dialed_by(|h| commitment(h, &[6; 32]), [6; 32]).is_ok());
        let mut other = [6; 32];
        other[31] ^= 1;
        assert!(matches!(dialed_by(|h| commitment(h, &[6; 32]), other), Err(Error::Handshake(_))));
        // The commitment itself changed on its way.
        let changed = |h: &[u8; 32]| {
            let mut c = commitment(h, &[6; 32]);
            c[0] ^= 1;
            c
        };
        assert!(matches!(dialed_by(changed, [6; 32]), Err(Error::Handshake(_))));
    }

    #[test]
    fn what_was_said_on_another_connection_gives_no_code() {
        // A whole exchange, heard by the side that dialed.
        let (mut here, there) = channels();
        let dialed = agreeing(there, false);
        let Message::PairCommit(committed) = hear(&mut here) else { panic!("not a commitment") };
        say(&mut here, Message::PairNonce([5; 32]));
        let Message::PairNonce(theirs) = hear(&mut here) else { panic!("not a nonce") };
        dialed.join().unwrap().unwrap();
        // Said again on a new one, it is about another handshake.
        assert!(matches!(dialed_by(|_| committed, theirs), Err(Error::Handshake(_))));
    }

    #[test]
    fn anything_out_of_order_ends_it() {
        // To the side that dialed, in place of the commitment.
        for msg in [Message::PairNonce([6; 32]), Message::PairConfirm, Message::Ping] {
            let (here, mut there) = channels();
            let dialing = agreeing(here, true);
            say(&mut there, msg);
            assert!(matches!(dialing.join().unwrap(), Err(Error::Protocol)));
        }
        // In place of the nonce.
        for msg in [Message::PairCommit([6; 32]), Message::PairConfirm, Message::Ping] {
            let (here, mut there) = channels();
            let dialing = agreeing(here, true);
            let committed = commitment(&there.handshake, &[6; 32]);
            say(&mut there, Message::PairCommit(committed));
            say(&mut there, msg);
            assert!(matches!(dialing.join().unwrap(), Err(Error::Protocol)));
        }
        // To the side that was dialed: it keeps its nonce to itself.
        for msg in [Message::PairCommit([6; 32]), Message::PairConfirm, Message::Ping] {
            let (mut here, there) = channels();
            let dialed = agreeing(there, false);
            assert!(matches!(hear(&mut here), Message::PairCommit(_)));
            say(&mut here, msg);
            assert!(matches!(dialed.join().unwrap(), Err(Error::Protocol)));
            assert!(read_message(&mut here.reader).is_err());
        }
    }
}
