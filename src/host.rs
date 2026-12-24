//! The window on the user's desktop. Forwards input to the compositor.

use crate::compositor::{self, Event, Grab, Pace};
use crate::config::{FrameGen, Mode};
use crate::gpu::{Gpu, dmabuf, present::Surface};
use crate::render::{Mailbox, Renderer, Timing};
use anyhow::{Context, Result, anyhow};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use smithay::reexports::calloop::channel::{Sender, channel};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::thread::JoinHandle;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::window::{CursorGrabMode, CursorIcon, CustomCursor, Fullscreen, Window, WindowId};

/// What the other threads ask of the window.
pub enum HostRequest {
    Title(String),
    HideCursor,
    DefaultCursor,
    Cursor { size: (u32, u32), hotspot: (u32, u32), rgba: Vec<u8> },
    Grab(Grab),
    /// A thread finished: the game ended or something failed.
    Exit(Result<()>),
}

pub struct Session {
    pub source: Source,
    pub mode: Mode,
    pub screen: (u32, u32),
    pub window: Option<(u32, u32)>,
    pub fullscreen: bool,
    pub sixty_fps: bool,
    pub frame_gen: FrameGen,
}

/// Where the pictures come from.
pub enum Source {
    Game(Command),
    Recording(PathBuf, crate::video::Range),
}

struct App {
    session: Option<Session>,
    proxy: EventLoopProxy<HostRequest>,
    mailbox: Arc<Mailbox>,
    running: Option<Running>,
    /// The modifier keys that are down. Not every display server reports them reliably.
    modifiers: Vec<KeyCode>,
    refresh: u32,
    result: Result<()>,
}

// Fields drop in order: threads are joined before the window goes away.
struct Running {
    events: Sender<Event>,
    /// Frames on the screen for each one of the game.
    frames: u32,
    sixty_fps: bool,
    renderer: Option<JoinHandle<()>>,
    compositor: Option<JoinHandle<()>>,
    window: Window,
}

pub fn run(session: Session) -> Result<()> {
    let event_loop = EventLoop::<HostRequest>::with_user_event().build().context("connecting to the desktop")?;
    let mut app = App {
        session: Some(session),
        proxy: event_loop.create_proxy(),
        mailbox: Default::default(),
        running: None,
        modifiers: vec![],
        refresh: 0,
        result: Ok(()),
    };
    event_loop.run_app(&mut app)?;
    app.mailbox.quit();
    if let Some(mut running) = app.running.take() {
        let _ = running.renderer.take().unwrap().join();
        let _ = running.compositor.take().unwrap().join();
    }
    app.result
}

/// Reports a thread's result, turning panics into errors as well.
fn spawn(name: &str, proxy: EventLoopProxy<HostRequest>, f: impl FnOnce() -> Result<()> + Send + 'static) -> Result<JoinHandle<()>> {
    let label = name.to_owned();
    Ok(std::thread::Builder::new().name(name.into()).spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
            .unwrap_or_else(|_| Err(anyhow!("internal error in the {label} thread")));
        let _ = proxy.send_event(HostRequest::Exit(result));
    })?)
}

impl App {
    fn start(&mut self, event_loop: &ActiveEventLoop, session: Session) -> Result<Running> {
        let size = session.window.unwrap_or_else(|| default_window_size(event_loop, session.screen));
        let mut attributes = Window::default_attributes()
            .with_title("Linux Visual Processor")
            .with_inner_size(PhysicalSize::new(size.0, size.1));
        if session.fullscreen {
            attributes = attributes.with_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        {
            use winit::platform::wayland::WindowAttributesExtWayland;
            attributes = WindowAttributesExtWayland::with_name(attributes, "linux-visual-processor", "lvp");
        }
        let window = event_loop.create_window(attributes).context("creating the window")?;
        let display = window.display_handle()?.as_raw();
        let gpu = Gpu::new(Some(display))?;
        // SAFETY: `Running` joins the render thread, which owns the surface, before the window drops.
        let surface = unsafe { Surface::new(&gpu, display, window.window_handle()?.as_raw())? };

        self.refresh = refresh_rate(event_loop, &window);
        self.mailbox.set_refresh(self.refresh);
        self.mailbox.resize(window.inner_size().into());

        let generator = session.frame_gen.enabled.then_some(session.frame_gen.generator);
        let frames = session.frame_gen.frames();
        let timing = Timing { generator, frames, sixty_fps: session.sixty_fps };
        let command = match session.source {
            Source::Game(command) => command,
            Source::Recording(path, range) => {
                let (events, receiver) = channel();
                let renderer = {
                    let (mailbox, events, mode) = (self.mailbox.clone(), events.clone(), session.mode);
                    spawn("render", self.proxy.clone(), move || {
                        Renderer::new(gpu, surface, mailbox, events, mode, timing)?.run()
                    })?
                };
                let mailbox = self.mailbox.clone();
                let player = spawn("player", self.proxy.clone(), move || {
                    crate::video::play(&path, &range, &mailbox, &receiver)
                })?;
                return Ok(Running { events, frames, sixty_fps: session.sixty_fps, renderer: Some(renderer), compositor: Some(player), window });
            }
        };
        let options = compositor::Options {
            command,
            screen: session.screen,
            pace: pace(self.refresh, frames, session.sixty_fps),
            formats: dmabuf::supported_formats(&gpu),
            render_node: gpu.render_node,
            keymap: crate::keymap::from_desktop(),
        };
        log::info!(
            "monitor runs at {:.2} Hz, the game is limited to {:.2} fps",
            self.refresh as f64 / 1000.0,
            options.pace.refresh as f64 / 1000.0
        );
        let (events, receiver) = channel();
        let renderer = {
            let (mailbox, events, mode) = (self.mailbox.clone(), events.clone(), session.mode);
            spawn("render", self.proxy.clone(), move || {
                Renderer::new(gpu, surface, mailbox, events, mode, timing)?.run()
            })?
        };
        let compositor = {
            let (mailbox, events, proxy) = (self.mailbox.clone(), events.clone(), self.proxy.clone());
            spawn("compositor", self.proxy.clone(), move || {
                let host = Box::new(move |request| drop(proxy.send_event(request)));
                compositor::run(options, mailbox, (events, receiver), host)
            })?
        };
        Ok(Running { events, frames, sixty_fps: session.sixty_fps, renderer: Some(renderer), compositor: Some(compositor), window })
    }

    fn update_refresh(&mut self, event_loop: &ActiveEventLoop) {
        let Some(running) = &self.running else { return };
        let refresh = refresh_rate(event_loop, &running.window);
        if refresh != self.refresh {
            log::info!("monitor changed to {:.2} Hz", refresh as f64 / 1000.0);
            self.refresh = refresh;
            self.mailbox.set_refresh(refresh);
            let _ = running.events.send(Event::Pace(pace(refresh, running.frames, running.sixty_fps)));
        }
    }
}

/// Frame generation multiplies the frame rate, so the game gets exactly its share. In mHz, so nothing
/// that matters is lost to rounding.
///
/// Games made for 60 fps get that instead, and a clock of their own: the display may want fewer or
/// more frames. If it is as good as 60 already, following it is smoother.
pub fn pace(refresh: u32, frames: u32, sixty_fps: bool) -> Pace {
    let share = refresh / frames;
    if sixty_fps && share.abs_diff(60_000) > 300 {
        Pace { refresh: 60_000, own_clock: true }
    } else {
        Pace { refresh: share, own_clock: false }
    }
}

fn refresh_rate(event_loop: &ActiveEventLoop, window: &Window) -> u32 {
    let of = |m: winit::monitor::MonitorHandle| m.refresh_rate_millihertz();
    window
        .current_monitor()
        .and_then(of)
        .or_else(|| event_loop.available_monitors().filter_map(of).max())
        .unwrap_or(60_000)
}

/// The largest whole multiple of the virtual screen that comfortably fits the monitor.
fn default_window_size(event_loop: &ActiveEventLoop, screen: (u32, u32)) -> (u32, u32) {
    let Some(monitor) = event_loop.available_monitors().next() else { return screen };
    let k = (monitor.size().width / screen.0.max(1)).min(monitor.size().height / screen.1.max(1)).max(1);
    (screen.0 * k, screen.1 * k)
}

impl ApplicationHandler<HostRequest> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(session) = self.session.take() {
            match self.start(event_loop, session) {
                Ok(running) => self.running = Some(running),
                Err(e) => {
                    self.result = Err(e);
                    event_loop.exit();
                }
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, request: HostRequest) {
        let Some(running) = &self.running else { return };
        let window = &running.window;
        match request {
            HostRequest::Title(title) if title.is_empty() => {}
            HostRequest::Title(title) => window.set_title(&title),
            HostRequest::HideCursor => window.set_cursor_visible(false),
            HostRequest::DefaultCursor => {
                window.set_cursor(CursorIcon::Default);
                window.set_cursor_visible(true);
            }
            HostRequest::Cursor { size: (w, h), hotspot, rgba } => {
                let blank = rgba.iter().skip(3).step_by(4).all(|a| *a == 0);
                let hotspot = (hotspot.0.min(w.max(1) - 1), hotspot.1.min(h.max(1) - 1));
                match CustomCursor::from_rgba(rgba, w as u16, h as u16, hotspot.0 as u16, hotspot.1 as u16) {
                    Ok(source) if !blank => {
                        window.set_cursor(event_loop.create_custom_cursor(source));
                        window.set_cursor_visible(true);
                    }
                    _ => window.set_cursor_visible(false),
                }
            }
            HostRequest::Grab(grab) => {
                let mode = match grab {
                    Grab::None => CursorGrabMode::None,
                    Grab::Confined => CursorGrabMode::Confined,
                    Grab::Locked => CursorGrabMode::Locked,
                };
                if let Err(e) = window.set_cursor_grab(mode) {
                    log::warn!("could not capture the pointer: {e}");
                }
            }
            HostRequest::Exit(result) => {
                // Keep the first error; the other thread ends because of it.
                if self.result.is_ok() {
                    self.result = result;
                }
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(running) = &self.running else { return };
        let send = |event| drop(running.events.send(event));
        match event {
            WindowEvent::CloseRequested => send(Event::Close),
            WindowEvent::Resized(size) => {
                self.mailbox.resize(size.into());
                self.update_refresh(event_loop);
            }
            WindowEvent::ScaleFactorChanged { .. } | WindowEvent::Moved(_) | WindowEvent::CursorEntered { .. } => {
                self.update_refresh(event_loop)
            }
            WindowEvent::Focused(focused) => {
                send(Event::Focus(focused));
                self.modifiers.clear();
                self.update_refresh(event_loop);
            }
            WindowEvent::CursorMoved { position, .. } => send(Event::PointerMoved(position.x, position.y)),
            WindowEvent::MouseInput { state, button, .. } => {
                // Codes from linux/input-event-codes.h.
                let code = match button {
                    MouseButton::Left => 0x110,
                    MouseButton::Right => 0x111,
                    MouseButton::Middle => 0x112,
                    MouseButton::Back => 0x113,
                    MouseButton::Forward => 0x114,
                    MouseButton::Other(code) => code as u32,
                };
                send(Event::Button { code, pressed: state.is_pressed() });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (x, y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x as f64, y as f64),
                    MouseScrollDelta::PixelDelta(p) => (p.x / 15.0, p.y / 15.0),
                };
                send(Event::Scroll(-x, -y));
            }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } if !event.repeat => {
                let pressed = event.state == ElementState::Pressed;
                if let PhysicalKey::Code(
                    key @ (KeyCode::ControlLeft | KeyCode::ControlRight | KeyCode::AltLeft | KeyCode::AltRight),
                ) = event.physical_key
                {
                    self.modifiers.retain(|k| *k != key);
                    if pressed {
                        self.modifiers.push(key);
                    }
                }
                let held = |keys: [KeyCode; 2]| self.modifiers.iter().any(|k| keys.contains(k));
                let shortcut = held([KeyCode::ControlLeft, KeyCode::ControlRight])
                    && held([KeyCode::AltLeft, KeyCode::AltRight]);
                if shortcut && event.physical_key == PhysicalKey::Code(KeyCode::KeyF) {
                    if pressed {
                        let window = &running.window;
                        let next = window.fullscreen().is_none().then_some(Fullscreen::Borderless(None));
                        window.set_fullscreen(next);
                    }
                } else if shortcut && event.physical_key == PhysicalKey::Code(KeyCode::KeyV) {
                    if pressed {
                        self.mailbox.toggle_recording();
                    }
                } else if let Some(code) = event.physical_key.to_scancode() {
                    send(Event::Key { code, pressed });
                }
            }
            _ => {}
        }
    }

    fn device_event(&mut self, _: &ActiveEventLoop, _: DeviceId, event: DeviceEvent) {
        if let (DeviceEvent::MouseMotion { delta }, Some(running)) = (event, &self.running) {
            let _ = running.events.send(Event::PointerDelta(delta.0, delta.1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn games_get_their_share_or_60() {
        let display = |refresh| Pace { refresh, own_clock: false };
        let clock = Pace { refresh: 60_000, own_clock: true };
        assert_eq!(pace(165_000, 1, false), display(165_000));
        assert_eq!(pace(165_000, 2, false), display(82_500));
        for frames in 1..=4 {
            assert_eq!(pace(165_000, frames, true), clock);
        }
        assert_eq!(pace(50_000, 1, true), clock);
        assert_eq!(pace(119_880, 2, true), display(59_940));
    }
}
