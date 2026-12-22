//! What this computer says on a connection, sent by a thread of its own:
//! whoever has something to say hands it over and goes on, however slow the
//! other computer is to take it.

use std::collections::VecDeque;
use std::io;
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use otherdesk_proto::{Message, write_frame, write_message};

use crate::secure::SecureWriter;

/// Messages waiting to be sent, at most: a computer that lets more pile up
/// isn't reading them, and is hung up on.
const MOST_WAITING: usize = 256;
/// How long a last message may take to go before the connection is closed
/// anyway.
const LAST_WORD: Duration = Duration::from_secs(3);

/// The sending side of a connection. Nothing here ever waits for the
/// network, so all of it may be called with other locks held.
pub(crate) struct Outbox {
    queue: Mutex<Queue>,
    more: Condvar,
    /// The same connection as the writer's, to close it without waiting for
    /// what is being written.
    tcp: TcpStream,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Item>,
    /// Nothing more is taken: the connection closes after what waits.
    finishing: bool,
    closed: bool,
}

enum Item {
    Message(Message),
    /// A copy to share, as a whole frame encoded once for every computer.
    Copy(Arc<Vec<u8>>),
}

impl Outbox {
    /// Sends on `writer` from now on, until closed.
    pub fn start(writer: SecureWriter) -> io::Result<Arc<Outbox>> {
        let tcp = writer.tcp().try_clone()?;
        let outbox = Arc::new(Outbox { queue: Mutex::default(), more: Condvar::new(), tcp });
        let sending = outbox.clone();
        std::thread::Builder::new().name("otherdesk-send".into()).spawn(move || sending.run(writer))?;
        Ok(outbox)
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn run(&self, mut writer: SecureWriter) {
        loop {
            let item = {
                let waits = |q: &mut Queue| q.waiting.is_empty() && !q.finishing && !q.closed;
                let mut queue = self.more.wait_while(self.queue(), waits).unwrap_or_else(|e| e.into_inner());
                if queue.closed {
                    return;
                }
                queue.waiting.pop_front()
            };
            let sent = match item {
                Some(Item::Message(msg)) => write_message(&mut writer, &msg),
                Some(Item::Copy(frame)) => write_frame(&mut writer, &frame),
                // Said all there was to say. The other computer hangs up once
                // it has heard it, or `finish` does: closed both ways now,
                // with something of the other's still arriving, the
                // connection would be reset and the last word lost.
                None => {
                    let _ = self.tcp.shutdown(Shutdown::Write);
                    return;
                }
            };
            // Its reader thread cleans up.
            if sent.is_err() {
                return self.close();
            }
        }
    }

    /// Sends `msg` after what waits already. Whether it will be: not once
    /// the connection is closing, and not a `Ping` while another waits.
    pub fn send(&self, msg: Message) -> bool {
        let mut queue = self.queue();
        let pinging = |i: &Item| matches!(i, Item::Message(Message::Ping));
        if queue.finishing || queue.closed || (msg == Message::Ping && queue.waiting.iter().any(pinging)) {
            return false;
        }
        if queue.waiting.len() >= MOST_WAITING {
            drop(queue);
            self.close();
            return false;
        }
        queue.waiting.push_back(Item::Message(msg));
        self.more.notify_one();
        true
    }

    /// Sends a copy (a whole frame), in place of an older one not sent yet.
    pub fn send_copy(&self, frame: Arc<Vec<u8>>) {
        let mut queue = self.queue();
        if queue.finishing || queue.closed {
            return;
        }
        queue.waiting.retain(|i| !matches!(i, Item::Copy(_)));
        queue.waiting.push_back(Item::Copy(frame));
        self.more.notify_one();
    }

    /// Sends `bye`, in place of whatever waits, and nothing after it. The
    /// other computer closes the connection when it hears it; it is closed
    /// here [`LAST_WORD`] from now if not.
    pub fn finish(self: &Arc<Self>, bye: Message) {
        {
            let mut queue = self.queue();
            if queue.finishing || queue.closed {
                return;
            }
            queue.waiting.clear();
            queue.waiting.push_back(Item::Message(bye));
            queue.finishing = true;
            self.more.notify_one();
        }
        let outbox = self.clone();
        let late = move || {
            std::thread::sleep(LAST_WORD);
            outbox.close();
        };
        if std::thread::Builder::new().name("otherdesk-bye".into()).spawn(late).is_err() {
            self.close();
        }
    }

    /// Closes the connection both ways, at once: a thread reading or
    /// writing it wakes up.
    pub fn close(&self) {
        self.queue().closed = true;
        self.more.notify_all();
        let _ = self.tcp.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::secure::{self, Channel};
    use otherdesk_proto::read_message;
    use std::net::TcpListener;
    use std::time::Instant;

    fn channels() -> (Channel, Channel) {
        let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = Identity::load_or_create(ha.path(), "a".into()).unwrap();
        let b = Identity::load_or_create(hb.path(), "b".into()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let there = std::thread::spawn(move || secure::accept(listener.accept().unwrap().0, &b).unwrap());
        (secure::connect(TcpStream::connect(at).unwrap(), &a).unwrap(), there.join().unwrap())
    }

    /// An outbox stuck sending a copy the other computer doesn't read.
    fn stuck() -> (Arc<Outbox>, Channel) {
        let (here, there) = channels();
        let outbox = Outbox::start(here.writer).unwrap();
        outbox.send_copy(Arc::new(vec![0; 64 << 20]));
        while !outbox.queue().waiting.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        (outbox, there)
    }

    #[test]
    fn nothing_waits_for_a_computer_that_does_not_read() {
        let (outbox, _there) = stuck();
        let start = Instant::now();
        assert!(outbox.send(Message::Drives(true)));
        assert!(outbox.send(Message::Ping));
        assert!(!outbox.send(Message::Ping), "one at a time");
        outbox.send_copy(Arc::new(vec![1]));
        outbox.send_copy(Arc::new(vec![2]));
        assert_eq!(outbox.queue().waiting.len(), 3, "only the last copy");
        outbox.finish(Message::Unpair);
        assert!(!outbox.send(Message::Ping));
        assert!(start.elapsed() < Duration::from_secs(1));

        // And the connection is closed soon, said or not.
        while !outbox.queue().closed {
            assert!(start.elapsed() < LAST_WORD * 3);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_computer_that_lets_messages_pile_up_is_hung_up_on() {
        let (outbox, _there) = stuck();
        for _ in 0..MOST_WAITING {
            assert!(outbox.send(Message::Pong));
        }
        assert!(!outbox.send(Message::Pong));
        assert!(outbox.queue().closed);
    }

    #[test]
    fn the_last_word_is_heard() {
        let (here, mut there) = channels();
        let outbox = Outbox::start(here.writer).unwrap();
        outbox.finish(Message::Unpair);
        assert_eq!(read_message(&mut there.reader).unwrap(), Message::Unpair);
        assert!(read_message(&mut there.reader).unwrap_err().is_disconnect());
    }

    /// Closed right away, a connection where something is still arriving is
    /// reset, and what was said last is lost with it.
    #[test]
    fn the_last_word_is_heard_while_the_other_side_talks() {
        for _ in 0..20 {
            let (here, mut there) = channels();
            for _ in 0..50 {
                write_message(&mut there.writer, &Message::Pong).unwrap();
            }
            let outbox = Outbox::start(here.writer).unwrap();
            outbox.finish(Message::Unpair);
            let _ = write_message(&mut there.writer, &Message::Pong);
            std::thread::sleep(Duration::from_millis(20));
            let _ = write_message(&mut there.writer, &Message::Pong);
            assert_eq!(read_message(&mut there.reader).unwrap(), Message::Unpair);
        }
    }
}
