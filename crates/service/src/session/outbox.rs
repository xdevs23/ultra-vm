use super::ToHost;
use serde_bytes::ByteBuf;
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Condvar, Mutex, MutexGuard};
use vm_channel::frame;

#[derive(Default)]
struct Waiting {
    output: Option<ToHost>,
    calls: VecDeque<ToHost>,
    closed: bool,
}

#[derive(Default)]
pub struct Outbox {
    waiting: Mutex<Waiting>,
    changed: Condvar,
}

impl Outbox {
    pub fn output(&self, chunk: Vec<u8>) -> bool {
        let mut waiting = self
            .changed
            .wait_while(self.lock(), |waiting| {
                waiting.output.is_some() && !waiting.closed
            })
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if waiting.closed {
            return false;
        }
        waiting.output = Some(ToHost::Output(ByteBuf::from(chunk)));
        self.changed.notify_all();
        true
    }

    pub fn call(&self, id: u64, argv: Vec<String>) -> bool {
        let mut waiting = self.lock();
        if waiting.closed {
            return false;
        }
        waiting.calls.push_back(ToHost::Clipboard { id, argv });
        self.changed.notify_all();
        true
    }

    pub fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }

    pub fn write_to<W: Write>(&self, host: &mut W) {
        while let Some(next) = self.next() {
            if frame::write_frame(host, &next).is_err() {
                break;
            }
        }
        let mut waiting = self.lock();
        waiting.closed = true;
        waiting.output = None;
        waiting.calls.clear();
        self.changed.notify_all();
    }

    fn next(&self) -> Option<ToHost> {
        let mut waiting = self
            .changed
            .wait_while(self.lock(), |waiting| {
                waiting.calls.is_empty() && waiting.output.is_none() && !waiting.closed
            })
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let next = waiting.calls.pop_front().or_else(|| waiting.output.take());
        self.changed.notify_all();
        next
    }

    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::super::stalled_host::stalled_host;
    use super::*;
    use std::io;
    use std::sync::Arc;
    use std::thread;

    fn frames(mut bytes: &[u8]) -> Vec<ToHost> {
        let mut read = Vec::new();
        while !bytes.is_empty() {
            read.push(frame::read_frame(&mut bytes).unwrap());
        }
        read
    }

    #[test]
    fn a_call_is_queued_while_the_host_takes_nothing() {
        let outbox = Arc::new(Outbox::default());
        let (mut host, stall) = stalled_host();
        let writer = {
            let outbox = Arc::clone(&outbox);
            thread::spawn(move || outbox.write_to(&mut host))
        };
        assert!(outbox.output(b"first".to_vec()));
        stall.entered.recv().unwrap();
        assert!(outbox.output(b"second".to_vec()));
        assert!(outbox.call(7, vec!["-l".into()]));

        outbox.close();
        drop(stall.release);
        writer.join().unwrap();
        let written = frames(&stall.written.lock().unwrap());
        assert!(matches!(&written[0], ToHost::Output(bytes) if bytes.as_ref() == b"first"));
        assert!(matches!(&written[1], ToHost::Clipboard { id: 7, .. }));
        assert!(matches!(&written[2], ToHost::Output(bytes) if bytes.as_ref() == b"second"));
    }

    struct Gone;

    impl Write for Gone {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn once_the_host_stops_taking_frames_nothing_more_is_queued() {
        let outbox = Outbox::default();
        assert!(outbox.output(b"lost".to_vec()));
        outbox.write_to(&mut Gone);
        assert!(!outbox.output(b"more".to_vec()));
        assert!(!outbox.call(1, Vec::new()));
    }

    #[test]
    fn output_behind_an_untaken_chunk_ends_with_the_connection() {
        let outbox = Arc::new(Outbox::default());
        assert!(outbox.output(b"held".to_vec()));
        let behind = {
            let outbox = Arc::clone(&outbox);
            thread::spawn(move || outbox.output(b"behind it".to_vec()))
        };
        outbox.write_to(&mut Gone);
        assert!(!behind.join().unwrap());
    }
}
