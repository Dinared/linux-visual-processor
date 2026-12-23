//! Vulkan plumbing. Every image the program owns stays in the GENERAL layout, which keeps
//! synchronization down to plain memory barriers between passes.

pub mod chain;
pub mod compose;
pub mod dmabuf;
pub mod present;

use anyhow::{Context, Result, anyhow};
use ash::{khr, vk};
use std::ffi::CStr;
use std::sync::Arc;

pub struct Gpu {
    pub entry: ash::Entry,
    pub instance: ash::Instance,
    pub physical: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue: vk::Queue,
    pub family: u32,
    pub swapchain: khr::swapchain::Device,
    pub surface: khr::surface::Instance,
    /// Tells when a picture has appeared on the screen, if the driver can.
    pub present_wait: Option<khr::present_wait::Device>,
    pub memory_fd: khr::external_memory_fd::Device,
    pub semaphore_fd: khr::external_semaphore_fd::Device,
    /// Device number of the render node, for the dmabuf protocol.
    pub render_node: Option<libc::dev_t>,
    memory: vk::PhysicalDeviceMemoryProperties,
}

const DEVICE_EXTENSIONS: &[&CStr] = &[
    khr::swapchain::NAME,
    khr::external_memory_fd::NAME,
    khr::external_semaphore_fd::NAME,
    ash::ext::external_memory_dma_buf::NAME,
    ash::ext::image_drm_format_modifier::NAME,
    ash::ext::queue_family_foreign::NAME,
];

impl Gpu {
    /// `window` is the raw display handle to present to, or `None` for offline rendering.
    pub fn new(window: Option<raw_window_handle::RawDisplayHandle>) -> Result<Arc<Self>> {
        // SAFETY: loading the system's Vulkan loader; all handles below stay owned by `Gpu`.
        unsafe {
            let entry = ash::Entry::load().context("loading the Vulkan loader")?;
            let extensions = match window {
                Some(w) => ash_window::enumerate_required_extensions(w)?.to_vec(),
                None => vec![khr::surface::NAME.as_ptr()],
            };
            let app = vk::ApplicationInfo::default()
                .application_name(c"linux-visual-processor")
                .api_version(vk::API_VERSION_1_3);
            let info = vk::InstanceCreateInfo::default()
                .application_info(&app)
                .enabled_extension_names(&extensions);
            let instance = entry.create_instance(&info, None).context("creating the Vulkan instance")?;

            let mut candidates: Vec<_> = instance
                .enumerate_physical_devices()?
                .into_iter()
                .filter_map(|p| Self::rate(&instance, p).map(|(score, family)| (score, p, family)))
                .collect();
            candidates.sort_by_key(|c| std::cmp::Reverse(c.0));
            let &(_, physical, family) = candidates.first().ok_or_else(|| {
                anyhow!("no GPU supports Vulkan 1.3 with dmabuf import; is the driver up to date?")
            })?;
            let props = instance.get_physical_device_properties(physical);
            let name = props.device_name_as_c_str().unwrap_or(c"?").to_string_lossy().into_owned();
            log::info!("using GPU {name}");

            let priorities = [1.0];
            let queues =
                [vk::DeviceQueueCreateInfo::default().queue_family_index(family).queue_priorities(&priorities)];
            let mut names: Vec<_> = DEVICE_EXTENSIONS.iter().map(|e| e.as_ptr()).collect();
            let mut present_id = vk::PhysicalDevicePresentIdFeaturesKHR::default();
            let mut present_wait = vk::PhysicalDevicePresentWaitFeaturesKHR::default();
            let available = instance.enumerate_device_extension_properties(physical)?;
            let has = |name: &CStr| available.iter().any(|e| e.extension_name_as_c_str() == Ok(name));
            let mut can_wait = has(khr::present_id::NAME) && has(khr::present_wait::NAME);
            if can_wait {
                let mut query =
                    vk::PhysicalDeviceFeatures2::default().push_next(&mut present_id).push_next(&mut present_wait);
                instance.get_physical_device_features2(physical, &mut query);
                can_wait = present_id.present_id == vk::TRUE && present_wait.present_wait == vk::TRUE;
            }
            if can_wait {
                names.extend([khr::present_id::NAME.as_ptr(), khr::present_wait::NAME.as_ptr()]);
            }
            present_id.p_next = std::ptr::null_mut();
            present_wait.p_next = std::ptr::null_mut();
            let features = vk::PhysicalDeviceFeatures::default()
                .shader_storage_image_read_without_format(true)
                .shader_storage_image_write_without_format(true)
                .shader_storage_image_extended_formats(true)
                .shader_image_gather_extended(true);
            let mut sync2 = vk::PhysicalDeviceVulkan13Features::default().synchronization2(true);
            let info = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queues)
                .enabled_extension_names(&names)
                .enabled_features(&features)
                .push_next(&mut sync2);
            let info = if can_wait { info.push_next(&mut present_id).push_next(&mut present_wait) } else { info };
            let device = instance.create_device(physical, &info, None).context("creating the Vulkan device")?;

            Ok(Arc::new(Self {
                queue: device.get_device_queue(family, 0),
                family,
                swapchain: khr::swapchain::Device::new(&instance, &device),
                surface: khr::surface::Instance::new(&entry, &instance),
                present_wait: can_wait.then(|| khr::present_wait::Device::new(&instance, &device)),
                memory_fd: khr::external_memory_fd::Device::new(&instance, &device),
                semaphore_fd: khr::external_semaphore_fd::Device::new(&instance, &device),
                render_node: Self::find_render_node(&instance, physical),
                memory: instance.get_physical_device_memory_properties(physical),
                entry,
                instance,
                physical,
                device,
            }))
        }
    }

    /// Scores a GPU and picks its queue family, or `None` if it lacks something required.
    unsafe fn rate(instance: &ash::Instance, physical: vk::PhysicalDevice) -> Option<(u32, u32)> {
        unsafe {
            let props = instance.get_physical_device_properties(physical);
            if props.api_version < vk::API_VERSION_1_3 {
                return None;
            }
            let available = instance.enumerate_device_extension_properties(physical).ok()?;
            let has = |name: &CStr| available.iter().any(|e| e.extension_name_as_c_str() == Ok(name));
            if !DEVICE_EXTENSIONS.iter().all(|e| has(e)) {
                return None;
            }
            let wanted = vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE;
            let family = instance
                .get_physical_device_queue_family_properties(physical)
                .iter()
                .position(|f| f.queue_flags.contains(wanted))?;
            let score = match props.device_type {
                vk::PhysicalDeviceType::DISCRETE_GPU => 3,
                vk::PhysicalDeviceType::INTEGRATED_GPU => 2,
                vk::PhysicalDeviceType::CPU => 0,
                _ => 1,
            };
            Some((score, family as u32))
        }
    }

    unsafe fn find_render_node(instance: &ash::Instance, physical: vk::PhysicalDevice) -> Option<libc::dev_t> {
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
        unsafe { instance.get_physical_device_properties2(physical, &mut props) };
        (drm.has_render != 0).then(|| libc::makedev(drm.render_major as u32, drm.render_minor as u32))
    }

    pub fn memory_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> Result<u32> {
        self.memory
            .memory_types_as_slice()
            .iter()
            .enumerate()
            .position(|(i, t)| bits & (1 << i) != 0 && t.property_flags.contains(flags))
            .map(|i| i as u32)
            .ok_or_else(|| anyhow!("no suitable GPU memory type"))
    }

    /// Records commands with `f`, submits them and waits for completion.
    pub fn run_once(&self, f: impl FnOnce(vk::CommandBuffer)) -> Result<()> {
        self.run_once_after(|cmd| {
            f(cmd);
            vec![]
        })
    }

    /// Like [`Self::run_once`], but starts after the semaphores that `f` returns.
    pub fn run_once_after(&self, f: impl FnOnce(vk::CommandBuffer) -> Vec<vk::Semaphore>) -> Result<()> {
        // SAFETY: the pool and everything allocated from it outlive the wait below.
        unsafe {
            let d = &self.device;
            let pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(self.family),
                None,
            )?;
            let result = (|| -> Result<()> {
                let cmd = d.allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1),
                )?[0];
                d.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())?;
                let waits = f(cmd);
                d.end_command_buffer(cmd)?;
                let cmds = [cmd];
                let stages = vec![vk::PipelineStageFlags::ALL_COMMANDS; waits.len()];
                let submit = vk::SubmitInfo::default()
                    .command_buffers(&cmds)
                    .wait_semaphores(&waits)
                    .wait_dst_stage_mask(&stages);
                d.queue_submit(self.queue, &[submit], vk::Fence::null())?;
                d.queue_wait_idle(self.queue)?;
                Ok(())
            })();
            d.destroy_command_pool(pool, None);
            result
        }
    }

    /// Makes all earlier writes visible to all later commands.
    pub fn full_barrier(&self, cmd: vk::CommandBuffer) {
        let stages = vk::PipelineStageFlags2::COMPUTE_SHADER | vk::PipelineStageFlags2::ALL_TRANSFER;
        let barrier = [vk::MemoryBarrier2::default()
            .src_stage_mask(stages)
            .src_access_mask(vk::AccessFlags2::MEMORY_WRITE)
            .dst_stage_mask(stages)
            .dst_access_mask(vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE)];
        // SAFETY: `cmd` is in the recording state.
        unsafe {
            self.device.cmd_pipeline_barrier2(cmd, &vk::DependencyInfo::default().memory_barriers(&barrier))
        };
    }

    pub fn image_barrier(&self, cmd: vk::CommandBuffer, barrier: vk::ImageMemoryBarrier2) {
        let barrier = [barrier.subresource_range(COLOR_RANGE)];
        // SAFETY: `cmd` is in the recording state and the image is alive.
        unsafe {
            self.device
                .cmd_pipeline_barrier2(cmd, &vk::DependencyInfo::default().image_memory_barriers(&barrier))
        };
    }

    pub fn wait_idle(&self) {
        // SAFETY: only the render thread uses the queue.
        let _ = unsafe { self.device.device_wait_idle() };
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: everything created from the device holds an Arc<Gpu>, so it is gone by now.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

pub const COLOR_RANGE: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};

pub const COLOR_LAYER: vk::ImageSubresourceLayers = vk::ImageSubresourceLayers {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    mip_level: 0,
    base_array_layer: 0,
    layer_count: 1,
};

/// A 2D image with its view and memory.
pub struct Image {
    gpu: Arc<Gpu>,
    pub image: vk::Image,
    pub view: vk::ImageView,
    memory: vk::DeviceMemory,
    pub size: (u32, u32),
}

impl Image {
    /// Creates an image usable by every effect stage, already in the GENERAL layout.
    pub fn new(gpu: &Arc<Gpu>, size: (u32, u32), format: vk::Format, storage: bool) -> Result<Self> {
        let mut usage = vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST;
        if storage {
            usage |= vk::ImageUsageFlags::STORAGE;
        }
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width: size.0, height: size.1, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(usage);
        // SAFETY: handles are either stored in the returned value or freed by its Drop.
        let image = unsafe {
            let d = &gpu.device;
            let image = d.create_image(&info, None).with_context(|| format!("creating a {size:?} {format:?} image"))?;
            // From here on Drop cleans up; destroying null handles is a no-op.
            let mut this = Self {
                gpu: gpu.clone(),
                image,
                view: vk::ImageView::null(),
                memory: vk::DeviceMemory::null(),
                size,
            };
            let req = d.get_image_memory_requirements(image);
            let ty = gpu.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            let alloc = vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty);
            this.memory = d.allocate_memory(&alloc, None).context("allocating GPU memory")?;
            d.bind_image_memory(image, this.memory, 0)?;
            this.view = create_view(gpu, image, format)?;
            this
        };
        gpu.run_once(|cmd| {
            gpu.image_barrier(
                cmd,
                vk::ImageMemoryBarrier2::default()
                    .image(image.image)
                    .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                    .dst_access_mask(vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::GENERAL),
            )
        })?;
        Ok(image)
    }

    /// Replaces the whole contents with tightly packed texels.
    pub fn upload(&self, data: &[u8]) -> Result<()> {
        let staging = Buffer::new(&self.gpu, data.len(), vk::BufferUsageFlags::TRANSFER_SRC)?;
        staging.write(data);
        self.gpu.run_once(|cmd| self.copy_from(cmd, &staging))
    }

    pub fn copy_from(&self, cmd: vk::CommandBuffer, buffer: &Buffer) {
        // SAFETY: `cmd` is recording and both resources are alive.
        unsafe {
            self.gpu.device.cmd_copy_buffer_to_image(
                cmd,
                buffer.buffer,
                self.image,
                vk::ImageLayout::GENERAL,
                &[self.whole_copy()],
            )
        };
        self.gpu.full_barrier(cmd);
    }

    /// Reads back an image with 4-byte texels.
    pub fn download(&self) -> Result<Vec<u8>> {
        let len = self.size.0 as usize * self.size.1 as usize * 4;
        let staging = Buffer::new(&self.gpu, len, vk::BufferUsageFlags::TRANSFER_DST)?;
        self.gpu.run_once(|cmd| self.copy_to(cmd, &staging))?;
        Ok(staging.bytes().to_vec())
    }

    pub fn copy_to(&self, cmd: vk::CommandBuffer, buffer: &Buffer) {
        self.gpu.full_barrier(cmd);
        // SAFETY: `cmd` is recording and both resources are alive.
        unsafe {
            self.gpu.device.cmd_copy_image_to_buffer(
                cmd,
                self.image,
                vk::ImageLayout::GENERAL,
                buffer.buffer,
                &[self.whole_copy()],
            )
        };
        self.gpu.full_barrier(cmd);
    }

    fn whole_copy(&self) -> vk::BufferImageCopy {
        vk::BufferImageCopy::default()
            .image_subresource(COLOR_LAYER)
            .image_extent(vk::Extent3D { width: self.size.0, height: self.size.1, depth: 1 })
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: owners wait for the GPU before dropping images it may still use.
        unsafe {
            self.gpu.device.destroy_image_view(self.view, None);
            self.gpu.device.destroy_image(self.image, None);
            self.gpu.device.free_memory(self.memory, None);
        }
    }
}

pub fn create_view(gpu: &Gpu, image: vk::Image, format: vk::Format) -> Result<vk::ImageView> {
    let info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .subresource_range(COLOR_RANGE);
    // SAFETY: `image` is a live image of this format.
    Ok(unsafe { gpu.device.create_image_view(&info, None)? })
}

/// Host-visible, persistently mapped buffer.
pub struct Buffer {
    gpu: Arc<Gpu>,
    pub buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the mapping belongs to the buffer and is only accessed through `&self` methods by the
// one thread that owns it.
unsafe impl Send for Buffer {}

impl Buffer {
    pub fn new(gpu: &Arc<Gpu>, len: usize, usage: vk::BufferUsageFlags) -> Result<Self> {
        // SAFETY: handles are stored in the value and freed by its Drop.
        unsafe {
            let d = &gpu.device;
            let info = vk::BufferCreateInfo::default().size(len as u64).usage(usage);
            let mut this = Self {
                gpu: gpu.clone(),
                buffer: d.create_buffer(&info, None)?,
                memory: vk::DeviceMemory::null(),
                ptr: std::ptr::null_mut(),
                len,
            };
            let req = d.get_buffer_memory_requirements(this.buffer);
            let flags = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let ty = gpu
                .memory_type(req.memory_type_bits, flags | vk::MemoryPropertyFlags::HOST_CACHED)
                .or_else(|_| gpu.memory_type(req.memory_type_bits, flags))?;
            let alloc = vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty);
            this.memory = d.allocate_memory(&alloc, None)?;
            d.bind_buffer_memory(this.buffer, this.memory, 0)?;
            this.ptr = d.map_memory(this.memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())?.cast();
            Ok(this)
        }
    }

    pub fn write(&self, data: &[u8]) {
        assert!(data.len() <= self.len);
        // SAFETY: the mapping covers `self.len` bytes and the GPU is not using them.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr, data.len()) };
    }

    /// What the GPU has written. It has to be done with the buffer.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping covers `self.len` initialized bytes.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: owners wait for the GPU before dropping buffers it may still use.
        unsafe {
            self.gpu.device.destroy_buffer(self.buffer, None);
            self.gpu.device.free_memory(self.memory, None);
        }
    }
}

/// A compute pipeline with its layouts. All bindings are in set 0.
pub struct Pipeline {
    gpu: Arc<Gpu>,
    pub pipeline: vk::Pipeline,
    pub layout: vk::PipelineLayout,
    pub set_layout: vk::DescriptorSetLayout,
}

impl Pipeline {
    pub fn new(
        gpu: &Arc<Gpu>,
        spirv: &[u32],
        entry: &CStr,
        bindings: &[vk::DescriptorType],
        push_constants: u32,
    ) -> Result<Self> {
        let bindings: Vec<_> = bindings
            .iter()
            .enumerate()
            .map(|(i, ty)| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(i as u32)
                    .descriptor_type(*ty)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        // SAFETY: handles are stored in the value and freed by its Drop.
        unsafe {
            let d = &gpu.device;
            let mut this = Self {
                gpu: gpu.clone(),
                pipeline: vk::Pipeline::null(),
                layout: vk::PipelineLayout::null(),
                set_layout: d.create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )?,
            };
            let sets = [this.set_layout];
            let ranges = [vk::PushConstantRange {
                stage_flags: vk::ShaderStageFlags::COMPUTE,
                offset: 0,
                size: push_constants,
            }];
            let mut info = vk::PipelineLayoutCreateInfo::default().set_layouts(&sets);
            if push_constants > 0 {
                info = info.push_constant_ranges(&ranges);
            }
            this.layout = d.create_pipeline_layout(&info, None)?;
            let module = d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(spirv), None)?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(entry);
            let info = [vk::ComputePipelineCreateInfo::default().stage(stage).layout(this.layout)];
            let result = d.create_compute_pipelines(vk::PipelineCache::null(), &info, None);
            d.destroy_shader_module(module, None);
            this.pipeline = result.map_err(|(_, e)| e).context("creating a compute pipeline")?[0];
            Ok(this)
        }
    }

    /// Allocates one descriptor set from `pool`.
    pub fn allocate_set(&self, pool: vk::DescriptorPool) -> Result<vk::DescriptorSet> {
        let layouts = [self.set_layout];
        let info = vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&layouts);
        // SAFETY: the pool and layout are alive.
        Ok(unsafe { self.gpu.device.allocate_descriptor_sets(&info)?[0] })
    }

    /// Binds the pipeline and set, then dispatches.
    pub fn dispatch(&self, cmd: vk::CommandBuffer, set: vk::DescriptorSet, push: &[u8], groups: (u32, u32)) {
        let d = &self.gpu.device;
        // SAFETY: `cmd` is recording and the set matches this layout.
        unsafe {
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            d.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::COMPUTE, self.layout, 0, &[set], &[]);
            if !push.is_empty() {
                d.cmd_push_constants(cmd, self.layout, vk::ShaderStageFlags::COMPUTE, 0, push);
            }
            d.cmd_dispatch(cmd, groups.0, groups.1, 1);
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // SAFETY: owners wait for the GPU before dropping pipelines it may still use.
        unsafe {
            self.gpu.device.destroy_pipeline(self.pipeline, None);
            self.gpu.device.destroy_pipeline_layout(self.layout, None);
            self.gpu.device.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

pub struct Sampler {
    gpu: Arc<Gpu>,
    pub sampler: vk::Sampler,
}

impl Sampler {
    pub fn new(gpu: &Arc<Gpu>, linear: bool, wrap: bool) -> Result<Self> {
        let filter = if linear { vk::Filter::LINEAR } else { vk::Filter::NEAREST };
        let address =
            if wrap { vk::SamplerAddressMode::REPEAT } else { vk::SamplerAddressMode::CLAMP_TO_EDGE };
        let info = vk::SamplerCreateInfo::default()
            .min_filter(filter)
            .mag_filter(filter)
            .address_mode_u(address)
            .address_mode_v(address)
            .address_mode_w(address);
        // SAFETY: freed in Drop.
        Ok(Self { gpu: gpu.clone(), sampler: unsafe { gpu.device.create_sampler(&info, None)? } })
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        // SAFETY: owners wait for the GPU before dropping samplers it may still use.
        unsafe { self.gpu.device.destroy_sampler(self.sampler, None) };
    }
}

/// Descriptor pool sized for the kinds of descriptors used here.
pub struct DescriptorPool {
    gpu: Arc<Gpu>,
    pub pool: vk::DescriptorPool,
}

impl DescriptorPool {
    pub fn new(gpu: &Arc<Gpu>, sets: u32, per_kind: u32) -> Result<Self> {
        let sizes = [
            vk::DescriptorType::UNIFORM_BUFFER,
            vk::DescriptorType::SAMPLED_IMAGE,
            vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            vk::DescriptorType::STORAGE_IMAGE,
            vk::DescriptorType::SAMPLER,
        ]
        .map(|ty| vk::DescriptorPoolSize { ty, descriptor_count: per_kind });
        let info = vk::DescriptorPoolCreateInfo::default().max_sets(sets).pool_sizes(&sizes);
        // SAFETY: freed in Drop.
        Ok(Self { gpu: gpu.clone(), pool: unsafe { gpu.device.create_descriptor_pool(&info, None)? } })
    }
}

impl Drop for DescriptorPool {
    fn drop(&mut self) {
        // SAFETY: owners wait for the GPU before dropping pools it may still use.
        unsafe { self.gpu.device.destroy_descriptor_pool(self.pool, None) };
    }
}

pub enum Binding<'a> {
    Uniform(&'a Buffer),
    Sampled(vk::ImageView),
    Combined(vk::ImageView, &'a Sampler),
    Storage(vk::ImageView),
    Sampler(&'a Sampler),
}

/// Points bindings 0.. of `set` at the given resources.
pub fn write_set(gpu: &Gpu, set: vk::DescriptorSet, bindings: &[Binding]) {
    for (i, b) in bindings.iter().enumerate() {
        let image = |view, sampler| {
            [vk::DescriptorImageInfo { sampler, image_view: view, image_layout: vk::ImageLayout::GENERAL }]
        };
        let write = vk::WriteDescriptorSet::default().dst_set(set).dst_binding(i as u32);
        let (ty, infos, buffers) = match b {
            Binding::Uniform(b) => (
                vk::DescriptorType::UNIFORM_BUFFER,
                None,
                Some([vk::DescriptorBufferInfo { buffer: b.buffer, offset: 0, range: vk::WHOLE_SIZE }]),
            ),
            Binding::Sampled(v) => (vk::DescriptorType::SAMPLED_IMAGE, Some(image(*v, vk::Sampler::null())), None),
            Binding::Combined(v, s) => {
                (vk::DescriptorType::COMBINED_IMAGE_SAMPLER, Some(image(*v, s.sampler)), None)
            }
            Binding::Storage(v) => (vk::DescriptorType::STORAGE_IMAGE, Some(image(*v, vk::Sampler::null())), None),
            Binding::Sampler(s) => (vk::DescriptorType::SAMPLER, Some(image(vk::ImageView::null(), s.sampler)), None),
        };
        let mut write = write.descriptor_type(ty);
        if let Some(infos) = &infos {
            write = write.image_info(infos);
        }
        if let Some(buffers) = &buffers {
            write = write.buffer_info(buffers);
        }
        // SAFETY: the set is not in use by the GPU and the resources are alive.
        unsafe { gpu.device.update_descriptor_sets(&[write], &[]) };
    }
}
