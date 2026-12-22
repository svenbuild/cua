// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Many accessibility calls in flight on one connection.
//!
//! zbus shows every reply to every pending call, and reads nothing further
//! from the socket until each of them has looked at it. That suits one call
//! at a time. With dozens in flight the looking costs more than the calls,
//! and a pending call that nobody polls stops the whole connection. Here one
//! task reads the replies and wakes only the call each one belongs to.
//!
//! Another task sends the calls. zbus hands its fair send lock to the next in
//! line, so a call that nobody polls just then would keep it from everybody.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use serde::{de::DeserializeOwned, Serialize};
use tokio::sync::{mpsc, oneshot, OnceCell};
use tokio::time::Instant;
use zbus::message::{Message, Type as MessageType};
use zbus::zvariant::{DynamicType, OwnedValue, Type};

use super::{RawObjectRef, CALL_TIMEOUT, OP_DEADLINE, OP_TIMEOUT};

/// Applications whose last answer is remembered.
const APPLICATIONS: usize = 64;
/// Most [`CALL_TIMEOUT`]s one call may take while its application answers
/// others.
const MOST_WAITS: u32 = 3;

#[derive(Default)]
struct Replies {
    /// Who waits for the reply to which call.
    waiting: HashMap<NonZeroU32, oneshot::Sender<Message>>,
    /// When each application, by unique bus name, last answered a call.
    answered: HashMap<String, Instant>,
    /// Nobody reads the connection any more.
    closed: bool,
}

impl Replies {
    fn take(&mut self, message: Message) {
        let header = message.header();
        let call = header.reply_serial();
        if let Some(application) = header.sender() {
            if let Some(answered) = self.answered.get_mut(application.as_str()) {
                *answered = Instant::now();
            } else {
                if self.answered.len() >= APPLICATIONS {
                    self.answered
                        .retain(|_, answered| answered.elapsed() < CALL_TIMEOUT);
                }
                self.answered
                    .insert(application.to_string(), Instant::now());
            }
        }
        if let Some(waiting) = call.and_then(|call| self.waiting.remove(&call)) {
            let _ = waiting.send(message);
        }
    }
}

pub(super) struct Calls {
    connection: zbus::Connection,
    outgoing: mpsc::UnboundedSender<(NonZeroU32, Message)>,
    replies: Arc<Mutex<Replies>>,
}

/// Forgets a call that is no longer awaited, answered or not.
struct Waiting<'a>(&'a Mutex<Replies>, NonZeroU32);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().waiting.remove(&self.1);
    }
}

fn closed() -> zbus::Error {
    let error = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "socket closed");
    zbus::Error::InputOutput(error.into())
}

impl Calls {
    /// The calls of the shared accessibility connection.
    pub async fn shared() -> anyhow::Result<&'static Calls> {
        static CALLS: OnceCell<Calls> = OnceCell::const_new();
        CALLS
            .get_or_try_init(|| async {
                let connection = super::shared_connection().await?.connection().clone();
                Ok(Self::new(connection))
            })
            .await
    }

    fn new(connection: zbus::Connection) -> Self {
        let replies = Arc::<Mutex<Replies>>::default();
        let mut messages = zbus::MessageStream::from(&connection);
        let routed = replies.clone();
        super::runtime().spawn(async move {
            while let Some(Ok(message)) = messages.next().await {
                if matches!(
                    message.message_type(),
                    MessageType::MethodReturn | MessageType::Error
                ) {
                    routed.lock().unwrap().take(message);
                }
            }
            // The connection is gone: every call fails now, and any later one.
            let mut routed = routed.lock().unwrap();
            routed.closed = true;
            routed.waiting.clear();
        });
        let (outgoing, mut queued) = mpsc::unbounded_channel::<(NonZeroU32, Message)>();
        let (sender, waited) = (connection.clone(), replies.clone());
        super::runtime().spawn(async move {
            while let Some((call, message)) = queued.recv().await {
                // Given up before its turn: the application is not asked.
                if !waited.lock().unwrap().waiting.contains_key(&call) {
                    continue;
                }
                if sender.send(&message).await.is_err() {
                    waited.lock().unwrap().waiting.remove(&call);
                }
            }
        });
        Self {
            connection,
            outgoing,
            replies,
        }
    }

    /// Await `call` to `application` (its unique bus name). `None` once the
    /// application has answered nothing for [`CALL_TIMEOUT`], or when the
    /// operation's deadline passes.
    ///
    /// The time counts from the application's last answer, not only from
    /// sending this call: its one thread takes the calls in order, so a late
    /// answer may just mean that many others were sent before it.
    async fn patiently<T>(
        &self,
        application: &str,
        call: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        let sent = Instant::now();
        let deadline = OP_DEADLINE
            .try_with(|deadline| *deadline)
            .unwrap_or(sent + OP_TIMEOUT)
            .min(sent + CALL_TIMEOUT * MOST_WAITS);
        let mut since = sent;
        tokio::pin!(call);
        loop {
            let until = (since + CALL_TIMEOUT).min(deadline);
            if Instant::now() >= until {
                return None;
            }
            if let Ok(answer) = tokio::time::timeout_at(until, &mut call).await {
                return Some(answer);
            }
            let replies = self.replies.lock().unwrap();
            if let Some(answered) = replies.answered.get(application) {
                since = since.max(*answered);
            }
        }
    }

    /// Call `member` of `interface` on `node`, see [`Self::patiently`].
    pub async fn call<B, T>(
        &self,
        application: &str,
        node: &RawObjectRef,
        interface: &str,
        member: &str,
        body: &B,
    ) -> Option<zbus::Result<T>>
    where
        B: Serialize + DynamicType,
        T: DeserializeOwned + Type,
    {
        self.patiently(application, self.send(node, interface, member, body))
            .await
    }

    /// Read the property `name` of `interface` on `node`.
    pub async fn property<T>(
        &self,
        application: &str,
        node: &RawObjectRef,
        interface: &str,
        name: &str,
    ) -> Option<zbus::Result<T>>
    where
        T: TryFrom<OwnedValue>,
        T::Error: Into<zbus::Error>,
    {
        const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
        let value: zbus::Result<OwnedValue> = self
            .call(application, node, PROPERTIES, "Get", &(interface, name))
            .await?;
        Some(value.and_then(|value| T::try_from(value).map_err(Into::into)))
    }

    async fn send<B, T>(
        &self,
        node: &RawObjectRef,
        interface: &str,
        member: &str,
        body: &B,
    ) -> zbus::Result<T>
    where
        B: Serialize + DynamicType,
        T: DeserializeOwned + Type,
    {
        let mut message = Message::method_call(node.path.as_str(), member)?
            .destination(node.name.as_str())?
            .interface(interface)?;
        if let Some(name) = self.connection.unique_name() {
            message = message.sender(name)?;
        }
        let message = message.build(body)?;
        let serial = message.primary_header().serial_num();
        let (answer, reply) = oneshot::channel();
        {
            let mut replies = self.replies.lock().unwrap();
            if replies.closed {
                return Err(closed());
            }
            replies.waiting.insert(serial, answer);
        }
        let _waiting = Waiting(&self.replies, serial);
        self.outgoing
            .send((serial, message))
            .map_err(|_| closed())?;
        let reply = reply.await.map_err(|_| closed())?;
        match reply.message_type() {
            MessageType::Error => Err(reply.into()),
            _ => reply.body().deserialize(),
        }
    }
}
