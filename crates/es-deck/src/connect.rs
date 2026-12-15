//! Connection settings, shown in a dialog: the saved connections on the left, the selected one on the
//! right. The saved list holds no secrets; the secret goes to the OS keychain and is read back from
//! there on later connects.

use std::path::PathBuf;
use std::sync::Arc;

use es_client::connection::{self, AuthKind, Connection, Keychain, Secrets};
use es_client::{Client, ClusterMeta};
use es_dsl_core::Version;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{AlertDialog, DialogId};
use gpui_kit::component::form::field;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, EventEmitter, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Window, div, rems,
};
use rust_i18n::t;

/// A cluster that answered `GET /`; the owner starts completion against it.
pub struct Connected {
    pub client: Arc<Client>,
    pub version: Version,
    pub meta: ClusterMeta,
    pub name: String,
    /// Who the connection talks to and as whom; no secret.
    pub identity: es_client::Identity,
}

impl EventEmitter<Connected> for ConnectPanel {}

/// Emitted when a saved secret could not be read from the keychain. The owner shows the
/// connection dialog, where typing the secret is the way past it.
pub struct NeedsSecret;

impl EventEmitter<NeedsSecret> for ConnectPanel {}

/// Why an action on the form failed. A keychain failure keeps the person in the form with the
/// secret field, since typing the secret is how to get past it; everything else is a toast.
enum Failure {
    Keychain(es_client::Error),
    /// Already worded for the person.
    Message(String),
}

impl Failure {
    fn from_client(e: es_client::Error) -> Self {
        match e {
            es_client::Error::Keychain(_) => Self::Keychain(e),
            e => Self::Message(e.to_string()),
        }
    }
}

/// The notification id of a connection-form failure. One per window: a later failure replaces
/// the last toast instead of stacking another.
struct ConnectFailure;

const AUTH: [AuthKind; 4] = [
    AuthKind::None,
    AuthKind::Basic,
    AuthKind::ApiKey,
    AuthKind::Bearer,
];

/// The visible name of an authentication kind, as the radio group shows it.
fn auth_label(kind: AuthKind) -> String {
    match kind {
        AuthKind::None => t!("app.connect.auth_none").to_string(),
        AuthKind::Basic => t!("app.connect.auth_basic").to_string(),
        AuthKind::ApiKey => t!("app.connect.auth_api_key").to_string(),
        AuthKind::Bearer => t!("app.connect.auth_bearer").to_string(),
    }
}

/// Per-field validation messages shown under the form fields. A message stays until the field is
/// edited, so it never describes a value that has already changed.
#[derive(Default)]
struct FormErrors {
    name: Option<SharedString>,
    url: Option<SharedString>,
    timeout: Option<SharedString>,
}

/// Why a URL cannot be connected to, as a message key, or `None` when it looks usable. Only the
/// scheme is checked here; the client still rejects anything else it cannot parse.
fn url_problem(url: &str) -> Option<&'static str> {
    if url.is_empty() {
        Some("app.connect.url_required")
    } else if !(url.starts_with("http://") || url.starts_with("https://")) {
        Some("app.connect.url_invalid")
    } else {
        None
    }
}

/// Why a timeout cannot be used, as a message key. An empty field means the client's default.
fn timeout_problem(text: &str) -> Option<&'static str> {
    if text.is_empty() || text.parse::<u64>().is_ok_and(|secs| secs > 0) {
        None
    } else {
        Some("app.connect.timeout_invalid")
    }
}

pub struct ConnectPanel {
    path: PathBuf,
    name: Entity<InputState>,
    url: Entity<InputState>,
    user: Entity<InputState>,
    secret: Entity<InputState>,
    ca_file: Entity<InputState>,
    timeout: Entity<InputState>,
    insecure: bool,
    auth: AuthKind,
    errors: FormErrors,
    /// A connections file that could not be read, shown with the form; action failures are
    /// reported as toasts.
    load_warning: Option<SharedString>,
    /// The last action failure, for the live region only: toasts do not reach the a11y tree.
    announcement: Option<SharedString>,
    /// The saved connection the form was filled from; Save renames it instead of adding a new one.
    editing: Option<String>,
    /// The last success of Test or Save, shown with the actions.
    notice: Option<SharedString>,
    /// A saved secret the keychain would not hand over, shown in the form next to the secret field.
    secret_warning: Option<SharedString>,
    busy: bool,
    saved: Vec<Connection>,
    /// The dialog this panel is shown in. A successful connect closes that dialog by id, so a
    /// dialog opened above it in the meantime is left alone.
    dialog: Option<DialogId>,
}

impl ConnectPanel {
    pub fn new(path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (saved, unreadable) = match connection::load(&path) {
            Ok(saved) => (saved, None),
            Err(e) => (Vec::new(), Some(SharedString::from(e.to_string()))),
        };
        let input = |hint: &str, window: &mut Window, cx: &mut Context<Self>| {
            let hint = hint.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(hint))
        };
        let secret = cx.new(|cx| InputState::new(window, cx).masked(true));
        let mut panel = Self {
            name: input("local", window, cx),
            url: input("https://localhost:9200", window, cx),
            user: input("elastic", window, cx),
            secret,
            ca_file: input(&t!("app.connect.optional_pem"), window, cx),
            timeout: input("30", window, cx),
            insecure: false,
            auth: AuthKind::None,
            errors: FormErrors::default(),
            load_warning: None,
            announcement: None,
            notice: None,
            secret_warning: None,
            editing: None,
            busy: false,
            saved,
            dialog: None,
            path,
        };
        match panel.saved.first().cloned() {
            Some(first) => panel.fill(&first, window, cx),
            None => panel.fill(&blank(), window, cx),
        }
        panel.load_warning = unreadable;
        cx.subscribe(&panel.name, |this, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) && this.errors.name.take().is_some() {
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&panel.url, |this, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) && this.errors.url.take().is_some() {
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&panel.timeout, |this, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) && this.errors.timeout.take().is_some() {
                cx.notify();
            }
        })
        .detach();
        panel
    }

    /// Records the connections dialog this panel was just opened in, so a successful connect can
    /// close exactly that dialog.
    pub fn set_dialog(&mut self, id: DialogId) {
        self.dialog = Some(id);
    }

    /// Fills the form. The secret box stays empty, so connecting reuses the keychain entry.
    fn fill(&mut self, c: &Connection, window: &mut Window, cx: &mut Context<Self>) {
        let set = |s: &Entity<InputState>, v: &str, window: &mut Window, cx: &mut Context<Self>| {
            s.update(cx, |s, cx| s.set_value(v.to_string(), window, cx));
        };
        set(&self.name, &c.name, window, cx);
        set(&self.url, &c.url, window, cx);
        set(&self.user, &c.user, window, cx);
        set(&self.secret, "", window, cx);
        set(&self.ca_file, &c.ca_file, window, cx);
        let secs = if c.timeout_secs > 0 {
            c.timeout_secs.to_string()
        } else {
            String::new()
        };
        set(&self.timeout, &secs, window, cx);
        (
            self.auth,
            self.insecure,
            self.load_warning,
            self.secret_warning,
        ) = (c.auth, c.insecure, None, None);
        self.errors = FormErrors::default();
        self.editing = self
            .saved
            .iter()
            .any(|s| s.name == c.name)
            .then(|| c.name.clone());
        cx.notify();
    }

    /// Clears the form for a new connection, or keeps it as a copy under a new name. A copy has no
    /// secret: the keychain entry belongs to the original name.
    pub fn start_new(&mut self, copy: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !copy {
            self.fill(&blank(), window, cx);
            return;
        }
        let name = t!("app.connect.copy_name", name = self.name(cx));
        self.name.update(cx, |s, cx| s.set_value(name, window, cx));
        self.secret.update(cx, |s, cx| s.set_value("", window, cx));
        (self.load_warning, self.editing, self.secret_warning) = (None, None, None);
        cx.notify();
    }

    fn name(&self, cx: &Context<Self>) -> String {
        self.name.read(cx).value().trim().to_string()
    }

    fn is_saved(&self, cx: &Context<Self>) -> bool {
        let name = self.name(cx);
        self.saved.iter().any(|c| c.name == name)
    }

    /// Saved connection names, most recently used first.
    pub fn names(&self) -> Vec<String> {
        self.saved.iter().map(|c| c.name.clone()).collect()
    }

    /// Connects to a saved connection with its keychain secret, without the dialog; a failure is
    /// shown as a notification.
    pub fn switch_to(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conn) = self.saved.iter().find(|c| c.name == name).cloned() else {
            return;
        };
        self.fill(&conn, window, cx);
        self.start(conn, String::new(), true, window, cx);
    }

    /// Reconnects to the last used connection (the first saved one); a no-op with none saved.
    pub fn reconnect_last(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(name) = self.saved.first().map(|c| c.name.clone()) {
            self.switch_to(&name, window, cx);
        }
    }

    /// The form as a connection, plus the secret typed into it (empty keeps the keychain entry).
    fn read_form(&self, cx: &Context<Self>) -> (Connection, String) {
        let text =
            |s: &Entity<InputState>, cx: &Context<Self>| s.read(cx).value().trim().to_string();
        let conn = Connection {
            name: text(&self.name, cx),
            url: text(&self.url, cx),
            auth: self.auth,
            user: text(&self.user, cx),
            ca_file: text(&self.ca_file, cx),
            insecure: self.insecure,
            // Anything that is not a whole number of seconds keeps the default.
            timeout_secs: text(&self.timeout, cx).parse().unwrap_or(0),
        };
        (conn, self.secret.read(cx).value().to_string())
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (conn, typed) = self.read_form(cx);
        self.errors.name = conn
            .name
            .is_empty()
            .then(|| t!("app.connect.name_required").into());
        self.errors.url = url_problem(&conn.url).map(|key| t!(key).into());
        self.errors.timeout = self.timeout_error(cx);
        if self.errors.name.is_some() || self.errors.url.is_some() || self.errors.timeout.is_some()
        {
            self.announce_invalid(cx);
            return;
        }
        self.start(conn, typed, false, window, cx);
    }

    fn timeout_error(&self, cx: &Context<Self>) -> Option<SharedString> {
        let text = self.timeout.read(cx).value().trim().to_string();
        timeout_problem(&text).map(|key| t!(key).into())
    }

    /// Keeps the field messages for the live region: an inline error alone is not announced.
    fn announce_invalid(&mut self, cx: &mut Context<Self>) {
        let messages: Vec<&str> = [&self.errors.name, &self.errors.url, &self.errors.timeout]
            .into_iter()
            .flatten()
            .map(|m| m.as_ref())
            .collect();
        self.announcement = Some(messages.join(" ").into());
        cx.notify();
    }

    /// Reports a form action's failure as a toast. `announcement` keeps it for the live region:
    /// the toast itself is not in the accessibility tree.
    fn report_failure(
        &mut self,
        window: &mut Window,
        title: &str,
        message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let message = message.into();
        self.announcement = Some(format!("{title}. {message}").into());
        // One connection-form failure at a time: a later one replaces the last toast.
        window.push_notification(
            Notification::error(message)
                .title(title)
                .id::<ConnectFailure>(),
            cx,
        );
        cx.notify();
    }

    /// Reports an action failure. A keychain failure is not a dead end: the form asks for the
    /// secret again, with the caret in its box. When no dialog is open (a switch from the switcher
    /// or at startup), the owner opens it in response to [`NeedsSecret`].
    fn failed(
        &mut self,
        title: &str,
        failure: Failure,
        in_dialog: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Failure::Message(message) = failure {
            // A later failure is not about the keychain, so the earlier warning no longer holds.
            self.secret_warning = None;
            self.report_failure(window, title, message, cx);
            return;
        }
        let Failure::Keychain(e) = failure else {
            return;
        };
        let message: SharedString = t!("app.connect.keychain_retry", error = e.to_string()).into();
        self.secret_warning = Some(message.clone());
        self.announcement = Some(format!("{title}. {message}").into());
        if in_dialog {
            self.focus_secret(window, cx);
        } else {
            cx.emit(NeedsSecret);
        }
        cx.notify();
    }

    /// Puts the caret in the secret box, where a keychain failure asks the person to type it.
    pub fn focus_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.secret.read(cx).focus_handle(cx).focus(window, cx);
    }

    /// Checks that the cluster answers with the form's settings; nothing is saved or switched.
    fn test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (conn, typed) = self.read_form(cx);
        self.busy = true;
        (
            self.load_warning,
            self.announcement,
            self.notice,
            self.secret_warning,
        ) = (None, None, None, None);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            // The keychain may block on the platform service, so it stays off the UI thread.
            let built = cx
                .background_spawn(async move { probe(&conn, &typed) })
                .await;
            let outcome = match built {
                Ok(client) => client.version().await.map_err(Failure::from_client),
                Err(e) => Err(e),
            };
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match outcome {
                    Ok(v) => {
                        this.notice = Some(
                            t!(
                                "app.connect.connection_works",
                                version = format!("{}.{}.{}", v[0], v[1], v[2])
                            )
                            .into(),
                        )
                    }
                    Err(e) => {
                        this.failed(&t!("app.connect.could_not_connect"), e, true, window, cx)
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Writes the form to the saved list and the keychain without connecting.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (conn, typed) = self.read_form(cx);
        (
            self.load_warning,
            self.announcement,
            self.notice,
            self.secret_warning,
        ) = (None, None, None, None);
        self.errors = FormErrors::default();
        self.errors.name = conn
            .name
            .is_empty()
            .then(|| t!("app.connect.name_required").into());
        self.errors.timeout = self.timeout_error(cx);
        if self.errors.name.is_some() || self.errors.timeout.is_some() {
            self.announce_invalid(cx);
            return;
        }
        let path = self.path.clone();
        let (old, name) = (self.editing.clone(), conn.name.clone());
        self.busy = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let done = cx
                .background_spawn(async move { persist(&path, &conn, &typed, old.as_deref()) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match done {
                    Ok(saved) => {
                        this.saved = saved;
                        this.editing = Some(name);
                        this.notice = Some(t!("app.connect.saved").into());
                    }
                    Err(e) => this.failed(&t!("app.connect.could_not_save"), e, true, window, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Connects in the background. `quiet` means no dialog is open, so success must not try to
    /// close one; a failure is reported as a notification either way.
    fn start(
        &mut self,
        conn: Connection,
        typed: String,
        quiet: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = self.path.clone();
        // Closing by id only touches the dialog that showed this form; `close_dialog` would close
        // whatever is on top when the request finishes.
        let dialog = self.dialog;
        self.busy = true;
        (
            self.load_warning,
            self.announcement,
            self.notice,
            self.secret_warning,
        ) = (None, None, None, None);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            // The keychain may block on the platform service, so it stays off the UI thread.
            let c = conn.clone();
            let prepared = cx
                .background_spawn(async move { prepare(&path, &c, &typed) })
                .await;
            let outcome = match prepared {
                Ok((client, saved)) => {
                    let client = Arc::new(client);
                    client
                        .version()
                        .await
                        .map(|version| {
                            (
                                Connected {
                                    client,
                                    version,
                                    meta: ClusterMeta::default(),
                                    name: conn.name.clone(),
                                    identity: conn.identity(),
                                },
                                saved,
                            )
                        })
                        .map_err(Failure::from_client)
                }
                Err(e) => Err(e),
            };
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match outcome {
                    Ok((done, saved)) => {
                        this.saved = saved;
                        // Connecting also saves the form's connection, so the list lights it up.
                        this.editing = Some(done.name.clone());
                        cx.emit(done);
                        if !quiet {
                            match dialog {
                                Some(id) => window.close_dialog_by_id(id, cx),
                                // A panel shown without its own dialog (tests, an inline host)
                                // keeps the old behavior.
                                None => window.close_dialog(cx),
                            }
                        }
                    }
                    Err(e) => {
                        this.failed(&t!("app.connect.could_not_connect"), e, !quiet, window, cx)
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Asks before removing the connection named in the form; a saved password cannot be recovered.
    fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name(cx);
        let this = cx.entity();
        window.open_alert_dialog(cx, move |alert: AlertDialog, _, _| {
            let (this, name) = (this.clone(), name.clone());
            alert
                .title(t!("app.connect.delete_title", name = name))
                .description(t!("app.connect.delete_description"))
                .ok_text(t!("app.connect.delete_ok"))
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| this.delete(name.clone(), window, cx));
                    true
                })
        });
    }

    /// Removes the connection, then shows the next saved one (or a blank form) so the dialog visibly
    /// changes; a failure is reported as a notification rather than in the form.
    fn delete(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let n = name.clone();
            let done = cx.background_spawn(async move { remove(&path, &n) }).await;
            this.update_in(cx, |this, window, cx| {
                match done {
                    Ok(saved) => {
                        this.saved = saved;
                        let next = this.saved.first().cloned().unwrap_or_else(blank);
                        this.fill(&next, window, cx);
                        window.push_notification(
                            t!("app.connect.deleted", name = name).to_string(),
                            cx,
                        );
                    }
                    Err(e) => this.report_failure(
                        window,
                        &t!("app.connect.could_not_delete"),
                        e.to_string(),
                        cx,
                    ),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// One labelled form row.
    fn field(
        label: impl Into<SharedString>,
        input: impl IntoElement,
        error: Option<SharedString>,
    ) -> AnyElement {
        field()
            .label(label.into())
            .child(input)
            .when_some(error, |field, error| field.error(error))
            .into_any_element()
    }

    fn render_saved(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // The row stays lit while the form is edited: `editing` survives a rename in progress,
        // where the name field no longer matches the saved entry.
        let current = self.editing.clone();
        let muted = cx.theme().muted_foreground;
        div()
            .flex()
            .flex_col()
            .gap_2()
            .w_48()
            .flex_none()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .text_color(muted)
                    .child(t!("app.connect.saved_connections"))
                    .children((!self.saved.is_empty()).then(|| self.saved.len().to_string())),
            )
            .child(
                Button::new("new-connection")
                    .outline()
                    .w_full()
                    .icon(IconName::Plus)
                    .label(t!("app.connect.new_connection"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let blank = blank();
                        this.fill(&blank, window, cx);
                    })),
            )
            .child(
                div()
                    .id("saved-connections")
                    .flex()
                    .flex_col()
                    .gap_1()
                    // Scrolling keeps a long list from pushing the actions out of the dialog.
                    .max_h(rems(22.))
                    .overflow_y_scrollbar()
                    .children(self.saved.is_empty().then(|| {
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .px_2()
                            .py_1()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(muted)
                                    .child(t!("app.connect.no_saved")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(t!("app.connect.no_saved_hint")),
                            )
                    }))
                    .children(self.saved.iter().map(|c| {
                        let target = c.clone();
                        Button::new(("saved", row_id(&c.name)))
                            .ghost()
                            .selected(current.as_deref() == Some(c.name.as_str()))
                            .w_full()
                            .icon(IconName::Database)
                            .accessibility_label(c.name.clone())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_left()
                                    .child(SharedString::from(c.name.clone())),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.fill(&target, window, cx);
                            }))
                    })),
            )
    }

    fn render_form(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let auth_ix = AUTH.iter().position(|k| *k == self.auth);
        let on_auth = {
            let this = this.clone();
            move |ix: &usize, _: &mut Window, cx: &mut gpui_kit::App| {
                this.update(cx, |t, cx| {
                    t.auth = AUTH[*ix];
                    cx.notify();
                })
            }
        };
        let secret_label = match self.auth {
            AuthKind::Basic => t!("app.connect.password").to_string(),
            AuthKind::ApiKey => t!("app.connect.api_key").to_string(),
            _ => t!("app.connect.token").to_string(),
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .min_w_0()
            .child(Self::field(
                t!("app.connect.name"),
                Input::new(&self.name).aria_label(t!("app.connect.name")),
                self.errors.name.clone(),
            ))
            .child(Self::field(
                t!("app.connect.url"),
                Input::new(&self.url).aria_label(t!("app.connect.url")),
                self.errors.url.clone(),
            ))
            .child(Self::field(
                t!("app.connect.authentication"),
                RadioGroup::horizontal("auth")
                    .children(
                        AUTH.iter()
                            .enumerate()
                            .map(|(i, kind)| Radio::new(("auth", i)).label(auth_label(*kind))),
                    )
                    .selected_index(auth_ix)
                    .on_click(on_auth),
                None,
            ))
            .children((self.auth == AuthKind::Basic).then(|| {
                Self::field(
                    t!("app.connect.user"),
                    Input::new(&self.user).aria_label(t!("app.connect.user")),
                    None,
                )
            }))
            .children((self.auth != AuthKind::None).then(|| {
                Self::field(
                    secret_label.clone(),
                    Input::new(&self.secret)
                        .aria_label(secret_label)
                        .mask_toggle(),
                    None,
                )
            }))
            .child(Self::field(
                t!("app.connect.ca_certificate"),
                Input::new(&self.ca_file).aria_label(t!("app.connect.ca_certificate")),
                None,
            ))
            .child(Self::field(
                t!("app.connect.timeout"),
                Input::new(&self.timeout).aria_label(t!("app.connect.timeout_aria")),
                self.errors.timeout.clone(),
            ))
            .child(
                Checkbox::new("insecure")
                    .label(t!("app.connect.skip_verify").to_string())
                    .checked(self.insecure)
                    .on_click(move |checked: &bool, _, cx| {
                        this.update(cx, |t, cx| {
                            t.insecure = *checked;
                            cx.notify();
                        })
                    }),
            )
            .children(self.insecure.then(|| {
                let warning = cx.theme().warning;
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .text_sm()
                    .text_color(warning)
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .small()
                            .text_color(warning),
                    )
                    .child(t!("app.connect.insecure_warning"))
            }))
    }

    /// A connections file that could not be read, a secret the keychain would not hand over, or
    /// the last Test/Save success, on its own line so it never squeezes the buttons. Other action
    /// failures are toasts.
    fn render_status(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let (icon, color, text) = match (&self.secret_warning, &self.load_warning, &self.notice) {
            (Some(warning), ..) => (IconName::KeyRound, cx.theme().danger, warning),
            (None, Some(warning), _) => (IconName::TriangleAlert, cx.theme().danger, warning),
            (None, None, Some(notice)) => (IconName::CircleCheck, cx.theme().success, notice),
            (None, None, None) => return None,
        };
        Some(
            div()
                .flex()
                .items_start()
                .gap_2()
                .text_sm()
                .text_color(color)
                .child(Icon::new(icon).small().text_color(color))
                .child(div().min_w_0().child(text.clone()))
                .into_any_element(),
        )
    }

    fn render_actions(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let hint = self.auth != AuthKind::None;
        let status = self.render_status(cx);
        div().flex().flex_col().gap_3().children(status).child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .children(self.is_saved(cx).then(|| {
                    Button::new("delete")
                        .outline()
                        .danger()
                        .icon(IconName::Trash)
                        .label(t!("app.connect.delete"))
                        .tooltip(t!("app.connect.delete_tooltip"))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.confirm_delete(window, cx)),
                        )
                }))
                .child(div().flex_1())
                .child(
                    Button::new("test")
                        .outline()
                        .icon(IconName::Play)
                        .label(t!("app.connect.test"))
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| this.test(window, cx))),
                )
                .child(
                    Button::new("save")
                        .outline()
                        .icon(IconName::Save)
                        .label(t!("app.action.save"))
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                )
                .child(
                    Button::new("connect")
                        .primary()
                        .icon(IconName::Plug)
                        .label(t!("app.connect.connect"))
                        .loading(self.busy)
                        // Only worth a tooltip when it says something the label does not.
                        .when(hint, |button| {
                            button.tooltip(t!("app.connect.empty_secret"))
                        })
                        .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
                ),
        )
    }
}

/// A new connection form pointed at the default local cluster; the name stays empty until typed.
fn blank() -> Connection {
    Connection {
        url: "http://localhost:9200".into(),
        ..Connection::default()
    }
}

/// Stores the typed secret (if any), then builds a client from what the keychain holds.
fn prepare(
    path: &std::path::Path,
    conn: &Connection,
    typed: &str,
) -> Result<(Client, Vec<Connection>), Failure> {
    if conn.auth != AuthKind::None && !typed.is_empty() {
        Keychain
            .set(&conn.name, typed)
            .map_err(Failure::from_client)?;
    }
    let secret = if conn.auth == AuthKind::None {
        None
    } else {
        Keychain.get(&conn.name).map_err(Failure::from_client)?
    };
    let config = conn.config(secret).map_err(Failure::from_client)?;
    let client = Client::new(config).map_err(Failure::from_client)?;
    let mut saved = connection::load(path).map_err(Failure::from_client)?;
    // The newest connection goes first: the form and the switcher default to the last one used.
    saved.retain(|c| c.name != conn.name);
    saved.insert(0, conn.clone());
    connection::save(path, &saved).map_err(Failure::from_client)?;
    Ok((client, saved))
}

/// Builds a client from the form without touching the keychain or the saved list; a typed secret
/// wins over the stored one.
fn probe(conn: &Connection, typed: &str) -> Result<Client, Failure> {
    let secret = if conn.auth == AuthKind::None {
        None
    } else if !typed.is_empty() {
        Some(typed.to_string())
    } else {
        Keychain.get(&conn.name).map_err(Failure::from_client)?
    };
    Client::new(conn.config(secret).map_err(Failure::from_client)?).map_err(Failure::from_client)
}

/// Stores the typed secret (if any) and writes the connection in place of `old`, the entry the form
/// was filled from; a new name moves the keychain secret along. Without `old` it is a new entry.
fn persist(
    path: &std::path::Path,
    conn: &Connection,
    typed: &str,
    old: Option<&str>,
) -> Result<Vec<Connection>, Failure> {
    let mut saved = connection::load(path).map_err(Failure::from_client)?;
    let old = old.filter(|o| *o != conn.name);
    if old.is_some() && saved.iter().any(|c| c.name == conn.name) {
        return Err(Failure::Message(
            t!("app.connect.duplicate", name = conn.name).to_string(),
        ));
    }
    if conn.auth != AuthKind::None {
        let secret = match (typed.is_empty(), old) {
            (false, _) => Some(typed.to_string()),
            (true, Some(old)) => Keychain.get(old).map_err(Failure::from_client)?,
            (true, None) => None,
        };
        if let Some(secret) = secret {
            Keychain
                .set(&conn.name, &secret)
                .map_err(Failure::from_client)?;
        }
    }
    let key = old.unwrap_or(&conn.name);
    match saved.iter_mut().find(|c| c.name == key) {
        Some(slot) => *slot = conn.clone(),
        None => saved.insert(0, conn.clone()),
    }
    connection::save(path, &saved).map_err(Failure::from_client)?;
    if let Some(old) = old {
        Keychain.delete(old).map_err(Failure::from_client)?;
    }
    Ok(saved)
}

/// Drops `name` from the saved list and the keychain; returns the remaining list.
fn remove(path: &std::path::Path, name: &str) -> Result<Vec<Connection>, String> {
    let show = |e: es_client::Error| e.to_string();
    let mut saved = connection::load(path).map_err(show)?;
    saved.retain(|c| c.name != name);
    connection::save(path, &saved).map_err(show)?;
    Keychain.delete(name).map_err(show)?;
    Ok(saved)
}

/// A stable element id for a saved connection, so rows keep their identity when the list changes.
pub(crate) fn row_id(name: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    let mut h = DefaultHasher::new();
    name.hash(&mut h);
    h.finish()
}

impl Render for ConnectPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_6()
                    .child(self.render_saved(cx))
                    .child(self.render_form(cx)),
            )
            .child(self.render_actions(cx))
            // Toasts do not reach the accessibility tree; this carries the last action failure to
            // it as a change of text without drawing anything.
            .child(
                LiveRegion::new(
                    "connect-announcement",
                    self.announcement.clone().unwrap_or_default(),
                )
                .absolute()
                .size_0()
                .overflow_hidden()
                .assertive(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::WaitForWindow as _;
    use gpui_kit::TestAppContext;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};

    fn conn(name: &str, url: &str) -> Connection {
        Connection {
            name: name.into(),
            url: url.into(),
            ..Connection::default()
        }
    }

    /// Opening a saved connection from the list fills the form with it, and New connection clears
    /// the form back to the defaults; both are reached through the dialog's own rows and buttons.
    #[gpui_kit::test]
    fn the_saved_list_fills_the_form_and_new_connection_clears_it(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _panel) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| {
                        // A missing file loads as an empty list; the test supplies its own.
                        let mut panel = ConnectPanel::new(PathBuf::from("unused.json"), window, cx);
                        panel.saved = vec![
                            conn("local", "http://localhost:9200"),
                            conn("prod", "https://prod.example:9243"),
                        ];
                        let first = panel.saved[0].clone();
                        panel.fill(&first, window, cx);
                        panel
                    })
                })
            })
            .wait(cx);

        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
            assert!(window.try_find_by_label("New connection").is_some());
            assert_eq!(window.find_by_label("Name").value(), Some("local"));
            window.click(("saved", row_id("prod")), cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find_by_label("Name").value(), Some("prod"));
            assert_eq!(
                window.find_by_label("URL").value(),
                Some("https://prod.example:9243")
            );
            window.click("new-connection", cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find_by_label("Name").value(), Some(""));
            assert_eq!(
                window.find_by_label("URL").value(),
                Some("http://localhost:9200")
            );
        })
        .unwrap();
    }

    /// Only a keychain failure is one the secret box can fix; a configuration error stays a message.
    #[test]
    fn only_a_keychain_failure_keeps_the_secret_field_open() {
        let keychain = Failure::from_client(es_client::Error::Keychain("locked".into()));
        assert!(matches!(keychain, Failure::Keychain(_)));
        let message = Failure::from_client(es_client::Error::Config("no url".into()));
        match message {
            Failure::Message(text) => assert_eq!(text, "invalid configuration: no url"),
            Failure::Keychain(_) => panic!("a configuration error must not ask for the secret"),
        }
    }

    /// A keychain failure shows in the form and is announced; a plain failure leaves the form
    /// alone. Both paths run through the same handler the actions use.
    #[gpui_kit::test]
    fn a_keychain_failure_asks_for_the_secret_in_the_form(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, panel) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| ConnectPanel::new(PathBuf::from("unused.json"), window, cx))
                })
            })
            .wait(cx);

        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.failed(
                    "Could not connect",
                    Failure::Keychain(es_client::Error::Keychain("locked".into())),
                    true,
                    window,
                    cx,
                );
            });
        })
        .unwrap();
        let (warning, announcement) = cx.update(|cx| {
            let panel = panel.read(cx);
            (panel.secret_warning.clone(), panel.announcement.clone())
        });
        let warning = warning.expect("a keychain failure must show in the form");
        assert!(warning.contains("locked"), "{warning}");
        assert!(announcement.is_some_and(|a| a.contains("locked")));

        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.failed(
                    "Could not connect",
                    Failure::Message("no url".into()),
                    true,
                    window,
                    cx,
                );
            });
        })
        .unwrap();
        assert_eq!(cx.update(|cx| panel.read(cx).secret_warning.clone()), None);
    }

    #[test]
    fn a_url_needs_an_http_scheme() {
        assert_eq!(url_problem(""), Some("app.connect.url_required"));
        assert_eq!(
            url_problem("localhost:9200"),
            Some("app.connect.url_invalid")
        );
        assert_eq!(url_problem("ftp://host"), Some("app.connect.url_invalid"));
        assert_eq!(url_problem("http://localhost:9200"), None);
        assert_eq!(url_problem("https://es.example.com"), None);
    }

    #[test]
    fn a_timeout_is_empty_or_a_positive_whole_number() {
        for ok in ["", "1", "30", "600"] {
            assert_eq!(timeout_problem(ok), None, "{ok:?}");
        }
        for bad in ["0", "abc", "1.5", "-5", "30s"] {
            assert_eq!(
                timeout_problem(bad),
                Some("app.connect.timeout_invalid"),
                "{bad:?}"
            );
        }
    }

    #[gpui_kit::test]
    fn an_invalid_form_shows_field_errors_until_the_field_is_edited(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, panel) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| ConnectPanel::new(PathBuf::from("unused.json"), window, cx))
                })
            })
            .wait(cx);

        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.fill(&blank(), window, cx);
                panel.url.update(cx, |s, cx| s.set_value("", window, cx));
                panel.connect(window, cx);
            });
        })
        .unwrap();
        let (name, url, announced, busy) = cx.update(|cx| {
            let p = panel.read(cx);
            (
                p.errors.name.clone(),
                p.errors.url.clone(),
                p.announcement.clone(),
                p.busy,
            )
        });
        assert!(name.is_some() && url.is_some(), "{name:?} {url:?}");
        assert!(announced.is_some(), "the live region must hear the errors");
        assert!(!busy, "an invalid form must not start a connection");

        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.name.update(cx, |s, cx| s.insert("local", window, cx));
            });
        })
        .unwrap();
        let (name, url) = cx.update(|cx| {
            let p = panel.read(cx);
            (p.errors.name.clone(), p.errors.url.clone())
        });
        assert_eq!(name, None, "editing the name clears its message");
        assert!(url.is_some(), "the other field keeps its message");
        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel
                    .url
                    .update(cx, |s, cx| s.insert("https://localhost:9200", window, cx));
                panel
                    .timeout
                    .update(cx, |s, cx| s.insert("abc", window, cx));
            });
        })
        .unwrap();
        // A separate update: the edit's change event is delivered when the first one ends.
        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| panel.connect(window, cx));
        })
        .unwrap();
        let (url, timeout, busy) = cx.update(|cx| {
            let p = panel.read(cx);
            (p.errors.url.clone(), p.errors.timeout.clone(), p.busy)
        });
        assert_eq!(url, None);
        assert!(
            timeout.is_some(),
            "a timeout that is not a number is refused"
        );
        assert!(!busy);
    }
}
