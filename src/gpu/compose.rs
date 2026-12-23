//! Flattens a scene into the first image of the scaling chain.

use super::{Binding, Buffer, Gpu, Image, Pipeline, Sampler, dmabuf, write_set};
use crate::scene::{Content, Layer, Pixels, Scene};
use anyhow::Result;
use ash::vk;
use std::any::Any;
use std::sync::Arc;

pub struct Composer {
    gpu: Arc<Gpu>,
    pipeline: Pipeline,
    sampler: Sampler,
    imports: dmabuf::Cache,
}

/// Things the GPU reads while a frame is in flight.
#[derive(Default)]
pub struct InFlight {
    pub keep: Vec<Box<dyn Any>>,
    pub waits: Vec<dmabuf::Semaphore>,
}

impl Composer {
    pub fn new(gpu: &Arc<Gpu>) -> Result<Self> {
        let code = crate::fx::compile::compile_glsl(include_str!("compose.comp"))?;
        let bindings = [
            vk::DescriptorType::SAMPLED_IMAGE,
            vk::DescriptorType::SAMPLER,
            vk::DescriptorType::STORAGE_IMAGE,
        ];
        Ok(Self {
            gpu: gpu.clone(),
            pipeline: Pipeline::new(gpu, &code, c"main", &bindings, 36)?,
            sampler: Sampler::new(gpu, true, false)?,
            imports: Default::default(),
        })
    }

    pub fn record(
        &mut self,
        cmd: vk::CommandBuffer,
        pool: vk::DescriptorPool,
        scene: &Scene,
        target: &Image,
        flight: &mut InFlight,
    ) -> Result<()> {
        self.gpu.full_barrier(cmd);
        // SAFETY: `cmd` is recording.
        unsafe {
            self.gpu.device.cmd_clear_color_image(
                cmd,
                target.image,
                vk::ImageLayout::GENERAL,
                &vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] },
                &[super::COLOR_RANGE],
            )
        };
        self.gpu.full_barrier(cmd);
        for layer in &scene.layers {
            self.draw(cmd, pool, layer, target, flight)?;
        }
        Ok(())
    }

    fn draw(
        &mut self,
        cmd: vk::CommandBuffer,
        pool: vk::DescriptorPool,
        layer: &Layer,
        target: &Image,
        flight: &mut InFlight,
    ) -> Result<()> {
        let [x, y, w, h] = layer.dst;
        let visible = (
            (x + w).min(target.size.0 as i32) - x.max(0),
            (y + h).min(target.size.1 as i32) - y.max(0),
        );
        if visible.0 <= 0 || visible.1 <= 0 {
            return Ok(());
        }
        let set = self.pipeline.allocate_set(pool)?;
        let content: Arc<Content> = layer.content.clone();
        let mut imported = None;
        let view = match &content.pixels {
            Pixels::Dmabuf(buffer) => {
                let image = self.imports.get(&self.gpu, buffer)?;
                flight.waits.extend(dmabuf::acquire_fence(&self.gpu, buffer)?);
                image.acquire(cmd);
                let view = image.view;
                imported = Some(image);
                view
            }
            Pixels::Memory { size, bgra } => {
                let image = Image::new(&self.gpu, *size, vk::Format::B8G8R8A8_UNORM, false)?;
                let staging = Buffer::new(&self.gpu, bgra.len(), vk::BufferUsageFlags::TRANSFER_SRC)?;
                staging.write(bgra);
                image.copy_from(cmd, &staging);
                let view = image.view;
                flight.keep.push(Box::new((image, staging)));
                view
            }
        };
        write_set(
            &self.gpu,
            set,
            &[Binding::Sampled(view), Binding::Sampler(&self.sampler), Binding::Storage(target.view)],
        );
        let mut push = Vec::with_capacity(36);
        layer.src.iter().for_each(|v| push.extend(v.to_ne_bytes()));
        layer.dst.iter().for_each(|v| push.extend(v.to_ne_bytes()));
        push.extend((layer.opaque as i32).to_ne_bytes());
        let groups = ((visible.0 as u32).div_ceil(8), (visible.1 as u32).div_ceil(8));
        self.pipeline.dispatch(cmd, set, &push, groups);
        self.gpu.full_barrier(cmd);
        if let Some(image) = imported {
            image.release(cmd);
            flight.keep.push(Box::new(image));
        }
        flight.keep.push(Box::new(content));
        Ok(())
    }
}
