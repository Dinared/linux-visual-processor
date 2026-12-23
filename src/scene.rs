//! What the compositor hands to the renderer: the game's window and anything on top of it.

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::reexports::calloop::channel::Sender;
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use std::sync::Arc;

pub enum Pixels {
    Dmabuf(Dmabuf),
    /// Copied from shared memory: tightly packed BGRA.
    Memory { size: (u32, u32), bgra: Vec<u8> },
}

/// Sent once nobody reads a client buffer any more.
pub struct Released {
    pub buffer: WlBuffer,
    /// Whether the buffer counts against the game's frame rate limit.
    pub limited: bool,
}

/// Contents of a client buffer. Dropping the last reference gives the buffer back.
pub struct Content {
    pub pixels: Pixels,
    pub release: Option<(Released, Sender<super::compositor::Event>)>,
}

impl Drop for Content {
    fn drop(&mut self) {
        if let Some((released, sender)) = self.release.take() {
            // Fails only while shutting down.
            let _ = sender.send(super::compositor::Event::Released(released));
        }
    }
}

#[derive(Clone)]
pub struct Layer {
    pub content: Arc<Content>,
    /// Source rectangle as fractions of the buffer: x, y, width, height.
    pub src: [f32; 4],
    /// Destination in scene pixels: x, y, width, height.
    pub dst: [i32; 4],
    pub opaque: bool,
}

/// Bottom layer first.
#[derive(Clone)]
pub struct Scene {
    pub size: (u32, u32),
    pub layers: Vec<Layer>,
}
