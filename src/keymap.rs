//! Reads the desktop's keymap, so that games see the user's keyboard layout.

use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use wayland_client::protocol::{wl_keyboard, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

#[derive(Default)]
struct Probe {
    keymap: Option<String>,
}

/// `None` on X11 desktops, or if there is no keyboard.
pub fn from_desktop() -> Option<String> {
    let connection = Connection::connect_to_env().ok()?;
    let mut queue = connection.new_event_queue();
    connection.display().get_registry(&queue.handle(), ());
    let mut probe = Probe::default();
    // Globals, then capabilities, then the keymap.
    for _ in 0..3 {
        queue.roundtrip(&mut probe).ok()?;
    }
    probe.keymap
}

impl Dispatch<wl_registry::WlRegistry, ()> for Probe {
    fn event(
        _: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, .. } = event
            && interface == "wl_seat"
        {
            registry.bind::<wl_seat::WlSeat, _, _>(name, 1, queue, ());
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Probe {
    fn event(
        _: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = event
            && c.contains(wl_seat::Capability::Keyboard)
        {
            seat.get_keyboard(queue, ());
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Probe {
    fn event(
        probe: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1), fd, size } = event {
            probe.keymap = read(fd, size as usize);
        }
    }
}

fn read(fd: OwnedFd, size: usize) -> Option<String> {
    let mut file = std::fs::File::from(fd);
    let mut bytes = vec![0; size];
    // The descriptor may be shared with other clients, so do not depend on its position.
    if file.read_exact_at(&mut bytes, 0).is_err() {
        bytes.clear();
        file.read_to_end(&mut bytes).ok()?;
    }
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    bytes.truncate(end);
    String::from_utf8(bytes).ok()
}

