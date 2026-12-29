//! End-to-end tests for the desktop UI, driving the real Dioxus Native (`DioxusDocument` +
//! `blitz-dom`) tree and `terabox_core::ops::Ops` against a local `wiremock::MockServer`.
//!
//! No window server, GPU, keyring, network, or real user config is touched, so the whole suite
//! runs under plain `cargo test --workspace`, inside the Nix build sandbox, and in headless CI.

use std::any::Any;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant, SystemTime};

use blitz_dom::{BaseDocument, Document};
use blitz_traits::events::{
    BlitzKeyEvent, BlitzPointerEvent, BlitzPointerId, KeyState, MouseEventButton,
    MouseEventButtons, Point, PointerCoords, PointerDetails, UiEvent,
};
use blitz_traits::shell::{ColorScheme, Viewport};
use dioxus_native::prelude::dioxus_html::PlatformEventData;
use dioxus_native::prelude::dioxus_vdom::{ElementId, ScopeId, VirtualDom};
use dioxus_native::prelude::document::NoOpDocument;
use dioxus_native::prelude::keyboard_types::{Code, Key, Location, Modifiers, NamedKey};
use dioxus_native::prelude::*;
use dioxus_native::{
    DioxusDocument, DocumentConfig, NodeId, synthetic_click_event, synthetic_form_event,
};
use serde_json::json;
use terabox_core::config::{Config, Paths};
use terabox_core::ops::Ops;
use terabox_core::progress::Event as ProgressEvent;
use terabox_core::secrets::{SecretStore, StoredSession};
use terabox_core::wire::endpoints::Endpoints;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::state::{App, OpKind, RunSummary};
use crate::{
    AppShell, RetrySlot, TestBoot, handle_escape, handle_mouse_back, handle_mouse_forward, prefs,
    use_app_state,
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
static NO_KEYRING: Once = Once::new();

fn sandbox_paths(tag: &str) -> (PathBuf, Paths) {
    NO_KEYRING.call_once(|| unsafe { std::env::set_var("TERABOX_NO_KEYRING", "1") });
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("terabox-ui-e2e-{tag}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let paths = Paths {
        config_dir: root.join("config"),
        state_dir: root.join("state"),
        challenges_dir: root.join("state/challenges"),
        session_file: root.join("config/session.json"),
        config_file: root.join("config/config.toml"),
        defaults_file: root.join("config/defaults.toml"),
        system_config_file: root.join("system.toml"),
        no_keyring: true,
    };
    paths.create_all().expect("create sandbox paths");
    (root, paths)
}

fn seed_profiles(paths: &Paths, profiles: &[(&str, &str)], active: Option<&str>) {
    let mut config = Config::default();
    for (name, email) in profiles {
        config.upsert(name, email);
    }
    if let Some(name) = active {
        config.set_active(name);
    }
    config.save(paths).expect("save registry");
}

fn seed_session(paths: &Paths, email: &str) {
    SecretStore::File(paths.session_file.clone())
        .save_session(&StoredSession {
            email: email.to_string(),
            cookies: BTreeMap::from([("ndus".to_string(), format!("TOKEN-{email}"))]),
            saved_at: 1_700_000_000,
        })
        .expect("seed session");
}

async fn ops_at(paths: Paths, host: &str) -> Arc<Ops> {
    let ops = Ops::with_endpoints(
        paths,
        Endpoints {
            host: host.parse().expect("mock url"),
        },
        None,
    )
    .await
    .expect("ops");
    // Keep cache memory-only so tests stay isolated from any keyring/disk state.
    ops.cache().set_enabled(false);
    Arc::new(ops)
}

fn test_app() -> Element {
    let boot = consume_context::<TestBoot>();
    let mut app = use_app_state(boot.args.clone(), false);
    use_hook(|| {
        if let Some(ref ops) = boot.ops {
            ops.cache().set_enabled(false);
            app.cache.set(Some(ops.cache()));
            app.boot_error.set(None);
            app.ops.set(Some(Arc::clone(ops)));
            app.refresh_account();
        } else if let Some(ref err) = boot.boot_error {
            app.boot_error.set(Some(err.clone()));
        }
        if let Some(ref cb) = boot.on_init {
            cb(app.clone());
        }
    });
    rsx! { AppShell { include_fonts: false } }
}

struct Harness {
    doc: DioxusDocument,
    app: Rc<RefCell<Option<App>>>,
    root: PathBuf,
    prefs_file: PathBuf,
    retry_slot: RetrySlot,
}

impl Drop for Harness {
    fn drop(&mut self) {
        prefs::set_test_path(None);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Harness {
    fn new(
        root: PathBuf,
        ops: Option<Arc<Ops>>,
        boot_error: Option<String>,
        args: Vec<String>,
    ) -> Self {
        let prefs_file = root.join("config/ui.toml");
        prefs::set_test_path(Some(prefs_file.clone()));

        let app_cell: Rc<RefCell<Option<App>>> = Rc::new(RefCell::new(None));
        let app_cb = Rc::clone(&app_cell);
        let retry_slot: RetrySlot = Arc::new(Mutex::new(None));

        let boot = TestBoot {
            ops,
            boot_error,
            args,
            retry_ops: Arc::clone(&retry_slot),
            on_init: Some(Rc::new(move |a| {
                *app_cb.borrow_mut() = Some(a);
            })),
        };

        let vdom = VirtualDom::new(test_app);
        vdom.provide_root_context(Rc::new(NoOpDocument) as Rc<dyn document::Document>);
        vdom.provide_root_context(boot);

        let mut doc = DioxusDocument::new(
            vdom,
            DocumentConfig {
                viewport: Some(Viewport::new(1280, 820, 1.0, ColorScheme::Dark)),
                ..Default::default()
            },
        );
        doc.initial_build();
        doc.inner_mut().resolve(0.0);

        Self {
            doc,
            app: app_cell,
            root,
            prefs_file,
            retry_slot,
        }
    }

    fn with_ops(root: PathBuf, ops: Arc<Ops>) -> Self {
        Self::new(root, Some(ops), None, Vec::new())
    }

    fn app(&self) -> App {
        self.app.borrow().clone().expect("app initialized")
    }

    fn pump(&mut self) {
        for _ in 0..32 {
            if !self.doc.poll(None) {
                break;
            }
        }
        self.doc.inner_mut().resolve(0.0);
    }

    async fn settle(&mut self) {
        for _ in 0..6 {
            self.pump();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        self.pump();
    }

    async fn wait_for<F>(&mut self, desc: &str, mut pred: F)
    where
        F: FnMut(&Self) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.pump();
            if pred(self) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for: {desc}\n--- DOM text ---\n{}",
                self.text()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_text(&mut self, needle: &str) {
        let owned = needle.to_string();
        self.wait_for(&format!("text containing {owned:?}"), |h| {
            h.text().contains(&owned)
        })
        .await;
    }

    async fn wait_no_text(&mut self, needle: &str) {
        let owned = needle.to_string();
        self.wait_for(&format!("text NOT containing {owned:?}"), |h| {
            !h.text().contains(&owned)
        })
        .await;
    }

    fn text(&self) -> String {
        let inner = self.doc.inner();
        // Query `.app` or `.boot` instead of `#main` so the sibling `<style>` block is excluded.
        let root = inner
            .query_selector(".app")
            .ok()
            .flatten()
            .or_else(|| inner.query_selector(".boot").ok().flatten());
        root.and_then(|id| inner.get_node(id))
            .map(|n| normalize_ws(&n.text_content()))
            .unwrap_or_default()
    }

    fn query_all(&self, selector: &str) -> Vec<NodeId> {
        self.doc
            .inner()
            .query_selector_all(selector)
            .unwrap_or_else(|e| panic!("invalid selector {selector:?}: {e:?}"))
            .into_iter()
            .collect()
    }

    fn query(&self, selector: &str) -> Option<NodeId> {
        self.doc
            .inner()
            .query_selector(selector)
            .unwrap_or_else(|e| panic!("invalid selector {selector:?}: {e:?}"))
    }

    fn node_text(&self, id: NodeId) -> String {
        self.doc
            .inner()
            .get_node(id)
            .map(|n| normalize_ws(&n.text_content()))
            .unwrap_or_default()
    }

    fn has_attr(&self, id: NodeId, name: &str) -> bool {
        self.doc
            .inner()
            .get_node(id)
            .and_then(|n| n.element_data())
            .is_some_and(|el| el.attrs.iter().any(|a| *a.name.local == *name))
    }

    fn attr(&self, id: NodeId, name: &str) -> Option<String> {
        self.doc
            .inner()
            .get_node(id)
            .and_then(|n| n.element_data())
            .and_then(|el| el.attrs.iter().find(|a| *a.name.local == *name))
            .map(|a| a.value.clone())
    }

    fn find_button(&self, label: &str) -> NodeId {
        let mut seen = Vec::new();
        for id in self.query_all("button") {
            let t = self.node_text(id);
            if t == label || t.contains(label) {
                return id;
            }
            seen.push(t);
        }
        panic!("button {label:?} not found; visible buttons: {seen:?}");
    }

    fn find_button_in(&self, container_selector: &str, label: &str) -> NodeId {
        let container = self
            .query(container_selector)
            .unwrap_or_else(|| panic!("container {container_selector:?} not found"));
        let buttons: Vec<NodeId> = self
            .doc
            .inner()
            .query_selector_all_in(container, "button")
            .expect("selector")
            .into_iter()
            .collect();
        let mut seen = Vec::new();
        for id in buttons {
            let t = self.node_text(id);
            if t == label || t.contains(label) {
                return id;
            }
            seen.push(t);
        }
        panic!("button {label:?} not found in {container_selector:?}; visible: {seen:?}");
    }

    fn find_input_by_placeholder(&self, placeholder_part: &str) -> NodeId {
        let mut seen = Vec::new();
        for id in self.query_all("input") {
            let ph = self.attr(id, "placeholder").unwrap_or_default();
            if ph.contains(placeholder_part) {
                return id;
            }
            seen.push(ph);
        }
        panic!(
            "input with placeholder containing {placeholder_part:?} not found; visible: {seen:?}"
        );
    }

    /// Click a node at its resolved layout center via real Blitz `PointerDown`/`PointerUp`
    /// events so hit-testing and event bubbling run end-to-end.
    fn click(&mut self, id: NodeId) {
        self.pump();
        let (x, y) = {
            let inner = self.doc.inner();
            let node = inner.get_node(id).expect("click target exists");
            let size = node.final_layout().size;
            let pos = node.absolute_position(size.width * 0.5, size.height * 0.5);
            (pos.x, pos.y)
        };
        let down = pointer_event(x, y, MouseEventButton::Main, MouseEventButtons::Primary);
        let up = pointer_event(x, y, MouseEventButton::Main, MouseEventButtons::None);
        self.doc.handle_ui_event(UiEvent::PointerDown(down));
        self.doc.handle_ui_event(UiEvent::PointerUp(up));
        self.pump();
    }

    fn click_button(&mut self, label: &str) {
        let id = self.find_button(label);
        self.click(id);
    }

    fn click_nav(&mut self, label: &str) {
        let mut seen = Vec::new();
        let target = self
            .query_all("button.nav-item")
            .into_iter()
            .find(|&id| {
                let t = self.node_text(id);
                let matched = t.starts_with(label);
                seen.push(t);
                matched
            })
            .unwrap_or_else(|| panic!("nav button {label:?} not found; visible: {seen:?}"));
        self.click(target);
    }

    fn dblclick(&mut self, id: NodeId) {
        self.pump();
        let (elem_id, data) = {
            let inner = self.doc.inner();
            let elem_id = dioxus_id_of(&inner, id).expect("dioxus id for dblclick");
            let node = inner.get_node(id).expect("node exists");
            let data = synthetic_click_event(node, Modifiers::empty());
            (elem_id, data)
        };
        let event = dioxus_native::prelude::dioxus_vdom::Event::new(
            Rc::new(PlatformEventData::new(data)) as Rc<dyn Any>,
            true,
        );
        self.doc
            .vdom
            .runtime()
            .handle_event("dblclick", event, elem_id);
        self.pump();
    }

    fn set_input(&mut self, id: NodeId, value: &str) {
        self.pump();
        let elem_id = {
            let inner = self.doc.inner();
            dioxus_id_of(&inner, id).expect("dioxus id for input")
        };
        let data = synthetic_form_event(value, vec![]);
        let event = dioxus_native::prelude::dioxus_vdom::Event::new(
            Rc::new(PlatformEventData::new(data)) as Rc<dyn Any>,
            true,
        );
        self.doc
            .vdom
            .runtime()
            .handle_event("input", event, elem_id);
        self.pump();
    }

    fn press_enter(&mut self, id: NodeId) {
        self.click(id);
        let key_evt = BlitzKeyEvent {
            key: Key::Named(NamedKey::Enter),
            code: Code::Enter,
            modifiers: Modifiers::empty(),
            location: Location::Standard,
            is_auto_repeating: false,
            is_composing: false,
            state: KeyState::Pressed,
            text: None,
        };
        self.doc.handle_ui_event(UiEvent::KeyDown(key_evt));
        self.pump();
    }

    fn in_app_scope<F: FnOnce(&mut App)>(&mut self, f: F) {
        let mut app = self.app();
        self.doc.vdom.in_scope(ScopeId::APP, || f(&mut app));
        self.pump();
    }
}

fn pointer_event(
    x: f32,
    y: f32,
    button: MouseEventButton,
    buttons: MouseEventButtons,
) -> BlitzPointerEvent {
    BlitzPointerEvent {
        id: BlitzPointerId::mouse(),
        is_primary: true,
        coords: PointerCoords {
            page_x: x,
            page_y: y,
            screen_x: x,
            screen_y: y,
            client_x: x,
            client_y: y,
        },
        button,
        buttons,
        mods: Modifiers::empty(),
        details: PointerDetails::default(),
        element: Point::default(),
        active_pointers: Default::default(),
    }
}

fn dioxus_id_of(doc: &BaseDocument, mut node_id: NodeId) -> Option<ElementId> {
    loop {
        let node = doc.get_node(node_id)?;
        if let Some(el) = node.element_data()
            && let Some(attr) = el.attrs.iter().find(|a| *a.name.local == *"data-dioxus-id")
            && let Ok(raw) = attr.value.parse::<usize>()
        {
            return Some(ElementId::from_raw(raw));
        }
        node_id = node.parent?;
    }
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn mount_account_mocks(server: &MockServer, is_vip: u8, used: u64, total: u64) {
    Mock::given(method("GET"))
        .and(path("/rest/2.0/membership/proxy/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "error_code": 0,
            "data": {"member_info": {"is_vip": is_vip, "vip_level": if is_vip > 0 { 2 } else { 0 }}}
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/quota"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errno": 0,
            "used": used,
            "total": total
        })))
        .mount(server)
        .await;
}

async fn mount_drive_list(server: &MockServer, dir: &str, list: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .and(query_param("dir", dir))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errno": 0,
            "list": list
        })))
        .mount(server)
        .await;
}

async fn mount_share_read(server: &MockServer, title: &str, list: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/api/shorturlinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errno": 0,
            "title": title,
            "fcount": list.as_array().map_or(0, Vec::len)
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/share/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errno": 0,
            "list": list
        })))
        .mount(server)
        .await;
}

// ---------------------------------------------------------------------------
// End-to-end scenarios
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn boots_into_rail_and_navigates_all_six_views() {
    let server = MockServer::start().await;
    let (root, paths) = sandbox_paths("nav");
    let ops = ops_at(paths, &server.uri()).await;
    let mut h = Harness::with_ops(root, ops);

    h.wait_text("Tera RS").await;
    h.wait_text("Not signed in").await;

    for (nav, heading) in [
        ("Trash", "Trash"),
        ("Shares", "Shares"),
        ("Transfers", "Transfers"),
        ("Accounts", "Accounts"),
        ("Settings", "Settings"),
    ] {
        h.click_nav(nav);
        h.wait_text(heading).await;
        let title_id = h.query(".view-title").expect("view-title present");
        assert!(
            h.node_text(title_id).contains(heading),
            "expected view-title to contain {heading:?}, got {:?}",
            h.node_text(title_id)
        );
    }

    // Drive uses a root breadcrumb ("My drive") instead of `.view-title`.
    h.click_nav("Drive");
    h.wait_text("My drive").await;
}

#[tokio::test(flavor = "current_thread")]
async fn boot_error_renders_fatal_screen_and_retry_recovers() {
    let server = MockServer::start().await;
    let (root, paths) = sandbox_paths("boot-err");
    let ops = ops_at(paths, &server.uri()).await;

    let mut h = Harness::new(
        root,
        None,
        Some("config directory unreadable".to_string()),
        Vec::new(),
    );
    h.wait_text("The client could not start: config directory unreadable")
        .await;

    *h.retry_slot.lock().expect("retry") = Some(Ok(ops));
    h.click_button("Retry");

    h.wait_text("Not signed in").await;
    assert!(h.query(".rail").is_some(), "rail should mount after retry");
}

#[tokio::test(flavor = "current_thread")]
async fn drive_lists_filters_and_navigates_folders_with_history() {
    let server = MockServer::start().await;
    mount_account_mocks(&server, 0, 1024, 10_240).await;
    mount_drive_list(
        &server,
        "/",
        json!([
            {"fs_id": 1, "server_filename": "docs", "path": "/docs", "isdir": 1, "size": 0, "server_mtime": 1700000000},
            {"fs_id": 2, "server_filename": "report.pdf", "path": "/report.pdf", "isdir": 0, "size": 2048, "server_mtime": 1700000100},
            {"fs_id": 3, "server_filename": "notes.txt", "path": "/notes.txt", "isdir": 0, "size": 512, "server_mtime": 1700000200}
        ]),
    )
    .await;
    mount_drive_list(
        &server,
        "/docs",
        json!([
            {"fs_id": 4, "server_filename": "inner.txt", "path": "/docs/inner.txt", "isdir": 0, "size": 64, "server_mtime": 1700000300}
        ]),
    )
    .await;

    let (root, paths) = sandbox_paths("drive");
    seed_profiles(&paths, &[("work", "me@work.com")], Some("work"));
    seed_session(&paths, "me@work.com");
    let ops = ops_at(paths, &server.uri()).await;
    let mut h = Harness::with_ops(root, ops);

    h.wait_text("report.pdf").await;
    assert!(h.text().contains("docs"));
    assert!(h.text().contains("notes.txt"));

    // Local filter narrows visible rows instantly without touching the server.
    let filter = h.find_input_by_placeholder("Filter this folder");
    h.set_input(filter, "report");
    h.wait_no_text("notes.txt").await;
    assert!(h.text().contains("report.pdf"));

    h.set_input(filter, "");
    h.wait_text("notes.txt").await;

    // Double-click `docs` row to descend into `/docs`.
    let docs_cell = h
        .query_all(".row .c-name")
        .into_iter()
        .find(|&id| h.node_text(id).contains("docs"))
        .expect("docs row");
    h.dblclick(docs_cell);
    h.wait_text("inner.txt").await;
    h.wait_no_text("report.pdf").await;

    // Mouse Back/Forward navigate Drive folder history.
    h.in_app_scope(handle_mouse_back);
    h.wait_text("report.pdf").await;

    h.in_app_scope(handle_mouse_forward);
    h.wait_text("inner.txt").await;
}

#[tokio::test(flavor = "current_thread")]
async fn drive_new_folder_modal_creates_folder_and_escape_closes() {
    let server = MockServer::start().await;
    mount_account_mocks(&server, 0, 0, 10_000).await;
    mount_drive_list(&server, "/", json!([])).await;
    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"errno": 0, "info": []})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .and(query_param("dir", "/Projects"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"errno": -9})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/create"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"errno": 0})))
        .expect(1)
        .mount(&server)
        .await;

    let (root, paths) = sandbox_paths("mkdir");
    seed_profiles(&paths, &[("work", "me@work.com")], Some("work"));
    seed_session(&paths, "me@work.com");
    let ops = ops_at(paths, &server.uri()).await;
    let mut h = Harness::with_ops(root, ops);

    h.wait_text("New folder").await;
    h.click_button("New folder");
    h.wait_text("Folder name").await;

    // Create button is disabled while the name is blank.
    let create_btn = h.find_button_in(".modal", "Create");
    assert!(h.has_attr(create_btn, "disabled"));

    // Escape closes the open modal.
    h.in_app_scope(handle_escape);
    h.wait_no_text("Folder name").await;

    // Reopen, fill in a folder name, and submit.
    h.click_button("New folder");
    h.wait_text("Folder name").await;
    let name_input = h.find_input_by_placeholder("does not already hold");
    h.set_input(name_input, "Projects");
    let create_btn = h.find_button_in(".modal", "Create");
    assert!(!h.has_attr(create_btn, "disabled"));
    h.click(create_btn);

    h.wait_text("Folder created").await;
    h.wait_no_text("Folder name").await;
}

#[tokio::test(flavor = "current_thread")]
async fn trash_lists_selects_and_restores_item_and_opens_empty_modal() {
    let server = MockServer::start().await;
    mount_account_mocks(&server, 0, 0, 10_000).await;
    mount_drive_list(&server, "/", json!([])).await;
    Mock::given(method("GET"))
        .and(path("/api/recycle/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errno": 0,
            "total": 1,
            "list": [{
                "fs_id": 42,
                "server_filename": "old.txt",
                "path": "/old.txt",
                "isdir": 0,
                "size": 128,
                "leftTime": 28,
                "server_mtime": 1700000000
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/recycle/restore"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"errno": 0, "taskid": 1})))
        .expect(1)
        .mount(&server)
        .await;

    let (root, paths) = sandbox_paths("trash");
    seed_profiles(&paths, &[("work", "me@work.com")], Some("work"));
    seed_session(&paths, "me@work.com");
    let ops = ops_at(paths, &server.uri()).await;
    let mut h = Harness::with_ops(root, ops);

    h.wait_text("Drive").await;
    h.click_nav("Trash");
    h.wait_text("old.txt").await;

    // Empty trash opens confirmation modal and Cancel dismisses it.
    h.click_button("Empty trash");
    h.wait_for("empty trash modal", |h| h.query(".modal").is_some())
        .await;
    let cancel = h.find_button_in(".modal", "Cancel");
    h.click(cancel);
    h.wait_for("modal closed", |h| h.query(".modal").is_none())
        .await;

    // Select all and restore the trashed file.
    h.click_button("Select all");
    h.wait_text("1 selected").await;
    h.click_button("Restore");
    h.wait_text("Restored").await;
}

#[tokio::test(flavor = "current_thread")]
async fn share_opens_public_link_and_lists_my_shares() {
    let server = MockServer::start().await;
    mount_account_mocks(&server, 0, 0, 10_000).await;
    mount_drive_list(&server, "/", json!([])).await;
    mount_share_read(
        &server,
        "Vacation Pack",
        json!([
            {"fs_id": 1, "server_filename": "beach.jpg", "path": "/beach.jpg", "size": 4096, "isdir": 0}
        ]),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/share/teratransfer/sharelist"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errno": 0,
            "data": {
                "Page": 1,
                "Total": 1,
                "share_list": [{
                    "share_id": 999,
                    "name": "my-release-pack",
                    "surl": "https://1024terabox.com/s/1abc",
                    "passwd": "",
                    "ctime": 1700000000,
                    "expired_day": 0,
                    "expired_type": -1,
                    "file_cnt": 2,
                    "size": 512,
                    "status": 0,
                    "is_pay_link": false
                }]
            }
        })))
        .mount(&server)
        .await;

    let (root, paths) = sandbox_paths("share");
    seed_profiles(&paths, &[("work", "me@work.com")], Some("work"));
    seed_session(&paths, "me@work.com");
    let ops = ops_at(paths, &server.uri()).await;
    let mut h = Harness::with_ops(root, ops);

    h.wait_text("Drive").await;
    h.click_nav("Shares");
    let link_input = h.find_input_by_placeholder("terabox.com/s/");
    h.set_input(link_input, "https://1024terabox.com/s/1AbCdEf");
    h.press_enter(link_input);

    h.wait_text("beach.jpg").await;

    h.click_button("My shares");
    h.wait_text("my-release-pack").await;
}

#[tokio::test(flavor = "current_thread")]
async fn launch_deep_link_opens_share_and_invalid_link_shows_error_toast() {
    let server = MockServer::start().await;
    mount_share_read(
        &server,
        "Deep Pack",
        json!([
            {"fs_id": 7, "server_filename": "deep.bin", "path": "/deep.bin", "size": 100, "isdir": 0}
        ]),
    )
    .await;

    let (root, paths) = sandbox_paths("deeplink-ok");
    let ops = ops_at(paths, &server.uri()).await;
    let mut h = Harness::new(
        root,
        Some(ops),
        None,
        vec!["terabox://share/s/1AbCdEf".to_string()],
    );
    h.wait_text("deep.bin").await;
    drop(h);

    let (root2, paths2) = sandbox_paths("deeplink-bad");
    let ops2 = ops_at(paths2, &server.uri()).await;
    let mut h2 = Harness::new(root2, Some(ops2), None, vec!["terabox://bogus".to_string()]);
    h2.wait_for("error toast", |h| h.query(".toast.error").is_some())
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn accounts_displays_profiles_and_switches_active_profile() {
    let server = MockServer::start().await;
    mount_account_mocks(&server, 1, 512, 2048).await;
    mount_drive_list(&server, "/", json!([])).await;

    let (root, paths) = sandbox_paths("accounts");
    seed_profiles(
        &paths,
        &[("work", "me@work.com"), ("media", "me@media.com")],
        Some("work"),
    );
    seed_session(&paths, "me@work.com");
    let ops = ops_at(paths, &server.uri()).await;
    let mut h = Harness::with_ops(root, ops);

    h.wait_text("work").await;
    h.click_nav("Accounts");
    h.wait_text("media").await;

    h.click_button("Use");
    h.wait_text("Switched").await;
    h.wait_text("active account is now media").await;
}

#[tokio::test(flavor = "current_thread")]
async fn settings_persists_download_dir_and_resets() {
    let server = MockServer::start().await;
    let (root, paths) = sandbox_paths("settings");
    let ops = ops_at(paths, &server.uri()).await;
    let mut h = Harness::with_ops(root, ops);

    h.wait_text("Drive").await;
    h.click_nav("Settings");
    h.wait_text("Default download location").await;

    let input = h.find_input_by_placeholder("System default download folder");
    h.set_input(input, "/tmp/terabox-custom-downloads");
    h.click_button("Save");
    h.wait_text("Default download location updated").await;

    let saved = std::fs::read_to_string(&h.prefs_file).expect("ui.toml written");
    assert!(
        saved.contains("download_dir = \"/tmp/terabox-custom-downloads\""),
        "unexpected ui.toml: {saved}"
    );

    // First Reset button in Settings belongs to the download location row.
    h.click_button("Reset");
    h.settle().await;
    let reset = std::fs::read_to_string(&h.prefs_file).expect("ui.toml updated");
    assert!(
        !reset.contains("terabox-custom-downloads"),
        "expected download_dir cleared, got: {reset}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn transfers_renders_live_progress_dock_and_finishes_into_history() {
    let server = MockServer::start().await;
    let (root, paths) = sandbox_paths("transfers");
    let ops = ops_at(paths, &server.uri()).await;
    let mut h = Harness::with_ops(root, ops);

    h.wait_text("Drive").await;

    let (op_id, reporter) = {
        let app = h.app();
        h.doc.vdom.in_scope(ScopeId::APP, || {
            app.start_op("get /demo.bin", OpKind::Pull, 4, false)
        })
    };
    h.pump();

    reporter(ProgressEvent::Planned {
        files: 1,
        bytes: 1000,
    });
    reporter(ProgressEvent::Started {
        id: 1,
        path: "/demo.bin".to_string(),
        size: Some(1000),
        resumed_from: 0,
    });
    reporter(ProgressEvent::Chunk { id: 1, bytes: 500 });

    h.wait_text("1 transferring").await;
    h.click_nav("Transfers");
    h.wait_text("demo.bin").await;

    reporter(ProgressEvent::Chunk { id: 1, bytes: 500 });
    reporter(ProgressEvent::Done);
    h.settle().await;

    h.in_app_scope(|app| {
        app.finish_op(
            op_id,
            RunSummary {
                id: op_id,
                title: "Downloaded demo.bin".to_string(),
                ok: true,
                files: 1,
                bytes: 1000,
                failures: Vec::new(),
                at: SystemTime::now(),
                detail: "1 file · 1000 B".to_string(),
                local_dest: None,
                thumb_paths: Vec::new(),
                done_files: Vec::new(),
                retry: None,
            },
        );
    });
    h.wait_no_text("1 transferring").await;
    h.wait_text("Downloaded demo.bin").await;
}

#[tokio::test(flavor = "current_thread")]
async fn signed_out_account_chip_opens_accounts() {
    let server = MockServer::start().await;
    let (root, paths) = sandbox_paths("signed-out");
    let ops = ops_at(paths, &server.uri()).await;
    let mut h = Harness::with_ops(root, ops);

    h.wait_text("Not signed in").await;
    let chip = h.query("button.account-chip").expect("account chip");
    h.click(chip);
    h.wait_for("Accounts view", |h| {
        h.query(".view-title")
            .is_some_and(|id| h.node_text(id).contains("Accounts"))
    })
    .await;
}
