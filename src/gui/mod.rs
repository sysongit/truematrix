//! The graphical interface: one window, drawn with OpenGL (or by the
//! processor where there's no GPU), on top of the same app state and logic as the terminal interface. Keys go through the
//! terminal interface's bindings (translated); the mouse does what they do.
//!
//! The window has no decorations from the desktop: it draws its own buttons,
//! moves by its top bar and resizes by its edges.

mod anim;
mod gl;
mod keys;
mod overlay;
pub mod paint;
mod soft;
mod text;
mod theme;
mod view;

use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode};
use tokio::sync::mpsc;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::ModifiersState;
use winit::window::{CursorIcon, ResizeDirection, Window, WindowAttributes, WindowId};

use crate::session::Session;
use crate::tui::app::{App, Msg};
use crate::tui::images::Images;
use crate::tui::modal::Modal;
use anim::Anims;
use paint::Canvas;
use text::Fonts;
use view::{Action, Frame, ViewState};

pub async fn run(session: Session, opts: crate::tui::Options) -> Result<()> {
    // Fonts load while the session starts.
    let (family, mono) = {
        let c = crate::config::get();
        (c.font.clone(), c.font_mono.clone())
    };
    let fonts = std::thread::spawn(move || Fonts::load(family, mono));
    let event_loop = {
        let mut b = EventLoop::<Msg>::with_user_event();
        winit::platform::wayland::EventLoopBuilderExtWayland::with_any_thread(&mut b, true);
        winit::platform::x11::EventLoopBuilderExtX11::with_any_thread(&mut b, true);
        b.build()
            .context("opening a window (is there a display? --tui uses the terminal instead)")?
    };

    let mut core = crate::tui::start(session).await?;
    let mut app = core.app(Images::pixels(opts.images != crate::tui::ImageMode::Off));
    app.gui = true;
    app.mouse = true;
    // Background updates wake the window's loop.
    let mut rx = std::mem::replace(&mut core.rx, mpsc::unbounded_channel().1);
    let proxy = event_loop.create_proxy();
    tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if proxy.send_event(m).is_err() {
                break;
            }
        }
    });

    let fonts = Fonts::new(
        fonts
            .join()
            .map_err(|_| anyhow::anyhow!("loading fonts failed"))?,
    );
    let mut gui = Gui {
        app,
        window: None,
        painter: None,
        canvas: Canvas::new(),
        fonts,
        anims: Anims::new(),
        st: ViewState::default(),
        mods: ModifiersState::empty(),
        mouse: None,
        hits: Vec::new(),
        hovered: None,
        last_click: None,
        wheel: 0.0,
        zoom: 1.0,
        last_wheel: None,
        error: None,
        next_frame: None,
    };
    let res = event_loop.run_app(&mut gui);
    let error = gui.error.take();
    drop(gui);
    core.stop().await;
    res.context("running the window")?;
    match error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// What puts frames on screen.
enum Painter {
    Gl(Box<gl::Painter>),
    Soft(soft::Painter),
}

impl Painter {
    /// Open the window, with OpenGL if it's there for real. The `gpu`
    /// setting forces either way.
    fn open(el: &ActiveEventLoop, attrs: WindowAttributes) -> Result<(Rc<Window>, Painter)> {
        let gpu = crate::config::get().gpu;
        if gpu != Some(false) {
            match gl::Painter::open(el, attrs.clone(), gpu == Some(true)) {
                Ok((w, p)) => return Ok((w, Painter::Gl(Box::new(p)))),
                Err(e) => tracing::warn!("no GPU drawing, using the processor: {e:#}"),
            }
        }
        let window = Rc::new(el.create_window(attrs).context("creating the window")?);
        let p = soft::Painter::new(window.clone())?;
        tracing::info!("drawing with the processor");
        Ok((window, Painter::Soft(p)))
    }

    /// Whether showing a frame waits for the screen: then the next one can
    /// be asked for right away.
    fn paced(&self) -> bool {
        match self {
            Painter::Gl(p) => p.paced,
            Painter::Soft(p) => p.paced,
        }
    }

    fn draw(&mut self, c: &Canvas, fonts: &mut Fonts, window: &Window) -> Result<()> {
        match self {
            Painter::Gl(p) => p.draw(c, fonts, window),
            Painter::Soft(p) => p.draw(c, fonts, window),
        }
    }
}

struct Gui {
    app: App,
    /// Before the window: it draws on it, so it goes first.
    painter: Option<Painter>,
    window: Option<Rc<Window>>,
    canvas: Canvas,
    fonts: Fonts,
    anims: Anims,
    st: ViewState,
    mods: ModifiersState,
    mouse: Option<(f32, f32)>,
    /// What can be clicked, from the last frame (topmost last).
    hits: Vec<(paint::Rect, Action)>,
    /// Index of the hit under the pointer, to redraw only when it changes.
    hovered: Option<usize>,
    last_click: Option<(Instant, (f32, f32))>,
    /// Wheel movement not yet a whole line.
    wheel: f32,
    /// C-+ / C-- on top of the scale setting.
    zoom: f32,
    last_wheel: Option<(Instant, MouseScrollDelta)>,
    error: Option<anyhow::Error>,
    /// Draw again then (an animation runs).
    next_frame: Option<Instant>,
}

impl ApplicationHandler<Msg> for Gui {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let mut attrs = Window::default_attributes()
            .with_title("truematrix")
            .with_decorations(false)
            .with_inner_size(LogicalSize::new(1120.0, 740.0))
            .with_min_inner_size(LogicalSize::new(420.0, 320.0));
        attrs = winit::platform::wayland::WindowAttributesExtWayland::with_name(
            attrs,
            "truematrix",
            "truematrix",
        );
        attrs = winit::platform::x11::WindowAttributesExtX11::with_name(
            attrs,
            "truematrix",
            "truematrix",
        );
        match Painter::open(el, attrs) {
            Ok((window, painter)) => {
                // A scale setting other than the screen's: the window's
                // size follows it.
                if let Some(s) = crate::config::get().scale {
                    let k = s as f64 / window.scale_factor();
                    if (k - 1.0).abs() > 0.01 {
                        let size = |w: f64, h: f64| {
                            LogicalSize::new(w * k, h * k).to_physical::<u32>(window.scale_factor())
                        };
                        window.set_min_inner_size(Some(size(420.0, 320.0)));
                        let _ = window.request_inner_size(size(1120.0, 740.0));
                    }
                }
                self.window = Some(window);
                self.painter = Some(painter);
                self.redraw();
            }
            Err(e) => {
                self.error = Some(e);
                el.exit();
            }
        }
    }

    fn new_events(&mut self, _el: &ActiveEventLoop, cause: StartCause) {
        if let StartCause::ResumeTimeReached { .. } = cause {
            self.app.tick();
            self.redraw();
        }
    }

    fn user_event(&mut self, _el: &ActiveEventLoop, msg: Msg) {
        self.app.on_msg(msg);
        self.redraw();
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, ev: WindowEvent) {
        match ev {
            WindowEvent::CloseRequested => self.app.quit(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => self.redraw(),
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.draw() {
                    self.error = Some(e);
                    el.exit();
                }
                // Redraws can come after `about_to_wait`: schedule the next
                // animation frame here too.
                self.schedule(el);
            }
            WindowEvent::Focused(f) => {
                self.app.on_event(if f {
                    Event::FocusGained
                } else {
                    Event::FocusLost
                });
                self.redraw();
            }
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::CursorMoved { position, .. } => {
                self.mouse = Some((position.x as f32, position.y as f32));
                self.update_hover();
            }
            WindowEvent::CursorLeft { .. } => {
                self.mouse = None;
                self.hovered = None;
                self.redraw();
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button,
                ..
            } => self.on_click(button),
            WindowEvent::MouseWheel { delta, .. } => {
                // Some X servers report each notch twice, at once.
                let now = Instant::now();
                let twice = matches!(delta, MouseScrollDelta::LineDelta(..))
                    && self.last_wheel.is_some_and(|(t, d)| {
                        d == delta && now.duration_since(t) < Duration::from_millis(1)
                    });
                self.last_wheel = Some((now, delta));
                if !twice {
                    self.on_wheel(delta);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if self.app.lightbox.is_some() {
                    if event.state.is_pressed() {
                        self.app.lightbox = None;
                        self.redraw();
                    }
                    return;
                }
                match keys::translate(&event, self.mods) {
                    Some(keys::Input::Keys(ks)) => {
                        for k in ks {
                            self.app.on_event(Event::Key(k));
                        }
                        self.redraw();
                    }
                    Some(keys::Input::Paste) => self.paste(false),
                    Some(keys::Input::Zoom(z)) => self.zoom(z),
                    None => {}
                }
            }
            WindowEvent::DroppedFile(path) => {
                if self.app.selected.is_some() {
                    self.app.upload(&path.to_string_lossy());
                }
                self.redraw();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        if self.app.quitting() {
            el.exit();
            return;
        }
        self.schedule(el);
    }
}

impl Gui {
    /// Wake up for the next animation frame or status expiry.
    fn schedule(&self, el: &ActiveEventLoop) {
        let mut wake = self.app.status_expires();
        if let Some(t) = self.next_frame {
            wake = Some(wake.map_or(t, |w| w.min(t)));
        }
        el.set_control_flow(match wake {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        });
    }

    fn redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn draw(&mut self) -> Result<()> {
        let scale = self.scale();
        let (Some(window), Some(painter)) = (&self.window, &mut self.painter) else {
            return Ok(());
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }
        self.canvas.begin(size.width, size.height);
        self.fonts.scale = scale;
        let hc = crate::config::high_contrast();
        self.fonts.high_contrast = hc;
        self.anims.instant = hc;
        self.canvas.high_contrast = hc;
        self.canvas.line = scale.round().max(1.0);
        self.st.maximized = window.is_maximized();
        self.anims.begin_frame();
        let started = Instant::now();
        let mut fr = Frame {
            c: &mut self.canvas,
            f: &mut self.fonts,
            an: &mut self.anims,
            mouse: self.mouse,
            real_mouse: self.mouse,
            hits: Vec::new(),
            st: &mut self.st,
            s: scale,
        };
        view::draw(&mut fr, &mut self.app);
        self.hits = std::mem::take(&mut fr.hits);
        self.fonts.end_frame();

        let laid = started.elapsed();
        painter.draw(&self.canvas, &mut self.fonts, window)?;
        let paced = painter.paced();
        tracing::debug!("layout: {laid:?}, frame: {:?}", started.elapsed());

        self.app.after_draw();
        self.hovered = self.hit_index();
        // While something moves: the next frame as soon as the screen takes
        // one; where nothing waits for the screen, at its refresh rate.
        self.next_frame = None;
        if self.anims.active || self.st.animating {
            if paced {
                window.request_redraw();
            } else {
                let hz = window
                    .current_monitor()
                    .and_then(|m| m.refresh_rate_millihertz())
                    .map_or(60.0, |mhz| mhz as f64 / 1000.0)
                    .clamp(24.0, 500.0);
                self.next_frame = Some(Instant::now() + Duration::from_secs_f64(1.0 / hz));
            }
        }
        self.update_cursor();
        Ok(())
    }

    fn hit_index(&self) -> Option<usize> {
        let m = self.mouse?;
        self.hits.iter().rposition(|(r, _)| r.contains(m))
    }

    fn update_hover(&mut self) {
        let h = self.hit_index();
        if h != self.hovered {
            self.hovered = h;
            self.redraw();
        }
        self.update_cursor();
    }

    /// Which window edge the pointer is on, for resizing.
    fn edge(&self) -> Option<ResizeDirection> {
        let window = self.window.as_ref()?;
        if window.is_maximized() {
            return None;
        }
        let (x, y) = self.mouse?;
        let size = window.inner_size();
        let (w, h) = (size.width as f32, size.height as f32);
        let d = 6.0 * self.scale();
        let (l, r, t, b) = (x < d, x >= w - d, y < d, y >= h - d);
        Some(match (l, r, t, b) {
            (true, _, true, _) => ResizeDirection::NorthWest,
            (_, true, true, _) => ResizeDirection::NorthEast,
            (true, _, _, true) => ResizeDirection::SouthWest,
            (_, true, _, true) => ResizeDirection::SouthEast,
            (true, ..) => ResizeDirection::West,
            (_, true, ..) => ResizeDirection::East,
            (_, _, true, _) => ResizeDirection::North,
            (_, _, _, true) => ResizeDirection::South,
            _ => return None,
        })
    }

    fn update_cursor(&self) {
        let Some(window) = &self.window else { return };
        let icon = match self.edge() {
            Some(d) => CursorIcon::from(d),
            None => match self.hovered.and_then(|i| self.hits.get(i)) {
                Some((_, a)) if a.pointer() => CursorIcon::Pointer,
                Some((_, Action::Composer)) => CursorIcon::Text,
                _ => CursorIcon::Default,
            },
        };
        window.set_cursor(icon);
    }

    fn on_click(&mut self, button: MouseButton) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if self.app.lightbox.is_some() {
            self.app.lightbox = None;
            self.redraw();
            return;
        }
        match button {
            MouseButton::Left => {}
            MouseButton::Middle => {
                self.paste(true);
                return;
            }
            _ => return,
        }
        if let Some(dir) = self.edge() {
            let _ = window.drag_resize_window(dir);
            return;
        }
        let Some(m) = self.mouse else { return };
        let double = self
            .last_click
            .is_some_and(|(t, p)| t.elapsed() < Duration::from_millis(400) && dist(p, m) < 6.0);
        self.last_click = Some((Instant::now(), m));
        let action = self
            .hit_index()
            .and_then(|i| self.hits.get(i))
            .map(|(_, a)| a.clone());
        match action {
            Some(a) => self.act(a, double, &window),
            None => {
                // Clicking elsewhere ends a message selection.
                if let Some(v) = self.app.view_mut() {
                    v.selected = None;
                }
            }
        }
        self.redraw();
    }

    fn act(&mut self, a: Action, double: bool, window: &Window) {
        let app = &mut self.app;
        match a {
            Action::Drag if double => window.set_maximized(!window.is_maximized()),
            Action::Drag => {
                let _ = window.drag_window();
            }
            Action::Minimize => window.set_minimized(true),
            Action::Maximize => window.set_maximized(!window.is_maximized()),
            Action::Close => app.quit(),
            Action::Room(id) => app.select(id),
            Action::Keys(ks) => {
                for k in ks {
                    app.on_event(Event::Key(k));
                }
            }
            Action::Message(uid) => {
                if let Some(v) = app.view_mut() {
                    v.selected = if v.selected.as_ref() == Some(&uid) {
                        None
                    } else {
                        Some(uid)
                    };
                }
            }
            Action::MessageKeys(uid, ks) => {
                if let Some(v) = app.view_mut() {
                    v.selected = Some(uid);
                }
                for k in ks {
                    app.on_event(Event::Key(k));
                }
            }
            Action::React(uid, key) => {
                let ev = app.view().and_then(|v| {
                    v.items
                        .iter()
                        .find(|i| i.unique_id().0 == uid)
                        .and_then(|i| i.as_event().map(|e| e.identifier()))
                });
                if let Some(item) = ev {
                    app.react(item, &key);
                }
            }
            Action::Composer => {
                if let (Some((tx, x, y)), Some(m)) = (&self.st.composer, self.mouse)
                    && let Some(i) = tx.hit(m.0 - x, m.1 - y)
                {
                    let len = app.composer.text().chars().count();
                    app.composer.set_cursor(i.min(len));
                }
                if let Some(v) = app.view_mut() {
                    v.selected = None;
                }
            }
            Action::Attach => pick_file(app),
            Action::Switch(n) => {
                if let Some(sw) = &mut app.switcher {
                    sw.selected = n;
                }
                app.on_event(Event::Key(keys::plain(KeyCode::Enter)));
            }
            Action::Emoji(i) => {
                if let Some(p) = app.emoji_picker() {
                    app.emoji_sel = (p.query, i);
                    app.on_event(Event::Key(keys::plain(KeyCode::Tab)));
                }
            }
            Action::SpaceChoice(i) => {
                if let Some(Modal::Spaces { selected }) = &mut app.modal {
                    *selected = i;
                }
                app.on_event(Event::Key(keys::plain(KeyCode::Enter)));
            }
            Action::Copy(text) => {
                crate::clipboard::copy(&text);
                app.on_msg(Msg::Status(crate::tui::app::Level::Info, "Copied".into()));
            }
            Action::CloseLightbox => app.lightbox = None,
            Action::ScrollBottom => {
                if let Some(v) = app.view_mut() {
                    v.scroll = 0;
                    v.selected = None;
                }
            }
            Action::Command(c) => {
                app.command(&c);
            }
            Action::Nothing => {}
        }
    }

    fn on_wheel(&mut self, delta: MouseScrollDelta) {
        let lh = self.st.line_h.max(1.0);
        // In lines; up is positive.
        let lines = match delta {
            MouseScrollDelta::LineDelta(_, y) => y * 3.0,
            MouseScrollDelta::PixelDelta(PhysicalPosition { y, .. }) => y as f32 / lh,
        };
        if self.mods.control_key() {
            self.wheel += lines / 3.0;
            let n = self.wheel.trunc();
            self.wheel -= n;
            if n != 0.0 {
                self.zoom(n.signum() as i8);
            }
            return;
        }
        let app = &mut self.app;
        if app.show_help {
            self.wheel += lines;
            let n = self.wheel.trunc();
            self.wheel -= n;
            app.help_scroll = (app.help_scroll as i64 - n as i64).max(0) as usize;
            self.redraw();
            return;
        }
        if app.modal.is_some() || app.switcher.is_some() || app.lightbox.is_some() {
            return;
        }
        let Some(m) = self.mouse else { return };
        if self.st.list_area.contains(m) {
            self.st.list_scroll -= lines * lh;
        } else if let Some(v) = app.view_mut() {
            self.wheel += lines;
            let n = self.wheel.trunc();
            self.wheel -= n;
            v.scroll = (v.scroll as i64 + n as i64).max(0) as usize;
        }
        self.redraw();
    }

    fn paste(&mut self, primary: bool) {
        if let Some(text) = crate::clipboard::paste(primary) {
            self.app.on_event(Event::Paste(text));
            self.redraw();
        }
    }
}

/// Scale bounds, and one step of C-+ / C--.
const MIN_SCALE: f32 = 0.5;
const MAX_SCALE: f32 = 4.0;
const ZOOM_STEP: f32 = 1.1;

impl Gui {
    /// Device pixels per logical pixel: the setting, else the screen's,
    /// times the text size setting and C-+ / C--.
    fn scale(&self) -> f32 {
        self.unclamped_scale().clamp(MIN_SCALE, MAX_SCALE)
    }

    fn unclamped_scale(&self) -> f32 {
        let c = crate::config::get();
        let base = c.scale.unwrap_or_else(|| {
            self.window
                .as_ref()
                .map_or(1.0, |w| w.scale_factor() as f32)
        });
        let text = c.font_size.map_or(1.0, |s| (s / 14.0).clamp(0.6, 3.0));
        base * text * self.zoom
    }

    fn zoom(&mut self, z: i8) {
        self.zoom = match z {
            0 => 1.0,
            1 => self.zoom * ZOOM_STEP,
            _ => self.zoom / ZOOM_STEP,
        };
        // Stop at the bounds, so the way back takes no extra steps.
        let s = self.unclamped_scale();
        self.zoom *= s.clamp(MIN_SCALE, MAX_SCALE) / s;
        let pct = (self.scale() * 100.0).round();
        self.app.on_msg(Msg::Status(
            crate::tui::app::Level::Info,
            format!("Scale {pct}%"),
        ));
        self.redraw();
    }
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// Ask for a file to send with the desktop's file chooser (zenity or
/// kdialog); without one, ask for its path.
fn pick_file(app: &mut App) {
    if app.selected.is_none() {
        return;
    }
    let tool = [
        ("zenity", &["--file-selection", "--title=send a file"][..]),
        ("kdialog", &["--getopenfilename", "."][..]),
    ]
    .into_iter()
    .find(|(t, _)| crate::tui::caca::has(t));
    let Some((tool, args)) = tool else {
        app.on_event(Event::Key(keys::ctrl('x')));
        app.on_event(Event::Key(keys::ctrl('f')));
        return;
    };
    let tx = app.tx.clone();
    std::thread::spawn(move || {
        let out = std::process::Command::new(tool)
            .args(args)
            .stderr(std::process::Stdio::null())
            .output();
        if let Ok(out) = out
            && out.status.success()
        {
            let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !path.is_empty() {
                let _ = tx.send(Msg::Upload(path.into()));
            }
        }
    });
}
