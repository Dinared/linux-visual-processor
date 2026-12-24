//! The swapchain of the host window. lsfg-vk's layer hooks in here, after all scaling is done.

use std::cell::Cell;
use std::time::Duration;
use super::{COLOR_LAYER, COLOR_RANGE, Gpu, Image, dmabuf::Semaphore};
use anyhow::{Context, Result};
use ash::vk;
use std::sync::Arc;

pub struct Surface {
    gpu: Arc<Gpu>,
    pub surface: vk::SurfaceKHR,
}

impl Surface {
    /// # Safety
    /// The handles must stay valid for the lifetime of the surface.
    pub unsafe fn new(
        gpu: &Arc<Gpu>,
        display: raw_window_handle::RawDisplayHandle,
        window: raw_window_handle::RawWindowHandle,
    ) -> Result<Self> {
        let surface = unsafe { ash_window::create_surface(&gpu.entry, &gpu.instance, display, window, None) }
            .context("creating the window's Vulkan surface")?;
        Ok(Self { gpu: gpu.clone(), surface })
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: swapchains hold an Arc<Surface>, so none is left.
        unsafe { self.gpu.surface.destroy_surface(self.surface, None) };
    }
}

pub struct Swapchain {
    gpu: Arc<Gpu>,
    _surface: Arc<Surface>,
    swapchain: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    /// Signaled when an image is ready to be presented, one per image.
    finished: Vec<Semaphore>,
    /// Number of the last presented picture.
    presented: Cell<u64>,
    pub size: (u32, u32),
}

/// The swapchain no longer matches the window.
pub struct OutOfDate;

impl Swapchain {
    pub fn new(gpu: &Arc<Gpu>, surface: &Arc<Surface>, size: (u32, u32)) -> Result<Self> {
        // SAFETY: the surface is alive; handles are stored in the value and freed by its Drop.
        unsafe {
            let (s, p) = (surface.surface, gpu.physical);
            let caps = gpu.surface.get_physical_device_surface_capabilities(p, s)?;
            let formats = gpu.surface.get_physical_device_surface_formats(p, s)?;
            // Plain UNORM: effects work on gamma-encoded values, as in Magpie.
            let format = [vk::Format::B8G8R8A8_UNORM, vk::Format::R8G8B8A8_UNORM]
                .iter()
                .find_map(|want| {
                    formats.iter().find(|f| {
                        f.format == *want && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
                    })
                })
                .context("the window supports no 8-bit sRGB format")?;
            let extent = match caps.current_extent.width {
                u32::MAX => vk::Extent2D {
                    width: size.0.clamp(caps.min_image_extent.width, caps.max_image_extent.width),
                    height: size.1.clamp(caps.min_image_extent.height, caps.max_image_extent.height),
                },
                _ => caps.current_extent,
            };
            let max = if caps.max_image_count == 0 { u32::MAX } else { caps.max_image_count };
            let alpha = if caps.supported_composite_alpha.contains(vk::CompositeAlphaFlagsKHR::OPAQUE) {
                vk::CompositeAlphaFlagsKHR::OPAQUE
            } else {
                vk::CompositeAlphaFlagsKHR::INHERIT
            };
            let info = vk::SwapchainCreateInfoKHR::default()
                .surface(s)
                .min_image_count(caps.min_image_count.max(3).min(max))
                .image_format(format.format)
                .image_color_space(format.color_space)
                .image_extent(extent)
                .image_array_layers(1)
                .image_usage(vk::ImageUsageFlags::TRANSFER_DST)
                .pre_transform(caps.current_transform)
                .composite_alpha(alpha)
                .present_mode(vk::PresentModeKHR::FIFO)
                .clipped(true);
            let mut this = Self {
                gpu: gpu.clone(),
                _surface: surface.clone(),
                swapchain: gpu.swapchain.create_swapchain(&info, None).context("creating the swapchain")?,
                images: vec![],
                finished: vec![],
                presented: Cell::new(0),
                size: (extent.width, extent.height),
            };
            this.images = gpu.swapchain.get_swapchain_images(this.swapchain)?;
            this.finished = this.images.iter().map(|_| Semaphore::new(gpu)).collect::<Result<_>>()?;
            Ok(this)
        }
    }

    /// Blocks until the display is ready to take another frame.
    pub fn acquire(&self, signal: &Semaphore) -> Result<Result<u32, OutOfDate>> {
        // SAFETY: the semaphore is unsignaled and unused.
        let r = unsafe {
            self.gpu.swapchain.acquire_next_image(self.swapchain, u64::MAX, signal.semaphore, vk::Fence::null())
        };
        match r {
            Ok((index, _)) => Ok(Ok(index)),
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => Ok(Err(OutOfDate)),
            Err(e) => Err(e).context("acquiring a swapchain image"),
        }
    }

    /// Copies `image` to the middle of the window, cropping it if necessary. Without an image the
    /// window is cleared. `mark` goes into the top left corner. Returns where the image ended up: x, y, width, height.
    pub fn record(&self, cmd: vk::CommandBuffer, index: u32, image: Option<&Image>, mark: Option<&Image>) -> [i32; 4] {
        let d = &self.gpu.device;
        let target = self.images[index as usize];
        let transfer = vk::PipelineStageFlags2::ALL_TRANSFER;
        let to_dst = vk::ImageMemoryBarrier2::default()
            .image(target)
            .src_stage_mask(transfer)
            .dst_stage_mask(transfer)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        self.gpu.image_barrier(cmd, to_dst);
        // SAFETY: `cmd` is recording; both images are alive and in the stated layouts.
        unsafe {
            d.cmd_clear_color_image(
                cmd,
                target,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] },
                &[COLOR_RANGE],
            )
        };
        self.gpu.full_barrier(cmd);
        let mut rect = [0; 4];
        if let Some(image) = image {
            let (x, src_x, dst_x, w) = centre(image.size.0, self.size.0);
            let (y, src_y, dst_y, h) = centre(image.size.1, self.size.1);
            rect = [x, y, image.size.0 as i32, image.size.1 as i32];
            let corners = |x: i32, y: i32| {
                [vk::Offset3D { x, y, z: 0 }, vk::Offset3D { x: x + w, y: y + h, z: 1 }]
            };
            let blit = [vk::ImageBlit {
                src_subresource: COLOR_LAYER,
                src_offsets: corners(src_x, src_y),
                dst_subresource: COLOR_LAYER,
                dst_offsets: corners(dst_x, dst_y),
            }];
            // SAFETY: as above, and `centre` keeps the regions inside both images.
            unsafe {
                d.cmd_blit_image(
                    cmd,
                    image.image,
                    vk::ImageLayout::GENERAL,
                    target,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &blit,
                    vk::Filter::NEAREST,
                )
            };
        }
        if let Some(mark) = mark.filter(|m| m.size.0 < self.size.0 && m.size.1 < self.size.1) {
            self.gpu.full_barrier(cmd);
            let end = vk::Offset3D { x: mark.size.0 as i32, y: mark.size.1 as i32, z: 1 };
            let blit = [vk::ImageBlit {
                src_subresource: COLOR_LAYER,
                src_offsets: [vk::Offset3D::default(), end],
                dst_subresource: COLOR_LAYER,
                dst_offsets: [vk::Offset3D::default(), end],
            }];
            // SAFETY: as above.
            unsafe {
                d.cmd_blit_image(
                    cmd,
                    mark.image,
                    vk::ImageLayout::GENERAL,
                    target,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &blit,
                    vk::Filter::NEAREST,
                )
            };
        }
        let to_present = vk::ImageMemoryBarrier2::default()
            .image(target)
            .src_stage_mask(transfer)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::PRESENT_SRC_KHR);
        self.gpu.image_barrier(cmd, to_present);
        rect
    }

    pub fn finished(&self, index: u32) -> vk::Semaphore {
        self.finished[index as usize].semaphore
    }

    /// Waits until the picture before the last presented one is on the screen. It may take longer
    /// than `timeout`, for example while the window is hidden, which does not matter.
    pub fn wait_for_previous(&self, timeout: Duration) {
        self.wait_for(self.presented.get().saturating_sub(1), timeout);
    }

    /// Like [`Self::wait_for_previous`] for the last picture. lsfg-vk hands its number to the first
    /// of the generated pictures that go before it. Returns whether it is on the screen.
    pub fn wait_for_last(&self, timeout: Duration) -> bool {
        self.wait_for(self.presented.get(), timeout)
    }

    fn wait_for(&self, number: u64, timeout: Duration) -> bool {
        let (Some(extension), 1..) = (&self.gpu.present_wait, number) else { return false };
        // SAFETY: the swapchain is alive and got this number. Errors show up when presenting.
        unsafe { extension.wait_for_present(self.swapchain, number, timeout.as_nanos() as u64) }.is_ok()
    }

    /// `numbered` makes [`Self::wait_for_previous`] and the like possible.
    pub fn present(&self, index: u32, numbered: bool) -> Result<Result<(), OutOfDate>> {
        let (wait, chains, indices) = ([self.finished(index)], [self.swapchain], [index]);
        let ids = [self.presented.get() + 1];
        let mut id = vk::PresentIdKHR::default().present_ids(&ids);
        let mut info =
            vk::PresentInfoKHR::default().wait_semaphores(&wait).swapchains(&chains).image_indices(&indices);
        if numbered && self.gpu.present_wait.is_some() {
            info = info.push_next(&mut id);
        }
        self.presented.set(ids[0]);
        // SAFETY: the image was acquired and its commands were submitted.
        match unsafe { self.gpu.swapchain.queue_present(self.gpu.queue, &info) } {
            Ok(_) => Ok(Ok(())),
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => Ok(Err(OutOfDate)),
            Err(e) => Err(e).context("presenting"),
        }
    }
}

impl Drop for Swapchain {
    fn drop(&mut self) {
        self.gpu.wait_idle();
        // SAFETY: the GPU is idle.
        unsafe { self.gpu.swapchain.destroy_swapchain(self.swapchain, None) };
    }
}

/// Centres `image` in `window` along one axis: (image position, source start, target start, length).
fn centre(image: u32, window: u32) -> (i32, i32, i32, i32) {
    let position = (window as i32 - image as i32) / 2;
    (position, (-position).max(0), position.max(0), image.min(window) as i32)
}

#[cfg(test)]
mod tests {
    #[test]
    fn centring_letterboxes_or_crops() {
        assert_eq!(super::centre(800, 1000), (100, 0, 100, 800));
        assert_eq!(super::centre(1000, 800), (-100, 100, 0, 800));
        assert_eq!(super::centre(5, 5), (0, 0, 0, 5));
    }
}
