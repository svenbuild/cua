// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a tree walk asks each node, asked a few nodes ahead of the walk.
//!
//! One node costs about ten small D-Bus calls. Asked one after another, a
//! walk mostly waits: for the bus, and for two processes to wake up per call.
//! The walk still visits and judges the nodes strictly in tree order. Only
//! the questions for the nodes next on its stack are already on their way.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use atspi::proxy::accessible::AccessibleProxy;
use atspi::{Interface, InterfaceSet, ObjectRefOwned, RelationType, Role, StateSet};
use atspi_connection::AccessibilityConnection;
use futures_util::future::{BoxFuture, FutureExt};
use futures_util::stream::{self, FuturesUnordered, StreamExt};
use tokio::time::Instant;
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type};

use super::calls::Calls;
use super::{
    accessible_for, call, dbg_enabled, deadline_passed, format_value, is_control_role,
    is_terminal_role, is_tooltip_role, promote_text_content, remaining_budget,
    text_content_is_used, text_read_range, RawObjectRef, CALL_TIMEOUT,
};

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const ACTION: &str = "org.a11y.atspi.Action";
const DOCUMENT: &str = "org.a11y.atspi.Document";
const TEXT: &str = "org.a11y.atspi.Text";
const VALUE: &str = "org.a11y.atspi.Value";

/// Most nodes read at the same time. A toolkit answers from one thread, so
/// more would only queue there.
pub(super) const MAX_WINDOW: usize = 16;
const FIRST_WINDOW: usize = 4;
/// A read this quick doubles the window.
const QUICK_READ: Duration = Duration::from_millis(50);
/// A read this slow ends reading ahead until the application is quick again:
/// calls queued behind each other must not run into [`CALL_TIMEOUT`].
const SLOW_READ: Duration = Duration::from_millis(250);
/// An answer read ahead is good for this long. The walk may still be in the
/// subtree of an earlier node, and base its next steps on what a page showed
/// before it changed.
const FRESH_FOR: Duration = Duration::from_millis(500);
/// Action names asked for at the same time.
const ACTION_NAMES: usize = 8;

/// What the application answered about one node.
pub(super) struct NodeFacts<'a> {
    pub acc: AccessibleProxy<'a>,
    pub ifaces: InterfaceSet,
    pub role: String,
    /// The name, else the Text content or `LABELLED_BY` name that stands in.
    pub name: String,
    pub description: String,
    pub value: Option<String>,
    pub document_uri: Option<String>,
    pub actions: Vec<String>,
    pub state: Option<StateSet>,
    /// `None` when the application did not answer in time.
    pub children: Option<Result<Vec<RawObjectRef>>>,
    /// The child count of a container too large to enumerate.
    pub huge: Option<usize>,
}

pub(super) enum NodeRead<'a> {
    Facts(Box<NodeFacts<'a>>),
    /// A toplevel tooltip: its name must not be read.
    Tooltip,
    /// The node answered with an error.
    Failed,
    /// The node did not answer in time.
    TimedOut,
}

struct Finished<'a> {
    ticket: usize,
    read: NodeRead<'a>,
    took: Duration,
    at: Instant,
    /// At least one call of it got no answer in time.
    timed_out: bool,
}

/// The reads under way and those the walk has not used yet. Dropping it
/// drops every read.
pub(super) struct ReadAhead<'a> {
    conn: &'a AccessibilityConnection,
    calls: &'static Calls,
    child_cap: usize,
    next_ticket: usize,
    window: usize,
    running: FuturesUnordered<BoxFuture<'a, Finished<'a>>>,
    finished: HashMap<usize, Finished<'a>>,
}

impl<'a> ReadAhead<'a> {
    pub async fn new(conn: &'a AccessibilityConnection, child_cap: usize) -> Result<Self> {
        Ok(Self {
            conn,
            calls: Calls::shared().await?,
            child_cap,
            next_ticket: 0,
            window: FIRST_WINDOW,
            running: FuturesUnordered::new(),
            finished: HashMap::new(),
        })
    }

    /// How many of the next nodes are worth starting now, when the walk still
    /// takes at most `budget` elements.
    pub fn room(&self, budget: usize) -> usize {
        // Leave nothing queued in the application for the caller, who may
        // have kept the rest of its time for a write.
        if remaining_budget() < SLOW_READ {
            return 0;
        }
        let unused = self.running.len() + self.finished.len();
        self.window
            .saturating_sub(self.running.len())
            .min(budget.saturating_sub(unused))
    }

    /// Start reading a node and return the ticket for its answer. `address`
    /// is the node with its bus name pinned to the current owner.
    pub fn start(&mut self, node: RawObjectRef, address: RawObjectRef, depth: usize) -> usize {
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        let (conn, calls, child_cap) = (self.conn, self.calls, self.child_cap);
        self.running.push(
            async move {
                let started = Instant::now();
                let node = Node {
                    calls,
                    node,
                    address,
                    timed_out: AtomicBool::new(false),
                };
                let read = read_node(conn, &node, depth, child_cap).await;
                let at = Instant::now();
                Finished {
                    ticket,
                    read,
                    took: at - started,
                    at,
                    timed_out: node.timed_out.into_inner(),
                }
            }
            .boxed(),
        );
        ticket
    }

    /// The answer for `ticket`, now that the walk has reached the node.
    /// `None` when it is out of date, or calls of it timed out before the
    /// walk got here: the node is due its own full time, so start it again.
    pub async fn finish(&mut self, ticket: usize) -> Option<NodeRead<'a>> {
        let reached = Instant::now();
        while !self.finished.contains_key(&ticket) {
            let Some(finished) = self.running.next().await else {
                break;
            };
            if finished.took >= SLOW_READ {
                self.window = 1;
            } else if finished.took < QUICK_READ {
                self.window = (self.window * 2).min(MAX_WINDOW);
            }
            self.finished.insert(finished.ticket, finished);
        }
        let finished = self.finished.remove(&ticket)?;
        let gave_up_early = finished.timed_out && reached.elapsed() < CALL_TIMEOUT.mul_f32(0.9);
        let outdated = finished.at.elapsed() >= FRESH_FOR;
        if (gave_up_early || outdated) && !deadline_passed() {
            return None;
        }
        Some(finished.read)
    }
}

/// One node and how to ask it.
struct Node<'a> {
    calls: &'a Calls,
    node: RawObjectRef,
    /// `node` with its bus name pinned to the current owner.
    address: RawObjectRef,
    timed_out: AtomicBool,
}

impl Node<'_> {
    async fn call<B, T>(&self, interface: &str, member: &str, body: &B) -> Option<zbus::Result<T>>
    where
        B: serde::Serialize + DynamicType,
        T: serde::de::DeserializeOwned + Type,
    {
        let address = &self.address;
        let calls = self.calls;
        self.noted(
            calls
                .call(&address.name, address, interface, member, body)
                .await,
        )
    }

    async fn property<T>(&self, interface: &str, name: &str) -> Option<zbus::Result<T>>
    where
        T: TryFrom<OwnedValue>,
        T::Error: Into<zbus::Error>,
    {
        let address = &self.address;
        let calls = self.calls;
        self.noted(
            calls
                .property(&address.name, address, interface, name)
                .await,
        )
    }

    /// Remember a missing answer.
    fn noted<T>(&self, answer: Option<T>) -> Option<T> {
        if answer.is_none() {
            self.timed_out.store(true, Ordering::Relaxed);
        }
        answer
    }

    /// The AT-SPI role, preferring the human-readable `GetRoleName`.
    ///
    /// Some toolkits (AccessKit-backed ones such as GPUI apps) implement only
    /// `GetRole` and the localized role name, so `GetRoleName` fails with
    /// `UnknownMethod`. `libatspi` falls back to `GetRole` in that case; do
    /// the same instead of reporting every element as having an empty role. A
    /// node that timed out on `GetRoleName` is not asked again.
    async fn role_name(&self) -> Option<zbus::Result<String>> {
        match self.call(ACCESSIBLE, "GetRoleName", &()).await {
            Some(Ok(name)) if !String::is_empty(&name) => Some(Ok(name)),
            None => None,
            role_name => match self.call(ACCESSIBLE, "GetRole", &()).await {
                Some(Ok(role)) => Some(Ok(Role::name(&role).to_owned())),
                Some(Err(error)) => Some(Err(error)),
                None => role_name,
            },
        }
    }

    async fn child_count(&self) -> Option<zbus::Result<i32>> {
        let (calls, application) = (self.calls, &self.address.name);
        let count = calls.property(application, &self.node, ACCESSIBLE, "ChildCount");
        self.noted(count.await)
    }

    /// Accessible.GetChildren without deserializing the bus-name field as a
    /// `UniqueName` (see [`super::raw_children`]).
    async fn children(&self) -> Option<Result<Vec<RawObjectRef>>> {
        let (calls, application) = (self.calls, &self.address.name);
        let refs = calls.call(application, &self.node, ACCESSIBLE, "GetChildren", &());
        let refs: zbus::Result<Vec<(String, OwnedObjectPath)>> = self.noted(refs.await)?;
        let node = |(name, path): (String, OwnedObjectPath)| RawObjectRef {
            name,
            path: path.to_string(),
        };
        Some(
            refs.map(|refs| refs.into_iter().map(node).collect())
                .map_err(Into::into),
        )
    }

    /// Preserve the AT-SPI action index even when an individual name lookup
    /// fails. `do_action` takes this original index, so compacting the vector
    /// could otherwise actuate a different action than the name we selected.
    async fn action_names(&self) -> Vec<String> {
        let count = self.property(ACTION, "NActions").await;
        let count: i32 = count.and_then(|count| count.ok()).unwrap_or(0);
        stream::iter(0..count)
            .map(|index| async move {
                let name = self.call(ACTION, "GetName", &index).await;
                name.and_then(|name| name.ok()).unwrap_or_default()
            })
            .buffered(ACTION_NAMES)
            .collect()
            .await
    }

    /// The name of the first `LABELLED_BY` target, when there is one.
    async fn label(&self) -> Option<String> {
        let relations = self.call(ACCESSIBLE, "GetRelationSet", &()).await?;
        let relations: Vec<(RelationType, Vec<ObjectRefOwned>)> = relations.ok()?;
        let labels = relations
            .iter()
            .filter(|(kind, _)| *kind == RelationType::LabelledBy)
            .flat_map(|(_, targets)| targets)
            .filter_map(RawObjectRef::from_atspi);
        for label in labels {
            let name = self.calls.property(&label.name, &label, ACCESSIBLE, "Name");
            let name: Option<zbus::Result<String>> = self.noted(name.await);
            let name = name.and_then(|name| name.ok()).unwrap_or_default();
            if !name.trim().is_empty() {
                return Some(name.trim().to_owned());
            }
        }
        None
    }
}

/// The interfaces gate every other answer: a node that cannot even list
/// them is unreachable.
fn reachable<'a>(ifaces: Option<zbus::Result<InterfaceSet>>) -> Result<InterfaceSet, NodeRead<'a>> {
    match ifaces {
        Some(Ok(ifaces)) => Ok(ifaces),
        Some(Err(error)) => {
            dlog!("  get_interfaces failed: {error:#}");
            Err(NodeRead::Failed)
        }
        None => Err(NodeRead::TimedOut),
    }
}

async fn read_node<'a>(
    conn: &'a AccessibilityConnection,
    node: &Node<'_>,
    depth: usize,
    child_cap: usize,
) -> NodeRead<'a> {
    let acc = match call(accessible_for(conn, &node.address)).await {
        Some(Ok(acc)) => acc,
        Some(Err(error)) => {
            dlog!("  accessible_for failed: {error:#}");
            return NodeRead::Failed;
        }
        None => return NodeRead::TimedOut,
    };
    let identify = async {
        tokio::join!(
            node.call(ACCESSIBLE, "GetInterfaces", &()),
            node.role_name()
        )
    };
    let describe = async {
        tokio::join!(
            node.property::<String>(ACCESSIBLE, "Name"),
            node.call::<_, StateSet>(ACCESSIBLE, "GetState", &()),
            node.child_count(),
        )
    };
    let (ifaces, role, (name, state, count)) = if depth == 0 {
        let (ifaces, role) = identify.await;
        let ifaces = match reachable(ifaces) {
            Ok(ifaces) => ifaces,
            Err(read) => return read,
        };
        // A toplevel transient of role `tool tip` is never read or entered:
        // gail (GTK2, e.g. GIMP 2.10) answers `name` on a tooltip-role popup
        // whose child is not a plain label with a `g_message` ("ATK_ROLE_TOOLTIP
        // object found, but doesn't look like a tooltip"), which GIMP shows as
        // a "GIMP Message" dialog. Such a popup exists only after the real
        // pointer hovered a widget (foreground delivery); it carries no
        // actionable element, so skipping it changes nothing else.
        if matches!(&role, Some(Ok(role)) if is_tooltip_role(role)) {
            dlog!("skipping tooltip toplevel {}", node.node.path);
            return NodeRead::Tooltip;
        }
        (ifaces, role, describe.await)
    } else {
        let ((ifaces, role), described) = tokio::join!(identify, describe);
        match reachable(ifaces) {
            Ok(ifaces) => (ifaces, role, described),
            Err(read) => return read,
        }
    };
    let role = role.and_then(|role| role.ok()).unwrap_or_default();
    let role_lower = role.to_ascii_lowercase();
    let has_action = ifaces.contains(Interface::Action);
    let has_editable = ifaces.contains(Interface::EditableText);
    let has_value = ifaces.contains(Interface::Value);
    // Chromium puts the Document interface on nearly every node; only a
    // document's own URI names the rendered page, so read it there alone.
    let has_document = ifaces.contains(Interface::Document)
        && matches!(role_lower.as_str(), "document web" | "document frame");
    // AT-SPI `Description` for controls (one `Get` per actionable node,
    // never for passive containers/labels): Qt reports tooltips there.
    let is_control = has_action
        || has_value
        || has_editable
        || (ifaces.contains(Interface::Component) && is_control_role(&role_lower));

    // Fetch the child list only for real containers within the cap: leaves
    // (the majority of nodes) save a round-trip, and a huge container is
    // never enumerated (see CHILD_ENUMERATION_CAP).
    let huge = match &count {
        Some(Ok(count)) if *count > 0 => Some(*count as usize).filter(|count| *count > child_cap),
        _ => None,
    };
    let children = async {
        match count {
            Some(Ok(count)) if count <= 0 || huge.is_some() => Some(Ok(Vec::new())),
            // Count unavailable (older bridges, error): fall back to the
            // historical unconditional fetch.
            Some(_) => node.children().await,
            None => None,
        }
    };
    let actions = async {
        if has_action {
            node.action_names().await
        } else {
            Vec::new()
        }
    };
    let value = async {
        if !has_value {
            return None;
        }
        let value: f64 = node.property(VALUE, "CurrentValue").await?.ok()?;
        Some(format_value(value))
    };
    let name = name.and_then(|name| name.ok()).unwrap_or_default();
    // Text content is where editable/entry text (the typed string) lives;
    // `name` is usually empty for such widgets.
    let text = async {
        if !ifaces.contains(Interface::Text)
            || !text_content_is_used(&role_lower, has_editable, has_value, &name)
        {
            return None;
        }
        let count: i32 = node.property(TEXT, "CharacterCount").await?.ok()?;
        if count <= 0 {
            return None;
        }
        let range = text_read_range(count, is_terminal_role(&role_lower));
        node.call(TEXT, "GetText", &range).await?.ok()
    };
    // Chromium maps AXTreeData.url to the standard ATK / AT-SPI Document
    // "URI" attribute. It is the rendered destination, unlike localized names
    // and titles.
    let document_uri = async {
        if !has_document {
            return None;
        }
        let uri = node.call(DOCUMENT, "GetAttributeValue", &("URI",));
        let uri: String = uri.await?.ok()?;
        Some(uri).filter(|uri| !uri.trim().is_empty())
    };
    let description = async {
        if !is_control {
            return None;
        }
        let text: String = node.property(ACCESSIBLE, "Description").await?.ok()?;
        Some(text.trim().to_owned())
    };
    let (children, actions, value, text, document_uri, description) =
        tokio::join!(children, actions, value, text, document_uri, description);

    // Text content becomes the value of an editable widget or terminal,
    // and the display name of an unnamed text widget (see
    // `promote_text_content`).
    let (value, mut name) = promote_text_content(
        &role_lower,
        has_editable,
        has_value,
        value,
        text.unwrap_or_default(),
        name,
    );
    // An unnamed value/editable control: its `LABELLED_BY` relation names
    // it (GTK grids, Qt forms with buddies). One relation read plus one
    // name read, only for the controls that need it.
    if name.trim().is_empty() && (has_value || has_editable || is_control_role(&role_lower)) {
        if let Some(label) = node.label().await {
            name = label;
        }
    }
    NodeRead::Facts(Box::new(NodeFacts {
        acc,
        ifaces,
        role,
        name,
        description: description.unwrap_or_default(),
        value,
        document_uri,
        actions,
        state: state.and_then(|state| state.ok()),
        children,
        huge,
    }))
}
