//! `LISTEN` and `NOTIFY`: messages from one connection to all that listen to a channel.
//!
//! What a transaction asks for happens when it commits. Messages go out in the order of the commits,
//! into a list for each connection that listens. Nothing of it is in the file.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use dovetail_common::{DovetailError, Result};

/// What may wait for one connection, about, with the names of the channels.
const MAX_WAITING: usize = if cfg!(test) { 64 << 10 } else { 64 << 20 };
/// Bytes of a message.
const MAX_PAYLOAD: usize = 8000;
/// Bytes of the name of a channel.
const MAX_NAME: usize = 64;

/// A message that has arrived.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Notification {
    pub channel: String,
    pub payload: String,
    /// The connection that has sent it: what `pg_backend_pid()` gives there.
    pub sender: u32,
}

impl Notification {
    fn size(&self) -> usize {
        self.channel.len() + self.payload.len() + 96
    }
}

/// What a transaction has asked for.
#[derive(Debug, Clone)]
pub(crate) enum Request {
    Listen(String),
    /// `None` for all channels.
    Unlisten(Option<String>),
    Notify(Arc<Notification>),
}

/// The requests of the open transaction of a session.
#[derive(Default)]
pub(crate) struct Requests {
    all: Vec<Request>,
    /// Bytes of the messages up to each of them.
    sizes: Vec<usize>,
}

impl Requests {
    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    pub fn has_messages(&self) -> bool {
        self.size() > 0
    }

    pub fn len(&self) -> usize {
        self.all.len()
    }

    pub fn truncate(&mut self, len: usize) {
        self.all.truncate(len);
        self.sizes.truncate(len);
    }

    fn size(&self) -> usize {
        self.sizes.last().copied().unwrap_or(0)
    }

    pub fn push(&mut self, request: Request) {
        let mut size = self.size();
        if let Request::Notify(message) = &request {
            // Only one of several equal messages is sent. Those that follow each other need no memory.
            if matches!(self.all.last(), Some(Request::Notify(last)) if last == message) {
                return;
            }
            size += message.size();
        }
        self.all.push(request);
        self.sizes.push(size);
    }
}

/// Called when there is something for a connection that had nothing. It must not wait for anybody.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Listener {
    channels: BTreeSet<String>,
    waiting: VecDeque<Arc<Notification>>,
    size: usize,
    wake: Option<Wake>,
}

#[derive(Default)]
pub(crate) struct Channels {
    listeners: Mutex<HashMap<u32, Listener>>,
    /// Held by a transaction with messages from before its commit until they are sent.
    order: Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Channels {
    /// Keeps messages of other transactions back until the guard is dropped.
    pub fn in_order(&self) -> MutexGuard<'_, ()> {
        lock(&self.order)
    }

    /// Checks a message and adds it to those that the transaction will send.
    pub fn add(&self, requests: &mut Requests, sender: u32, channel: &str, payload: &str) -> Result<()> {
        let invalid = |message: &str| Err(DovetailError::sql("22023", message));
        if channel.is_empty() {
            return invalid("channel name cannot be empty");
        }
        if channel.len() >= MAX_NAME {
            return invalid("channel name too long");
        }
        if payload.len() >= MAX_PAYLOAD {
            return invalid("payload string too long");
        }
        let message = Notification { channel: channel.to_owned(), payload: payload.to_owned(), sender };
        if self.most() + requests.size() + message.size() > MAX_WAITING {
            return Err(DovetailError::sql("54000", "too many notifications in the NOTIFY queue"));
        }
        requests.push(Request::Notify(Arc::new(message)));
        Ok(())
    }

    /// Bytes that wait for the slowest connection.
    fn most(&self) -> usize {
        lock(&self.listeners).values().map(|l| l.size).max().unwrap_or(0)
    }

    /// The part of the room for waiting messages that is used.
    pub fn usage(&self) -> f64 {
        (self.most() as f64 / MAX_WAITING as f64).min(1.0)
    }

    /// The transaction is committed. Returns if the session listens to something.
    pub fn commit(&self, session: u32, requests: Requests) -> bool {
        let mut messages = vec![];
        let mut wakes: Vec<Wake> = vec![];
        let mut listeners = lock(&self.listeners);
        for request in requests.all {
            match request {
                Request::Listen(channel) => drop(listeners.entry(session).or_default().channels.insert(channel)),
                Request::Unlisten(channel) => {
                    if let Some(own) = listeners.get_mut(&session) {
                        match channel {
                            Some(channel) => drop(own.channels.remove(&channel)),
                            None => own.channels.clear(),
                        }
                        let channels = &own.channels;
                        own.waiting.retain(|message| channels.contains(&message.channel));
                        own.size = own.waiting.iter().map(|message| message.size()).sum();
                    }
                }
                Request::Notify(message) => messages.push(message),
            }
        }
        let mut sent = HashSet::new();
        for message in &messages {
            if !sent.insert(message) {
                continue;
            }
            for own in listeners.values_mut().filter(|l| l.channels.contains(&message.channel)) {
                if own.waiting.is_empty() {
                    wakes.extend(own.wake.clone());
                }
                own.size += message.size();
                own.waiting.push_back(message.clone());
            }
        }
        let is_listening = listeners.get(&session).is_some_and(|own| !own.channels.is_empty() || !own.waiting.is_empty());
        drop(listeners);
        wakes.iter().for_each(|wake| wake());
        is_listening
    }

    /// The names of the channels to which a session listens.
    pub fn of(&self, session: u32) -> Vec<String> {
        lock(&self.listeners).get(&session).map_or(vec![], |own| own.channels.iter().cloned().collect())
    }

    /// Takes all messages that wait for a session.
    pub fn take(&self, session: u32) -> Vec<Notification> {
        let mut listeners = lock(&self.listeners);
        let Some(own) = listeners.get_mut(&session) else { return vec![] };
        own.size = 0;
        let waiting = std::mem::take(&mut own.waiting);
        drop(listeners);
        waiting.into_iter().map(|message| Arc::try_unwrap(message).unwrap_or_else(|m| (*m).clone())).collect()
    }

    /// Calls `wake` from now on when the first message comes for a session that has none.
    pub fn set_wake(&self, session: u32, wake: Wake) {
        lock(&self.listeners).entry(session).or_default().wake = Some(wake);
    }

    pub fn forget(&self, session: u32) {
        lock(&self.listeners).remove(&session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_that_reads_nothing_stops_the_senders() {
        let channels = Channels::default();
        let mut requests = Requests::default();
        requests.push(Request::Listen("a".into()));
        assert!(channels.commit(1, requests));
        let send = |count: usize| {
            let mut requests = Requests::default();
            let result = (0..count).try_for_each(|i| channels.add(&mut requests, 2, "a", &i.to_string()));
            result.map(|()| channels.commit(2, requests))
        };
        // In one transaction, and in many.
        assert_eq!(send(10_000).unwrap_err().sqlstate(), "54000");
        assert_eq!(channels.usage(), 0.0);
        let sent = (0..10_000).take_while(|_| send(1).is_ok()).count();
        assert!(sent > 100 && sent < 10_000 && channels.usage() > 0.9, "{sent}");
        assert_eq!(channels.take(1).len(), sent);
        assert!(send(1).is_ok());
    }
}
