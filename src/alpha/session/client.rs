// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The host side of the session protocol: commands to the runtime of one run, and its events.
//!
//! A session is used by one task, one command at a time. It has no time limit of its own: the
//! code that owns the run bounds the whole run and kills the process when the time is over.

use std::collections::VecDeque;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use serde_json::value::RawValue;
use tokio::io::{AsyncBufRead, AsyncWrite};

use super::framing::{self, FramingError};

/// The bytes of the events that may arrive in place of answers, in one session. The runtime
/// sends a few short ones. The other side is not trusted: without a limit, a run that was taken
/// over fills the memory of the host with events that nobody reads.
const MAX_WAITING_BYTES: usize = 1024 * 1024;
/// The largest message that is read from the runtime of a run. The protocol allows more, for
/// the editor; a run that sends a larger one is ended. What a message carries is kept as
/// text until it is read as the type that the caller asks for, so a message never takes much
/// more memory than its bytes.
const MAX_RUN_MESSAGE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("the runtime closed the session")]
    Closed,
    #[error("the runtime sent a message that is not of the protocol: {0}")]
    NotProtocol(#[source] serde_json::Error),
    #[error("the runtime answered a command that was not sent")]
    UnknownAnswer,
    #[error("the runtime sent more than {MAX_WAITING_BYTES} bytes of events in place of answers")]
    TooManyEvents,
    /// The runtime answered with an error. `message` is written for a user, but by a process
    /// that is not trusted: it is cut and stored, never taken as a fact.
    #[error("the runtime refused `{method}`: {message}")]
    Refused { method: String, code: Option<String>, message: String },
    #[error(transparent)]
    Framing(#[from] FramingError),
    #[error("the command could not be sent to the runtime")]
    Send(#[source] std::io::Error),
}

/// Something the runtime says without being asked.
#[derive(Debug, Clone)]
pub struct Event {
    pub method: String,
    params: Option<Box<RawValue>>,
}

impl Event {
    /// The parameters as the type of this event.
    pub fn read<T: DeserializeOwned>(self) -> Result<T, SessionError> {
        read(self.params.as_deref())
    }
}

/// What an event or an answer carries, as the type that the caller asks for.
fn read<T: DeserializeOwned>(carried: Option<&RawValue>) -> Result<T, SessionError> {
    serde_json::from_str(carried.map_or("null", RawValue::get)).map_err(SessionError::NotProtocol)
}

#[derive(serde::Deserialize)]
struct Incoming {
    id: Option<u64>,
    method: Option<String>,
    #[serde(default)]
    params: Option<Box<RawValue>>,
    #[serde(default)]
    result: Option<Box<RawValue>>,
    error: Option<ErrorAnswer>,
}

#[derive(serde::Deserialize)]
struct ErrorAnswer {
    message: String,
    data: Option<ErrorData>,
}

#[derive(serde::Deserialize)]
struct ErrorData {
    code: String,
}

pub struct Session<R, W> {
    reader: R,
    writer: W,
    last_id: u64,
    /// Events that arrived while an answer was awaited.
    events: VecDeque<Event>,
    /// The bytes of all the events that arrived while an answer was awaited.
    waited_bytes: usize,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Session<R, W> {
    pub fn new(reader: R, writer: W) -> Self {
        Self { reader, writer, last_id: 0, events: VecDeque::new(), waited_bytes: 0 }
    }

    /// The stream, for what follows the session on it. Events that were not asked for are lost.
    pub fn into_parts(self) -> (R, W) {
        (self.reader, self.writer)
    }

    /// Gives back an event that the caller does not handle: it is the next one again.
    pub fn put_back(&mut self, event: Event) {
        self.events.push_front(event);
    }

    /// The first event with this name among the ones that arrived and were not asked for yet.
    pub fn take_event(&mut self, method: &str) -> Option<Event> {
        let at = self.events.iter().position(|event| event.method == method)?;
        self.events.remove(at)
    }

    /// The next message and the bytes of its body.
    async fn receive(&mut self) -> Result<(Incoming, usize), SessionError> {
        let body = framing::read_message_within(&mut self.reader, MAX_RUN_MESSAGE_BYTES).await?.ok_or(SessionError::Closed)?;
        Ok((serde_json::from_slice(&body).map_err(SessionError::NotProtocol)?, body.len()))
    }

    /// Sends a command and waits for its answer. Events that come first are kept for
    /// [`Session::next_event`].
    pub async fn call<T: DeserializeOwned>(&mut self, method: &str, params: impl Serialize) -> Result<T, SessionError> {
        self.last_id += 1;
        let id = self.last_id;
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        framing::write_message(&mut self.writer, body.as_bytes()).await.map_err(SessionError::Send)?;
        loop {
            let (message, bytes) = self.receive().await?;
            match (message.id, message.method) {
                (None, Some(method)) => {
                    self.waited_bytes += bytes;
                    if self.waited_bytes > MAX_WAITING_BYTES {
                        return Err(SessionError::TooManyEvents);
                    }
                    self.events.push_back(Event { method, params: message.params });
                }
                (Some(answered), None) if answered == id => {
                    return match message.error {
                        Some(error) => Err(SessionError::Refused {
                            method: method.to_owned(),
                            code: error.data.map(|data| data.code),
                            message: error.message,
                        }),
                        None => read(message.result.as_deref()),
                    };
                }
                _ => return Err(SessionError::UnknownAnswer),
            }
        }
    }

    /// The next event, in the order the runtime sent them.
    pub async fn next_event(&mut self) -> Result<Event, SessionError> {
        if let Some(event) = self.events.pop_front() {
            return Ok(event);
        }
        let (message, _) = self.receive().await?;
        match (message.id, message.method) {
            (None, Some(method)) => Ok(Event { method, params: message.params }),
            _ => Err(SessionError::UnknownAnswer),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value};
    use tokio::io::{AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

    use super::*;

    type Side = Session<BufReader<ReadHalf<DuplexStream>>, WriteHalf<DuplexStream>>;

    /// A session and the other end of its stream, where the test plays the runtime.
    fn pair() -> (Side, BufReader<ReadHalf<DuplexStream>>, WriteHalf<DuplexStream>) {
        let (host, runtime) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(host);
        let (theirs, ours) = tokio::io::split(runtime);
        (Session::new(BufReader::new(reader), writer), BufReader::new(theirs), ours)
    }

    async fn say(writer: &mut WriteHalf<DuplexStream>, message: Value) {
        framing::write_message(writer, message.to_string().as_bytes()).await.unwrap();
    }

    async fn sent(reader: &mut BufReader<ReadHalf<DuplexStream>>) -> Value {
        serde_json::from_slice(&framing::read_message(reader).await.unwrap().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn a_command_gets_its_answer_and_the_events_before_it_are_kept_in_order() {
        let (mut session, mut theirs, mut ours) = pair();
        let runtime = tokio::spawn(async move {
            let command = sent(&mut theirs).await;
            assert_eq!(command, json!({"jsonrpc": "2.0", "id": 1, "method": "run", "params": {"trigger": "manual"}}));
            say(&mut ours, json!({"jsonrpc": "2.0", "method": "log", "params": {"message": "one"}})).await;
            say(&mut ours, json!({"jsonrpc": "2.0", "method": "log", "params": {"message": "two"}})).await;
            say(&mut ours, json!({"jsonrpc": "2.0", "id": 1, "result": {"run_id": "r"}})).await;
            say(&mut ours, json!({"jsonrpc": "2.0", "method": "run.finished", "params": {}})).await;
            ours
        });
        let answer: Map<String, Value> = session.call("run", json!({"trigger": "manual"})).await.unwrap();
        assert_eq!(answer["run_id"], "r");
        let ours = runtime.await.unwrap();
        for expected in ["one", "two"] {
            assert_eq!(session.next_event().await.unwrap().read::<Value>().unwrap()["message"], expected);
        }
        assert_eq!(session.next_event().await.unwrap().method, "run.finished");
        // The runtime ends: the session says so, it does not wait for ever.
        let mut ours = ours;
        ours.shutdown().await.unwrap();
        assert!(matches!(session.next_event().await, Err(SessionError::Closed)));
    }

    #[tokio::test]
    async fn events_in_place_of_an_answer_end_the_session_before_they_fill_the_memory() {
        let (mut session, mut theirs, mut ours) = pair();
        tokio::spawn(async move {
            sent(&mut theirs).await;
            let event = json!({"jsonrpc": "2.0", "method": "log", "params": {"message": "x".repeat(64 * 1024)}}).to_string();
            // Until the session is dropped and the stream closes.
            while framing::write_message(&mut ours, event.as_bytes()).await.is_ok() {}
        });
        assert!(matches!(session.call::<Value>("run", json!({})).await, Err(SessionError::TooManyEvents)));
    }

    #[tokio::test]
    async fn an_error_answer_keeps_its_stable_code() {
        let (mut session, mut theirs, mut ours) = pair();
        tokio::spawn(async move {
            sent(&mut theirs).await;
            let error = json!({"code": -32000, "message": "No test case is loaded.", "data": {"code": "not_found"}});
            say(&mut ours, json!({"jsonrpc": "2.0", "id": 1, "error": error})).await;
            sent(&mut theirs).await;
            say(&mut ours, json!({"jsonrpc": "2.0", "id": 2, "result": null})).await;
            // The stream stays open until the test is over.
            std::future::pending::<()>().await;
        });
        match session.call::<Value>("run", json!({})).await {
            Err(SessionError::Refused { method, code, message }) => {
                assert_eq!((method.as_str(), code.as_deref(), message.as_str()), ("run", Some("not_found"), "No test case is loaded."));
            }
            other => panic!("{other:?}"),
        }
        // The session goes on after a refused command, and `null` is a result.
        assert_eq!(session.call::<Value>("shutdown", json!({})).await.unwrap(), Value::Null);
    }

    #[tokio::test]
    async fn what_is_not_of_the_protocol_ends_the_session_with_an_error() {
        let (mut session, _theirs, mut ours) = pair();
        say(&mut ours, json!({"jsonrpc": "2.0", "id": 7, "result": {}})).await;
        assert!(matches!(session.next_event().await, Err(SessionError::UnknownAnswer)));

        let (mut session, mut theirs, mut ours) = pair();
        tokio::spawn(async move {
            sent(&mut theirs).await;
            say(&mut ours, json!({"jsonrpc": "2.0", "id": 99, "result": {}})).await;
            std::future::pending::<()>().await;
        });
        assert!(matches!(session.call::<Value>("load", json!({})).await, Err(SessionError::UnknownAnswer)));

        let (mut session, _theirs, mut ours) = pair();
        framing::write_message(&mut ours, b"not json").await.unwrap();
        assert!(matches!(session.next_event().await, Err(SessionError::NotProtocol(_))));

        let (mut session, _theirs, mut ours) = pair();
        ours.write_all(b"Content-Length: 10\r\n\r\n{}").await.unwrap();
        ours.shutdown().await.unwrap();
        assert!(matches!(session.next_event().await, Err(SessionError::Framing(FramingError::Truncated))));
    }
}
