//! Runs a scaling mode: its effects in order, then the optional downscale to fit the window.

use super::{Binding, Buffer, DescriptorPool, Gpu, Image, Pipeline, Sampler, write_set};
use crate::config::{EffectOptions, Mode, Scaling, fit_factor};
use crate::fx::{self, Effect, INPUT, OUTPUT};
use anyhow::{Context, Result, bail};
use ash::vk;
use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;

/// An effect with everything that does not depend on image sizes.
pub struct Compiled {
    pub effect: Effect,
    pipelines: Vec<Pipeline>,
    samplers: Vec<Sampler>,
    /// Lookup tables loaded from files, by texture index.
    tables: HashMap<usize, Image>,
}

impl Compiled {
    fn new(gpu: &Arc<Gpu>, name: &str) -> Result<Self> {
        let effect = fx::load(name)?;
        let spirv = fx::compile::compile(&effect)?;
        let pipelines = effect
            .passes
            .par_iter()
            .zip(&spirv)
            .map(|(pass, code)| {
                let mut bindings = vec![vk::DescriptorType::UNIFORM_BUFFER];
                let input = match pass.combined {
                    Some(_) => vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                    None => vk::DescriptorType::SAMPLED_IMAGE,
                };
                bindings.extend(pass.inputs.iter().map(|_| input));
                bindings.extend(pass.outputs.iter().map(|_| vk::DescriptorType::STORAGE_IMAGE));
                bindings.extend(effect.samplers.iter().map(|_| vk::DescriptorType::SAMPLER));
                let entry = if effect.kind == fx::Kind::Glsl { c"main" } else { c"lvp_main" };
                Pipeline::new(gpu, code, entry, &bindings, 0)
            })
            .collect::<Result<Vec<_>>>()
            .with_context(|| format!("preparing effect `{name}`"))?;
        let samplers =
            effect.samplers.iter().map(|s| Sampler::new(gpu, s.linear, s.wrap)).collect::<Result<_>>()?;
        let mut tables = HashMap::new();
        for (i, texture) in effect.textures.iter().enumerate() {
            if let Some(source) = &texture.source {
                let data = match source {
                    fx::Source::File(path) => Arc::new(fx::dds::load(path)?),
                    fx::Source::Data(data) => data.clone(),
                };
                let image = Image::new(gpu, (data.width, data.height), data.format, false)?;
                image.upload(&data.data)?;
                tables.insert(i, image);
            }
        }
        Ok(Self { effect, pipelines, samplers, tables })
    }
}

/// Compiled effects by name, kept across chain rebuilds.
#[derive(Default)]
pub struct Library(HashMap<String, Arc<Compiled>>);

impl Library {
    pub fn get(&mut self, gpu: &Arc<Gpu>, name: &str) -> Result<Arc<Compiled>> {
        if let Some(c) = self.0.get(name) {
            return Ok(c.clone());
        }
        let start = std::time::Instant::now();
        let compiled = Arc::new(Compiled::new(gpu, name)?);
        log::info!("prepared effect {name} in {:.0?}", start.elapsed());
        self.0.insert(name.into(), compiled.clone());
        Ok(compiled)
    }
}

struct Stage {
    fx: Arc<Compiled>,
    options: EffectOptions,
    sizes: Vec<(u32, u32)>,
    /// Images owned by the stage, by texture index. INPUT belongs to the previous stage.
    images: HashMap<usize, Image>,
    constants: Buffer,
    sets: Vec<vk::DescriptorSet>,
    _pool: DescriptorPool,
}

impl Stage {
    fn new(
        gpu: &Arc<Gpu>,
        fx: Arc<Compiled>,
        options: &EffectOptions,
        input: &Image,
        requested: (u32, u32),
    ) -> Result<Self> {
        let e = &fx.effect;
        let output = e.output_size(input.size, requested)?;
        let mut sizes = vec![input.size, output];
        for (i, t) in e.textures.iter().enumerate().skip(2) {
            sizes.push(match (&t.size, fx.tables.get(&i)) {
                (_, Some(table)) => table.size,
                (Some((w, h)), None) => {
                    let vars = fx::expr::Vars { input: input.size, output: Some(output) };
                    (fx::expr::eval_size(w, &vars)?, fx::expr::eval_size(h, &vars)?)
                }
                (None, None) => bail!("texture {} has no size", t.name),
            });
        }
        let mut images = HashMap::new();
        for (i, t) in e.textures.iter().enumerate() {
            if i != INPUT && !fx.tables.contains_key(&i) {
                images.insert(i, Image::new(gpu, sizes[i], t.format.vk, true)?);
            }
        }
        let view = |i: usize| match i {
            INPUT => input.view,
            _ => fx.tables.get(&i).unwrap_or_else(|| &images[&i]).view,
        };

        let words = fx::compile::constants(e, &sizes, |p| p.default, 0).len();
        // Uniform blocks are padded to 16 bytes.
        let constants = Buffer::new(gpu, (words * 4).next_multiple_of(16), vk::BufferUsageFlags::UNIFORM_BUFFER)?;
        let per_kind = e.passes.iter().map(|p| p.inputs.len() + p.outputs.len() + e.samplers.len() + 1).sum::<usize>();
        let pool = DescriptorPool::new(gpu, e.passes.len() as u32, per_kind as u32)?;
        let mut sets = Vec::new();
        for (pass, pipeline) in e.passes.iter().zip(&fx.pipelines) {
            let set = pipeline.allocate_set(pool.pool)?;
            let mut bindings = vec![Binding::Uniform(&constants)];
            bindings.extend(pass.inputs.iter().map(|&i| match pass.combined {
                Some(s) => Binding::Combined(view(i), &fx.samplers[s]),
                None => Binding::Sampled(view(i)),
            }));
            bindings.extend(pass.outputs.iter().map(|&i| Binding::Storage(view(i))));
            bindings.extend(fx.samplers.iter().map(Binding::Sampler));
            write_set(gpu, set, &bindings);
            sets.push(set);
        }
        let stage =
            Self { options: options.clone(), sizes, images, constants, sets, _pool: pool, fx: fx.clone() };
        stage.write_constants(0);
        Ok(stage)
    }

    fn write_constants(&self, frame: u32) {
        let params = &self.options.params;
        let words = fx::compile::constants(
            &self.fx.effect,
            &self.sizes,
            |p| params.get(&p.name).copied().unwrap_or(p.default),
            frame,
        );
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
        self.constants.write(&bytes);
    }

    fn output(&self) -> &Image {
        &self.images[&OUTPUT]
    }

    fn record(&self, gpu: &Gpu, cmd: vk::CommandBuffer) {
        for ((pass, pipeline), set) in self.fx.effect.passes.iter().zip(&self.fx.pipelines).zip(&self.sets) {
            let (w, h) = self.sizes[pass.outputs[0]];
            let groups = (w.div_ceil(pass.block.0), h.div_ceil(pass.block.1));
            pipeline.dispatch(cmd, *set, &[], groups);
            gpu.full_barrier(cmd);
        }
    }
}

/// A scaling mode instantiated for one input size and window size.
pub struct Chain {
    gpu: Arc<Gpu>,
    pub input: Image,
    pub window: (u32, u32),
    stages: Vec<Stage>,
    frame: u32,
}

impl Chain {
    pub fn new(
        gpu: &Arc<Gpu>,
        library: &mut Library,
        mode: &Mode,
        input: (u32, u32),
        window: (u32, u32),
    ) -> Result<Self> {
        let input = Image::new(gpu, input, vk::Format::R8G8B8A8_UNORM, true)?;
        let mut stages: Vec<Stage> = Vec::new();
        for options in &mode.effects {
            let current = stages.last().map_or(&input, Stage::output);
            let fx = library.get(gpu, &options.name)?;
            let size = options.scaling.size(current.size, window);
            let stage = Stage::new(gpu, fx, options, current, size)
                .with_context(|| format!("setting up effect `{}`", options.name))?;
            stages.push(stage);
        }
        let result = stages.last().map_or(&input, Stage::output);
        if let Some(size) = downscaled_size(mode, result.size, window) {
            let fx = library.get(gpu, &mode.downscaler.name)?;
            if !fx.effect.free_size() {
                bail!("`{}` has a fixed scale, so it cannot be used as the downscaler", mode.downscaler.name);
            }
            let options = EffectOptions { scaling: Scaling::Fill, ..mode.downscaler.clone() };
            stages.push(Stage::new(gpu, fx, &options, result, size)?);
        }
        let chain = Self { gpu: gpu.clone(), input, window, stages, frame: 0 };
        log::info!("scaling: {}", chain.describe());
        Ok(chain)
    }

    fn describe(&self) -> String {
        let mut s = format!("{}x{}", self.input.size.0, self.input.size.1);
        for stage in &self.stages {
            let (w, h) = stage.output().size;
            s += &format!(" -> {} {w}x{h}", stage.fx.effect.name);
        }
        s + &format!(" in a {}x{} window", self.window.0, self.window.1)
    }

    pub fn output(&self) -> &Image {
        self.stages.last().map_or(&self.input, Stage::output)
    }

    /// Records all stages. Barriers order this after earlier frames on the same queue.
    pub fn record(&mut self, cmd: vk::CommandBuffer) {
        self.frame = self.frame.wrapping_add(1);
        self.gpu.full_barrier(cmd);
        for stage in &self.stages {
            if stage.fx.effect.uses_frame_count {
                stage.write_constants(self.frame);
            }
            stage.record(&self.gpu, cmd);
        }
    }
}

/// Size to scale `size` down to, or `None` if it already fits or fitting is off.
fn downscaled_size(mode: &Mode, size: (u32, u32), window: (u32, u32)) -> Option<(u32, u32)> {
    if !mode.fit || (size.0 <= window.0 && size.1 <= window.1) {
        return None;
    }
    let k = fit_factor(size, window);
    let px = |v: u32, max: u32| ((v as f32 * k).round() as u32).clamp(1, max);
    Some((px(size.0, window.0), px(size.1, window.1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_only_shrinks() {
        let mut mode = Mode::new("m", vec![]);
        assert_eq!(downscaled_size(&mode, (2560, 1440), (1920, 1200)), Some((1920, 1080)));
        assert_eq!(downscaled_size(&mode, (1000, 3000), (1000, 1000)), Some((333, 1000)));
        assert_eq!(downscaled_size(&mode, (1280, 720), (1920, 1080)), None);
        mode.fit = false;
        assert_eq!(downscaled_size(&mode, (2560, 1440), (1920, 1080)), None);
    }

    /// Prints the GPU time of every mode in the configuration, for 720p, 1080p and 1440p games.
    #[test]
    #[ignore = "a benchmark"]
    fn time_modes() {
        let gpu = Gpu::new(None).unwrap();
        let mut library = Library::default();
        for mode in &crate::config::Config::load().unwrap().modes {
            let times = [(1280, 720), (1920, 1080), (2560, 1440)].map(|input| {
                let mut chain = Chain::new(&gpu, &mut library, mode, input, (2560, 1440)).unwrap();
                let mut run = |count| {
                    let start = std::time::Instant::now();
                    gpu.run_once(|cmd| (0..count).for_each(|_| chain.record(cmd))).unwrap();
                    start.elapsed().as_secs_f64() * 1000.0
                };
                // Let the GPU reach its clock speed first.
                run(50);
                run(50) / 50.0
            });
            println!("{:28} {:.2} {:.2} {:.2} ms", mode.name, times[0], times[1], times[2]);
        }
    }

    /// Needs a GPU: every bundled effect must run and keep a flat image roughly flat.
    #[test]
    #[ignore = "needs a GPU"]
    fn every_effect_renders() {
        let gpu = Gpu::new(None).unwrap();
        let mut library = Library::default();
        let (w, h) = (160u32, 120u32);
        let pixels: Vec<u8> = (0..w * h).flat_map(|_| [90, 140, 200, 255]).collect();
        let mut bad = Vec::new();
        for name in fx::list() {
            let mode = Mode {
                fit: false,
                ..Mode::new("t", vec![EffectOptions::new(&name, Scaling::Factor { x: 2.0, y: 2.0 })])
            };
            let mut chain = Chain::new(&gpu, &mut library, &mode, (w, h), (320, 240)).unwrap();
            chain.input.upload(&pixels).unwrap();
            gpu.run_once(|cmd| chain.record(cmd)).unwrap();
            let (ow, oh) = chain.output().size;
            let out = chain.output().download().unwrap();
            let at = ((oh / 2 * ow + ow / 2) * 4) as usize;
            let mid = &out[at..at + 3];
            let off = mid.iter().zip([90u8, 140, 200]).map(|(a, b)| a.abs_diff(b)).max().unwrap();
            // CRT effects draw scanlines and masks.
            if off > 12 && !name.starts_with("libretro/crt/") {
                bad.push(format!("{name}: {ow}x{oh} centre is {mid:?}"));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }
}
