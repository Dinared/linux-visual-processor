//! Loads mpv user shaders (`//!HOOK`), the format most video upscalers are published in, so that
//! their official releases can be used unmodified.
//!
//! Format reference: <https://mpv.io/manual/stable/#options-glsl-shaders>. Differences to mpv:
//! `//!WHEN` is ignored, because an effect the user put into a chain should always run. Shaders for
//! the LUMA plane get the luma of the RGB input, and their result is merged with its colors.

use super::{Effect, INPUT, Kind, OUTPUT, Pass, Source, Texture, dds, format, read_text};
use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use std::collections::HashMap;
use std::fmt::Write;
use std::path::Path;

struct Block<'a> {
    directives: Vec<(&'a str, &'a str)>,
    body: String,
}

impl<'a> Block<'a> {
    fn get(&self, key: &str) -> Option<&'a str> {
        self.directives.iter().find(|d| d.0 == key).map(|d| d.1)
    }
}

fn split_blocks(text: &str) -> Vec<Block<'_>> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut in_directives = false;
    for line in text.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("//!") {
            // Directives directly after shader code or texture data start a new block.
            if !in_directives {
                blocks.push(Block { directives: vec![], body: String::new() });
                in_directives = true;
            }
            let rest = rest.trim();
            let (key, value) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            blocks.last_mut().unwrap().directives.push((key, value.trim()));
        } else {
            in_directives &= line.trim().is_empty();
            // Anything before the first directive is the file's header.
            if let Some(block) = blocks.last_mut() {
                block.body.push_str(line);
                block.body.push('\n');
            }
        }
    }
    blocks
}

struct Builder {
    fx: Effect,
    /// The texture each name currently stands for.
    names: HashMap<String, usize>,
    /// Shift of the result relative to the input, in output pixels.
    offset: (f32, f32),
}

const LUMA: &str = "float lvp_luma(vec3 c) { return dot(c, vec3(0.2126, 0.7152, 0.0722)); }\n";

pub fn parse(name: &str, path: &Path) -> Result<Effect> {
    let text = read_text(path)?;
    let blocks = split_blocks(&text);
    let hooks: Vec<&Block> = blocks.iter().filter(|b| b.get("HOOK").is_some()).collect();
    let hook = hooks.first().and_then(|b| b.get("HOOK")).context("not an mpv shader: there is no HOOK")?;
    if hooks.iter().any(|b| b.get("HOOK") != Some(hook)) {
        bail!("shaders that hook several stages are not supported");
    }

    let texture = |name: &str, size| Texture { name: name.into(), size, format: format::rgba8(), source: None };
    let input_size = Some(("INPUT_WIDTH".to_owned(), "INPUT_HEIGHT".to_owned()));
    let mut b = Builder {
        fx: Effect {
            name: name.into(),
            kind: Kind::Glsl,
            params: vec![],
            textures: vec![texture("INPUT", None), texture("OUTPUT", None)],
            samplers: vec![
                super::Sampler { name: "lvp_linear".into(), linear: true, wrap: false },
                super::Sampler { name: "lvp_point".into(), linear: false, wrap: false },
            ],
            passes: vec![],
            uses_frame_count: false,
            uses_mul_add: false,
            common: "#define input_size (lvp_size[0].xy)\n#define tex_offset vec2(0.0)\n".into(),
        },
        names: HashMap::new(),
        offset: (0.0, 0.0),
    };

    for block in blocks.iter().filter(|b| b.get("TEXTURE").is_some()) {
        b.add_table(block).with_context(|| format!("texture {}", block.get("TEXTURE").unwrap()))?;
    }
    if blocks.iter().any(|b| b.get("BUFFER").is_some() || b.get("PARAM").is_some()) {
        bail!("shaders with BUFFER or PARAM blocks are not supported");
    }

    match hook {
        "MAIN" | "RGB" => {
            b.names.insert(hook.into(), INPUT);
        }
        "LUMA" => {
            let luma = b.add_texture("lvp_luma_plane", input_size);
            b.add_pass(vec![INPUT], luma, None, &format!(
                "{LUMA}vec4 hook() {{ return vec4(lvp_luma(texelFetch(lvp_t{INPUT}, lvp_id, 0).rgb), 0.0, 0.0, 1.0); }}\n"
            ));
            b.names.insert(hook.into(), luma);
        }
        "POSTKERNEL" => {
            // Shaders for this stage refine the result of a conventional scaler.
            let scaled = b.add_texture("lvp_kernel", Some(("OUTPUT_WIDTH".into(), "OUTPUT_HEIGHT".into())));
            b.add_pass(vec![INPUT], scaled, None, BICUBIC);
            b.names.extend([("PREKERNEL".to_owned(), INPUT), ("POSTKERNEL".to_owned(), scaled)]);
        }
        _ => bail!("shaders that hook {hook} are not supported"),
    }

    for (i, block) in hooks.iter().enumerate() {
        b.add_hook(block, hook).with_context(|| format!("pass {}", i + 1))?;
    }

    let result = b.names[hook];
    if hook == "LUMA" {
        if let Some(size) = b.fx.textures[result].size.clone() {
            b.fx.textures[OUTPUT].size = free_unless_fixed(size);
        }
        // Colors are shifted the same way as the luma, which keeps the latter sharp.
        let (x, y) = b.offset;
        b.add_pass(vec![INPUT, result], OUTPUT, None, &format!(
            "{LUMA}vec4 hook() {{\n\
             \tvec3 c = textureLod(sampler2D(lvp_t{INPUT}, lvp_linear), lvp_pos - vec2({x:?}, {y:?}) * lvp_size[{OUTPUT}].zw, 0.0).rgb;\n\
             \tfloat y = texelFetch(lvp_t{result}, lvp_id, 0).r;\n\
             \treturn vec4(c + (y - lvp_luma(c)), 1.0);\n}}\n"
        ));
    } else {
        // Let the pass that produced the result write to OUTPUT directly.
        let used_later = b.fx.passes.iter().any(|p| p.inputs.contains(&result));
        let last = b.fx.passes.last_mut().unwrap();
        if last.outputs != [result] || used_later {
            bail!("the last pass does not produce the result");
        }
        last.outputs = vec![OUTPUT];
        let size = b.fx.textures[result].size.clone().unwrap();
        b.fx.textures[OUTPUT].size = free_unless_fixed(size);
    }
    Ok(b.fx)
}

/// An output size that depends on the requested size means the effect scales freely.
fn free_unless_fixed(size: (String, String)) -> Option<(String, String)> {
    (!size.0.contains("OUTPUT_") && !size.1.contains("OUTPUT_")).then_some(size)
}

const BICUBIC: &str = "\
// Catmull-Rom, widened when scaling down.
float weight(float x) {
	x = abs(x);
	return x < 1.0 ? (1.5 * x - 2.5) * x * x + 1.0 : x < 2.0 ? ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0 : 0.0;
}
vec4 hook() {
	vec2 size = lvp_size[0].xy;
	vec2 scale = max(size * lvp_size[1].zw, vec2(1.0));
	vec2 centre = lvp_pos * size - 0.5;
	ivec2 lo = ivec2(ceil(centre - 2.0 * scale)), hi = ivec2(floor(centre + 2.0 * scale));
	vec3 sum = vec3(0.0);
	float total = 0.0;
	for (int y = lo.y; y <= hi.y; y++) {
		float wy = weight((float(y) - centre.y) / scale.y);
		for (int x = lo.x; x <= hi.x; x++) {
			float w = wy * weight((float(x) - centre.x) / scale.x);
			sum += w * texelFetch(lvp_t0, clamp(ivec2(x, y), ivec2(0), ivec2(size) - 1), 0).rgb;
			total += w;
		}
	}
	return vec4(clamp(sum / total, 0.0, 1.0), 1.0);
}
";

impl Builder {
    fn add_texture(&mut self, name: &str, size: Option<(String, String)>) -> usize {
        self.fx.textures.push(Texture {
            name: name.into(),
            size,
            format: format::by_name("R16G16B16A16_FLOAT").unwrap(),
            source: None,
        });
        self.fx.textures.len() - 1
    }

    /// `compute` is (block size, threads); without it `hook` returns the color of one pixel.
    fn add_pass(&mut self, inputs: Vec<usize>, output: usize, compute: Option<[u32; 4]>, body: &str) {
        let [bw, bh, tx, ty] = compute.unwrap_or([8; 4]);
        self.fx.passes.push(Pass {
            inputs,
            outputs: vec![output],
            block: (bw, bh),
            threads: [tx, ty, 1],
            ps_style: compute.is_none(),
            combined: None,
            body: body.into(),
        });
    }

    fn add_table(&mut self, block: &Block) -> Result<()> {
        let name = block.get("TEXTURE").unwrap();
        let size: Vec<u32> =
            block.get("SIZE").context("no SIZE")?.split_whitespace().map(str::parse).collect::<Result<_, _>>()?;
        let [width, height] = size[..] else { bail!("only 2D textures are supported") };
        let hex: Vec<u8> = block.body.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
        let digit = |c: u8| (c as char).to_digit(16).ok_or_else(|| anyhow!("invalid hex data"));
        let data = hex
            .chunks(2)
            .map(|p| match p {
                [a, b] => Ok((digit(*a)? << 4 | digit(*b)?) as u8),
                _ => bail!("incomplete hex data"),
            })
            .collect::<Result<Vec<u8>>>()?;
        let format = block.get("FORMAT").context("no FORMAT")?;
        let texels = width as usize * height as usize;
        // `rgba16f` data is written as 32-bit floats, `rgba16hf` as 16-bit ones.
        let vk = match (format, data.len() / texels.max(1)) {
            ("rgba16f" | "rgba32f", 16) => vk::Format::R32G32B32A32_SFLOAT,
            ("rgba16hf" | "rgba16f", 8) => vk::Format::R16G16B16A16_SFLOAT,
            ("rgba8", 4) => vk::Format::R8G8B8A8_UNORM,
            _ => bail!("unsupported format {format} with {} bytes", data.len()),
        };
        let linear = block.get("FILTER").is_some_and(|f| f == "LINEAR");
        let index = self.add_texture(name, None);
        self.fx.textures[index].source =
            Some(Source::Data(std::sync::Arc::new(dds::Image { width, height, format: vk, data })));
        let sampler = if linear { "lvp_linear" } else { "lvp_point" };
        let _ = writeln!(self.fx.common, "#define {name} sampler2D(lvp_t{index}, {sampler})");
        self.names.insert(name.into(), index);
        Ok(())
    }

    fn add_hook(&mut self, block: &Block, hook: &str) -> Result<()> {
        let save = block.get("SAVE").unwrap_or(hook);
        let save = if save == "HOOKED" { hook } else { save };
        let mut size = [String::new(), String::new()];
        for (out, (key, axis)) in size.iter_mut().zip([("WIDTH", 'w'), ("HEIGHT", 'h')]) {
            *out = match block.get(key) {
                Some(rpn) => self.expression(rpn, hook)?,
                None => self.size_of(hook, axis)?,
            };
        }

        let mut inputs = Vec::new();
        let mut body = String::new();
        let bound: Vec<&str> = block.directives.iter().filter(|d| d.0 == "BIND").map(|d| d.1).collect();
        for name in &bound {
            let source = if *name == "HOOKED" { hook } else { name };
            let &index = self.names.get(source).ok_or_else(|| anyhow!("unknown texture {name}"))?;
            if !inputs.contains(&index) {
                inputs.push(index);
            }
            if self.fx.textures[index].source.is_none() {
                write_accessors(&mut body, name, index, block.get("COMPUTE").is_some());
                // Shaders may use both names even if they bind only one.
                if *name == "HOOKED" && !bound.contains(&hook) {
                    write_accessors(&mut body, hook, index, block.get("COMPUTE").is_some());
                } else if *name == hook && !bound.contains(&"HOOKED") {
                    write_accessors(&mut body, "HOOKED", index, block.get("COMPUTE").is_some());
                }
            }
        }
        // Not every GPU has 16-bit arithmetic. Shaders fall back to 32 bits if the extension that
        // they test for does not exist.
        body.push_str(
            &block.body.replace("GL_EXT_shader_explicit_arithmetic_types_float16", "LVP_NO_FLOAT16"),
        );

        let compute = match block.get("COMPUTE") {
            Some(v) => {
                let n: Vec<u32> = v.split_whitespace().map(str::parse).collect::<Result<_, _>>()?;
                match n[..] {
                    [w, h] => Some([w, h, w, h]),
                    [w, h, x, y] => Some([w, h, x, y]),
                    _ => bail!("bad COMPUTE `{v}`"),
                }
            }
            None => None,
        };
        if compute.is_some_and(|c| c.contains(&0)) {
            bail!("COMPUTE sizes must not be zero");
        }
        if save == hook
            && let Some(offset) = block.get("OFFSET").filter(|o| *o != "ALIGN")
        {
            let (x, y) = offset.split_once(char::is_whitespace).context("bad OFFSET")?;
            self.offset.0 += x.parse::<f32>()?;
            self.offset.1 += y.trim().parse::<f32>()?;
        }

        let [w, h] = size;
        let output = self.add_texture(save, Some((w, h)));
        self.add_pass(inputs, output, compute, &body);
        self.names.insert(save.into(), output);
        Ok(())
    }

    fn size_of(&self, name: &str, axis: char) -> Result<String> {
        let i = match name {
            "OUTPUT" => OUTPUT,
            "NATIVE_CROPPED" | "NATIVE" => INPUT,
            _ => *self.names.get(name).ok_or_else(|| anyhow!("unknown texture {name}"))?,
        };
        let pick = |w: &str, h: &str| if axis == 'w' { w.to_owned() } else { h.to_owned() };
        Ok(match (i, &self.fx.textures[i]) {
            (INPUT, _) => pick("INPUT_WIDTH", "INPUT_HEIGHT"),
            (OUTPUT, _) => pick("OUTPUT_WIDTH", "OUTPUT_HEIGHT"),
            (_, Texture { size: Some((w, h)), .. }) => pick(w, h),
            (_, Texture { source: Some(Source::Data(d)), .. }) => pick(&d.width.to_string(), &d.height.to_string()),
            _ => bail!("texture {name} has no size"),
        })
    }

    /// Converts mpv's reverse Polish notation to an infix expression.
    fn expression(&self, rpn: &str, hook: &str) -> Result<String> {
        let mut stack: Vec<String> = Vec::new();
        for token in rpn.split_whitespace() {
            let item = if let "+" | "-" | "*" | "/" = token {
                let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else { bail!("bad expression `{rpn}`") };
                format!("({a} {token} {b})")
            } else if let Some((name, axis @ ("w" | "h" | "width" | "height"))) = token.split_once('.') {
                let name = if name == "HOOKED" { hook } else { name };
                self.size_of(name, axis.chars().next().unwrap())?
            } else {
                token.parse::<f64>().map_err(|_| anyhow!("unsupported token `{token}` in `{rpn}`"))?;
                token.to_owned()
            };
            stack.push(item);
        }
        match stack.pop() {
            Some(e) if stack.is_empty() => Ok(e),
            _ => bail!("bad expression `{rpn}`"),
        }
    }
}

/// The macros mpv defines for each bound texture.
fn write_accessors(s: &mut String, name: &str, index: usize, compute: bool) {
    let pos = if compute { format!("{name}_map(gl_GlobalInvocationID)") } else { "lvp_pos".into() };
    let _ = write!(
        s,
        "#define {name}_raw sampler2D(lvp_t{index}, lvp_linear)\n\
         #define {name}_size (lvp_size[{index}].xy)\n\
         #define {name}_pt (lvp_size[{index}].zw)\n\
         #define {name}_map(id) ((vec2(id) + 0.5) * lvp_out_pt)\n\
         #define {name}_pos {pos}\n\
         #define {name}_off vec2(0.0)\n\
         #define {name}_rot mat2(1.0)\n\
         #define {name}_mul 1.0\n\
         #define {name}_tex(pos) textureLod({name}_raw, pos, 0.0)\n\
         #define {name}_texOff(off) {name}_tex({name}_pos + {name}_pt * vec2(off))\n\
         #define {name}_gather(pos, c) textureGather({name}_raw, pos, c)\n"
    );
}
