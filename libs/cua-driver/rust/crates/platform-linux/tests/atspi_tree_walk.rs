// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a tree walk returns, and what it may ask, against a generated
//! application on a private D-Bus bus. Its own test binary: the AT-SPI
//! connection is process wide and is pointed at that bus.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use atspi::{State, StateSet};
use platform_linux::atspi::native::invoke_menu_path;
use platform_linux::atspi::{walk_tree_bounded_within, AtspiTreeResult};
use zbus::fdo;
use zbus::zvariant::OwnedObjectPath;

const ROOT: &str = "/org/a11y/atspi/accessible/root";
const LIST_ITEMS: usize = 40;

struct PrivateBus {
    daemon: Child,
    /// Holds the bus socket.
    _dir: tempfile::TempDir,
}
impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// What the application publishes.
#[derive(Clone, Copy, Default, PartialEq)]
enum Published {
    #[default]
    Everything,
    /// It is not registered with the accessibility bus.
    Nothing,
    /// Its window has no content yet.
    BareWindow,
    /// Its menu bar has the menus of [`menus`].
    Menus,
}

/// How the application misbehaves during one walk.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// The node `slow` never answers in time, every other node does.
    OneNodeSilent,
    /// From the first call to `slow` on, nothing answers for this long.
    AllSilentFor(Duration),
    /// From the first call to `slow` on, for the second duration, the calls
    /// are answered one after another, each taking the first.
    BusyFor(Duration, Duration),
}

#[derive(Default)]
struct App {
    bus: OnceLock<String>,
    published: Mutex<Published>,
    log: Mutex<Vec<(&'static str, String)>>,
    fault: Mutex<Option<Fault>>,
    silent_until: Mutex<Option<Instant>>,
    busy_until: Mutex<Option<Instant>>,
    /// Held while the one thread of a busy application answers a call.
    turn: tokio::sync::Mutex<()>,
}

impl App {
    fn reference(&self, id: &str) -> (String, OwnedObjectPath) {
        (self.bus.get().unwrap().clone(), path(id))
    }

    fn publish(&self, published: Published) {
        *self.published.lock().unwrap() = published;
    }

    /// The children `node` has now.
    fn children(&self, node: &Node) -> Vec<String> {
        match (*self.published.lock().unwrap(), node.id.as_str()) {
            (Published::Nothing, "root") | (Published::BareWindow, "frame") => Vec::new(),
            (Published::BareWindow, "app") => vec!["frame".into()],
            (Published::Menus, "menus") => menus().into_iter().map(|menu| menu.id).collect(),
            _ => node.children.clone(),
        }
    }

    async fn answer(&self, member: &'static str, id: &str) {
        self.log.lock().unwrap().push((member, id.to_owned()));
        let fault = *self.fault.lock().unwrap();
        if id == "slow" {
            match fault {
                Some(Fault::OneNodeSilent) => tokio::time::sleep(Duration::from_secs(20)).await,
                Some(Fault::BusyFor(_, time)) => {
                    let mut until = self.busy_until.lock().unwrap();
                    until.get_or_insert(Instant::now() + time);
                }
                Some(Fault::AllSilentFor(time)) => {
                    let mut until = self.silent_until.lock().unwrap();
                    until.get_or_insert(Instant::now() + time);
                }
                _ => {}
            }
        }
        let until = *self.silent_until.lock().unwrap();
        if let Some(until) = until {
            tokio::time::sleep_until(until.into()).await;
        }
        let until = *self.busy_until.lock().unwrap();
        if let (Some(until), Some(Fault::BusyFor(each, _))) = (until, fault) {
            let _turn = self.turn.lock().await;
            if Instant::now() < until {
                tokio::time::sleep(each).await;
            }
        }
    }

    /// The nodes asked `member` since the last walk started.
    fn asked(&self, member: &str) -> Vec<String> {
        let log = self.log.lock().unwrap();
        log.iter()
            .filter(|(name, _)| *name == member)
            .map(|(_, id)| id.clone())
            .collect()
    }
}

fn path(id: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(if id == "root" {
        ROOT.to_owned()
    } else {
        format!("/org/a11y/atspi/accessible/{id}")
    })
    .unwrap()
}

#[derive(Clone, Default)]
struct Node {
    id: String,
    role: &'static str,
    name: String,
    description: &'static str,
    states: Vec<State>,
    children: Vec<String>,
    /// A child count that differs from `children`.
    claimed: Option<i32>,
    actions: Vec<&'static str>,
    value: Option<f64>,
    text: Option<&'static str>,
    editable: bool,
    labelled_by: Option<&'static str>,
    broken: bool,
    /// Only `GetRole` is implemented, as AccessKit does.
    role_number: Option<atspi::Role>,
    /// `ChildCount` raises.
    uncounted: bool,
    document: bool,
}

struct Accessible(Node, Arc<App>);
#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl Accessible {
    async fn get_role_name(&self) -> fdo::Result<String> {
        self.1.answer("GetRoleName", &self.0.id).await;
        match self.0.role_number {
            Some(_) => Err(fdo::Error::UnknownMethod("GetRoleName".into())),
            None => Ok(self.0.role.into()),
        }
    }
    async fn get_role(&self) -> u32 {
        self.1.answer("GetRole", &self.0.id).await;
        self.0.role_number.unwrap() as u32
    }
    async fn get_interfaces(&self) -> fdo::Result<Vec<String>> {
        self.1.answer("GetInterfaces", &self.0.id).await;
        if self.0.broken {
            return Err(fdo::Error::Failed("defunct".into()));
        }
        let mut names = vec!["Accessible", "Component"];
        names.extend((!self.0.actions.is_empty()).then_some("Action"));
        names.extend(self.0.value.map(|_| "Value"));
        names.extend(self.0.text.map(|_| "Text"));
        names.extend(self.0.editable.then_some("EditableText"));
        names.extend(self.0.document.then_some("Document"));
        Ok(names
            .into_iter()
            .map(|name| format!("org.a11y.atspi.{name}"))
            .collect())
    }
    async fn get_children(&self) -> Vec<(String, OwnedObjectPath)> {
        self.1.answer("GetChildren", &self.0.id).await;
        let children = self.1.children(&self.0);
        children.iter().map(|id| self.1.reference(id)).collect()
    }
    async fn get_state(&self) -> StateSet {
        self.1.answer("GetState", &self.0.id).await;
        self.0
            .states
            .iter()
            .copied()
            .fold(StateSet::empty(), |set, state| set | state.into())
    }
    async fn get_relation_set(&self) -> Vec<(u32, Vec<(String, OwnedObjectPath)>)> {
        self.1.answer("GetRelationSet", &self.0.id).await;
        let labels = self.0.labelled_by.iter();
        labels
            .map(|id| {
                let kind = atspi::RelationType::LabelledBy as u32;
                (kind, vec![self.1.reference(id)])
            })
            .collect()
    }
    async fn get_attributes(&self) -> HashMap<String, String> {
        HashMap::new()
    }
    #[zbus(property)]
    async fn name(&self) -> String {
        self.1.answer("Name", &self.0.id).await;
        self.0.name.clone()
    }
    #[zbus(property)]
    async fn description(&self) -> String {
        self.1.answer("Description", &self.0.id).await;
        self.0.description.into()
    }
    #[zbus(property)]
    async fn child_count(&self) -> fdo::Result<i32> {
        self.1.answer("ChildCount", &self.0.id).await;
        if self.0.uncounted {
            return Err(fdo::Error::Failed("not counted".into()));
        }
        let children = self.1.children(&self.0).len() as i32;
        Ok(self.0.claimed.unwrap_or(children))
    }
}

struct Action(Node, Arc<App>);
#[zbus::interface(name = "org.a11y.atspi.Action")]
impl Action {
    #[zbus(property, name = "NActions")]
    async fn n_actions(&self) -> i32 {
        self.1.answer("NActions", &self.0.id).await;
        self.0.actions.len() as i32
    }
    async fn do_action(&self, _index: i32) -> bool {
        self.1.answer("DoAction", &self.0.id).await;
        self.0.id != "open"
    }
    /// An action named "" raises: its index must survive.
    async fn get_name(&self, index: i32) -> fdo::Result<String> {
        self.1.answer("GetName", &self.0.id).await;
        // Later names answer first: the order must come from the index.
        let left = self.0.actions.len() - index as usize;
        tokio::time::sleep(Duration::from_millis(left as u64)).await;
        match self.0.actions[index as usize] {
            "" => Err(fdo::Error::Failed("no name".into())),
            name => Ok(name.into()),
        }
    }
}

struct Value(Node, Arc<App>);
#[zbus::interface(name = "org.a11y.atspi.Value")]
impl Value {
    #[zbus(property)]
    async fn current_value(&self) -> f64 {
        self.1.answer("CurrentValue", &self.0.id).await;
        self.0.value.unwrap()
    }
}

struct Text(Node, Arc<App>);
#[zbus::interface(name = "org.a11y.atspi.Text")]
impl Text {
    #[zbus(property)]
    async fn character_count(&self) -> i32 {
        self.1.answer("CharacterCount", &self.0.id).await;
        self.0.text.unwrap().chars().count() as i32
    }
    async fn get_text(&self, start: i32, end: i32) -> String {
        self.1.answer("GetText", &self.0.id).await;
        let text = self.0.text.unwrap().chars();
        text.skip(start as usize)
            .take((end - start) as usize)
            .collect()
    }
}

struct Document(Node, Arc<App>);
#[zbus::interface(name = "org.a11y.atspi.Document")]
impl Document {
    async fn get_attribute_value(&self, name: &str) -> String {
        self.1.answer("GetAttributeValue", &self.0.id).await;
        assert_eq!(name, "URI");
        "https://example.test/".into()
    }
}

/// Every node lies somewhere else.
struct Component(i32);
#[zbus::interface(name = "org.a11y.atspi.Component")]
impl Component {
    async fn get_extents(&self, _coord: u32) -> (i32, i32, i32, i32) {
        (100 + self.0, 200 + self.0, 30, 40)
    }
}

/// The accessibility bus launcher: the a11y bus is this same private bus.
struct A11yBus(String);
#[zbus::interface(name = "org.a11y.Bus")]
impl A11yBus {
    fn get_address(&self) -> String {
        self.0.clone()
    }
}

const MENUS: usize = 12;

/// More closed menus than a walk reads ahead at first.
fn menus() -> Vec<Node> {
    let menu = |i| Node {
        id: format!("menu{i}"),
        role: "menu",
        name: format!("Menu {i}"),
        states: vec![State::Showing, State::Visible, State::Enabled],
        children: vec!["open".into(), "close".into()],
        actions: vec!["click"],
        ..Default::default()
    };
    (0..MENUS).map(menu).collect()
}

fn nodes() -> Vec<Node> {
    let shown = vec![State::Showing, State::Visible, State::Enabled];
    let node = |id: &str, role: &'static str, name: &str, children: &[&str]| Node {
        id: id.into(),
        role,
        name: name.into(),
        states: shown.clone(),
        children: children.iter().map(|id| id.to_string()).collect(),
        ..Default::default()
    };
    let items: Vec<String> = (0..LIST_ITEMS).map(|i| format!("item{i}")).collect();
    let mut nodes = vec![
        node("root", "desktop frame", "main", &["app"]),
        node("app", "application", "Fake", &["tip", "frame", "second"]),
        node("tip", "tool tip", "never read", &["tip_label"]),
        node("tip_label", "label", "never read", &[]),
        node(
            "frame",
            "frame",
            "Main",
            &["menus", "panel", "list", "last"],
        ),
        node("menus", "menu bar", "", &["file"]),
        Node {
            actions: vec!["click"],
            ..node("file", "menu", "File", &["open", "close"])
        },
        Node {
            states: vec![State::Visible, State::Enabled],
            actions: vec!["click"],
            ..node("open", "menu item", "Open", &[])
        },
        Node {
            states: vec![State::Visible, State::Enabled],
            ..node("close", "menu item", "Close", &[])
        },
        node(
            "panel",
            "panel",
            "",
            &[
                "caption", "spin", "note", "save", "broken", "table", "hidden", "check", "slow",
                "after",
            ],
        ),
        node("caption", "label", "Amount", &[]),
        Node {
            value: Some(5.0),
            text: Some("5"),
            editable: true,
            labelled_by: Some("caption"),
            ..node("spin", "spin button", "", &[])
        },
        Node {
            text: Some("typed"),
            editable: true,
            ..node("note", "text", "Note", &[])
        },
        Node {
            actions: vec!["click", "", "show menu"],
            description: " Stores it ",
            ..node("save", "push button", "Save", &[])
        },
        Node {
            broken: true,
            ..node("broken", "panel", "Broken", &["unreached"])
        },
        node("unreached", "label", "unreached", &[]),
        Node {
            claimed: Some(1_000_000),
            ..node("table", "table", "Sheet", &["unreached"])
        },
        Node {
            states: vec![State::Enabled],
            actions: vec!["click"],
            ..node("hidden", "push button", "Hidden", &[])
        },
        Node {
            states: vec![State::Visible, State::Enabled, State::Checked],
            actions: vec!["toggle"],
            ..node("check", "check box", "Scrolled away", &["nested"])
        },
        Node {
            role_number: Some(atspi::Role::Button),
            ..node("nested", "", "Nested", &[])
        },
        node("slow", "label", "Slow", &[]),
        node("after", "label", "After", &[]),
        Node {
            children: items.clone(),
            ..node("list", "list", "Items", &[])
        },
        Node {
            actions: vec!["click"],
            ..node("last", "push button", "Last", &[])
        },
        Node {
            uncounted: true,
            ..node("second", "frame", "Second", &["page"])
        },
        Node {
            document: true,
            ..node("page", "document web", "Page", &["link"])
        },
        Node {
            actions: vec!["jump"],
            ..node("link", "link", "Link", &[])
        },
    ];
    for (i, id) in items.iter().enumerate() {
        nodes.push(Node {
            actions: vec!["click"],
            ..node(id, "list item", &format!("Item {i}"), &[])
        });
    }
    nodes
}

/// Start a private bus with the application and its registry, and point the
/// driver's AT-SPI connection at it. `None` when dbus-daemon is missing.
fn start() -> Option<(
    PrivateBus,
    tokio::runtime::Runtime,
    zbus::Connection,
    Arc<App>,
)> {
    // An explicit config: a sandbox (Nix) has no session.conf.
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("bus.conf");
    std::fs::write(
        &config,
        format!(
            "<busconfig><type>session</type>\
             <listen>unix:dir={}</listen><auth>EXTERNAL</auth>\
             <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
             <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy>\
             <limit name=\"max_replies_per_connection\">50000</limit></busconfig>",
            dir.path().display()
        ),
    )
    .unwrap();
    let spawned = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", config.display()))
        .args(["--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .spawn();
    let mut bus = match spawned {
        Ok(daemon) => PrivateBus { daemon, _dir: dir },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping: dbus-daemon is not installed");
            return None;
        }
        Err(error) => panic!("private test bus: {error}"),
    };
    let mut address = String::new();
    std::io::BufReader::new(bus.daemon.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    let address = address.trim().to_owned();
    assert!(!address.is_empty(), "dbus-daemon printed no address");
    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &address);
    for name in ["DISPLAY", "WAYLAND_DISPLAY", "AT_SPI_BUS_ADDRESS"] {
        std::env::remove_var(name);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let app = Arc::new(App::default());
    let service = runtime.block_on(async {
        let service = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .serve_at("/org/a11y/bus", A11yBus(address.clone()))
            .unwrap()
            .build()
            .await
            .unwrap();
        app.bus
            .set(service.unique_name().unwrap().to_string())
            .unwrap();
        let server = service.object_server();
        for (place, node) in (0..).zip(nodes().into_iter().chain(menus())) {
            let path = path(&node.id);
            if !node.actions.is_empty() {
                let action = Action(node.clone(), app.clone());
                server.at(&path, action).await.unwrap();
            }
            if node.value.is_some() {
                let value = Value(node.clone(), app.clone());
                server.at(&path, value).await.unwrap();
            }
            if node.text.is_some() {
                let text = Text(node.clone(), app.clone());
                server.at(&path, text).await.unwrap();
            }
            if node.document {
                let document = Document(node.clone(), app.clone());
                server.at(&path, document).await.unwrap();
            }
            server.at(&path, Component(place)).await.unwrap();
            let accessible = Accessible(node, app.clone());
            server.at(&path, accessible).await.unwrap();
        }
        for name in ["org.a11y.Bus", "org.a11y.atspi.Registry"] {
            service.request_name(name).await.unwrap();
        }
        service
    });
    Some((bus, runtime, service, app))
}

fn walk(
    app: &App,
    fault: Fault,
    query: Option<&str>,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
    timeout: Duration,
) -> (AtspiTreeResult, Duration) {
    app.log.lock().unwrap().clear();
    *app.fault.lock().unwrap() = Some(fault);
    let started = Instant::now();
    let tree = walk_tree_bounded_within(
        std::process::id(),
        0,
        query,
        max_elements,
        max_depth,
        timeout,
    );
    let elapsed = started.elapsed();
    *app.fault.lock().unwrap() = None;
    *app.silent_until.lock().unwrap() = None;
    *app.busy_until.lock().unwrap() = None;
    (tree, elapsed)
}

const BEFORE_SLOW: &str = "\
- frame = \"Main\"
    - [0] menu \"File\" [actions=[click]] (closed menu, 2 items; click it to open)
    - label = \"Amount\"
    - [1] spin button \"Amount\" value=\"5.0\" [actions=[]]
    - [2] text \"Note\" value=\"typed\" [actions=[]]
    - [3] push button \"Save\" (description \"Stores it\") [actions=[click,,show menu]]
    - table = \"Sheet\"
    - [4] check box \"Scrolled away\" [actions=[toggle]]
      - [5] button \"Nested\" [actions=[]]
";

fn expected(slow: bool) -> String {
    let mut tree = BEFORE_SLOW.to_owned();
    if slow {
        tree.push_str("    - label = \"Slow\"\n");
    }
    tree.push_str("    - label = \"After\"\n  - list = \"Items\"\n");
    for i in 0..LIST_ITEMS {
        let index = 6 + i;
        tree.push_str(&format!(
            "    - [{index}] list item \"Item {i}\" [actions=[click]]\n"
        ));
    }
    let last = 6 + LIST_ITEMS;
    let link = last + 1;
    tree.push_str(&format!(
        "  - [{last}] push button \"Last\" [actions=[click]]\n\
         - frame = \"Second\"\n  - document web = \"Page\"\n\
         \x20   - [{link}] link \"Link\" [actions=[jump]]\n"
    ));
    tree
}

/// The tree at `max_depth` 1. The unnamed panel spends no depth.
const SHALLOW: &str = "\
- frame = \"Main\"
    - label = \"Amount\"
    - [0] spin button \"Amount\" value=\"5.0\" [actions=[]]
    - [1] text \"Note\" value=\"typed\" [actions=[]]
    - [2] push button \"Save\" (description \"Stores it\") [actions=[click,,show menu]]
    - table = \"Sheet\"
    - [3] check box \"Scrolled away\" [actions=[toggle]]
    - label = \"Slow\"
    - label = \"After\"
  - list = \"Items\"
  - [4] push button \"Last\" [actions=[click]]
- frame = \"Second\"
  - document web = \"Page\"
";

/// How often one read of window `xid` of `pid`, which has no tree, looks for
/// one.
fn tries(app: &App, pid: u32, xid: u64) -> usize {
    app.log.lock().unwrap().clear();
    let tree = walk_tree_bounded_within(pid, xid, None, None, None, Duration::from_secs(5));
    assert!(tree.nodes.is_empty(), "{}", tree.tree_markdown);
    let asked = app.asked("GetChildren");
    asked.iter().filter(|id| *id == "root").count()
}

/// One test: the driver's AT-SPI connection is set up once per process.
#[test]
fn a_walk_returns_the_tree_in_order_and_asks_only_what_it_may() {
    let Some((_bus, _runtime, _service, app)) = start() else {
        return;
    };
    let long = Duration::from_secs(10);
    let begin = Instant::now();

    // An application that is not on the bus may still be starting, so a read
    // of it tries four times. A young one always does.
    let mut young = Command::new("sleep").arg("60").spawn().unwrap();
    for _ in 0..2 {
        assert_eq!(tries(&app, young.id(), 0), 4);
        assert_eq!(tries(&app, 1, 0), 4);
    }

    let (tree, _) = walk(&app, Fault::None, None, None, None, long);
    assert_eq!(tree.tree_markdown, expected(true));
    // The sheet was not enumerated, and the result says so.
    assert_eq!(tree.truncation_reason.as_deref(), Some("huge_container"));
    assert!(tree.trusted && tree.bounds_complete);
    // Every index stands for the node its row shows.
    let items: Vec<String> = (0..LIST_ITEMS).map(|i| format!("item{i}")).collect();
    let mut ids = vec!["file", "spin", "note", "save", "check", "nested"];
    ids.extend(items.iter().map(String::as_str));
    ids.extend(["last", "link"]);
    let places: Vec<String> = nodes().into_iter().map(|node| node.id).collect();
    let mut bounds = Vec::new();
    assert_eq!(tree.nodes.len(), ids.len());
    for (index, (node, id)) in tree.nodes.iter().zip(&ids).enumerate() {
        let object = node.object_ref.as_ref().unwrap();
        assert_eq!(object.path, path(id).as_str());
        assert_eq!(node.element_index, Some(index));
        assert_eq!(node.parent_element_index, (*id == "nested").then_some(4));
        assert_eq!(node.in_web_content, *id == "link");
        let place = places.iter().position(|place| place == id).unwrap() as i32;
        bounds.push((index, 100 + place, 200 + place, 30, 40));
    }
    assert_eq!(tree.bounds, bounds);
    assert_eq!(tree.nodes[4].checked, Some(true));
    let note = tree.nodes[4].description.as_deref().unwrap();
    assert!(note.starts_with("off-screen"), "{note}");

    // GIMP shows a dialog when a tooltip's name is read, a sheet enumerates
    // every cell when its children are, and a defunct node has none.
    for id in ["tip", "tip_label", "unreached"] {
        assert!(!app.asked("Name").contains(&id.to_owned()), "{id}");
    }
    for id in ["tip", "table", "broken"] {
        assert!(!app.asked("GetChildren").contains(&id.to_owned()), "{id}");
    }
    // Entries of a closed menu are looked at, not read.
    assert!(app.asked("GetState").contains(&"open".to_owned()));
    assert!(!app.asked("Name").contains(&"open".to_owned()));

    // A label costs no description and no relations, and only a page its URI.
    for member in ["Description", "GetRelationSet"] {
        assert!(!app.asked(member).contains(&"caption".to_owned()));
    }
    assert_eq!(app.asked("GetAttributeValue"), ["page"]);
    assert_eq!(app.asked("GetText"), ["note"]);

    // A budget ends the tree at the same element, and the walk reads only a
    // few nodes past it.
    let (tree, _) = walk(&app, Fault::None, None, Some(8), None, long);
    assert_eq!(tree.truncation_reason.as_deref(), Some("node_budget"));
    let full = expected(true);
    let end = full.find("    - [8]").unwrap();
    assert_eq!(tree.tree_markdown, full[..end]);
    assert_eq!((tree.nodes_visited, tree.nodes_pending), (17, LIST_ITEMS));
    assert!(app.asked("GetState").len() < 17 + 20);

    let (tree, _) = walk(&app, Fault::None, None, None, Some(1), long);
    assert_eq!(tree.tree_markdown, SHALLOW);

    // A query counts matching rows instead of elements.
    let (tree, _) = walk(&app, Fault::None, Some("Item 3"), Some(4), None, long);
    let rows = tree.tree_markdown.lines();
    let rows: Vec<_> = rows.filter(|row| row.contains("list item")).collect();
    assert_eq!(rows.len(), 4, "{rows:?}");
    for (row, item) in rows.iter().zip([3, 30, 31, 32]) {
        let expected = format!("- [{}] list item \"Item {item}\"", 6 + item);
        assert!(row.contains(&expected), "{row}");
    }

    // One silent node is missing from the tree. Its neighbors are not.
    let (tree, elapsed) = walk(&app, Fault::OneNodeSilent, None, None, None, long);
    assert_eq!(tree.tree_markdown, expected(false));
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");

    // The whole application pauses for longer than one call may take. That
    // costs the one node the walk was waiting for (and its child, for the
    // check box), not the ones it had asked ahead.
    let pause = Fault::AllSilentFor(Duration::from_millis(3300));
    let (tree, elapsed) = walk(&app, pause, None, None, None, long);
    let without_index = |tree: &str| -> Vec<String> {
        let row = |row: &str| match (row.find('['), row.find("] ")) {
            (Some(from), Some(to)) => format!("{}{}", &row[..from], &row[to..]),
            _ => row.to_owned(),
        };
        tree.lines().map(row).collect()
    };
    let mut read = without_index(&tree.tree_markdown);
    let (mut kept, lost): (Vec<_>, Vec<_>) = without_index(&expected(true))
        .into_iter()
        .partition(|row| read.contains(row));
    assert!(lost.len() <= 2, "{lost:?}");
    // Nothing is added, and the rest is in its place.
    assert!(read.len() <= kept.len() + lost.len());
    read.retain(|row| kept.contains(row));
    assert_eq!(read, std::mem::take(&mut kept));
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");

    // It turns busy after a quick start. Every call is answered in the end,
    // so nothing is lost, however many calls wait for their turn.
    let busy = Fault::BusyFor(Duration::from_millis(60), Duration::from_secs(5));
    let (tree, _) = walk(&app, busy, None, None, None, Duration::from_secs(20));
    assert_eq!(tree.tree_markdown, expected(true));
    assert_eq!(tree.truncation_reason.as_deref(), Some("huge_container"));

    assert!(app.asked("GetState").len() < 2 * nodes().len());

    // It stops answering for good: the caller's budget still ends the walk
    // and keeps what it had reached.
    let silent = Fault::AllSilentFor(Duration::from_secs(20));
    let (tree, elapsed) = walk(&app, silent, None, None, None, Duration::from_secs(1));
    assert_eq!(tree.truncation_reason.as_deref(), Some("timeout"));
    // Rows in their place. The node it was silent at may lack an answer.
    let rows: Vec<_> = tree.tree_markdown.lines().collect();
    let full = expected(true);
    let (_, sure) = rows.split_last().unwrap();
    assert!(!sure.is_empty() && rows.len() <= BEFORE_SLOW.lines().count());
    assert!(full.lines().zip(sure).all(|(full, row)| full == *row));
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");

    // Seconds later the tries for an old application still find nothing. From
    // then on a read of it tries once.
    let uptime = std::fs::read_to_string("/proc/uptime").unwrap();
    let uptime: f64 = uptime.split_whitespace().next().unwrap().parse().unwrap();
    let stat = std::fs::read_to_string("/proc/1/stat").unwrap();
    let started = stat.rsplit(')').next().unwrap().split_whitespace().nth(19);
    let started: f64 = started.unwrap().parse().unwrap();
    // Kernel ticks are 1/100 s on every platform this runs on. In a container
    // process 1 can be younger than the 15 s an application may take to start.
    if uptime - started / 100.0 > 60.0 {
        assert_eq!(tries(&app, 1, 0), 4);
        assert_eq!(tries(&app, 1, 0), 1);
    }
    let _ = young.kill();
    let _ = young.wait();

    a_declined_menu_item_is_not_sent_again(&app);
    walks_at_the_same_time_do_not_hold_each_other_up(&app);
    a_tree_that_comes_later_is_seen(&app, begin);
}

/// The item may have run although it declined. It is asked once with its menu
/// closed and once more after the menu was opened.
fn a_declined_menu_item_is_not_sent_again(app: &App) {
    app.log.lock().unwrap().clear();
    let path = ["File".to_owned(), "Open".to_owned()];
    let error = invoke_menu_path(std::process::id(), &path).unwrap_err();
    assert!(error.to_string().contains("rejected"), "{error:#}");
    assert_eq!(app.asked("DoAction"), ["open", "file", "open"]);
}

/// The walks share one connection. A look into a closed menu is awaited while
/// nobody polls the nodes read ahead, so these must not keep the connection.
fn walks_at_the_same_time_do_not_hold_each_other_up(app: &App) {
    app.publish(Published::Menus);
    let read = || {
        let started = Instant::now();
        let long = Duration::from_secs(10);
        let tree = walk_tree_bounded_within(std::process::id(), 0, None, None, None, long);
        (tree.tree_markdown, started.elapsed())
    };
    let (alone, _) = read();
    let closed = alone.matches("closed menu, 2 items").count();
    assert_eq!(closed, MENUS, "{alone}");
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..15 {
                    let (tree, elapsed) = read();
                    assert_eq!(tree, alone);
                    // A call that is held up ends after 3 s.
                    assert!(elapsed < Duration::from_millis(2900), "{elapsed:?}");
                }
            });
        }
    });
    app.publish(Published::Everything);
}

/// Knowing that an application was not registered only spares the waiting for
/// it. Every read still looks, so a tree is in the first read that starts
/// after it was published.
fn a_tree_that_comes_later_is_seen(app: &App, begin: Instant) {
    let this = std::process::id();
    let read = |xid| {
        let started = Instant::now();
        let long = Duration::from_secs(10);
        let tree = walk_tree_bounded_within(this, xid, None, None, None, long);
        (tree.tree_markdown, started.elapsed())
    };
    let past_start = Duration::from_secs(16).saturating_sub(begin.elapsed());
    std::thread::sleep(past_start);

    // Two windows: one of an application that is not registered, known after
    // two reads 5 s apart, and one that is registered and empty. That one may
    // be filled by the next click, so every read waits for it.
    let (unregistered, bare) = (0, 77);
    for expected in [4, 4, 1] {
        app.publish(Published::Nothing);
        assert_eq!(tries(app, this, unregistered), expected);
        app.publish(Published::BareWindow);
        assert_eq!(tries(app, this, bare), 4);
        if expected == 4 {
            std::thread::sleep(Duration::from_millis(5100));
        }
    }
    // Another window of the same process gets every try.
    app.publish(Published::Nothing);
    assert_eq!(tries(app, this, 78), 4);

    // The empty window is filled after a read of it has started.
    app.publish(Published::BareWindow);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            app.publish(Published::Everything);
        });
        let (tree, _) = read(bare);
        assert!(tree.starts_with(BEFORE_SLOW), "{tree}");
    });
    app.publish(Published::Nothing);

    // The longest delay: a tree published during a read that no longer waits
    // is in the next read. Before, that read waited up to 450 ms for it.
    std::thread::scope(|scope| {
        let published = scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            app.publish(Published::Everything);
        });
        let (tree, elapsed) = read(unregistered);
        assert!(!tree.contains("Main"), "{tree}");
        assert!(elapsed < Duration::from_millis(150), "{elapsed:?}");
        published.join().unwrap();
    });
    for xid in [unregistered, bare] {
        let (tree, _) = read(xid);
        assert!(tree.starts_with(BEFORE_SLOW), "{tree}");
    }
    // And with it the window is a normal one again.
    app.publish(Published::Nothing);
    assert_eq!(tries(app, this, unregistered), 4);
    app.publish(Published::BareWindow);
    assert_eq!(tries(app, this, bare), 4);
}
