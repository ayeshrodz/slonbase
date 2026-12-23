//! The cluster bus: the messages the instances sharing a database send each other, through
//! PostgreSQL's `NOTIFY` on one channel.
//!
//! A message is a [`Message`]: [`send`] writes it and [`subscribe`] reads them, and their text
//! on the wire is known only here. Instances of different versions share a database during a
//! rolling upgrade, so that text doesn't change: a message is added, never reworded, and one an
//! instance doesn't know is ignored. The realtime triggers announce writes on the same channel
//! from SQL (`changed`, see `migrations/`).

use deadpool_postgres::GenericClient;
use tokio::sync::mpsc;

use crate::config::DatabaseConfig;

/// The channel the instances `LISTEN` on.
pub const CHANNEL: &str = "slonbase";

/// What one instance tells the others (and itself: a message reaches every listener, the
/// sender's included).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// Something was written: read the new events (they say which cached totals are stale).
    /// Sent by the instances after their own writes and by the realtime triggers for other
    /// programs'; `event:{id}`, which instances before 1.7 sent, is read as this too.
    Changed,
    /// Data changed where no event says (a `TRUNCATE`, SQL the console ran): every cached total
    /// is stale. It's sent with [`Message::Changed`], which instances before this one drop
    /// them on (and which only wakes the reader since).
    CountsStale,
    /// The data of one collection (its id) changed where no event says (records imported with
    /// their events off): the cached totals that read it are stale. Instances before this one
    /// ignore it.
    CountsStaleIn(String),
    /// The collections changed: read them again.
    Collections,
    /// The settings changed: read them again.
    Settings,
    /// An instance restored a backup: read everything it replaced again.
    Restored,
    /// An OAuth2 redirect for a realtime client (the JSON sent on its `@oauth2` topic, which
    /// names the client in `state`), to the instance that holds the client.
    OAuth2(String),
    /// The self-test of the notification path: `instance` expects its `n`th ping back.
    Ping { instance: String, n: u64 },
    /// An instance started: count it.
    Instance,
    /// A job was queued: an idle instance looks at the queue. Instances before 2.8.3 ignore
    /// it.
    Queued,
    /// A subscribe request for `client`, forwarded by `instance` (its row `id` in
    /// `_slonbase.realtime_forwards`) to the instance that holds the client.
    Forward {
        id: i64,
        instance: String,
        client: String,
    },
    /// This instance holds the client of [`Message::Forward`] `id` and is running the request:
    /// its sender waits the full time for the answer. Instances before 2.8.3 ignore it.
    Holding { id: i64 },
    /// The answer to [`Message::Forward`] `id`: whether this instance held the client (and ran
    /// the request).
    Forwarded { id: i64, held: bool },
}

impl Message {
    /// The message as it goes over the wire.
    pub fn payload(&self) -> String {
        match self {
            Message::Changed => "changed".into(),
            Message::CountsStale => "counts".into(),
            Message::CountsStaleIn(collection) => format!("counts:{collection}"),
            Message::Collections => "collections".into(),
            Message::Settings => "settings".into(),
            Message::Restored => "restored".into(),
            Message::OAuth2(data) => format!("oauth2:{data}"),
            Message::Ping { instance, n } => format!("ping:{instance}:{n}"),
            Message::Instance => "instance".into(),
            Message::Queued => "queued".into(),
            Message::Forward {
                id,
                instance,
                client,
            } => format!("forward:{id}:{instance}:{client}"),
            Message::Holding { id } => format!("holding:{id}"),
            Message::Forwarded { id, held } => format!("forwarded:{id}:{}", u8::from(*held)),
        }
    }

    /// Reads a message off the wire: `None` for one this instance doesn't know (sent by a newer
    /// version, say) or can't read, which is ignored.
    pub fn parse(payload: &str) -> Option<Self> {
        Some(match payload {
            "changed" => Message::Changed,
            "counts" => Message::CountsStale,
            "collections" => Message::Collections,
            "settings" => Message::Settings,
            "restored" => Message::Restored,
            "instance" => Message::Instance,
            "queued" => Message::Queued,
            _ => {
                let (kind, rest) = payload.split_once(':')?;
                match kind {
                    "event" => Message::Changed,
                    "counts" if !rest.is_empty() => Message::CountsStaleIn(rest.to_string()),
                    "oauth2" => Message::OAuth2(rest.to_string()),
                    "ping" => {
                        let (instance, n) = rest.split_once(':')?;
                        Message::Ping {
                            instance: instance.to_string(),
                            n: n.parse().ok()?,
                        }
                    }
                    "forward" => {
                        let mut parts = rest.splitn(3, ':');
                        Message::Forward {
                            id: parts.next()?.parse().ok()?,
                            instance: parts.next()?.to_string(),
                            client: parts.next()?.to_string(),
                        }
                    }
                    "holding" => Message::Holding {
                        id: rest.parse().ok()?,
                    },
                    "forwarded" => {
                        let (id, held) = rest.split_once(':')?;
                        Message::Forwarded {
                            id: id.parse().ok()?,
                            held: held == "1",
                        }
                    }
                    _ => return None,
                }
            }
        })
    }
}

/// Sends `message` to every instance (this one included). Sent in a transaction, it goes when
/// the transaction commits, and not at all if it rolls back.
pub async fn send(
    client: &impl GenericClient,
    message: &Message,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute("SELECT pg_notify($1, $2)", &[&CHANNEL, &message.payload()])
        .await?;
    Ok(())
}

/// The messages sent to the instances, from a connection of its own that listens for them.
pub struct Subscription {
    /// (holds the connection open)
    _client: tokio_postgres::Client,
    notifications: mpsc::UnboundedReceiver<tokio_postgres::Notification>,
}

impl Subscription {
    /// The next message, skipping those this instance doesn't know. `None` once the
    /// connection is lost.
    pub async fn recv(&mut self) -> Option<Message> {
        loop {
            let notification = self.notifications.recv().await?;
            if let Some(message) = Message::parse(notification.payload()) {
                return Some(message);
            }
        }
    }
}

/// Listens for the messages sent to the instances, on a connection of its own (to
/// `database.listen_url` when it is set: a pooler in transaction mode can't carry `LISTEN`).
/// What is sent before this returns isn't received.
pub async fn subscribe(url: &str, cfg: &DatabaseConfig) -> anyhow::Result<Subscription> {
    let (client, notifications) = crate::db::listen(url, cfg, CHANNEL).await?;
    Ok(Subscription {
        _client: client,
        notifications,
    })
}

#[cfg(test)]
mod tests {
    use super::Message;

    /// Every message, with its text on the wire. That text is what instances of other versions
    /// send and expect (a rolling upgrade has both on one database): it must not change.
    fn every_message() -> Vec<(Message, &'static str)> {
        vec![
            (Message::Changed, "changed"),
            (Message::CountsStale, "counts"),
            (Message::CountsStaleIn("pbc_123".into()), "counts:pbc_123"),
            (Message::Collections, "collections"),
            (Message::Settings, "settings"),
            (Message::Restored, "restored"),
            (Message::Queued, "queued"),
            (
                Message::OAuth2(r#"{"state":"abc","code":"x:y","error":""}"#.into()),
                r#"oauth2:{"state":"abc","code":"x:y","error":""}"#,
            ),
            (
                Message::Ping {
                    instance: "i9k2m4n6p8q0r1s".into(),
                    n: 42,
                },
                "ping:i9k2m4n6p8q0r1s:42",
            ),
            (Message::Instance, "instance"),
            (
                Message::Forward {
                    id: 17,
                    instance: "i9k2m4n6p8q0r1s".into(),
                    client: "c1:with:colons".into(),
                },
                "forward:17:i9k2m4n6p8q0r1s:c1:with:colons",
            ),
            (Message::Holding { id: 17 }, "holding:17"),
            (Message::Forwarded { id: 17, held: true }, "forwarded:17:1"),
            (
                Message::Forwarded {
                    id: 17,
                    held: false,
                },
                "forwarded:17:0",
            ),
        ]
    }

    #[test]
    fn messages_keep_their_wire_text() {
        for (message, wire) in every_message() {
            assert_eq!(message.payload(), wire, "{message:?}");
            assert_eq!(Message::parse(wire).as_ref(), Some(&message), "{wire}");
        }
    }

    #[test]
    fn what_older_instances_send_is_read() {
        // (instances before 1.7 announced each event)
        assert_eq!(Message::parse("event:123"), Some(Message::Changed));
        assert_eq!(Message::parse("event:"), Some(Message::Changed));
        // anything but `1` is a client not held
        assert_eq!(
            Message::parse("forwarded:5:yes"),
            Some(Message::Forwarded { id: 5, held: false })
        );
        assert_eq!(
            Message::parse("forwarded:5:1:x"),
            Some(Message::Forwarded { id: 5, held: false })
        );
        // the data of a redirect is read as it is, JSON or not
        assert_eq!(
            Message::parse("oauth2:not json"),
            Some(Message::OAuth2("not json".into()))
        );
    }

    #[test]
    fn unknown_and_unreadable_messages_are_ignored() {
        for payload in [
            "",
            "unknown",
            "Changed",
            "changed ",
            "collections:extra",
            "settingsx",
            "counts:",
            "ping:x",
            "ping:someone:not-a-number",
            "forward:x",
            "forward:1:instance",
            "forward:not-a-number:instance:client",
            "forwarded:x:1",
            "forwarded:5",
        ] {
            assert_eq!(Message::parse(payload), None, "{payload:?}");
        }
    }
}
