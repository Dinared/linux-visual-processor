//! A small Wayland compositor that hosts the game, including X11 games through Xwayland.
//!
//! It shows one window at a time, the newest, with its dialogs and menus on top. Instead of drawing,
//! it passes the client's buffers to the render thread.

use crate::host::HostRequest;
use crate::render::Mailbox;
use crate::scene::{Content, Layer, Pixels, Released, Scene};
use anyhow::{Context, Result, anyhow};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::{Buffer as _, Format};
use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::input::keyboard::{FilterResult, KeyboardTarget, KeysymHandle, Keycode, ModifiersState, XkbConfig};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, CursorImageStatus, CursorImageSurfaceData, MotionEvent, PointerHandle,
    RelativeMotionEvent,
};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::channel::{Channel, Event as ChannelEvent, Sender};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Display, DisplayHandle, Resource};
use smithay::utils::{IsAlive, Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size, Transform};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, SubsurfaceCachedState,
    SurfaceAttributes, SurfaceData, TraversalAction, get_parent, with_states, with_surface_tree_downward,
    with_surface_tree_upward,
};
use smithay::wayland::dmabuf::{
    DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::pointer_constraints::{
    PointerConstraint, PointerConstraintsHandler, PointerConstraintsState, with_pointer_constraint,
};
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode;
use smithay::wayland::shm::{ShmHandler, ShmState, with_buffer_contents};
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::viewporter::{ViewportCachedState, ViewporterState};
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{Reorder, ResizeEdge, X11Window, XwmId};
use smithay::xwayland::{X11Surface, X11Wm, XWayland, XWaylandClientData, XWaylandEvent, XwmHandler};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::os::unix::process::CommandExt;
use std::process::{ExitStatus, Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Everything the other threads tell the compositor.
pub enum Event {
    /// The display is ready for another frame.
    Tick,
    Released(Released),
    /// Pointer position in window pixels.
    PointerMoved(f64, f64),
    PointerDelta(f64, f64),
    Button { code: u32, pressed: bool },
    /// Scrolling right and down, in wheel notches.
    Scroll(f64, f64),
    /// evdev key code.
    Key { code: u32, pressed: bool },
    Focus(bool),
    Pace(Pace),
    Close,
}

/// How fast the game may run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pace {
    /// Refresh rate the game sees, in mHz.
    pub refresh: u32,
    /// Keep to `refresh` by ourselves instead of waiting for the display's ticks.
    pub own_clock: bool,
}

pub struct Options {
    pub command: Command,
    /// Size of the virtual screen.
    pub screen: (u32, u32),
    pub pace: Pace,
    pub formats: Vec<Format>,
    pub render_node: Option<libc::dev_t>,
    /// The host's keymap, if known.
    pub keymap: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum Window {
    X11(X11Surface),
    Wayland(ToplevelSurface),
}

impl Window {
    fn surface(&self) -> Option<WlSurface> {
        match self {
            Window::X11(w) => w.wl_surface(),
            Window::Wayland(w) => Some(w.wl_surface().clone()),
        }
    }

    fn close(&self) {
        match self {
            Window::X11(w) => drop(w.close()),
            Window::Wayland(w) => w.send_close(),
        }
    }
}

/// What a surface currently shows; kept in its data map.
#[derive(Clone)]
struct Shown {
    content: Arc<Content>,
    src: [f32; 4],
    /// Visible part of the buffer in pixels.
    pixels: (f64, f64),
    /// Size in the client's logical coordinates.
    size: Size<i32, Logical>,
    opaque: bool,
}
type ShownSlot = Mutex<Option<Shown>>;

fn shown(states: &SurfaceData) -> Option<Shown> {
    states.data_map.get::<ShownSlot>()?.lock().unwrap().clone()
}

/// A part of the scene in logical coordinates, for finding what is under the pointer.
struct Target {
    surface: WlSurface,
    rect: Rectangle<i32, Logical>,
}

struct State {
    display: DisplayHandle,
    handle: LoopHandle<'static, State>,
    compositor: CompositorState,
    xdg: XdgShellState,
    _decoration: XdgDecorationState,
    shm: ShmState,
    dmabuf: DmabufState,
    seats: SeatState<State>,
    data_device: DataDeviceState,
    xwayland_shell: XWaylandShellState,
    seat: Seat<State>,
    output: Output,
    xwm: Option<X11Wm>,
    events: Sender<Event>,
    host: Box<dyn Fn(HostRequest)>,
    mailbox: Arc<Mailbox>,

    screen: Size<i32, Logical>,
    /// Normal windows, topmost last.
    windows: Vec<Window>,
    /// X11 menus and tooltips, topmost last.
    overlays: Vec<X11Surface>,
    popups: Vec<(PopupSurface, Rectangle<i32, Logical>)>,
    /// The window that fills the image, and its logical area.
    base: Option<(Window, Rectangle<i32, Logical>)>,
    targets: Vec<Target>,
    dirty: bool,
    /// Buffers of the game waiting to be handed back, one per tick. A game renders into a small
    /// fixed set of buffers, so this limits its frame rate even if it ignores vsync.
    returns: VecDeque<WlBuffer>,
    /// The timer that replaces the display's ticks, see [`Pace::own_clock`].
    clock: Option<RegistrationToken>,

    /// Frames the game submitted since the given time, for the debug log.
    submitted: (u32, Instant),

    cursor: CursorImageStatus,
    pointer: Point<f64, Logical>,
    /// Last pointer constraint reported to the host.
    grab: Grab,
    focused: bool,
    start: Instant,

    command: Option<Command>,
    child: Option<Child>,
    child_exited: Option<(Instant, ExitStatus)>,
    /// Whether the game ever opened a window.
    had_window: bool,
    close_requested: Option<Instant>,
    quit: Option<Result<()>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grab {
    None,
    Confined,
    Locked,
}

#[derive(Default)]
struct ClientState {
    compositor: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

/// Runs the compositor and the game until the game exits or the window is closed.
pub fn run(
    options: Options,
    mailbox: Arc<Mailbox>,
    events: (Sender<Event>, Channel<Event>),
    host: Box<dyn Fn(HostRequest)>,
) -> Result<()> {
    let mut event_loop: EventLoop<State> = EventLoop::try_new()?;
    let handle = event_loop.handle();
    let display: Display<State> = Display::new()?;
    let dh = display.handle();

    let mut seats = SeatState::new();
    let mut seat = seats.new_wl_seat(&dh, "seat0");
    seat.add_keyboard(XkbConfig::default(), 400, 30).map_err(|e| anyhow!("setting up the keyboard: {e:?}"))?;
    seat.add_pointer();

    let output = Output::new(
        "LVP-1".into(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "linux-visual-processor".into(),
            model: "Virtual screen".into(),
        },
    );
    output.create_global::<State>(&dh);

    let mut dmabuf = DmabufState::new();
    let feedback = options
        .render_node
        .and_then(|node| DmabufFeedbackBuilder::new(node, options.formats.clone()).build().ok());
    match &feedback {
        Some(f) => dmabuf.create_global_with_default_feedback::<State>(&dh, f),
        None => dmabuf.create_global::<State>(&dh, options.formats.clone()),
    };

    let mut state = State {
        compositor: CompositorState::new::<State>(&dh),
        xdg: XdgShellState::new::<State>(&dh),
        _decoration: XdgDecorationState::new::<State>(&dh),
        shm: ShmState::new::<State>(&dh, vec![]),
        dmabuf,
        data_device: DataDeviceState::new::<State>(&dh),
        xwayland_shell: XWaylandShellState::new::<State>(&dh),
        seats,
        seat,
        output,
        xwm: None,
        events: events.0,
        host,
        mailbox,
        screen: (options.screen.0 as i32, options.screen.1 as i32).into(),
        windows: vec![],
        overlays: vec![],
        popups: vec![],
        base: None,
        targets: vec![],
        dirty: false,
        returns: VecDeque::new(),
        clock: None,
        submitted: (0, Instant::now()),
        cursor: CursorImageStatus::default_named(),
        pointer: Point::default(),
        grab: Grab::None,
        focused: true,
        start: Instant::now(),
        command: Some(options.command),
        child: None,
        child_exited: None,
        had_window: false,
        close_requested: None,
        quit: None,
        display: dh.clone(),
        handle: handle.clone(),
    };
    ViewporterState::new::<State>(&dh);
    RelativePointerManagerState::new::<State>(&dh);
    PointerConstraintsState::new::<State>(&dh);
    OutputManagerState::new_with_xdg_output::<State>(&dh);
    state.set_pace(options.pace)?;
    if let Some(keymap) = options.keymap {
        let keyboard = state.seat.get_keyboard().unwrap();
        if let Err(e) = keyboard.set_keymap_from_string(&mut state, keymap) {
            log::warn!("could not use the desktop's keyboard layout: {e:?}");
        }
    }

    let socket = ListeningSocketSource::new_auto().context("creating a Wayland socket")?;
    let socket_name = socket.socket_name().to_os_string();
    handle
        .insert_source(socket, |stream, _, state| {
            if let Err(e) = state.display.insert_client(stream, Arc::new(ClientState::default())) {
                log::warn!("rejected a client: {e}");
            }
        })
        .map_err(|e| anyhow!("{e}"))?;
    handle
        .insert_source(Generic::new(display, Interest::READ, Mode::Level), |_, display, state| {
            // SAFETY: the display is not dropped while the source is registered.
            unsafe { display.get_mut().dispatch_clients(state)? };
            Ok(PostAction::Continue)
        })
        .map_err(|e| anyhow!("{e}"))?;
    handle
        .insert_source(events.1, |event, _, state| {
            if let ChannelEvent::Msg(event) = event {
                state.handle(event);
            }
        })
        .map_err(|e| anyhow!("{e}"))?;
    handle
        .insert_source(Timer::from_duration(Duration::from_millis(250)), |_, _, state| {
            state.check_child();
            TimeoutAction::ToDuration(Duration::from_millis(250))
        })
        .map_err(|e| anyhow!("{e}"))?;

    let (xwayland, client) = XWayland::spawn(
        &dh,
        None,
        std::iter::empty::<(String, String)>(),
        true,
        Stdio::null(),
        Stdio::null(),
        |_| (),
    )
    .context("starting Xwayland; is it installed?")?;
    handle
        .insert_source(xwayland, move |event, _, state| match event {
            XWaylandEvent::Ready { x11_socket, display_number } => {
                match X11Wm::start_wm(state.handle.clone(), x11_socket, client.clone()) {
                    Ok(wm) => state.xwm = Some(wm),
                    Err(e) => return state.quit = Some(Err(anyhow!("managing Xwayland: {e}"))),
                }
                let mut command = state.command.take().unwrap();
                command.env("DISPLAY", format!(":{display_number}")).env("WAYLAND_DISPLAY", &socket_name);
                // Not with `{command:?}`: it would print the whole environment.
                log::info!("starting {:?} {:?}", command.get_program(), command.get_args().collect::<Vec<_>>());
                match command.spawn() {
                    Ok(child) => state.child = Some(child),
                    Err(e) => {
                        let program = command.get_program().to_string_lossy().into_owned();
                        state.quit = Some(Err(e).with_context(|| format!("could not start `{program}`")));
                    }
                }
            }
            XWaylandEvent::Error => state.quit = Some(Err(anyhow!("Xwayland failed to start"))),
        })
        .map_err(|e| anyhow!("{e}"))?;

    while state.quit.is_none() {
        event_loop.dispatch(None, &mut state)?;
        state.publish();
        state.sync_grab();
        state.display.flush_clients()?;
    }
    state.kill_child();
    state.quit.take().unwrap()
}

/// Puts the game in its own process group so that all of it can be stopped, and stops it even if
/// this program dies without getting to that.
pub fn own_process_group(command: &mut Command) {
    command.process_group(0);
    // SAFETY: prctl is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        })
    };
}

impl State {
    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn set_pace(&mut self, Pace { refresh, own_clock }: Pace) -> Result<()> {
        let mode = OutputMode { size: (self.screen.w, self.screen.h).into(), refresh: refresh as i32 };
        self.output.change_current_state(Some(mode), Some(Transform::Normal), None, Some((0, 0).into()));
        self.output.set_preferred(mode);
        if let Some(clock) = self.clock.take() {
            self.handle.remove(clock);
        }
        if own_clock {
            let period = Duration::from_secs_f64(1000.0 / refresh as f64);
            let timer = Timer::from_duration(period);
            let clock = self.handle.insert_source(timer, move |due, _, state| {
                state.tick();
                // Counts from when it was due, so that delays do not add up.
                let (next, now) = (due + period, Instant::now());
                TimeoutAction::ToInstant(if next > now { next } else { now + period })
            });
            self.clock = Some(clock.map_err(|e| anyhow!("{e}"))?);
        }
        Ok(())
    }

    fn handle(&mut self, event: Event) {
        let keyboard = self.seat.get_keyboard().unwrap();
        let pointer = self.seat.get_pointer().unwrap();
        let time = self.time();
        match event {
            Event::Tick if self.clock.is_some() => {}
            Event::Tick => self.tick(),
            Event::Released(r) if r.limited => self.returns.push_back(r.buffer),
            Event::Released(r) => r.buffer.release(),
            Event::PointerMoved(x, y) => self.pointer_moved(x, y),
            Event::PointerDelta(x, y) => {
                let focus = self.under_pointer();
                let event = RelativeMotionEvent {
                    delta: (x, y).into(),
                    delta_unaccel: (x, y).into(),
                    utime: self.start.elapsed().as_micros() as u64,
                };
                pointer.relative_motion(self, focus, &event);
                pointer.frame(self);
            }
            Event::Button { code, pressed } => {
                let event = ButtonEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                    button: code,
                    state: if pressed { ButtonState::Pressed } else { ButtonState::Released },
                };
                pointer.button(self, &event);
                pointer.frame(self);
            }
            Event::Scroll(x, y) => {
                let mut frame = AxisFrame::new(time).source(AxisSource::Wheel);
                for (axis, notches) in [(Axis::Horizontal, x), (Axis::Vertical, y)] {
                    if notches != 0.0 {
                        frame = frame.value(axis, notches * 15.0).v120(axis, (notches * 120.0).round() as i32);
                    }
                }
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            Event::Key { code, pressed } => {
                let state = if pressed { KeyState::Pressed } else { KeyState::Released };
                let serial = SERIAL_COUNTER.next_serial();
                // XKB key codes are evdev codes plus 8.
                keyboard.input::<(), _>(self, Keycode::new(code + 8), state, serial, time, |_, _, _| {
                    FilterResult::Forward
                });
            }
            Event::Focus(focused) => {
                self.focused = focused;
                if !focused {
                    // The host does not tell us about releases from now on.
                    for key in keyboard.pressed_keys() {
                        let serial = SERIAL_COUNTER.next_serial();
                        keyboard.input::<(), _>(self, key, KeyState::Released, serial, time, |_, _, _| {
                            FilterResult::Forward
                        });
                    }
                }
                self.update_focus();
            }
            Event::Pace(pace) => {
                if let Err(e) = self.set_pace(pace) {
                    self.quit = Some(Err(e));
                }
            }
            Event::Close => {
                if self.close_requested.is_some() || self.windows.is_empty() {
                    self.quit = Some(Ok(()));
                }
                self.close_requested = Some(Instant::now());
                self.windows.iter().for_each(Window::close);
            }
        }
    }

    /// Lets clients produce their next frame.
    fn tick(&mut self) {
        while let Some(buffer) = self.returns.pop_front() {
            if buffer.is_alive() {
                buffer.release();
                break;
            }
        }
        let time = self.time();
        let mut surfaces: Vec<_> = self.windows.iter().filter_map(Window::surface).collect();
        surfaces.extend(self.overlays.iter().filter_map(X11Surface::wl_surface));
        surfaces.extend(self.popups.iter().map(|p| p.0.wl_surface().clone()));
        if let CursorImageStatus::Surface(s) = &self.cursor {
            surfaces.push(s.clone());
        }
        for surface in surfaces.iter().filter(|s| s.alive()) {
            with_surface_tree_downward(
                surface,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |_, states, _| {
                    let mut attributes = states.cached_state.get::<SurfaceAttributes>();
                    for callback in attributes.current().frame_callbacks.drain(..) {
                        callback.done(time);
                    }
                },
                |_, _, _| true,
            );
        }
    }

    fn count_submitted(&mut self) {
        self.submitted.0 += 1;
        let elapsed = self.submitted.1.elapsed();
        if elapsed >= Duration::from_secs(2) {
            log::debug!("game submits {:.2} fps", self.submitted.0 as f64 / elapsed.as_secs_f64());
            self.submitted = (0, Instant::now());
        }
    }

    fn check_child(&mut self) {
        if self.child_exited.is_none()
            && let Some(child) = &mut self.child
            && let Ok(Some(status)) = child.try_wait()
        {
            log::info!("the game's process ended ({status})");
            self.child_exited = Some((Instant::now(), status));
        }
        let elapsed = |t: Option<Instant>, secs| t.is_some_and(|t| t.elapsed() > Duration::from_secs(secs));
        // Launchers may exit before the game they start has a window.
        let done = self.windows.is_empty() && elapsed(self.child_exited.map(|e| e.0), 3);
        if done && !self.had_window
            && let Some((_, status)) = self.child_exited
            && !status.success()
        {
            self.quit = Some(Err(anyhow!("the game stopped before it opened a window ({status})")));
        } else if done || elapsed(self.close_requested, 10) {
            self.quit = Some(Ok(()));
        }
    }

    fn kill_child(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        let group = child.id() as i32;
        // SAFETY: the child leads this process group, which we created.
        unsafe { libc::killpg(group, libc::SIGTERM) };
        for _ in 0..30 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // SAFETY: as above; the child has not been reaped, so the group still exists.
        unsafe { libc::killpg(group, libc::SIGKILL) };
        let _ = child.wait();
    }

    // Input

    fn pointer_moved(&mut self, x: f64, y: f64) {
        if self.grab == Grab::Locked {
            return;
        }
        let Some((_, area)) = &self.base else { return };
        let [vx, vy, vw, vh] = self.mailbox.view().map(f64::from);
        if vw <= 0.0 || vh <= 0.0 {
            return;
        }
        let clamp = |v: f64, max: i32| v.clamp(0.0, 1.0) * max as f64;
        // Stay inside: the far edge itself is already outside of the window.
        let local = (
            clamp((x - vx) / vw, area.size.w).min(area.size.w as f64 - 0.01),
            clamp((y - vy) / vh, area.size.h).min(area.size.h as f64 - 0.01),
        );
        self.pointer = area.loc.to_f64() + Point::from(local);
        self.send_motion();
    }

    fn send_motion(&mut self) {
        let pointer = self.seat.get_pointer().unwrap();
        let focus = self.under_pointer();
        let event = MotionEvent { location: self.pointer, serial: SERIAL_COUNTER.next_serial(), time: self.time() };
        pointer.motion(self, focus, &event);
        pointer.frame(self);
        self.activate_constraint();
    }

    fn under_pointer(&self) -> Option<(WlSurface, Point<f64, Logical>)> {
        let hit = self.targets.iter().rev().find(|t| t.surface.alive() && t.rect.to_f64().contains(self.pointer));
        hit.map(|t| (t.surface.clone(), t.rect.loc.to_f64()))
    }

    fn activate_constraint(&mut self) {
        let pointer = self.seat.get_pointer().unwrap();
        if let Some(surface) = pointer.current_focus().filter(|_| self.focused) {
            with_pointer_constraint(&surface, &pointer, |c| {
                if let Some(c) = c.filter(|c| !c.is_active()) {
                    c.activate();
                }
            });
        }
    }

    /// Mirrors the game's pointer constraint on the host window.
    fn sync_grab(&mut self) {
        let pointer = self.seat.get_pointer().unwrap();
        let grab = match pointer.current_focus().filter(|s| self.focused && s.alive()) {
            None => Grab::None,
            Some(surface) => with_pointer_constraint(&surface, &pointer, |c| {
                match c.filter(|c| c.is_active()).as_deref() {
                    Some(PointerConstraint::Locked(_)) => Grab::Locked,
                    Some(PointerConstraint::Confined(_)) => Grab::Confined,
                    None => Grab::None,
                }
            }),
        };
        if grab != self.grab {
            self.grab = grab;
            (self.host)(HostRequest::Grab(grab));
        }
    }

    /// Gives the keyboard to the topmost window.
    fn update_focus(&mut self) {
        let top = self.windows.last().cloned().filter(|_| self.focused);
        for window in &self.windows {
            let active = Some(window) == top.as_ref();
            match window {
                Window::X11(w) => drop(w.set_activated(active)),
                Window::Wayland(w) => {
                    w.with_pending_state(|s| {
                        if active {
                            s.states.set(xdg_toplevel::State::Activated);
                        } else {
                            s.states.unset(xdg_toplevel::State::Activated);
                        }
                    });
                    // New windows get this state in answer to their first commit.
                    if w.is_initial_configure_sent() {
                        w.send_pending_configure();
                    }
                }
            }
        }
        if let (Some(Window::X11(w)), Some(xwm)) = (&top, &mut self.xwm) {
            let _ = xwm.raise_window(w);
        }
        let keyboard = self.seat.get_keyboard().unwrap();
        let focus = top.map(|w| match w {
            Window::X11(w) => KeyboardFocus::X11(w),
            Window::Wayland(w) => KeyboardFocus::Wayland(w.wl_surface().clone()),
        });
        if keyboard.current_focus() != focus {
            keyboard.set_focus(self, focus, SERIAL_COUNTER.next_serial());
        }
        self.dirty = true;
    }

    // Windows

    fn add_window(&mut self, window: Window) {
        self.had_window = true;
        if !self.windows.contains(&window) {
            self.windows.push(window);
        }
        self.update_focus();
    }

    fn remove_window(&mut self, window: &Window) {
        self.windows.retain(|w| w != window);
        self.update_focus();
    }

    /// Keeps X11 windows reachable for the pointer, which cannot leave the virtual screen.
    fn placed(&self, mut rect: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
        let fits = |pos: i32, len: i32, max: i32| pos >= 0 && pos + len <= max;
        if !fits(rect.loc.x, rect.size.w, self.screen.w) {
            rect.loc.x = ((self.screen.w - rect.size.w) / 2).max(0);
        }
        if !fits(rect.loc.y, rect.size.h, self.screen.h) {
            rect.loc.y = ((self.screen.h - rect.size.h) / 2).max(0);
        }
        rect
    }

    fn is_dialog(&self, window: &Window) -> bool {
        match window {
            Window::X11(w) => w.is_transient_for().is_some_and(|parent| {
                self.windows.iter().any(|w| matches!(w, Window::X11(w) if w.window_id() == parent))
            }),
            Window::Wayland(w) => w.parent().is_some(),
        }
    }

    /// Position and size of a window in the coordinates of the virtual screen.
    fn area(&self, window: &Window) -> Option<Rectangle<i32, Logical>> {
        let surface = window.surface()?;
        let size = with_states(&surface, shown)?.size;
        Some(match window {
            Window::X11(w) => Rectangle::new(w.geometry().loc, size),
            Window::Wayland(_) => {
                let geometry = with_states(&surface, |s| {
                    s.cached_state.get::<SurfaceCachedState>().current().geometry
                });
                Rectangle::from_size(geometry.map_or(size, |g| g.size))
            }
        })
    }

    /// Sends the current windows to the renderer if anything changed.
    fn publish(&mut self) {
        if !std::mem::take(&mut self.dirty) {
            return;
        }
        self.windows.retain(|w| match w {
            Window::X11(w) => w.alive(),
            Window::Wayland(w) => w.alive(),
        });
        self.overlays.retain(X11Surface::alive);
        self.popups.retain(|p| p.0.alive());

        let visible = |w: &&Window| self.area(w).is_some();
        let base = self
            .windows
            .iter()
            .rev()
            .filter(visible)
            .find(|w| !self.is_dialog(w))
            .or_else(|| self.windows.iter().rev().find(visible))
            .cloned();
        let Some((base, area)) = base.and_then(|b| self.area(&b).map(|a| (b, a))) else {
            // Keep the last image while the game switches windows.
            self.base = None;
            self.targets.clear();
            return;
        };
        let area = without_excess(area, self.screen);
        let pixels = with_states(&base.surface().unwrap(), shown).unwrap();
        // One scene pixel is one pixel of the game's buffer.
        let scale = (
            pixels.pixels.0 / pixels.size.w.max(1) as f64,
            pixels.pixels.1 / pixels.size.h.max(1) as f64,
        );
        let px = |v: i32, s: f64| (v as f64 * s).round() as i32;
        let size = (px(area.size.w, scale.0).max(1) as u32, px(area.size.h, scale.1).max(1) as u32);

        // Collect surfaces bottom to top.
        let mut found: Vec<(Target, Shown)> = Vec::new();
        let first = self.windows.iter().position(|w| *w == base).unwrap();
        for window in &self.windows[first..] {
            let Some(surface) = window.surface() else { continue };
            let origin = self.surface_origin(window, &area);
            collect(&surface, origin, &mut found);
            for (popup, _) in &self.popups {
                if let Some(offset) = self.popup_offset(popup, &surface) {
                    // Offsets are relative to the window's visible area, not to its shadow.
                    let geometry = window_geometry_origin(&surface);
                    let own = window_geometry_origin(popup.wl_surface());
                    collect(popup.wl_surface(), origin + geometry + offset - own, &mut found);
                }
            }
        }
        for overlay in &self.overlays {
            if let Some(surface) = overlay.wl_surface() {
                collect(&surface, overlay.geometry().loc, &mut found);
            }
        }

        let layers = found
            .iter()
            .map(|(target, shown)| {
                let r = target.rect;
                let (x0, y0) = (r.loc.x - area.loc.x, r.loc.y - area.loc.y);
                let (x, y) = (px(x0, scale.0), px(y0, scale.1));
                Layer {
                    content: shown.content.clone(),
                    src: shown.src,
                    dst: [x, y, px(x0 + r.size.w, scale.0) - x, px(y0 + r.size.h, scale.1) - y],
                    opaque: shown.opaque,
                }
            })
            .collect();
        self.targets = found.into_iter().map(|(t, _)| t).collect();
        let changed = self.base.as_ref().is_none_or(|(w, a)| *w != base || *a != area);
        if changed {
            if self.base.as_ref().is_none_or(|(w, _)| *w != base) {
                let title = match &base {
                    Window::X11(w) => w.title(),
                    Window::Wayland(w) => with_states(w.wl_surface(), |s| {
                        let data = s.data_map.get::<XdgToplevelSurfaceData>();
                        data.and_then(|d| d.lock().unwrap().title.clone()).unwrap_or_default()
                    }),
                };
                (self.host)(HostRequest::Title(title));
            }
            self.base = Some((base, area));
            self.send_motion();
        }
        self.mailbox.show(Scene { size, layers });
    }

    /// Where the surface of `window` starts, such that the base's visible area is at `area`.
    fn surface_origin(&self, window: &Window, area: &Rectangle<i32, Logical>) -> Point<i32, Logical> {
        match window {
            Window::X11(w) => w.geometry().loc,
            Window::Wayland(w) => {
                let geometry = window_geometry_origin(w.wl_surface());
                let own = self.area(window).unwrap_or(*area);
                // Dialogs go to the middle of their parent.
                let centred = Point::from(((area.size.w - own.size.w) / 2, (area.size.h - own.size.h) / 2));
                let position = if w.parent().is_some() { centred } else { Point::default() };
                position - geometry
            }
        }
    }

    /// Position of `popup` relative to the window `root`, or `None` if it belongs elsewhere.
    fn popup_offset(&self, popup: &PopupSurface, root: &WlSurface) -> Option<Point<i32, Logical>> {
        let mut offset = Point::default();
        let mut current = popup.clone();
        for _ in 0..32 {
            offset += self.popups.iter().find(|p| p.0 == current)?.1.loc;
            let parent = current.get_parent_surface()?;
            if parent == *root {
                return Some(offset);
            }
            current = self.popups.iter().find(|p| *p.0.wl_surface() == parent)?.0.clone();
        }
        None
    }

    // Buffers

    /// Takes over the buffer attached by the latest commit, if any.
    fn update_surface(&mut self, surface: &WlSurface, states: &SurfaceData) -> Result<()> {
        let (assignment, buffer_scale) = {
            let mut attributes = states.cached_state.get::<SurfaceAttributes>();
            let current = attributes.current();
            (current.buffer.take(), current.buffer_scale)
        };
        let slot = states.data_map.get_or_insert_threadsafe(ShownSlot::default);
        let content = match assignment {
            Some(BufferAssignment::Removed) => {
                *slot.lock().unwrap() = None;
                self.dirty = true;
                return Ok(());
            }
            Some(BufferAssignment::NewBuffer(buffer)) => {
                let limited = self.base.as_ref().and_then(|(w, _)| w.surface()).as_ref() == Some(surface);
                if limited {
                    self.count_submitted();
                }
                let release = Some((Released { buffer: buffer.clone(), limited }, self.events.clone()));
                Arc::new(match get_dmabuf(&buffer) {
                    Ok(d) => Content { pixels: Pixels::Dmabuf(d.clone()), release },
                    // Constructed first so that the buffer is released even on failure.
                    Err(_) => {
                        let mut content =
                            Content { pixels: Pixels::Memory { size: (0, 0), bgra: vec![] }, release };
                        content.pixels = read_shm(&buffer)?;
                        content
                    }
                })
            }
            // Only the viewport may have changed.
            None => match &*slot.lock().unwrap() {
                Some(s) => s.content.clone(),
                None => return Ok(()),
            },
        };
        let (buffer_size, has_alpha) = match &content.pixels {
            Pixels::Dmabuf(d) => ((d.width(), d.height()), crate::gpu::dmabuf::has_alpha(d.format().code)),
            Pixels::Memory { size, .. } => (*size, true),
        };
        let (bw, bh) = (buffer_size.0 as f64, buffer_size.1 as f64);
        let buffer_scale = buffer_scale.max(1) as f64;
        let viewport = *states.cached_state.get::<ViewportCachedState>().current();
        let src = match viewport.src {
            Some(r) => [r.loc.x, r.loc.y, r.size.w, r.size.h].map(|v| v * buffer_scale),
            None => [0.0, 0.0, bw, bh],
        };
        let size = viewport.dst.unwrap_or_else(|| {
            ((src[2] / buffer_scale).round() as i32, (src[3] / buffer_scale).round() as i32).into()
        });
        let is_base = self.base.as_ref().and_then(|(w, _)| w.surface()).as_ref() == Some(surface);
        let new = Shown {
            content,
            src: [src[0] / bw, src[1] / bh, src[2] / bw, src[3] / bh].map(|v| v as f32),
            pixels: (src[2], src[3]),
            size,
            // Games often leave garbage in the alpha channel of their main window.
            opaque: !has_alpha || is_base,
        };
        let old = slot.lock().unwrap().replace(new);
        drop(old);
        self.dirty = true;
        Ok(())
    }

    fn update_cursor(&self) {
        let request = match &self.cursor {
            CursorImageStatus::Hidden => HostRequest::HideCursor,
            CursorImageStatus::Named(_) => HostRequest::DefaultCursor,
            CursorImageStatus::Surface(surface) => with_states(surface, |states| {
                let hotspot = states
                    .data_map
                    .get::<CursorImageSurfaceData>()
                    .map(|d| d.lock().unwrap().hotspot)
                    .unwrap_or_default();
                let Some(shown) = shown(states) else { return HostRequest::HideCursor };
                match &shown.content.pixels {
                    Pixels::Memory { size, bgra } => HostRequest::Cursor {
                        size: *size,
                        hotspot: (hotspot.x.max(0) as u32, hotspot.y.max(0) as u32),
                        rgba: straight_rgba(bgra),
                    },
                    Pixels::Dmabuf(_) => HostRequest::DefaultCursor,
                }
            }),
        };
        (self.host)(request);
    }
}

fn window_geometry_origin(surface: &WlSurface) -> Point<i32, Logical> {
    with_states(surface, |s| s.cached_state.get::<SurfaceCachedState>().current().geometry)
        .map(|g| g.loc)
        .unwrap_or_default()
}

/// Adds a surface and its subsurfaces, bottom to top.
fn collect(surface: &WlSurface, origin: Point<i32, Logical>, out: &mut Vec<(Target, Shown)>) {
    let position = |states: &SurfaceData, parent: Point<i32, Logical>| {
        if states.role == Some("subsurface") {
            parent + states.cached_state.get::<SubsurfaceCachedState>().current().location
        } else {
            parent
        }
    };
    with_surface_tree_upward(
        surface,
        origin,
        |_, states, parent| TraversalAction::DoChildren(position(states, *parent)),
        |surface, states, parent| {
            if let Some(shown) = shown(states) {
                let rect = Rectangle::new(position(states, *parent), shown.size);
                out.push((Target { surface: surface.clone(), rect }, shown));
            }
        },
        |_, _, _| true,
    );
}

fn read_shm(buffer: &WlBuffer) -> Result<Pixels> {
    with_buffer_contents(buffer, |ptr, len, data| {
        let opaque = match data.format {
            wl_shm::Format::Argb8888 => false,
            wl_shm::Format::Xrgb8888 => true,
            f => return Err(anyhow!("unsupported shared memory format {f:?}")),
        };
        let (w, h) = (data.width.max(0) as usize, data.height.max(0) as usize);
        let (offset, stride) = (data.offset.max(0) as usize, data.stride.max(0) as usize);
        if w == 0 || h == 0 || stride < w * 4 || offset + stride * (h - 1) + w * 4 > len {
            return Err(anyhow!("invalid shared memory buffer"));
        }
        let mut bgra = vec![0u8; w * h * 4];
        for (y, row) in bgra.chunks_exact_mut(w * 4).enumerate() {
            // SAFETY: the bounds were checked above, and `row` is a separate allocation.
            unsafe { std::ptr::copy_nonoverlapping(ptr.add(offset + y * stride), row.as_mut_ptr(), w * 4) };
        }
        if opaque {
            bgra.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
        }
        Ok(Pixels::Memory { size: (w as u32, h as u32), bgra })
    })
    .map_err(|e| anyhow!("reading shared memory: {e}"))?
}

/// Premultiplied BGRA to straight RGBA.
fn straight_rgba(bgra: &[u8]) -> Vec<u8> {
    let undo = |c: u8, a: u8| if a == 0 { 0 } else { (c as u32 * 255 / a as u32).min(255) as u8 };
    bgra.as_chunks::<4>().0.iter().flat_map(|p| [undo(p[2], p[3]), undo(p[1], p[3]), undo(p[0], p[3]), p[3]]).collect()
}

#[derive(Clone, Debug, PartialEq)]
enum KeyboardFocus {
    Wayland(WlSurface),
    X11(X11Surface),
}

impl IsAlive for KeyboardFocus {
    fn alive(&self) -> bool {
        match self {
            Self::Wayland(s) => s.alive(),
            Self::X11(s) => s.alive(),
        }
    }
}

impl WaylandFocus for KeyboardFocus {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            Self::Wayland(s) => Some(Cow::Borrowed(s)),
            Self::X11(s) => s.wl_surface().map(Cow::Owned),
        }
    }
}

impl KeyboardFocus {
    fn target(&self) -> &dyn KeyboardTargetDyn {
        match self {
            Self::Wayland(s) => s,
            Self::X11(s) => s,
        }
    }
}

/// Object-safe subset of [`KeyboardTarget`].
trait KeyboardTargetDyn {
    fn enter(&self, seat: &Seat<State>, data: &mut State, keys: Vec<KeysymHandle<'_>>, serial: Serial);
    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial);
    fn key(&self, seat: &Seat<State>, data: &mut State, key: KeysymHandle<'_>, state: KeyState, serial: Serial, time: u32);
    fn modifiers(&self, seat: &Seat<State>, data: &mut State, modifiers: ModifiersState, serial: Serial);
}

impl<T: KeyboardTarget<State>> KeyboardTargetDyn for T {
    fn enter(&self, seat: &Seat<State>, data: &mut State, keys: Vec<KeysymHandle<'_>>, serial: Serial) {
        KeyboardTarget::enter(self, seat, data, keys, serial)
    }
    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial) {
        KeyboardTarget::leave(self, seat, data, serial)
    }
    fn key(&self, seat: &Seat<State>, data: &mut State, key: KeysymHandle<'_>, state: KeyState, serial: Serial, time: u32) {
        KeyboardTarget::key(self, seat, data, key, state, serial, time)
    }
    fn modifiers(&self, seat: &Seat<State>, data: &mut State, modifiers: ModifiersState, serial: Serial) {
        KeyboardTarget::modifiers(self, seat, data, modifiers, serial)
    }
}

impl KeyboardTarget<State> for KeyboardFocus {
    fn enter(&self, seat: &Seat<State>, data: &mut State, keys: Vec<KeysymHandle<'_>>, serial: Serial) {
        self.target().enter(seat, data, keys, serial)
    }
    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial) {
        self.target().leave(seat, data, serial)
    }
    fn key(&self, seat: &Seat<State>, data: &mut State, key: KeysymHandle<'_>, state: KeyState, serial: Serial, time: u32) {
        self.target().key(seat, data, key, state, serial, time)
    }
    fn modifiers(&self, seat: &Seat<State>, data: &mut State, modifiers: ModifiersState, serial: Serial) {
        self.target().modifiers(seat, data, modifiers, serial)
    }
}

// Protocol handlers

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(data) = client.get_data::<XWaylandClientData>() {
            return &data.compositor_state;
        }
        &client.get_data::<ClientState>().expect("clients are created with data").compositor
    }

    fn commit(&mut self, surface: &WlSurface) {
        if let Err(e) = with_states(surface, |states| self.update_surface(surface, states)) {
            log::warn!("ignoring a buffer: {e:#}");
        }
        if matches!(&self.cursor, CursorImageStatus::Surface(s) if s == surface) {
            self.update_cursor();
        }
        if get_parent(surface).is_none() {
            // Wayland windows may only draw after a first, empty commit has been answered.
            if let Some(t) = self.xdg.toplevel_surfaces().iter().find(|t| t.wl_surface() == surface)
                && !t.is_initial_configure_sent()
            {
                t.send_configure();
            }
            if let Some((p, _)) = self.popups.iter().find(|p| p.0.wl_surface() == surface)
                && !p.is_initial_configure_sent()
            {
                let _ = p.send_configure();
            }
        }
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _: &WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf
    }

    fn dmabuf_imported(&mut self, _: &DmabufGlobal, _: Dmabuf, notifier: ImportNotifier) {
        // Formats and modifiers were checked against the advertised ones already.
        let _ = notifier.successful::<State>();
    }
}

impl SeatHandler for State {
    type KeyboardFocus = KeyboardFocus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seats
    }

    fn focus_changed(&mut self, _: &Seat<Self>, _: Option<&KeyboardFocus>) {}

    fn cursor_image(&mut self, _: &Seat<Self>, image: CursorImageStatus) {
        self.cursor = image;
        self.update_cursor();
    }
}

impl PointerConstraintsHandler for State {
    fn new_constraint(&mut self, _: &WlSurface, _: &PointerHandle<Self>) {
        self.activate_constraint();
    }

    fn cursor_position_hint(&mut self, surface: &WlSurface, _: &PointerHandle<Self>, location: Point<f64, Logical>) {
        // Where the game drew its cursor while the pointer was locked.
        if let Some(target) = self.targets.iter().find(|t| t.surface == *surface) {
            self.pointer = target.rect.loc.to_f64() + location;
        }
    }
}

impl OutputHandler for State {}
impl SelectionHandler for State {
    type SelectionUserData = ();
}
impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device
    }
}
impl ClientDndGrabHandler for State {}
impl ServerDndGrabHandler for State {}

/// Asks windows not to draw a title bar, which would take space from the game.
impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, _: DecorationMode) {
        self.new_decoration(toplevel);
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.new_decoration(toplevel);
    }
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        self.output.enter(surface.wl_surface());
        self.add_window(Window::Wayland(surface));
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.remove_window(&Window::Wayland(surface));
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _: Option<WlOutput>) {
        surface.with_pending_state(|s| {
            s.states.set(xdg_toplevel::State::Fullscreen);
            s.size = Some(self.screen);
        });
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|s| {
            s.states.unset(xdg_toplevel::State::Fullscreen);
            s.size = None;
        });
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|s| {
            s.states.set(xdg_toplevel::State::Maximized);
            s.size = Some(self.screen);
        });
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        let geometry = positioner.get_geometry();
        surface.with_pending_state(|s| s.geometry = geometry);
        self.popups.push((surface, geometry));
        self.dirty = true;
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        self.popups.retain(|p| p.0 != surface);
        self.dirty = true;
    }

    fn grab(&mut self, _: PopupSurface, _: WlSeat, _: Serial) {}

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        let geometry = positioner.get_geometry();
        surface.with_pending_state(|s| s.geometry = geometry);
        if let Some(p) = self.popups.iter_mut().find(|p| p.0 == surface) {
            p.1 = geometry;
        }
        surface.send_repositioned(token);
        self.dirty = true;
    }
}

impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell
    }

    fn surface_associated(&mut self, _: XwmId, _: WlSurface, _: X11Surface) {
        self.update_focus();
    }
}

impl XwmHandler for State {
    fn xwm_state(&mut self, _: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("events only come from a running window manager")
    }

    fn new_window(&mut self, _: XwmId, _: X11Surface) {}
    fn new_override_redirect_window(&mut self, _: XwmId, _: X11Surface) {}

    fn map_window_request(&mut self, _: XwmId, window: X11Surface) {
        let rect = if window.is_fullscreen() {
            Rectangle::from_size(self.screen)
        } else {
            self.placed(window.geometry())
        };
        let _ = window.configure(rect);
        let _ = window.set_mapped(true);
        self.add_window(Window::X11(window));
    }

    fn mapped_override_redirect_window(&mut self, _: XwmId, window: X11Surface) {
        self.overlays.push(window);
        self.dirty = true;
    }

    fn unmapped_window(&mut self, _: XwmId, window: X11Surface) {
        if window.is_override_redirect() {
            self.overlays.retain(|w| *w != window);
            self.dirty = true;
        } else {
            let _ = window.set_mapped(false);
            self.remove_window(&Window::X11(window));
        }
    }

    fn destroyed_window(&mut self, _: XwmId, window: X11Surface) {
        self.overlays.retain(|w| *w != window);
        self.remove_window(&Window::X11(window));
    }

    fn configure_request(
        &mut self,
        _: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _: Option<Reorder>,
    ) {
        let mut rect = window.geometry();
        rect.loc = (x.unwrap_or(rect.loc.x), y.unwrap_or(rect.loc.y)).into();
        rect.size =
            (w.map_or(rect.size.w, |w| w as i32), h.map_or(rect.size.h, |h| h as i32)).into();
        let _ = window.configure(self.placed(rect));
    }

    fn configure_notify(&mut self, _: XwmId, _: X11Surface, _: Rectangle<i32, Logical>, _: Option<X11Window>) {
        self.dirty = true;
    }

    fn fullscreen_request(&mut self, _: XwmId, window: X11Surface) {
        let _ = window.set_fullscreen(true);
        let _ = window.configure(Rectangle::from_size(self.screen));
    }

    fn unfullscreen_request(&mut self, _: XwmId, window: X11Surface) {
        let _ = window.set_fullscreen(false);
    }

    fn maximize_request(&mut self, _: XwmId, window: X11Surface) {
        let _ = window.set_maximized(true);
        let _ = window.configure(Rectangle::from_size(self.screen));
    }

    fn unmaximize_request(&mut self, _: XwmId, window: X11Surface) {
        let _ = window.set_maximized(false);
    }

    fn resize_request(&mut self, _: XwmId, _: X11Surface, _: u32, _: ResizeEdge) {}
    fn move_request(&mut self, _: XwmId, _: X11Surface, _: u32) {}

    fn disconnected(&mut self, _: XwmId) {
        self.quit.get_or_insert_with(|| Err(anyhow!("Xwayland stopped unexpectedly")));
    }
}

smithay::delegate_compositor!(State);
smithay::delegate_shm!(State);
smithay::delegate_dmabuf!(State);
smithay::delegate_seat!(State);
smithay::delegate_output!(State);
smithay::delegate_data_device!(State);
smithay::delegate_xdg_shell!(State);
smithay::delegate_xdg_decoration!(State);
smithay::delegate_viewporter!(State);
smithay::delegate_relative_pointer!(State);
smithay::delegate_pointer_constraints!(State);
smithay::delegate_xwayland_shell!(State);
/// Some games make their window a line larger than the screen, because Windows treats windows of
/// exactly that size differently. The rest of a window that is much larger is worth showing.
fn without_excess(area: Rectangle<i32, Logical>, screen: Size<i32, Logical>) -> Rectangle<i32, Logical> {
    let (w, h) = (area.size.w - screen.w, area.size.h - screen.h);
    if (0..=4).contains(&w) && (0..=4).contains(&h) {
        area.intersection(Rectangle::from_size(screen)).unwrap_or(area)
    } else {
        area
    }
}
