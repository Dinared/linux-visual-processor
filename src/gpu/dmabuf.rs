//! Zero-copy import of the buffers clients render into.

use super::{Gpu, create_view};
use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use smithay::backend::allocator::dmabuf::{Dmabuf, WeakDmabuf};
use smithay::backend::allocator::{Buffer as _, Format, Fourcc, Modifier};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::Arc;

const FORMATS: &[(Fourcc, vk::Format)] = &[
    (Fourcc::Argb8888, vk::Format::B8G8R8A8_UNORM),
    (Fourcc::Xrgb8888, vk::Format::B8G8R8A8_UNORM),
    (Fourcc::Abgr8888, vk::Format::R8G8B8A8_UNORM),
    (Fourcc::Xbgr8888, vk::Format::R8G8B8A8_UNORM),
    (Fourcc::Argb2101010, vk::Format::A2R10G10B10_UNORM_PACK32),
    (Fourcc::Xrgb2101010, vk::Format::A2R10G10B10_UNORM_PACK32),
    (Fourcc::Abgr2101010, vk::Format::A2B10G10R10_UNORM_PACK32),
    (Fourcc::Xbgr2101010, vk::Format::A2B10G10R10_UNORM_PACK32),
];

fn vk_format(code: Fourcc) -> Option<vk::Format> {
    FORMATS.iter().find(|f| f.0 == code).map(|f| f.1)
}

pub fn has_alpha(code: Fourcc) -> bool {
    matches!(code, Fourcc::Argb8888 | Fourcc::Abgr8888 | Fourcc::Argb2101010 | Fourcc::Abgr2101010)
}

fn modifier_properties(gpu: &Gpu, format: vk::Format) -> Vec<vk::DrmFormatModifierPropertiesEXT> {
    // SAFETY: the two-call pattern with a list sized by the first call.
    unsafe {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        gpu.instance.get_physical_device_format_properties2(gpu.physical, format, &mut props);
        let count = list.drm_format_modifier_count as usize;
        let mut out = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut out);
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        gpu.instance.get_physical_device_format_properties2(gpu.physical, format, &mut props);
        out
    }
}

/// Every format and modifier clients may use.
pub fn supported_formats(gpu: &Gpu) -> Vec<Format> {
    let mut out = Vec::new();
    for &(code, format) in FORMATS {
        for p in modifier_properties(gpu, format) {
            if p.drm_format_modifier_tiling_features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE) {
                out.push(Format { code, modifier: Modifier::from(p.drm_format_modifier) });
            }
        }
    }
    out
}

pub struct Imported {
    gpu: Arc<Gpu>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    pub view: vk::ImageView,
}

impl Imported {
    fn new(gpu: &Arc<Gpu>, buffer: &Dmabuf) -> Result<Self> {
        let format = buffer.format();
        let vk_format = vk_format(format.code).ok_or_else(|| anyhow!("unsupported format {:?}", format.code))?;
        let modifier: u64 = format.modifier.into();
        let planes: Vec<_> = buffer
            .offsets()
            .zip(buffer.strides())
            .map(|(offset, stride)| vk::SubresourceLayout {
                offset: offset as u64,
                row_pitch: stride as u64,
                ..Default::default()
            })
            .collect();
        let expected = modifier_properties(gpu, vk_format)
            .iter()
            .find(|p| p.drm_format_modifier == modifier)
            .map(|p| p.drm_format_modifier_plane_count as usize);
        if expected != Some(planes.len()) {
            bail!("unsupported buffer layout {format:?} with {} planes", planes.len());
        }
        let handle = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(handle);
        let mut layout = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&planes);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D { width: buffer.width(), height: buffer.height(), depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .push_next(&mut external)
            .push_next(&mut layout);
        // SAFETY: handles are stored in the value and freed by its Drop.
        unsafe {
            let d = &gpu.device;
            let mut this = Self {
                gpu: gpu.clone(),
                image: d.create_image(&info, None).context("creating an image for a client buffer")?,
                memory: vk::DeviceMemory::null(),
                view: vk::ImageView::null(),
            };
            // All planes share one allocation with every driver that matters here.
            let fd: OwnedFd = buffer.handles().next().context("buffer has no planes")?.try_clone_to_owned()?;
            let mut fd_props = vk::MemoryFdPropertiesKHR::default();
            gpu.memory_fd.get_memory_fd_properties(handle, fd.as_raw_fd(), &mut fd_props)?;
            let req = d.get_image_memory_requirements(this.image);
            let ty = gpu.memory_type(
                req.memory_type_bits & fd_props.memory_type_bits,
                vk::MemoryPropertyFlags::empty(),
            )?;
            let raw = fd.into_raw_fd();
            let mut import = vk::ImportMemoryFdInfoKHR::default().handle_type(handle).fd(raw);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(this.image);
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(ty)
                .push_next(&mut import)
                .push_next(&mut dedicated);
            this.memory = d.allocate_memory(&alloc, None).map_err(|e| {
                // Vulkan only takes ownership of the descriptor on success.
                drop(OwnedFd::from_raw_fd(raw));
                anyhow!("importing a client buffer: {e}")
            })?;
            d.bind_image_memory(this.image, this.memory, 0)?;
            this.view = create_view(gpu, this.image, vk_format)?;
            Ok(this)
        }
    }

    fn barrier(&self) -> vk::ImageMemoryBarrier2<'_> {
        vk::ImageMemoryBarrier2::default()
            .image(self.image)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::GENERAL)
    }

    pub fn acquire(&self, cmd: vk::CommandBuffer) {
        self.gpu.image_barrier(
            cmd,
            self.barrier()
                .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                .dst_queue_family_index(self.gpu.family)
                .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .dst_access_mask(vk::AccessFlags2::SHADER_READ),
        );
    }

    pub fn release(&self, cmd: vk::CommandBuffer) {
        self.gpu.image_barrier(
            cmd,
            self.barrier()
                .src_queue_family_index(self.gpu.family)
                .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .src_access_mask(vk::AccessFlags2::SHADER_READ),
        );
    }
}

impl Drop for Imported {
    fn drop(&mut self) {
        // SAFETY: in-flight frames hold their own Arc, so the GPU is done with it.
        unsafe {
            self.gpu.device.destroy_image_view(self.view, None);
            self.gpu.device.destroy_image(self.image, None);
            self.gpu.device.free_memory(self.memory, None);
        }
    }
}

/// Imports by buffer, dropped once the client destroys the buffer.
#[derive(Default)]
pub struct Cache(Vec<(WeakDmabuf, Arc<Imported>)>);

impl Cache {
    pub fn get(&mut self, gpu: &Arc<Gpu>, buffer: &Dmabuf) -> Result<Arc<Imported>> {
        self.0.retain(|(weak, _)| !weak.is_gone());
        let weak = buffer.weak();
        if let Some((_, image)) = self.0.iter().find(|(w, _)| *w == weak) {
            return Ok(image.clone());
        }
        let image = Arc::new(Imported::new(gpu, buffer)?);
        self.0.push((weak, image.clone()));
        Ok(image)
    }
}

pub struct Semaphore {
    gpu: Arc<Gpu>,
    pub semaphore: vk::Semaphore,
}

impl Semaphore {
    pub fn new(gpu: &Arc<Gpu>) -> Result<Self> {
        // SAFETY: freed in Drop.
        let semaphore = unsafe { gpu.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)? };
        Ok(Self { gpu: gpu.clone(), semaphore })
    }
}

impl Drop for Semaphore {
    fn drop(&mut self) {
        // SAFETY: owners wait for the GPU before dropping semaphores it may still use.
        unsafe { self.gpu.device.destroy_semaphore(self.semaphore, None) };
    }
}

#[repr(C)]
struct ExportSyncFile {
    flags: u32,
    fd: i32,
}
const DMA_BUF_SYNC_READ: u32 = 1;
/// `_IOWR('b', 2, struct dma_buf_export_sync_file)`
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xC008_6202;

/// Semaphore signaled once the client's rendering to `buffer` finishes. `None` if the kernel does
/// not track it, in which case there is nothing to wait for.
pub fn acquire_fence(gpu: &Arc<Gpu>, buffer: &Dmabuf) -> Result<Option<Semaphore>> {
    let Some(plane) = buffer.handles().next() else { return Ok(None) };
    let mut arg = ExportSyncFile { flags: DMA_BUF_SYNC_READ, fd: -1 };
    // SAFETY: the argument matches the ioctl's layout and the descriptor is a live dmabuf.
    let r = unsafe { libc::ioctl(plane.as_fd().as_raw_fd(), DMA_BUF_IOCTL_EXPORT_SYNC_FILE as _, &mut arg) };
    if r != 0 || arg.fd < 0 {
        return Ok(None);
    }
    // SAFETY: the kernel just gave us this descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(arg.fd) };
    let semaphore = Semaphore::new(gpu)?;
    let info = vk::ImportSemaphoreFdInfoKHR::default()
        .semaphore(semaphore.semaphore)
        .flags(vk::SemaphoreImportFlags::TEMPORARY)
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
        .fd(fd.as_raw_fd());
    // SAFETY: on success Vulkan owns the descriptor, so ours must not close it.
    unsafe { gpu.semaphore_fd.import_semaphore_fd(&info)? };
    std::mem::forget(fd);
    Ok(Some(semaphore))
}
