use serde::Serialize;
use serde_json::Value;
use std::io::{self, Write};
use std::thread;
use tokio::sync::{mpsc, oneshot};

/// What the relay last saw of the live session, as one line of its event stream.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Event {
    seq: u64,
    session_id: Option<String>,
    state_update: Option<Value>,
    message_id: Option<String>,
    pending_requests: usize,
}

/// Reports each change in what the relay sees of the live session as the next [`Event`].
pub(crate) struct Activity {
    events: mpsc::UnboundedSender<Event>,
    latest: Event,
    reported: Event,
    replayed: Option<Value>,
}

impl Activity {
    pub(crate) fn of(session_id: Option<String>) -> (Self, mpsc::UnboundedReceiver<Event>) {
        let (events, reported) = mpsc::unbounded_channel();
        let mut activity = Self {
            events,
            latest: Event { session_id, ..Event::default() },
            reported: Event::default(),
            replayed: None,
        };
        activity.report();
        (activity, reported)
    }

    pub(crate) fn follow(&mut self, session_id: Option<&str>) {
        if self.latest.session_id.as_deref() != session_id {
            let session_id = session_id.map(str::to_owned);
            self.latest = Event { seq: self.latest.seq, session_id, ..Event::default() };
        }
    }

    /// Takes in a `session/update` for the session. An agent replaying the session may repeat prompts and states
    /// from long ago, so of those only the last state counts, as the session's current one.
    pub(crate) fn observe(&mut self, update: &Value, replayed: bool) {
        match (update.get("sessionUpdate").and_then(Value::as_str), replayed) {
            (Some("state_update"), false) => self.latest.state_update = Some(update.clone()),
            (Some("state_update"), true) => self.replayed = Some(update.clone()),
            (Some("user_message" | "user_message_chunk"), false) => {
                if let Some(message_id) = update.get("messageId").and_then(Value::as_str) {
                    self.latest.message_id = Some(message_id.to_owned());
                }
            }
            _ => {}
        }
    }

    pub(crate) fn finish_replay(&mut self, resumed: bool) {
        if let Some(update) = self.replayed.take().filter(|_| resumed) {
            self.latest.state_update = Some(update);
        }
    }

    pub(crate) fn publish(&mut self, pending_requests: usize) {
        self.latest.pending_requests = pending_requests;
        if self.latest != self.reported {
            self.report();
        }
    }

    fn report(&mut self) {
        self.latest.seq += 1;
        self.reported.clone_from(&self.latest);
        let _ = self.events.send(self.latest.clone());
    }
}

/// Writes each event to `sink` on a thread of its own, so a reader that is slow or gone does not hold up the
/// relay. The receiver resolves once the last event is written.
pub(crate) fn write(
    mut events: mpsc::UnboundedReceiver<Event>,
    mut sink: impl Write + Send + 'static,
) -> io::Result<oneshot::Receiver<()>> {
    let (finished, written) = oneshot::channel::<()>();
    let write = move || {
        let _finished = finished;
        while let Some(event) = events.blocking_recv() {
            let line = serde_json::to_vec(&event).map_err(io::Error::from).and_then(|mut line| {
                line.push(b'\n');
                sink.write_all(&line)?;
                sink.flush()
            });
            if let Err(error) = line {
                return tracing::warn!(%error, "reporting no more events, as the last could not be written");
            }
        }
    };
    thread::Builder::new().name("relay-events".to_owned()).spawn(write)?;
    Ok(written)
}
