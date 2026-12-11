//! The input of one channel, between the SSH session and whatever reads it.
//!
//! russh calls the data handler inside its session loop, so that must never wait. What
//! has not been read yet is queued here and counted for the whole connection; the
//! handler slows the client down through the SSH window when the count grows.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

/// The most handed to the reader at once.
const CHUNK: usize = 64 * 1024;

#[derive(Default)]
struct State {
    data: VecDeque<u8>,
    /// Nothing more will be added (end of input).
    closed: bool,
    /// Nothing will be read any more.
    dead: bool,
}

struct Shared {
    state: Mutex<State>,
    notify: Notify,
    /// Bytes not yet written, over all channels of the connection.
    total: Arc<AtomicUsize>,
}

/// The session's end. Dropping it ends the input once what is queued has been read.
pub struct InputTx(Arc<Shared>);

/// The reader's end. It keeps `slot` (the channel's place among the open ones) as long
/// as it may hold data.
pub struct InputRx<S> {
    shared: Arc<Shared>,
    _slot: S,
}

/// Bytes being written; they count until dropped.
pub struct Chunk {
    pub data: Vec<u8>,
    total: Arc<AtomicUsize>,
}

impl Drop for Chunk {
    fn drop(&mut self) {
        self.total.fetch_sub(self.data.len(), Ordering::SeqCst);
    }
}

pub fn channel<S>(total: Arc<AtomicUsize>, slot: S) -> (InputTx, InputRx<S>) {
    let shared = Arc::new(Shared { state: Mutex::default(), notify: Notify::new(), total });
    (InputTx(shared.clone()), InputRx { shared, _slot: slot })
}

impl InputTx {
    pub fn push(&self, data: &[u8]) {
        let mut state = self.0.state.lock().unwrap();
        if !state.dead {
            state.data.extend(data);
            self.0.total.fetch_add(data.len(), Ordering::SeqCst);
            self.0.notify.notify_one();
        }
    }

    /// The reader has gone.
    pub fn is_dead(&self) -> bool {
        self.0.state.lock().unwrap().dead
    }
}

impl Drop for InputTx {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().closed = true;
        self.0.notify.notify_one();
    }
}

impl<S> InputRx<S> {
    /// The next piece of input, or None at its end.
    pub async fn recv(&mut self) -> Option<Chunk> {
        loop {
            {
                let mut state = self.shared.state.lock().unwrap();
                if !state.data.is_empty() {
                    let n = state.data.len().min(CHUNK);
                    let data = state.data.drain(..n).collect();
                    if state.data.is_empty() {
                        state.data = VecDeque::new(); // give the memory back
                    }
                    return Some(Chunk { data, total: self.shared.total.clone() });
                }
                if state.closed || state.dead {
                    return None;
                }
            }
            self.shared.notify.notified().await;
        }
    }

    /// A handle that can end this input from the output side.
    pub fn stopper(&self) -> Stopper {
        Stopper(self.shared.clone())
    }
}

/// Ends an input whose channel has been closed by us: russh then reports nothing more
/// for the channel, so the reader would otherwise wait forever.
pub struct Stopper(Arc<Shared>);

impl Stopper {
    pub fn stop(&self) {
        let mut state = self.0.state.lock().unwrap();
        self.0.total.fetch_sub(state.data.len(), Ordering::SeqCst);
        state.data = VecDeque::new();
        state.dead = true;
        self.0.notify.notify_one();
    }
}

impl<S> Drop for InputRx<S> {
    fn drop(&mut self) {
        self.stopper().stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn counts_what_is_not_yet_written() {
        let total = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = channel(total.clone(), ());
        tx.push(&vec![7; CHUNK + 10]);
        let first = rx.recv().await.unwrap();
        assert_eq!(first.data.len(), CHUNK);
        assert_eq!(total.load(Ordering::SeqCst), CHUNK + 10);
        drop(first);
        assert_eq!(total.load(Ordering::SeqCst), 10);
        drop(tx);
        assert_eq!(rx.recv().await.unwrap().data, vec![7; 10]);
        assert!(rx.recv().await.is_none());
        assert_eq!(total.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn stopping_discards_and_releases() {
        let total = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = channel(total.clone(), ());
        tx.push(b"abc");
        rx.stopper().stop();
        assert!(rx.recv().await.is_none() && tx.is_dead());
        tx.push(b"def");
        assert_eq!(total.load(Ordering::SeqCst), 0);
    }
}
