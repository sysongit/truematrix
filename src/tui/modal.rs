//! Dialogs on top of the main view: encryption panel, prompts, verification.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use matrix_sdk::encryption::recovery::RecoveryState;
use matrix_sdk::encryption::verification::VerificationRequest;
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::sync::oneshot;
use unicode_width::UnicodeWidthStr;

use matrix_sdk_ui::timeline::TimelineEventItemId;

use super::actions::Confirm;
use super::app::{App, Level, Msg};
use crate::e2ee::{self, AuthRequest, VerifyAction, VerifyEvent};
use crate::sanitize;

pub enum Modal {
    /// Encryption status, with the actions that make sense right now.
    Encryption,
    Input {
        purpose: Purpose,
        text: String,
    },
    /// Something to read; any key closes.
    Info {
        title: String,
        lines: Vec<String>,
    },
    /// Shown once after setup: the user must save it.
    RecoveryKey(String),
    /// An operation is running.
    Busy(String),
    Verify {
        state: VerifyEvent,
        actions: UnboundedSender<VerifyAction>,
    },
    /// Pick a space to limit the room list to (0 = all rooms).
    Spaces {
        selected: usize,
    },
    /// A yes/no question.
    Confirm {
        text: String,
        action: Confirm,
    },
}

pub enum Purpose {
    RecoveryKey,
    /// The server wants the account password to change the identity.
    Password(oneshot::Sender<Option<String>>),
    /// Type "reset" to confirm an identity reset.
    ConfirmReset,
    /// A reaction (emoji or :shortcode:) for this message.
    React(TimelineEventItemId),
    /// A file to send.
    Upload,
    /// Your own name for someone.
    Nick(matrix_sdk::ruma::OwnedUserId),
}

impl Purpose {
    fn title(&self) -> &'static str {
        match self {
            Purpose::RecoveryKey => " Enter your recovery key ",
            Purpose::Password(_) => " Confirm with your account password ",
            Purpose::ConfirmReset => " Reset encryption identity ",
            Purpose::React(_) => " React ",
            Purpose::Upload => " Send a file ",
            Purpose::Nick(_) => " Your name for them ",
        }
    }

    fn masked(&self) -> bool {
        matches!(self, Purpose::RecoveryKey | Purpose::Password(_))
    }
}

/// What a background encryption operation reports back.
pub enum E2eeMsg {
    Auth(AuthRequest),
    /// Finished; maybe with a new recovery key to show.
    Done(Result<Option<String>, String>),
    Status(e2ee::Status),
    Verify(VerifyEvent),
    IncomingRequest(VerificationRequest),
}

impl App {
    pub fn on_e2ee(&mut self, msg: E2eeMsg) {
        match msg {
            E2eeMsg::Status(s) => self.e2ee = Some(s),
            E2eeMsg::Auth(AuthRequest::Password(answer)) => {
                self.modal = Some(Modal::Input {
                    purpose: Purpose::Password(answer),
                    text: String::new(),
                });
            }
            E2eeMsg::Auth(AuthRequest::Approve(url)) => {
                self.modal = Some(Modal::Info {
                    title: " Approve in your browser ".into(),
                    lines: vec![
                        "Your server asks you to approve this change. Open:".into(),
                        String::new(),
                        url.to_string(),
                        String::new(),
                        "Waiting up to 2 minutes… (this closes by itself)".into(),
                    ],
                });
            }
            E2eeMsg::Done(Ok(Some(key))) => {
                self.modal = Some(Modal::RecoveryKey(key));
                self.refresh_e2ee();
            }
            E2eeMsg::Done(Ok(None)) => {
                self.modal = None;
                self.status = Some((Level::Info, "Done".into(), std::time::Instant::now()));
                self.refresh_e2ee();
            }
            E2eeMsg::Done(Err(e)) => {
                self.modal = Some(Modal::Info {
                    title: " Encryption ".into(),
                    lines: vec![e],
                });
                self.refresh_e2ee();
            }
            E2eeMsg::Verify(ev) => {
                let finished = matches!(ev, VerifyEvent::Done | VerifyEvent::Cancelled(_));
                if let Some(Modal::Verify { state, .. }) = &mut self.modal {
                    // Withdrawn, or answered on another device, before we
                    // said anything: no need to make a fuss.
                    if matches!(state, VerifyEvent::Incoming { .. })
                        && matches!(ev, VerifyEvent::Cancelled(_))
                    {
                        self.modal = None;
                        self.status = Some((
                            Level::Info,
                            "A verification request was withdrawn or answered on another device"
                                .into(),
                            std::time::Instant::now(),
                        ));
                        return;
                    }
                    *state = ev;
                }
                if finished {
                    self.refresh_e2ee();
                }
            }
            E2eeMsg::IncomingRequest(req) => {
                // One at a time. A newer request replaces one we haven't
                // answered yet (dropping its channel declines it); a running
                // verification isn't interrupted.
                let busy = match &self.modal {
                    Some(Modal::Verify { state, .. }) => {
                        matches!(state, VerifyEvent::Waiting(_) | VerifyEvent::Emojis(_))
                    }
                    Some(Modal::Input { .. } | Modal::Busy(_) | Modal::RecoveryKey(_)) => true,
                    _ => false,
                };
                if !busy {
                    self.start_verification(req, true);
                }
            }
        }
    }

    /// Re-read the encryption status in the background.
    pub fn refresh_e2ee(&self) {
        let client = self.client.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            // Give the server a moment to reflect a just-finished change.
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if let Ok(s) = e2ee::status(&client).await {
                let _ = tx.send(Msg::E2ee(E2eeMsg::Status(s)));
            }
        });
    }

    pub fn open_spaces(&mut self) {
        let selected = match &self.space {
            Some((id, _)) => self
                .spaces
                .iter()
                .position(|s| &s.space_room.room_id == id)
                .map_or(0, |i| i + 1),
            None => 0,
        };
        self.modal = Some(Modal::Spaces { selected });
    }

    fn start_verification(&mut self, req: VerificationRequest, incoming: bool) {
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let (act_tx, act_rx) = mpsc::unbounded_channel();
        let tx = self.tx.clone();
        tokio::spawn(e2ee::run_verification(
            self.client.clone(),
            req,
            incoming,
            ev_tx,
            act_rx,
        ));
        tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                if tx.send(Msg::E2ee(E2eeMsg::Verify(ev))).is_err() {
                    break;
                }
            }
        });
        self.modal = Some(Modal::Verify {
            state: VerifyEvent::Waiting("Starting…".into()),
            actions: act_tx,
        });
    }

    pub fn request_verification(&mut self) {
        let client = self.client.clone();
        let tx = self.tx.clone();
        self.modal = Some(Modal::Busy("Sending a verification request…".into()));
        tokio::spawn(async move {
            match e2ee::request_self_verification(&client).await {
                Ok(req) => {
                    let _ = tx.send(Msg::StartVerification(req));
                }
                Err(e) => {
                    let _ = tx.send(Msg::E2ee(E2eeMsg::Done(Err(format!("{e:#}")))));
                }
            }
        });
    }

    pub fn on_start_verification(&mut self, req: VerificationRequest) {
        self.start_verification(req, false);
    }

    /// Run an encryption operation in the background, with a "busy" dialog.
    fn spawn_op<F, Fut>(&mut self, what: &str, op: F)
    where
        F: FnOnce(matrix_sdk::Client, UnboundedSender<AuthRequest>) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<Option<String>>> + Send + 'static,
    {
        self.modal = Some(Modal::Busy(what.to_owned()));
        let client = self.client.clone();
        let tx = self.tx.clone();
        let (auth_tx, mut auth_rx) = mpsc::unbounded_channel();
        let tx2 = tx.clone();
        tokio::spawn(async move {
            while let Some(a) = auth_rx.recv().await {
                if tx2.send(Msg::E2ee(E2eeMsg::Auth(a))).is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let res = op(client, auth_tx).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::E2ee(E2eeMsg::Done(res)));
        });
    }

    /// Keys while a dialog is open.
    pub fn on_modal_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let cancel = k.code == KeyCode::Esc || (ctrl && k.code == KeyCode::Char('g'));
        let Some(modal) = self.modal.take() else {
            return;
        };
        match modal {
            Modal::Encryption => {
                if cancel || k.code == KeyCode::Char('q') {
                    return;
                }
                self.modal = Some(Modal::Encryption);
                self.on_encryption_key(k);
            }
            Modal::Input { purpose, mut text } => {
                if cancel {
                    if let Purpose::Password(answer) = purpose {
                        let _ = answer.send(None);
                    }
                    return;
                }
                match k.code {
                    KeyCode::Enter => self.submit_input(purpose, text),
                    KeyCode::Backspace => {
                        text.pop();
                        self.modal = Some(Modal::Input { purpose, text });
                    }
                    KeyCode::Char('u') if ctrl => {
                        self.modal = Some(Modal::Input {
                            purpose,
                            text: String::new(),
                        })
                    }
                    KeyCode::Char(c) if !ctrl => {
                        text.push(c);
                        self.modal = Some(Modal::Input { purpose, text });
                    }
                    _ => self.modal = Some(Modal::Input { purpose, text }),
                }
            }
            Modal::Info { .. } => {}
            Modal::RecoveryKey(key) => {
                // Only Enter, so a stray key doesn't hide it.
                if k.code != KeyCode::Enter {
                    self.modal = Some(Modal::RecoveryKey(key));
                }
            }
            Modal::Busy(text) => self.modal = Some(Modal::Busy(text)),
            Modal::Spaces { selected } => {
                let ctrl = k
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL);
                let n = self.spaces.len() + 1;
                let selected = match k.code {
                    KeyCode::Up | KeyCode::Char('k') => (selected + n - 1) % n,
                    KeyCode::Char('p') if ctrl => (selected + n - 1) % n,
                    KeyCode::Down | KeyCode::Char('j') => (selected + 1) % n,
                    KeyCode::Char('n') if ctrl => (selected + 1) % n,
                    KeyCode::Enter => {
                        let id = selected
                            .checked_sub(1)
                            .and_then(|i| self.spaces.get(i))
                            .map(|s| s.space_room.room_id.clone());
                        self.set_space(id);
                        return;
                    }
                    _ if cancel => return,
                    _ => selected,
                };
                self.modal = Some(Modal::Spaces { selected });
            }
            Modal::Confirm { text, action } => match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.confirmed(action),
                KeyCode::Char('n') | KeyCode::Char('N') => {}
                _ if cancel => {}
                _ => self.modal = Some(Modal::Confirm { text, action }),
            },
            Modal::Verify { state, actions } => {
                let send = |a| {
                    let _ = actions.send(a);
                };
                let mut keep = true;
                match (&state, k.code) {
                    (VerifyEvent::Done | VerifyEvent::Cancelled(_), _) => keep = false,
                    (VerifyEvent::Incoming { .. }, KeyCode::Char('a')) => {
                        send(VerifyAction::Accept)
                    }
                    (VerifyEvent::Incoming { .. }, KeyCode::Char('d')) => {
                        send(VerifyAction::Decline)
                    }
                    (VerifyEvent::Emojis(_), KeyCode::Char('y')) => send(VerifyAction::Match),
                    (VerifyEvent::Emojis(_), KeyCode::Char('n')) => send(VerifyAction::Mismatch),
                    _ if cancel => send(VerifyAction::Cancel),
                    _ => {}
                }
                if keep {
                    self.modal = Some(Modal::Verify { state, actions });
                }
            }
        }
    }

    pub fn on_modal_paste(&mut self, s: &str) {
        if let Some(Modal::Input { text, .. }) = &mut self.modal {
            text.push_str(&sanitize::line(s));
        }
    }

    fn on_encryption_key(&mut self, k: KeyEvent) {
        let st = self.e2ee.clone();
        let identity = st.as_ref().is_some_and(|s| s.identity);
        let verified = st.as_ref().is_some_and(|s| s.device_verified);
        match k.code {
            KeyCode::Char('s') if st.is_some() && !identity => {
                self.spawn_op("Setting up encryption…", |c, ask| async move {
                    e2ee::setup(&c, &ask).await.map(Some)
                });
            }
            KeyCode::Char('r') if identity => {
                self.modal = Some(Modal::Input {
                    purpose: Purpose::RecoveryKey,
                    text: String::new(),
                });
            }
            KeyCode::Char('v') if identity => self.request_verification(),
            KeyCode::Char('k') if verified => {
                self.spawn_op("Creating a recovery key…", |c, _| async move {
                    e2ee::enable_recovery(&c).await.map(Some)
                });
            }
            KeyCode::Char('R') if identity => {
                self.modal = Some(Modal::Input {
                    purpose: Purpose::ConfirmReset,
                    text: String::new(),
                });
            }
            _ => {}
        }
    }

    fn submit_input(&mut self, purpose: Purpose, text: String) {
        match purpose {
            Purpose::RecoveryKey => {
                self.spawn_op("Checking the recovery key…", move |c, _| async move {
                    e2ee::recover(&c, &text).await.map(|()| None)
                });
            }
            Purpose::Password(answer) => {
                let _ = answer.send(Some(text));
                self.modal = Some(Modal::Busy("Confirming…".into()));
            }
            Purpose::React(item) => self.react(item, &text),
            Purpose::Upload => self.upload(text.trim()),
            Purpose::Nick(user) => self.set_name(crate::names::Target::User(user), &text),
            Purpose::ConfirmReset => {
                if text.trim() == "reset" {
                    self.spawn_op("Resetting encryption…", |c, ask| async move {
                        e2ee::reset(&c, &ask).await.map(Some)
                    });
                } else {
                    self.modal = Some(Modal::Encryption);
                }
            }
        }
    }
}

// ---- drawing ----

fn popup(f: &mut Frame, area: Rect, title: &str, lines: Vec<Line>, width: u16) -> Rect {
    let w = width.min(area.width);
    // Rough height: wrapped lines plus borders.
    let inner_w = w.saturating_sub(2).max(1) as usize;
    let rows: usize = lines
        .iter()
        .map(|l| l.width().div_ceil(inner_w).max(1))
        .sum();
    let h = (rows as u16 + 2).min(area.height);
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title.to_owned());
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    inner
}

fn key_hint(key: &str, text: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("  [{key}] "), Style::new().bold()),
        Span::raw(text.to_owned()),
    ])
}

pub fn draw(f: &mut Frame, app: &App, area: Rect) {
    let Some(modal) = &app.modal else { return };
    match modal {
        Modal::Encryption => {
            let mut lines = Vec::new();
            match &app.e2ee {
                None => lines.push(Line::raw("Checking…")),
                Some(st) => {
                    let yes_no = |b: bool, y: &str, n: &str| {
                        if b {
                            Span::styled(y.to_owned(), Style::new().green())
                        } else {
                            Span::styled(n.to_owned(), Style::new().yellow())
                        }
                    };
                    lines.push(Line::from(vec![
                        Span::raw("  Encryption identity:  "),
                        yes_no(st.identity, "set up", "not set up"),
                    ]));
                    lines.push(Line::from(vec![
                        Span::raw("  This device:          "),
                        yes_no(st.device_verified, "verified", "not verified"),
                    ]));
                    lines.push(Line::from(vec![
                        Span::raw("  Recovery key:         "),
                        yes_no(
                            st.recovery == RecoveryState::Enabled,
                            e2ee::recovery_label(st.recovery),
                            e2ee::recovery_label(st.recovery),
                        ),
                    ]));
                    lines.push(Line::from(vec![
                        Span::raw("  Key backup:           "),
                        Span::raw(e2ee::backup_label(st.backup)),
                    ]));
                    lines.push(Line::raw(""));
                    if !st.identity {
                        lines.push(Line::raw(
                            "Set up encryption to verify your devices and keep a backup of \
                             your message keys.",
                        ));
                        lines.push(key_hint("s", "set up encryption"));
                    } else {
                        if !st.device_verified {
                            lines.push(Line::raw(
                                "Verify this device to read your message history and be \
                                 trusted by others:",
                            ));
                        }
                        lines.push(key_hint("r", "enter recovery key"));
                        if st.other_devices || !st.device_verified {
                            lines.push(key_hint("v", "verify with another device (emoji)"));
                        }
                        if st.device_verified {
                            let what = if st.recovery == RecoveryState::Enabled {
                                "create a new recovery key"
                            } else {
                                "create a recovery key"
                            };
                            lines.push(key_hint("k", what));
                        }
                        lines.push(key_hint("R", "reset everything (lost all devices and key)"));
                    }
                }
            }
            lines.push(key_hint("Esc", "close"));
            popup(f, area, " Encryption ", lines, 76);
        }
        Modal::Input { purpose, text } => {
            let shown = if purpose.masked() {
                "•".repeat(text.chars().count())
            } else {
                text.clone()
            };
            let hint = match purpose {
                Purpose::RecoveryKey => "Type or paste it (spaces don't matter), then Enter.",
                Purpose::Password(_) => "Your account password, then Enter. Esc cancels.",
                Purpose::React(_) => "An emoji, or a shortcode like :+1: :heart: :tada: :eyes:",
                Purpose::Upload => "Path of the file (~ for your home folder)",
                Purpose::Nick(_) => "Only you see it. Empty: back to their own name",
                Purpose::ConfirmReset => {
                    "Creates a new identity: contacts see it changed, your other devices \
                     must be verified again, and messages you can't read now are lost. \
                     Type \"reset\" and Enter to go on, Esc to cancel."
                }
            };
            let lines = vec![
                Line::raw(hint),
                Line::raw(""),
                Line::from(vec![
                    Span::styled("> ", Style::new().bold()),
                    Span::raw(shown.clone()),
                ]),
            ];
            let inner = popup(f, area, purpose.title(), lines, 70);
            let y = inner.y + inner.height.saturating_sub(1);
            f.set_cursor_position(Position::new(inner.x + 2 + shown.width() as u16, y));
        }
        Modal::Info { title, lines } => {
            let mut l: Vec<Line> = lines.iter().map(|s| Line::raw(s.clone())).collect();
            l.push(Line::raw(""));
            l.push(Line::styled("(any key closes)", Style::new().dark_gray()));
            popup(f, area, title, l, 76);
        }
        Modal::RecoveryKey(key) => {
            let lines = vec![
                Line::raw("This is your recovery key:"),
                Line::raw(""),
                Line::styled(format!("   {key}"), Style::new().bold()),
                Line::raw(""),
                Line::raw(
                    "Save it in a password manager now. You'll need it to read your \
                     messages on a new device when no other device is around.",
                ),
                Line::raw(""),
                Line::styled("Press Enter once it's saved.", Style::new().dark_gray()),
            ];
            popup(f, area, " Recovery key ", lines, 76);
        }
        Modal::Busy(text) => {
            popup(f, area, " Please wait ", vec![Line::raw(text.clone())], 50);
        }
        Modal::Spaces { selected } => {
            let active = app.space.as_ref().map(|(id, _)| id);
            let item = |i: usize, label: String, on: bool| {
                let mark = if on { "● " } else { "  " };
                let line = Line::raw(format!("{mark}{label}"));
                if i == *selected {
                    line.style(Style::new().add_modifier(ratatui::style::Modifier::REVERSED))
                } else {
                    line
                }
            };
            let mut lines = vec![item(0, "All rooms".into(), active.is_none())];
            for (i, s) in app.spaces.iter().enumerate() {
                let indent = "  ".repeat(s.level as usize);
                let label = format!(
                    "{indent}{} ({})",
                    sanitize::line(&s.space_room.display_name),
                    s.descendants.len()
                );
                lines.push(item(i + 1, label, active == Some(&s.space_room.room_id)));
            }
            if app.spaces.is_empty() {
                lines.push(Line::styled(
                    "  (you're not in any space)",
                    Style::new().dark_gray(),
                ));
            }
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                "↑ ↓ choose, Enter show its rooms, Esc close",
                Style::new().dark_gray(),
            ));
            popup(f, area, " Spaces ", lines, 50);
        }
        Modal::Confirm { text, .. } => {
            popup(f, area, " Confirm ", vec![Line::raw(text.clone())], 60);
        }
        Modal::Verify { state, .. } => {
            let mut lines = Vec::new();
            match state {
                VerifyEvent::Incoming { from } => {
                    lines.push(Line::raw(format!("{from} wants to verify with you.")));
                    lines.push(Line::raw(""));
                    lines.push(key_hint("a", "accept"));
                    lines.push(key_hint("d", "decline"));
                }
                VerifyEvent::Waiting(text) => {
                    lines.push(Line::raw(text.clone()));
                    lines.push(Line::raw(""));
                    lines.push(key_hint("Esc", "cancel"));
                }
                VerifyEvent::Emojis(list) => {
                    lines.push(Line::raw(
                        "Check that the other side shows the same emojis, in the same order:",
                    ));
                    lines.push(Line::raw(""));
                    let cell = 10;
                    let mut sym = String::from("  ");
                    let mut names = String::from("  ");
                    for (s, d) in list {
                        // Emoji widths vary between terminals; pad by our guess.
                        sym.push_str(s);
                        sym.push_str(&" ".repeat(cell - s.width().min(cell)));
                        let d = sanitize::line(d);
                        names.push_str(&d);
                        names.push_str(&" ".repeat(cell.saturating_sub(d.width()).max(1)));
                    }
                    lines.push(Line::styled(sym, Style::new().bold()));
                    lines.push(Line::raw(names));
                    lines.push(Line::raw(""));
                    lines.push(key_hint("y", "they match"));
                    lines.push(key_hint("n", "they don't match"));
                }
                VerifyEvent::Done => {
                    lines.push(Line::styled("Verified.", Style::new().green().bold()));
                    lines.push(Line::styled("(any key closes)", Style::new().dark_gray()));
                }
                VerifyEvent::Cancelled(why) => {
                    lines.push(Line::raw(format!("Verification stopped: {why}")));
                    lines.push(Line::styled("(any key closes)", Style::new().dark_gray()));
                }
            }
            popup(f, area, " Verification ", lines, 76);
        }
    }
}
