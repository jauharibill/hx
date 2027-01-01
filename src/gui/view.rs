//! The window: sidebar, header, chat log and composer, laid out like
//! `assets/desktop/index.html` + `app.css`.

use super::icons;
use super::log::{ApprovalState, Item, Log, NoteKind, Tool, ToolState};
use super::theme::{Palette, ThemePref, MONO, SANS, SERIF};
use crate::cancel::Cancel;
use crate::desktop::state::{DesktopState, StartError};
use crate::desktop::wire::UiEvent;
use crate::guard::PermissionMode;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::text::TextView;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::sync::Arc;
use std::time::Duration;

const STARTS: [&str; 3] = ["Explain this repository", "Find why the last build failed", "Review my uncommitted changes"];

fn mode_hint(m: PermissionMode) -> &'static str {
    match m {
        PermissionMode::Plan => "Plan: read-only. Nothing is changed.",
        PermissionMode::Permission => "Ask: you approve each tool call.",
        PermissionMode::FullAccess => "Yolo: tools run without asking. Credential and database guardrails still apply.",
    }
}

/// A sidebar row.
#[derive(Clone)]
struct Row {
    key: String,
    label: String,
    updated: i64,
    messages: i64,
}

/// Results of work done on the tokio side, handed back to the UI thread.
enum Msg {
    Sessions(Vec<Row>),
    History { key: String, messages: Vec<crate::model::Message>, context: usize, title: String },
    Model { key: String, name: String },
    Created(String),
    Flash(String, bool),
    Mode(PermissionMode),
}

pub struct Helix {
    st: Arc<DesktopState>,
    rt: tokio::runtime::Handle,
    tx: futures_util::channel::mpsc::UnboundedSender<Msg>,
    sessions: Vec<Row>,
    current: Option<String>,
    title: String,
    model: String,
    log: Log,
    mode: PermissionMode,
    budget: usize,
    hint: Option<(String, bool)>,
    theme: ThemePref,
    dark: bool,
    find: Entity<InputState>,
    prompt: Entity<TextareaState>,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
}

impl Helix {
    pub fn new(
        st: Arc<DesktopState>,
        rt: tokio::runtime::Handle,
        budget: usize,
        mode: PermissionMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let find = cx.new(|cx| InputState::new(window, cx).placeholder("Search sessions"));
        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                .submit_on_enter(true)
                .placeholder("Message Helix, or type / for commands")
        });
        let subs = vec![
            cx.subscribe_in(&prompt, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = ev {
                    this.send(window, cx);
                }
            }),
            cx.subscribe_in(&find, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                this.sync_dark(window);
                cx.notify();
            }),
        ];

        let (tx, rx) = futures_util::channel::mpsc::unbounded();
        let mut this = Helix {
            st,
            rt,
            tx,
            sessions: Vec::new(),
            current: None,
            title: String::new(),
            model: String::new(),
            log: Log::default(),
            mode,
            budget,
            hint: None,
            theme: ThemePref::System,
            dark: false,
            find,
            prompt,
            scroll: ScrollHandle::new(),
            _subs: subs,
            _tasks: Vec::new(),
        };
        this.sync_dark(window);
        this._tasks.push(this.pump_messages(rx, cx));
        this._tasks.push(this.pump_events(cx));
        this._tasks.push(this.tick(cx));
        this.load_sessions(true);
        this
    }

    // ---------- plumbing ----------

    /// Tokio -> UI: results of background calls.
    fn pump_messages(&self, mut rx: futures_util::channel::mpsc::UnboundedReceiver<Msg>, cx: &mut Context<Self>) -> Task<()> {
        use futures_util::StreamExt;
        cx.spawn(async move |this, cx| {
            while let Some(msg) = rx.next().await {
                if this.update(cx, |this, cx| this.on_msg(msg, cx)).is_err() {
                    break;
                }
            }
        })
    }

    /// The engine's event stream, the same one `/api/events` serves.
    fn pump_events(&self, cx: &mut Context<Self>) -> Task<()> {
        use futures_util::StreamExt;
        let (etx, mut erx) = futures_util::channel::mpsc::unbounded();
        let (mut rx, _, _) = self.st.subscribe(self.st.seq());
        self.rt.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(env) => {
                        if etx.unbounded_send(env).is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
        cx.spawn(async move |this, cx| {
            while let Some(env) = erx.next().await {
                if this.update(cx, |this, cx| this.on_event(env.session, env.event, cx)).is_err() {
                    break;
                }
            }
        })
    }

    /// Repaint once a second while something counts down or animates.
    fn tick(&self, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(1000)).await;
            let busy = this.update(cx, |this, _| this.log.pending_approval());
            match busy {
                Ok(true) => {
                    let _ = this.update(cx, |_, cx| cx.notify());
                }
                Ok(false) => {}
                Err(_) => break,
            }
        })
    }

    fn bg<F>(&self, f: F)
    where
        F: std::future::Future<Output = Option<Msg>> + Send + 'static,
    {
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if let Some(m) = f.await {
                let _ = tx.unbounded_send(m);
            }
        });
    }

    fn on_msg(&mut self, msg: Msg, cx: &mut Context<Self>) {
        match msg {
            Msg::Sessions(rows) => {
                self.sessions = rows;
                if let Some(cur) = &self.current {
                    if let Some(r) = self.sessions.iter().find(|r| &r.key == cur) {
                        if self.title.is_empty() {
                            self.title = r.label.clone();
                        }
                    }
                }
                if self.current.is_none() {
                    match self.sessions.first().map(|r| r.key.clone()) {
                        Some(k) => self.open(k, cx),
                        None => self.new_session(cx),
                    }
                }
            }
            Msg::History { key, messages, context, title } => {
                if self.current.as_deref() == Some(key.as_str()) {
                    self.log.load(&messages, context);
                    if !title.is_empty() {
                        self.title = title;
                    }
                    self.scroll.scroll_to_bottom();
                }
            }
            Msg::Model { key, name } => {
                if self.current.as_deref() == Some(key.as_str()) {
                    self.model = name;
                }
            }
            Msg::Created(key) => {
                self.load_sessions(false);
                self.open(key, cx);
            }
            Msg::Flash(m, err) => self.hint = Some((m, err)),
            Msg::Mode(m) => self.mode = m,
        }
        cx.notify();
    }

    fn on_event(&mut self, session: String, ev: UiEvent, cx: &mut Context<Self>) {
        if let UiEvent::Mode { mode } = &ev {
            if let Ok(m) = mode.parse() {
                self.mode = m;
            }
        }
        if self.current.as_deref() == Some(session.as_str()) {
            let down = self.log.apply(&ev);
            if let Some(t) = self.log.title.take() {
                self.title = t;
            }
            if down {
                self.scroll.scroll_to_bottom();
            }
        }
        if matches!(ev, UiEvent::TurnEnd(_) | UiEvent::TurnStart { .. } | UiEvent::Title { .. }) {
            self.load_sessions(false);
        }
        cx.notify();
    }

    fn sync_dark(&mut self, window: &Window) {
        self.dark = match self.theme {
            ThemePref::Light => false,
            ThemePref::Dark => true,
            ThemePref::System => matches!(window.appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark),
        };
    }

    fn palette(&self) -> Palette {
        Palette::for_dark(self.dark)
    }

    fn busy(&self) -> bool {
        self.current.as_deref().is_some_and(|k| self.st.is_busy(k))
    }

    // ---------- actions ----------

    fn load_sessions(&self, _first: bool) {
        let store = self.st.store.clone();
        self.bg(async move {
            let store = store.lock().await;
            let rows = store.list().ok()?;
            let out = rows
                .into_iter()
                .filter(|r| r.key.starts_with("cli:"))
                .map(|r| {
                    let preview = store.preview(&r.id, 80).ok().flatten().unwrap_or_default();
                    let label = if !r.title.is_empty() {
                        r.title.clone()
                    } else if !preview.is_empty() {
                        preview
                    } else if r.messages > 0 {
                        r.key.clone()
                    } else {
                        "New chat".into()
                    };
                    Row { key: r.key, label, updated: r.updated, messages: r.messages }
                })
                .collect();
            Some(Msg::Sessions(out))
        });
    }

    fn open(&mut self, key: String, cx: &mut Context<Self>) {
        self.current = Some(key.clone());
        self.title = self.sessions.iter().find(|r| r.key == key).map(|r| r.label.clone()).unwrap_or_default();
        self.log.clear();
        self.model.clear();
        let store = self.st.store.clone();
        let k = key.clone();
        self.bg(async move {
            let store = store.lock().await;
            let row = store.find(&k).ok()??;
            let messages = store.load(&row.id).ok()?;
            let context = crate::model::estimate_tokens(&messages);
            Some(Msg::History { key: k, messages, context, title: row.title })
        });
        let st = self.st.clone();
        self.bg(async move {
            let engine = st.kit.engine.read().await;
            let m = crate::channel::commands::session_model(&engine, &key, st.default_model.as_deref()).ok()?;
            Some(Msg::Model { key, name: m.model })
        });
        cx.notify();
    }

    fn new_session(&mut self, _cx: &mut Context<Self>) {
        let st = self.st.clone();
        self.bg(async move {
            let model = {
                let engine = st.kit.engine.read().await;
                engine.cfg.resolve(st.default_model.as_deref()).map(|m| m.name).unwrap_or_default()
            };
            let mut store = st.store.lock().await;
            let key = match store.new_chat_key(None) {
                Ok(k) => k,
                Err(e) => return Some(Msg::Flash(format!("{e:#}"), true)),
            };
            if let Err(e) = store.session_id(&key, &model) {
                return Some(Msg::Flash(format!("{e:#}"), true));
            }
            Some(Msg::Created(key))
        });
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.current.clone() else { return };
        let text = self.prompt.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        if self.st.is_busy(&key) {
            self.hint = Some(("A turn is running in this session; stop it first.".into(), true));
            cx.notify();
            return;
        }
        let turn_id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let cancel = Cancel::new();
        let idle = match self.st.claim(&key, &turn_id, cancel.clone()) {
            Ok(idle) => idle,
            Err(StartError::Busy) => return,
        };
        self.prompt.update(cx, |p, cx| p.set_value("", window, cx));
        self.hint = None;
        self.rt.spawn(self.st.clone().run_turn(key, turn_id, text, Vec::new(), cancel, idle));
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(k) = &self.current {
            if let Some(level) = self.st.stop(k) {
                self.hint = Some((format!("Stop: {level}"), false));
            }
        }
        cx.notify();
    }

    fn answer(&mut self, id: String, allow: bool, cx: &mut Context<Self>) {
        if let Some(k) = &self.current {
            if !self.st.approve(k, &id, allow) {
                self.hint = Some(("That approval was already answered or has expired.".into(), true));
            }
        }
        cx.notify();
    }

    fn set_mode(&mut self, mode: PermissionMode, cx: &mut Context<Self>) {
        if !self.st.active_turns().is_empty() {
            self.hint = Some(("A turn is running; stop it before changing the mode.".into(), true));
            cx.notify();
            return;
        }
        let st = self.st.clone();
        self.bg(async move {
            let w = tokio::time::timeout(Duration::from_millis(500), st.kit.engine.write()).await;
            let Ok(mut engine) = w else {
                return Some(Msg::Flash("A turn is running; stop it before changing the mode.".into(), true));
            };
            engine.set_mode(mode);
            drop(engine);
            st.publish("", UiEvent::Mode { mode: mode.label() });
            Some(Msg::Mode(mode))
        });
    }

    fn cycle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.theme = self.theme.next();
        self.sync_dark(window);
        cx.notify();
    }

    // ---------- rendering ----------

    fn icon_button(&self, id: &'static str, icon: &'static str, solid: bool, p: Palette) -> Stateful<Div> {
        let (bg, fg) = if solid { (p.key, p.onkey) } else { (gpui_kit::transparent_black(), p.fg) };
        div()
            .id(id)
            .size(px(36.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(if solid { 8. } else { 6. }))
            .bg(bg)
            .cursor_pointer()
            .when(!solid, |d| d.hover(move |s| s.bg(p.raise)))
            .when(solid, |d| d.hover(move |s| s.bg(p.fg)))
            .child(svg().path(format!("hx/{icon}.svg")).size(px(20.)).text_color(fg))
    }

    fn render_sidebar(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let q = self.find.read(cx).value().to_lowercase();
        let mut list = div().id("list").flex_1().overflow_y_scroll().px(px(8.)).pb(px(16.)).flex().flex_col();
        let mut day = String::new();
        let shown: Vec<&Row> =
            self.sessions.iter().filter(|r| q.is_empty() || format!("{} {}", r.label, r.key).to_lowercase().contains(&q)).collect();
        if shown.is_empty() {
            list = list.child(div().p(px(20.)).px(px(8.)).text_color(p.soft).child(if self.sessions.is_empty() { "No chats yet" } else { "No matches" }));
        }
        for (i, r) in shown.into_iter().enumerate() {
            let d = day_of(r.updated);
            if d != day {
                day = d.clone();
                list = list.child(
                    div()
                        .mt(px(10.))
                        .min_h(px(32.))
                        .pl(px(8.))
                        .flex()
                        .items_center()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.soft)
                        .child(d),
                );
            }
            let current = self.current.as_deref() == Some(r.key.as_str());
            let busy = self.st.is_busy(&r.key);
            let key = r.key.clone();
            let count = match r.messages {
                0 => "empty".to_string(),
                1 => "1 message".into(),
                n => format!("{n} messages"),
            };
            let (bg, fg, soft) = if current { (p.key, p.onkey, p.onkeysoft) } else { (gpui_kit::transparent_black(), p.fg, p.soft) };
            list = list.child(
                div()
                    .id(("session", i))
                    .rounded(px(6.))
                    .px(px(8.))
                    .py(px(7.))
                    .bg(bg)
                    .text_color(fg)
                    .line_height(relative(1.4))
                    .cursor_pointer()
                    .when(!current, |d| d.hover(move |s| s.bg(p.side_hover)))
                    .on_click(cx.listener(move |this, _, _, cx| this.open(key.clone(), cx)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .items_center()
                                    .overflow_hidden()
                                    .font_weight(FontWeight::MEDIUM)
                                    .when(busy, |d| d.child(div().size(px(8.)).mr(px(7.)).flex_none().bg(fg)))
                                    .child(div().truncate().child(r.label.clone())),
                            )
                            .child(div().text_size(px(13.)).text_color(soft).whitespace_nowrap().child(when(r.updated))),
                    )
                    .child(div().text_size(px(13.)).text_color(soft).child(count)),
            );
        }

        let version = format!("hx {}", env!("CARGO_PKG_VERSION"));
        div()
            .w(px(300.))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(p.side)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(16.))
                    .pt(px(16.))
                    .pb(px(14.))
                    .child(svg().path("hx/logo.svg").size(px(26.)).text_color(p.fg))
                    .child(div().flex_1().ml(px(4.)).text_size(px(18.)).font_weight(FontWeight::SEMIBOLD).child("Helix"))
                    .child(self.icon_button("theme", "theme", false, p).on_click(cx.listener(|this, _, w, cx| this.cycle_theme(w, cx))))
                    .child(self.icon_button("new", "plus", true, p).on_click(cx.listener(|this, _, _, cx| this.new_session(cx)))),
            )
            .child(
                div()
                    .mx(px(16.))
                    .mb(px(4.))
                    .h(px(38.))
                    .rounded(px(6.))
                    .bg(p.bg)
                    .child(Input::new(&self.find).appearance(false).h_full()),
            )
            .child(list)
            .child(
                div()
                    .px(px(16.))
                    .py(px(12.))
                    .border_t_1()
                    .border_color(p.line)
                    .text_size(px(13.))
                    .text_color(p.soft)
                    .flex()
                    .justify_between()
                    .gap(px(12.))
                    .child(div().font_family(MONO).truncate().child(self.st.workdir.clone()))
                    .child(div().whitespace_nowrap().child(version)),
            )
    }

    fn render_header(&self, p: Palette) -> impl IntoElement {
        let sid = self.current.clone().unwrap_or_default();
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .pl(px(28.))
            .pr(px(20.))
            .py(px(12.))
            .border_b_1()
            .border_color(p.line)
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_baseline()
                    .gap(px(14.))
                    .overflow_hidden()
                    .child(div().font_family(SERIF).text_size(px(23.)).line_height(relative(1.3)).truncate().child(if self.title.is_empty() {
                        "New chat".to_string()
                    } else {
                        self.title.clone()
                    }))
                    .child(div().flex_none().font_family(MONO).text_size(px(13.)).text_color(p.soft).child(sid)),
            )
            .child(self.icon_button("more", "dots", false, p))
    }

    fn render_empty(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = div().flex().flex_col().border_t_1().border_color(p.line);
        for (i, s) in STARTS.iter().enumerate() {
            let text = s.to_string();
            list = list.child(
                div()
                    .id(("start", i))
                    .py(px(11.))
                    .px(px(2.))
                    .border_b_1()
                    .border_color(p.line)
                    .text_size(px(16.))
                    .cursor_pointer()
                    .hover(move |st| st.bg(p.raise))
                    // Fills the box rather than sending: in yolo mode a turn acts at once.
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let t = text.clone();
                        this.prompt.update(cx, |st, cx| {
                            st.set_value(t, window, cx);
                            st.focus(window, cx);
                        });
                    }))
                    .child(*s),
            );
        }
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(260.))
                    .overflow_hidden()
                    .child(svg().path("hx/helix.svg").w(px(433.)).h(px(260.)).text_color(p.fg)),
            )
            .child(div().mt(px(28.)).mb(px(18.)).font_family(SERIF).text_size(px(40.)).line_height(relative(1.1)).child("What are we working on?"))
            .child(div().mt(px(-8.)).mb(px(18.)).text_color(p.soft).child(format!("Helix works in {}", self.st.workdir)))
            .child(list)
    }

    fn render_tool(&self, i: usize, t: &Tool, p: Palette, cx: &mut Context<Self>) -> AnyElement {
        let (status, err) = match &t.state {
            ToolState::Running => ("running".to_string(), false),
            ToolState::Done(s) => (s.clone(), false),
            ToolState::Failed => ("failed".into(), true),
            ToolState::NoResult => ("no result".into(), false),
        };
        let open = t.open;
        let mut card = div().border_1().border_color(p.line).rounded(px(8.)).overflow_hidden().child(
            div()
                .id(("tool", i))
                .flex()
                .items_center()
                .gap(px(12.))
                .px(px(14.))
                .py(px(9.))
                .font_family(MONO)
                .text_size(px(13.))
                .line_height(relative(1.5))
                .cursor_pointer()
                .hover(move |s| s.bg(p.raise))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(Item::Tool(t)) = this.log.items.get_mut(i) {
                        t.open = !t.open;
                    }
                    cx.notify();
                }))
                .child(div().font_weight(FontWeight::SEMIBOLD).when(err, |d| d.text_color(p.red)).child(t.name.clone()))
                .child(div().flex_1().truncate().child(t.detail.clone()))
                .child(div().flex_none().text_color(if err { p.red } else { p.soft }).child(status))
                .child(svg().path("hx/chevron.svg").size(px(14.)).text_color(p.soft).when(open, |s| s.with_transformation(Transformation::rotate(gpui_kit::radians(std::f32::consts::PI))))),
        );
        if open {
            if let Some(diff) = &t.diff {
                card = card.child(diff_block(diff, p, ("diff", i)));
            } else if !t.output.is_empty() {
                card = card.child(pre(t.output.clone(), p, ("out", i)));
            }
        }
        card.into_any_element()
    }

    fn render_item(&self, i: usize, item: &Item, p: Palette, cx: &mut Context<Self>) -> AnyElement {
        match item {
            Item::You { text, images } => div()
                .flex()
                .justify_end()
                .child(
                    div()
                        .max_w(relative(0.82))
                        .bg(p.key)
                        .text_color(p.onkey)
                        .px(px(16.))
                        .py(px(10.))
                        .rounded_tl(px(10.))
                        .rounded_tr(px(10.))
                        .rounded_bl(px(10.))
                        .rounded_br(px(2.))
                        .child(text.clone())
                        .when(*images > 0, |d| {
                            d.child(div().text_size(px(13.)).text_color(p.onkeysoft).child(format!(
                                "{images} image{} attached",
                                if *images > 1 { "s" } else { "" }
                            )))
                        }),
                )
                .into_any_element(),
            Item::Hx { text } => div()
                .text_size(px(16.))
                .line_height(relative(1.65))
                .child(TextView::markdown(("md", i), text.clone()).selectable(true))
                .into_any_element(),
            Item::Tool(t) => self.render_tool(i, t, p, cx),
            Item::Note { text, kind } => div()
                .text_size(px(13.))
                .text_color(match kind {
                    NoteKind::Plain => p.soft,
                    NoteKind::Warn => p.fg,
                    NoteKind::Err => p.red,
                })
                .child(text.clone())
                .into_any_element(),
            Item::Usage(s) => div().text_size(px(13.)).text_color(p.soft).child(s.clone()).into_any_element(),
            Item::Approval(c) => {
                let a = &c.approval;
                let pending = c.state == ApprovalState::Pending;
                let label = match &c.state {
                    ApprovalState::Done(s) => s.to_string(),
                    ApprovalState::Pending if a.guardrail && a.timeout_secs > 0 => {
                        let left = a.timeout_secs.saturating_sub(c.shown_at.elapsed().as_secs());
                        format!("{left}s left · then {}", if a.default_allow { "allow" } else { "deny" })
                    }
                    ApprovalState::Pending => String::new(),
                };
                let tag = |t: &'static str| {
                    div().ml(px(10.)).px(px(8.)).py(px(2.)).border_1().border_color(p.red).rounded(px(4.)).text_size(px(13.)).text_color(p.red).child(t)
                };
                let mut card = div()
                    .rounded(px(8.))
                    .when(pending, |d| d.bg(p.side).px(px(18.)).py(px(16.)))
                    .when(!pending, |d| d.border_1().border_color(p.line).px(px(14.)).py(px(10.)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("Allow {}?", a.tool)))
                            .when(a.credential, |d| d.child(tag("credentials")))
                            .when(a.guardrail, |d| d.child(tag("guardrail"))),
                    );
                if pending {
                    if !a.reason.is_empty() {
                        card = card.child(div().text_color(p.soft).child(a.reason.clone()));
                    }
                    if !a.summary.is_empty() {
                        card = card.child(div().mt(px(8.)).child(pre(a.summary.clone(), p, ("asum", i))));
                    }
                    if !a.detail.is_empty() && a.detail != a.summary {
                        card = card.child(div().mt(px(8.)).child(pre(a.detail.clone(), p, ("adet", i))));
                    }
                }
                let (yes, no) = (a.id.clone(), a.id.clone());
                card = card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .mt(px(if pending { 14. } else { 4. }))
                        .when(pending, |d| {
                            d.child(
                                button(("allow", i), "Allow once", true, p)
                                    .on_click(cx.listener(move |this, _, _, cx| this.answer(yes.clone(), true, cx))),
                            )
                            .child(
                                button(("deny", i), "Deny", false, p)
                                    .on_click(cx.listener(move |this, _, _, cx| this.answer(no.clone(), false, cx))),
                            )
                        })
                        .child(div().when(pending, |d| d.ml(px(6.))).text_size(px(14.)).text_color(p.soft).child(label)),
                );
                card.into_any_element()
            }
        }
    }

    fn render_working(&self, p: Palette) -> impl IntoElement {
        let mut mark = div().relative().w(px(16.5)).h(px(22.)).flex_none();
        for i in 0..3 {
            mark = mark.child(
                svg()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(16.5))
                    .h(px(22.))
                    .path(format!("hx/mark-{i}.svg"))
                    .text_color(p.fg)
                    .with_animation(
                        ("mark", i),
                        Animation::new(Duration::from_millis(1500)).repeat(),
                        // 0%,60%,100% = .22; 25% = 1 — staggered by .25s per stroke.
                        move |s, t| {
                            let t = (t - i as f32 / 6.0).rem_euclid(1.0);
                            let o = if t < 0.25 { 0.22 + 0.78 * t / 0.25 } else if t < 0.6 { 1.0 - 0.78 * (t - 0.25) / 0.35 } else { 0.22 };
                            s.opacity(o)
                        },
                    ),
            );
        }
        div()
            .max_w(px(800.))
            .w_full()
            .mx_auto()
            .px(px(28.))
            .pb(px(28.))
            .flex()
            .items_center()
            .gap(px(10.))
            .text_color(p.soft)
            .child(mark)
            .child("Working")
    }

    fn render_composer(&self, p: Palette, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy();
        let mut seg = div().flex();
        for (m, name) in [(PermissionMode::Plan, "Plan"), (PermissionMode::Permission, "Ask"), (PermissionMode::FullAccess, "Yolo")] {
            let on = self.mode == m;
            seg = seg.child(
                div()
                    .id(name)
                    .px(px(10.))
                    .min_h(px(32.))
                    .flex()
                    .items_center()
                    .rounded(px(6.))
                    .text_size(px(14.))
                    .cursor_pointer()
                    .when(on, |d| d.bg(p.key).text_color(p.onkey).font_weight(FontWeight::SEMIBOLD))
                    .when(!on, |d| d.text_color(p.soft).hover(move |s| s.bg(p.raise)))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_mode(m, cx)))
                    .child(name),
            );
        }
        let pct = if self.budget > 0 { (self.log.context * 100 / self.budget).min(100) } else { 0 };
        let ctx = div()
            .ml_auto()
            .flex()
            .items_center()
            .gap(px(8.))
            .text_size(px(13.))
            .text_color(p.soft)
            .whitespace_nowrap()
            .when(self.budget > 0, |d| {
                d.child(div().w(px(52.)).h(px(6.)).bg(p.line).child(div().h_full().w(relative(pct as f32 / 100.)).bg(p.fg)))
                    .child(format!("{pct}% context"))
            });
        let action = if busy {
            self.icon_button("stop", "stop", true, p).on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
        } else {
            self.icon_button("send", "send", true, p).on_click(cx.listener(|this, _, w, cx| this.send(w, cx)))
        };
        let (hint, err) = match &self.hint {
            Some((m, e)) => (m.clone(), *e),
            None => (mode_hint(self.mode).to_string(), false),
        };
        let focused = self.prompt.focus_handle(cx).is_focused(window);
        div()
            .px(px(28.))
            .pb(px(14.))
            .child(
                div()
                    .max_w(px(744.))
                    .w_full()
                    .mx_auto()
                    .border_1()
                    .border_color(if focused { p.fg } else { p.soft })
                    .rounded(px(12.))
                    .bg(p.bg)
                    .child(
                        div()
                            .px(px(8.))
                            .pt(px(6.))
                            .text_size(px(16.))
                            .child(Textarea::new(&self.prompt).appearance(false)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .px(px(8.))
                            .pt(px(6.))
                            .pb(px(8.))
                            .child(self.icon_button("img", "image", false, p))
                            .child(seg)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .px(px(10.))
                                    .min_h(px(32.))
                                    .rounded(px(6.))
                                    .text_size(px(14.))
                                    .max_w(px(190.))
                                    .child(div().truncate().child(if self.model.is_empty() { "…".to_string() } else { self.model.clone() }))
                                    .child(svg().path("hx/chevron.svg").size(px(14.)).text_color(p.soft)),
                            )
                            .child(ctx)
                            .child(action),
                    ),
            )
            .child(
                div()
                    .max_w(px(744.))
                    .mx_auto()
                    .mt(px(8.))
                    .min_h(px(21.))
                    .text_size(px(13.))
                    .text_color(if err { p.red } else { p.soft })
                    .flex()
                    .justify_center()
                    .child(hint),
            )
    }
}

fn pre(text: String, p: Palette, id: impl Into<ElementId>) -> impl IntoElement {
    div()
        .id(id)
        .max_h(px(420.))
        .overflow_y_scroll()
        .px(px(14.))
        .py(px(12.))
        .border_t_1()
        .border_color(p.line)
        .font_family(MONO)
        .text_size(px(13.))
        .line_height(relative(1.65))
        .child(text)
}

fn diff_block(lines: &[super::log::DiffLine], p: Palette, id: impl Into<ElementId>) -> impl IntoElement {
    let mut rows = div().flex().flex_col();
    for l in lines {
        let bg = match l.kind {
            "add" => Some(p.add),
            "del" => Some(p.del),
            _ => None,
        };
        rows = rows.child(
            div()
                .px(px(14.))
                .min_h(px(21.))
                .whitespace_nowrap()
                .when_some(bg, |d, c| d.bg(c))
                .when(l.kind == "gap", |d| d.text_color(p.soft))
                .child(l.text.clone()),
        );
    }
    div()
        .id(id)
        .max_h(px(420.))
        .overflow_y_scroll()
        .py(px(10.))
        .border_t_1()
        .border_color(p.line)
        .font_family(MONO)
        .text_size(px(13.))
        .line_height(relative(1.65))
        .child(rows)
}

fn button(id: impl Into<ElementId>, label: &'static str, solid: bool, p: Palette) -> Stateful<Div> {
    div()
        .id(id)
        .px(px(14.))
        .min_h(px(36.))
        .flex()
        .items_center()
        .rounded(px(6.))
        .border_1()
        .cursor_pointer()
        .when(solid, |d| d.bg(p.key).border_color(p.key).text_color(p.onkey).font_weight(FontWeight::SEMIBOLD).hover(move |s| s.bg(p.fg)))
        .when(!solid, |d| d.border_color(p.soft).hover(move |s| s.bg(p.raise)))
        .child(label)
}

fn day_of(ts: i64) -> String {
    use chrono::{Local, TimeZone};
    let Some(d) = Local.timestamp_opt(ts, 0).single() else { return String::new() };
    let today = Local::now().date_naive();
    let day = d.date_naive();
    if day == today {
        "Today".into()
    } else if Some(day) == today.pred_opt() {
        "Yesterday".into()
    } else {
        d.format("%-d %B %Y").to_string()
    }
}

fn when(ts: i64) -> String {
    use chrono::{Local, TimeZone};
    Local.timestamp_opt(ts, 0).single().map(|d| d.format("%H:%M").to_string()).unwrap_or_default()
}

impl Render for Helix {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        let mut log = div().max_w(px(800.)).w_full().mx_auto().px(px(28.)).py(px(32.)).flex().flex_col().gap(px(18.));
        if self.log.items.is_empty() && !self.busy() {
            log = log.child(self.render_empty(p, cx));
        }
        let items = std::mem::take(&mut self.log.items);
        for (i, it) in items.iter().enumerate() {
            log = log.child(self.render_item(i, it, p, cx));
        }
        self.log.items = items;

        div()
            .size_full()
            .flex()
            .bg(p.bg)
            .text_color(p.fg)
            .font_family(SANS)
            .text_size(px(15.))
            .line_height(relative(1.6))
            .child(self.render_sidebar(p, cx))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(self.render_header(p))
                    .child(
                        div()
                            .id("scroll")
                            .flex_1()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .child(log)
                            .when(self.busy(), |d| d.child(self.render_working(p))),
                    )
                    .child(self.render_composer(p, window, cx)),
            )
    }
}
