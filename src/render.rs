//! The render thread: waits for scenes from the compositor, scales and presents them.
//!
//! Presentation is also what paces the game. Each iteration first waits for room in the FIFO
//! swapchain and then sends one [`Event::Tick`]; the compositor lets the game produce one frame per
//! tick. With frame generation every present turns into two or more, so the display takes our
//! frames at exactly that fraction of its refresh rate, and that is the rate of the ticks.
//!
//! Games held to 60 fps are the exception: the compositor ignores the ticks and uses a clock of its
//! own. If that is faster than the display, only the newest picture is shown.

use crate::compositor::Event;
use crate::config::{Generator, Mode};
use crate::gpu::chain::{Chain, Library};
use crate::video::Recorder;
use crate::gpu::compose::{Composer, InFlight};
use crate::gpu::dmabuf::Semaphore;
use crate::gpu::present::{Surface, Swapchain};
use crate::gpu::{Buffer, DescriptorPool, Gpu, Image};
use crate::scene::Scene;
use anyhow::Result;
use ash::vk;
use smithay::reexports::calloop::channel::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Inbox {
    scene: Option<Scene>,
    window: (u32, u32),
    /// Refresh rate of the window's monitor in mHz.
    refresh: u32,
    quit: bool,
    /// Set when something other than the scene changed.
    redraw: bool,
    /// Whether to record the game's picture.
    recording: bool,
    /// Where the image is in the window, in pixels, for mapping the pointer.
    view: [i32; 4],
}

/// Shared between the host window, the compositor and the render thread.
#[derive(Default)]
pub struct Mailbox {
    inbox: Mutex<Inbox>,
    changed: Condvar,
}

impl Mailbox {
    fn update(&self, f: impl FnOnce(&mut Inbox)) {
        f(&mut self.inbox.lock().unwrap());
        self.changed.notify_all();
    }

    pub fn show(&self, scene: Scene) {
        // The replaced scene is dropped after unlocking, as that may release buffers.
        let mut scene = Some(scene);
        self.update(|i| std::mem::swap(&mut i.scene, &mut scene));
    }

    /// Whether the last scene has been picked up.
    pub fn is_idle(&self) -> bool {
        self.inbox.lock().unwrap().scene.is_none()
    }

    pub fn take_scene(&self, timeout: Duration) -> Option<Scene> {
        let guard = self.inbox.lock().unwrap();
        self.changed.wait_timeout_while(guard, timeout, |i| i.scene.is_none()).unwrap().0.scene.take()
    }

    pub fn resize(&self, window: (u32, u32)) {
        self.update(|i| {
            i.window = window;
            i.redraw = true;
        });
    }

    pub fn set_refresh(&self, mhz: u32) {
        self.update(|i| i.refresh = mhz);
    }

    pub fn toggle_recording(&self) {
        self.update(|i| {
            i.recording = !i.recording;
            i.redraw = true;
        });
    }

    pub fn quit(&self) {
        self.update(|i| i.quit = true);
    }

    pub fn view(&self) -> [i32; 4] {
        self.inbox.lock().unwrap().view
    }
}

/// How the pictures get their time on the screen.
#[derive(Clone, Copy)]
pub struct Timing {
    pub generator: Option<Generator>,
    /// Frames on the screen for each one of ours.
    pub frames: u32,
    /// Whether the game was made for 60 fps, see [`crate::host::pace`].
    pub sixty_fps: bool,
}

/// Keeps the queue of the display short when the game is faster than it and does not wait for it:
/// the next frame is chosen as late as possible instead of joining a full queue.
struct Lateness {
    /// Time to scale a frame and generate others before the display needs them.
    margin: Duration,
    /// When the last frame appeared.
    shown: Option<Instant>,
}

impl Lateness {
    const START: Duration = Duration::from_millis(8);
    const STEP: Duration = Duration::from_millis(1);

    fn new() -> Self {
        Self { margin: Self::START, shown: None }
    }

    /// Called when a frame appeared, with the time each one stays. Returns how long to wait.
    fn wait(&mut self, now: Instant, interval: Duration) -> Duration {
        // It came too late, so the one before stayed for longer.
        if self.shown.is_some_and(|shown| now - shown > interval.mul_f64(1.2)) {
            self.margin = (self.margin + Self::STEP).min(interval);
        }
        self.shown = Some(now);
        interval.saturating_sub(self.margin)
    }
}

struct Slot {
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    acquired: Semaphore,
    descriptors: DescriptorPool,
    flight: InFlight,
    busy: bool,
    /// Receives the game's picture while recording.
    capture: Option<Buffer>,
}

/// Descriptor sets per frame, i.e. how many layers a scene may have.
pub const MAX_LAYERS: usize = 64;

pub struct Renderer {
    gpu: Arc<Gpu>,
    surface: Arc<Surface>,
    mailbox: Arc<Mailbox>,
    events: Sender<Event>,
    mode: Mode,
    timing: Timing,
    composer: Composer,
    library: Library,
    pool: vk::CommandPool,
    slots: Vec<Slot>,
    next_slot: usize,
    swapchain: Option<Swapchain>,
    chain: Option<Chain>,
    scene: Option<Scene>,
    /// Whether `scene` has not been drawn yet.
    new_scene: bool,
    recorder: Option<Recorder>,
    /// Shown in the corner while recording.
    mark: Image,
    saving: Vec<std::thread::JoinHandle<()>>,
}

impl Renderer {
    pub fn new(
        gpu: Arc<Gpu>,
        surface: Surface,
        mailbox: Arc<Mailbox>,
        events: Sender<Event>,
        mode: Mode,
        timing: Timing,
    ) -> Result<Self> {
        let mut library = Library::default();
        for effect in mode.effects.iter().chain([&mode.downscaler]) {
            library.get(&gpu, &effect.name)?;
        }
        // SAFETY: freed in Drop, after waiting for the GPU.
        let (pool, slots) = unsafe {
            let d = &gpu.device;
            let pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(gpu.family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            let cmds = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(2),
            )?;
            let slots = cmds
                .into_iter()
                .map(|cmd| {
                    Ok(Slot {
                        cmd,
                        fence: d.create_fence(&vk::FenceCreateInfo::default(), None)?,
                        acquired: Semaphore::new(&gpu)?,
                        descriptors: DescriptorPool::new(&gpu, MAX_LAYERS as u32, MAX_LAYERS as u32)?,
                        flight: InFlight::default(),
                        busy: false,
                        capture: None,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            (pool, slots)
        };
        let mark = Image::new(&gpu, (24, 24), vk::Format::R8G8B8A8_UNORM, true)?;
        mark.upload(&[230, 30, 30, 255].repeat(24 * 24))?;
        Ok(Self {
            composer: Composer::new(&gpu)?,
            gpu,
            surface: Arc::new(surface),
            mailbox,
            events,
            mode,
            timing,
            library,
            pool,
            slots,
            next_slot: 0,
            swapchain: None,
            chain: None,
            scene: None,
            new_scene: false,
            recorder: None,
            mark,
            saving: vec![],
        })
    }

    /// Runs until the mailbox says to quit.
    pub fn run(&mut self) -> Result<()> {
        let mut last_dump = Instant::now();
        let mut dumped = true;
        let mut stats = Stats::new();
        let mut last_tick = Instant::now();
        let mut lateness = Lateness::new();
        loop {
            let (window, refresh, quit) = {
                let i = self.mailbox.inbox.lock().unwrap();
                (i.window, i.refresh.max(1000), i.quit)
            };
            if quit {
                return Ok(());
            }
            let interval = Duration::from_secs_f64(self.timing.frames as f64 * 1000.0 / refresh as f64);
            // The others do not say which of their pictures gets the number to wait for.
            let late = self.timing.generator == Some(Generator::Lsfg)
                && self.timing.sixty_fps
                && refresh / self.timing.frames < 60_000
                && crate::host::pace(refresh, self.timing.frames, true).own_clock;
            if window.0 == 0 || window.1 == 0 {
                self.wait_for_change(interval);
                continue;
            }

            if self.swapchain.as_ref().is_none_or(|s| s.size != window) {
                self.finish_all()?;
                self.swapchain = None;
                self.swapchain = Some(Swapchain::new(&self.gpu, &self.surface, window)?);
            }
            let slot = self.next_slot;
            self.finish(slot)?;
            // Blocks while the display still has enough frames queued.
            let swapchain = self.swapchain.as_ref().unwrap();
            let Ok(index) = swapchain.acquire(&self.slots[slot].acquired)? else {
                self.recreate_later()?;
                continue;
            };

            // The swapchain sets the pace. This only matters if it does not block, for example
            // while the window is hidden, and is slightly faster so that it never interferes.
            if let Some(early) = interval.mul_f64(0.98).checked_sub(last_tick.elapsed()) {
                std::thread::sleep(early);
            }
            loop {
                self.reap()?;
                last_tick = Instant::now();
                let _ = self.events.send(Event::Tick);
                if !dumped && last_dump.elapsed() > Duration::from_millis(300) {
                    self.dump();
                    (last_dump, dumped) = (Instant::now(), true);
                }
                if self.wait_for_change(interval) {
                    break;
                }
            }
            if self.mailbox.inbox.lock().unwrap().quit {
                return Ok(());
            }

            self.update_recorder()?;
            self.draw(slot, index)?;
            dumped = false;
            let swapchain = self.swapchain.as_ref().unwrap();
            if stats.frame() && late {
                log::debug!("frames are chosen {:?} before they are needed", lateness.margin);
            }
            let paced = self.timing.generator == Some(Generator::OpenFg);
            if swapchain.present(index, paced || late)?.is_err() {
                self.recreate_later()?;
            } else if paced {
                // Where the others wait, it leaves out frames. With the last frame on the screen,
                // only the pictures of this one are in the queue.
                swapchain.wait_for_previous(Duration::from_millis(100));
            } else if late {
                if swapchain.wait_for_last(Duration::from_millis(100)) {
                    std::thread::sleep(lateness.wait(Instant::now(), interval));
                } else {
                    lateness.shown = None;
                }
            }
            self.next_slot = (slot + 1) % self.slots.len();
        }
    }

    /// Waits for something to draw. Returns false on timeout.
    fn wait_for_change(&mut self, timeout: Duration) -> bool {
        let guard = self.mailbox.inbox.lock().unwrap();
        let idle = |i: &mut Inbox| i.scene.is_none() && !i.redraw && !i.quit;
        let (mut inbox, _) = self.mailbox.changed.wait_timeout_while(guard, timeout, idle).unwrap();
        let changed = !idle(&mut inbox);
        inbox.redraw = false;
        let new = inbox.scene.take();
        drop(inbox);
        if new.is_some() {
            self.scene = new;
            self.new_scene = true;
        }
        changed
    }

    fn recreate_later(&mut self) -> Result<()> {
        self.finish_all()?;
        self.swapchain = None;
        self.mailbox.update(|i| i.redraw = true);
        // An acquire semaphore may have been left signaled.
        for slot in &mut self.slots {
            slot.acquired = Semaphore::new(&self.gpu)?;
        }
        Ok(())
    }

    fn draw(&mut self, slot: usize, index: u32) -> Result<()> {
        let window = self.swapchain.as_ref().unwrap().size;
        if let Some(scene) = &self.scene {
            let stale = |c: &Chain| c.input.size != scene.size || c.window != window;
            if self.chain.as_ref().is_none_or(stale) {
                // In-flight frames may still use the old images.
                self.finish_all()?;
                self.chain = None;
                let scene = self.scene.as_ref().unwrap();
                self.chain = Some(Chain::new(&self.gpu, &mut self.library, &self.mode, scene.size, window)?);
            }
        }
        let swapchain = self.swapchain.as_ref().unwrap();
        let s = &mut self.slots[slot];
        let d = &self.gpu.device;
        // SAFETY: `finish` made sure the GPU is done with this slot's objects.
        unsafe {
            d.reset_descriptor_pool(s.descriptors.pool, vk::DescriptorPoolResetFlags::empty())?;
            d.begin_command_buffer(s.cmd, &vk::CommandBufferBeginInfo::default())?;
            if let (Some(scene), Some(chain)) = (&self.scene, &mut self.chain) {
                let pool = s.descriptors.pool;
                if let Err(e) = self.composer.record(s.cmd, pool, scene, &chain.input, &mut s.flight) {
                    log::error!("cannot show the game's buffer: {e:#}");
                }
                if let (Some(recorder), true) = (&mut self.recorder, self.new_scene) {
                    s.capture = recorder.buffer();
                    if let Some(buffer) = &s.capture {
                        chain.input.copy_to(s.cmd, buffer);
                    }
                }
                chain.record(s.cmd);
            }
            self.new_scene = false;
            let mark = self.recorder.is_some().then_some(&self.mark);
            let view = swapchain.record(s.cmd, index, self.chain.as_ref().map(Chain::output), mark);
            d.end_command_buffer(s.cmd)?;

            let cmds = [vk::CommandBufferSubmitInfo::default().command_buffer(s.cmd)];
            let all = vk::PipelineStageFlags2::ALL_COMMANDS;
            let info = |semaphore| vk::SemaphoreSubmitInfo::default().semaphore(semaphore).stage_mask(all);
            let mut waits = vec![info(s.acquired.semaphore)];
            waits.extend(s.flight.waits.iter().map(|w| info(w.semaphore)));
            let signals = [info(swapchain.finished(index))];
            let submit = [vk::SubmitInfo2::default()
                .command_buffer_infos(&cmds)
                .wait_semaphore_infos(&waits)
                .signal_semaphore_infos(&signals)];
            d.reset_fences(&[s.fence])?;
            d.queue_submit2(self.gpu.queue, &submit, s.fence)?;
            s.busy = true;
            self.mailbox.inbox.lock().unwrap().view = view;
        }
        Ok(())
    }

    /// For debugging: saves the scaled image as `$LVP_DUMP` every now and then.
    fn dump(&self) {
        if let (Some(path), Some(chain)) = (std::env::var_os("LVP_DUMP"), &self.chain) {
            let image = chain.output();
            let result = image.download().and_then(|mut pixels| {
                pixels.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
                let (w, h) = image.size;
                Ok(image::save_buffer(&path, &pixels, w, h, image::ExtendedColorType::Rgba8)?)
            });
            if let Err(e) = result {
                log::warn!("could not save the image: {e:#}");
            }
        }
    }

    /// Waits for a slot's frame and lets go of what it used.
    fn finish(&mut self, slot: usize) -> Result<()> {
        let s = &mut self.slots[slot];
        if s.busy {
            // SAFETY: the fence was submitted.
            unsafe { self.gpu.device.wait_for_fences(&[s.fence], true, u64::MAX)? };
            s.busy = false;
            s.flight = InFlight::default();
            if let (Some(picture), Some(recorder)) = (s.capture.take(), &mut self.recorder) {
                recorder.push(picture);
            }
        }
        Ok(())
    }

    fn oldest_first(&self) -> impl Iterator<Item = usize> + use<> {
        let (count, next) = (self.slots.len(), self.next_slot);
        (0..count).map(move |i| (next + i) % count)
    }

    /// Starts or stops recording as requested, or continues in a new file if the size changed.
    fn update_recorder(&mut self) -> Result<()> {
        let wanted = self.mailbox.inbox.lock().unwrap().recording;
        let size = self.scene.as_ref().map(|s| s.size);
        if self.recorder.as_ref().is_some_and(|r| !wanted || r.is_too_long() || Some(r.size) != size) {
            if self.recorder.as_ref().unwrap().is_too_long() {
                log::warn!("stopped recording because it is getting long");
                self.mailbox.update(|i| i.recording = false);
            }
            self.finish_all()?;
            let recorder = self.recorder.take();
            // Saving takes a moment, during which the game should go on.
            self.saving.push(std::thread::spawn(move || drop(recorder)));
        }
        let wanted = self.mailbox.inbox.lock().unwrap().recording;
        if let (true, None, Some(size)) = (wanted, &self.recorder, size) {
            self.finish_all()?;
            match Recorder::new(&self.gpu, size) {
                Ok(recorder) => self.recorder = Some(recorder),
                Err(e) => {
                    log::error!("cannot record: {e:#}");
                    self.mailbox.inbox.lock().unwrap().recording = false;
                }
            }
        }
        Ok(())
    }

    fn finish_all(&mut self) -> Result<()> {
        self.oldest_first().try_for_each(|i| self.finish(i))
    }

    /// Like [`Self::finish_all`] but only for frames that are already complete, so that the game
    /// gets its buffers back as early as possible.
    fn reap(&mut self) -> Result<()> {
        for i in self.oldest_first() {
            // SAFETY: the fence is alive.
            if self.slots[i].busy && unsafe { self.gpu.device.get_fence_status(self.slots[i].fence)? } {
                self.finish(i)?;
            }
        }
        Ok(())
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = self.finish_all();
        self.recorder = None;
        self.saving.drain(..).for_each(|t| drop(t.join()));
        self.gpu.wait_idle();
        // SAFETY: the GPU is idle.
        unsafe {
            for s in &self.slots {
                self.gpu.device.destroy_fence(s.fence, None);
            }
            self.gpu.device.destroy_command_pool(self.pool, None);
        }
    }
}

/// Logs the frame rate at debug level.
struct Stats {
    since: Instant,
    frames: u32,
}

impl Stats {
    fn new() -> Self {
        Self { since: Instant::now(), frames: 0 }
    }

    /// Counts a frame. Returns true every few seconds.
    fn frame(&mut self) -> bool {
        self.frames += 1;
        let elapsed = self.since.elapsed();
        if elapsed >= Duration::from_secs(2) {
            log::debug!("{:.2} real frames per second", self.frames as f64 / elapsed.as_secs_f64());
            *self = Self::new();
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_chosen_earlier_after_being_late() {
        let interval = Duration::from_millis(18);
        let mut lateness = Lateness::new();
        let start = Instant::now();
        assert_eq!(lateness.wait(start, interval), Duration::from_millis(10));
        assert_eq!(lateness.wait(start + interval, interval), Duration::from_millis(10));
        assert_eq!(lateness.wait(start + interval * 3, interval), Duration::from_millis(9));
        for i in 2..50 {
            lateness.wait(start + interval * 3 * i, interval);
        }
        assert_eq!(lateness.margin, interval);
    }
}
