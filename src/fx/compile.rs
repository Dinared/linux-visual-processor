//! Turns the passes of an [`Effect`] into HLSL compute shaders and compiles them to SPIR-V.

use super::{Effect, Kind, OUTPUT, Pass};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::fmt::Write;
use std::hash::{Hash, Hasher};
use std::io::Write as _;
use std::process::{Command, Stdio};

/// Descriptor bindings of a pass, all in set 0: constants, then inputs, outputs and samplers.
pub const CONSTANTS_BINDING: u32 = 0;
pub const FIRST_TEXTURE_BINDING: u32 = 1;

/// Bump when code generation changes, to invalidate cached SPIR-V.
const CACHE_VERSION: u32 = 1;

/// Compiles every pass in parallel. Results are cached on disk.
pub fn compile(fx: &Effect) -> Result<Vec<Vec<u32>>> {
    (0..fx.passes.len())
        .into_par_iter()
        .map(|i| {
            let args = if fx.kind == Kind::MagpieFx { HLSL_ARGS } else { GLSL_ARGS };
            compile_source(&pass_source(fx, i), args)
                .with_context(|| format!("compiling {} pass {}", fx.name, i + 1))
        })
        .collect()
}

const HLSL_ARGS: &[&str] = &["-x", "hlsl", "-fentry-point=lvp_main", "-fhlsl-offsets"];

const GLSL_ARGS: &[&str] = &["-x", "glsl"];

/// Compiles one of our own GLSL compute shaders.
pub fn compile_glsl(source: &str) -> Result<Vec<u32>> {
    compile_source(source, GLSL_ARGS)
}

fn compile_source(source: &str, args: &[&str]) -> Result<Vec<u32>> {
    let mut hasher = std::hash::DefaultHasher::new();
    (CACHE_VERSION, source, args).hash(&mut hasher);
    let cached = crate::config::cache_dir().join(format!("{:016x}.spv", hasher.finish()));
    if let Ok(bytes) = std::fs::read(&cached)
        && let Ok(words) = ash::util::read_spv(&mut std::io::Cursor::new(&bytes))
    {
        return Ok(words);
    }

    let spirv = run_glslc(source, args)?;
    let words = ash::util::read_spv(&mut std::io::Cursor::new(&spirv)).context("reading compiled shader")?;

    // Write atomically: several instances may share the cache. Failing to cache is harmless.
    let tmp = cached.with_extension(format!("{}.tmp", std::process::id()));
    let _ = std::fs::create_dir_all(cached.parent().unwrap());
    if std::fs::write(&tmp, &spirv).is_ok() {
        let _ = std::fs::rename(&tmp, &cached);
    }
    Ok(words)
}

/// Runs glslc as a separate process, because glslang is known to crash on some HLSL.
fn run_glslc(source: &str, args: &[&str]) -> Result<Vec<u8>> {
    let mut child = Command::new("glslc")
        .args(args)
        .args(["-fshader-stage=compute", "--target-env=vulkan1.2", "-O", "-w", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run glslc (it is part of the `shaderc` package)")?;
    // glslc reads all of its input before producing output, so this cannot deadlock. A write error
    // means it exited early, which its status explains better.
    let _ = child.stdin.take().unwrap().write_all(source.as_bytes());
    let out = child.wait_with_output()?;
    if !out.status.success() {
        let errors = String::from_utf8_lossy(&out.stderr);
        bail!("glslc failed ({})\n{}", out.status, errors.trim());
    }
    Ok(out.stdout)
}

/// Values for the constant buffer declared by [`constants_decl`], in the same order.
pub fn constants(
    fx: &Effect,
    texture_sizes: &[(u32, u32)],
    param: impl Fn(&super::Param) -> f32,
    frame: u32,
) -> Vec<u32> {
    let pt = |v: u32| (1.0 / v as f32).to_bits();
    if fx.kind == Kind::Glsl {
        return texture_sizes
            .iter()
            .flat_map(|&(w, h)| [(w as f32).to_bits(), (h as f32).to_bits(), pt(w), pt(h)])
            .chain(fx.params.iter().map(|p| param(p).clamp(p.min, p.max).to_bits()))
            .chain([frame])
            .collect();
    }
    let (i, o) = (texture_sizes[super::INPUT], texture_sizes[OUTPUT]);
    let scale = |o: u32, i: u32| (o as f32 / i as f32).to_bits();
    let mut c = vec![
        i.0, i.1, o.0, o.1, pt(i.0), pt(i.1), pt(o.0), pt(o.1), scale(o.0, i.0), scale(o.1, i.1),
    ];
    for p in ps_passes(fx).map(|(_, p)| p) {
        let (w, h) = texture_sizes[p.outputs[0]];
        c.extend([w, h, pt(w), pt(h)]);
    }
    for p in &fx.params {
        let v = param(p).clamp(p.min, p.max);
        c.push(if p.is_int { v.round() as i32 as u32 } else { v.to_bits() });
    }
    c.push(frame);
    c
}

fn ps_passes(fx: &Effect) -> impl Iterator<Item = (usize, &Pass)> {
    fx.passes.iter().enumerate().filter(|(_, p)| p.ps_style)
}

fn constants_decl(fx: &Effect) -> String {
    let mut s = format!(
        "[[vk::binding({CONSTANTS_BINDING}, 0)]] cbuffer LvpConstants {{\n\
         \tuint2 lvp_inputSize;\n\tuint2 lvp_outputSize;\n\
         \tfloat2 lvp_inputPt;\n\tfloat2 lvp_outputPt;\n\tfloat2 lvp_scale;\n"
    );
    for (i, _) in ps_passes(fx) {
        let _ = writeln!(s, "\tuint2 lvp_pass{i}Size;\n\tfloat2 lvp_pass{i}Pt;");
    }
    for p in &fx.params {
        let _ = writeln!(s, "\t{} {};", if p.is_int { "int" } else { "float" }, p.name);
    }
    s.push_str("\tuint lvp_frameCount;\n};\n");
    s
}

fn mul_add_functions() -> String {
    let mut s = String::new();
    for rows in 2..=4 {
        for cols in 2..=4 {
            let _ = writeln!(
                s,
                "MF{cols} MulAdd(MF{rows} x, MF{rows}x{cols} y, MF{cols} a) {{ return mul(x, y) + a; }}"
            );
        }
    }
    s
}

/// GLSL passes define `hook` and access textures as `lvp_t<index>`.
fn glsl_source(fx: &Effect, pass: &Pass) -> String {
    let [x, y, _] = pass.threads;
    let out = pass.outputs[0];
    let params: String = fx.params.iter().map(|p| format!("float lvp_p_{}; ", p.name)).collect();
    let mut s = format!(
        "#version 460\n\
         #extension GL_EXT_samplerless_texture_functions : require\n\
         layout(local_size_x = {x}, local_size_y = {y}) in;\n\
         layout(std140, binding = {CONSTANTS_BINDING}) uniform LvpConstants {{ vec4 lvp_size[{}]; {params}uint lvp_frame; }};\n",
        fx.textures.len()
    );
    let mut binding = FIRST_TEXTURE_BINDING;
    let mut bind = |decl: String| {
        let _ = writeln!(s, "layout(binding = {binding}) uniform {decl};");
        binding += 1;
    };
    pass.inputs.iter().for_each(|t| bind(format!("{} lvp_t{t}", if pass.combined.is_some() { "sampler2D" } else { "texture2D" })));
    bind("writeonly image2D out_image".into());
    fx.samplers.iter().for_each(|sampler| bind(format!("sampler {}", sampler.name)));
    let _ = writeln!(s, "#define lvp_out_pt (lvp_size[{out}].zw)\nvec2 lvp_pos;\nivec2 lvp_id;");
    s.push_str(&fx.common);
    s.push_str(&pass.body);
    if pass.ps_style {
        let _ = write!(
            s,
            "\nvoid main() {{\n\
             \tlvp_id = ivec2(gl_GlobalInvocationID.xy);\n\
             \tif (any(greaterThanEqual(lvp_id, ivec2(lvp_size[{out}].xy)))) return;\n\
             \tlvp_pos = (vec2(lvp_id) + 0.5) * lvp_out_pt;\n\
             \timageStore(out_image, lvp_id, hook());\n}}\n"
        );
    } else {
        s.push_str("\nvoid main() { hook(); }\n");
    }
    s
}

pub fn pass_source(fx: &Effect, index: usize) -> String {
    if fx.kind == Kind::Glsl {
        return glsl_source(fx, &fx.passes[index]);
    }
    let pass = &fx.passes[index];
    let n = index + 1;
    let mut s = String::new();

    let _ = writeln!(s, "#define MP_BLOCK_WIDTH {}\n#define MP_BLOCK_HEIGHT {}", pass.block.0, pass.block.1);
    for (axis, count) in ["X", "Y", "Z"].iter().zip(pass.threads) {
        let _ = writeln!(s, "#define MP_NUM_THREADS_{axis} {count}");
    }
    if pass.ps_style {
        s.push_str("#define MP_PS_STYLE\n");
    }
    s.push_str("#define MF float\n");
    for i in 1..=4 {
        let _ = writeln!(s, "#define MF{i} float{i}");
        for j in 1..=4 {
            let _ = writeln!(s, "#define MF{i}x{j} float{i}x{j}");
        }
    }

    s.push_str(&constants_decl(fx));
    let mut binding = FIRST_TEXTURE_BINDING;
    let mut bind = |s: &mut String, decl: String| {
        let _ = writeln!(s, "[[vk::binding({binding}, 0)]] {decl};");
        binding += 1;
    };
    for &t in &pass.inputs {
        let t = &fx.textures[t];
        bind(&mut s, format!("Texture2D<{}> {}", t.format.srv, t.name));
    }
    for &t in &pass.outputs {
        let t = &fx.textures[t];
        bind(&mut s, format!("RWTexture2D<{}> {}", t.format.uav, t.name));
    }
    for sampler in &fx.samplers {
        bind(&mut s, format!("SamplerState {}", sampler.name));
    }

    s.push_str(
        "uint2 Rmp8x8(uint a) {\n\
         \treturn uint2((a >> 1u) & 7u, (a & 1u) | (((a >> 3u) & 7u) & ~1u));\n\
         }\n\
         uint2 GetInputSize() { return lvp_inputSize; }\n\
         float2 GetInputPt() { return lvp_inputPt; }\n\
         uint2 GetOutputSize() { return lvp_outputSize; }\n\
         float2 GetOutputPt() { return lvp_outputPt; }\n\
         float2 GetScale() { return lvp_scale; }\n\
         uint GetFrameCount() { return lvp_frameCount; }\n",
    );
    if fx.uses_mul_add {
        s.push_str(&mul_add_functions());
    }
    let mut statics = RuntimeStatics::default();
    statics.push_code(&mut s, &fx.common);
    statics.push_code(&mut s, &pass.body);

    let [x, y, z] = pass.threads;
    let _ = writeln!(
        s,
        "\n[numthreads({x}, {y}, {z})]\n\
         void lvp_main(uint3 tid : SV_GroupThreadID, uint3 gid : SV_GroupID) {{"
    );
    s.push_str(&statics.assignments);
    if pass.ps_style {
        write_ps_entry(&mut s, fx, pass, index);
    } else {
        let _ = writeln!(s, "\tPass{n}(gid.xy * uint2({}, {}), tid);", pass.block.0, pass.block.1);
    }
    s.push_str("}\n");
    s
}

/// Works around HLSL that glslang mishandles.
///
/// File-scope variables initialized from values only known at run time can crash it, so their
/// initializers are moved to the start of the entry point.
#[derive(Default)]
struct RuntimeStatics {
    names: Vec<String>,
    assignments: String,
}

impl RuntimeStatics {
    fn push_code(&mut self, out: &mut String, code: &str) {
        for line in code.lines() {
            if let Some((ty, name, init)) = self.parse(line) {
                // The macro tells whether the declaration was active in the preprocessor.
                let flag = format!("LVP_STATIC_{}", self.names.len());
                let _ = writeln!(out, "#define {flag}\nstatic {ty} {name};");
                let _ = writeln!(self.assignments, "#ifdef {flag}\n\t{name} = {init};\n#endif");
                self.names.push(name.to_owned());
            } else if line.starts_with("#define matrixCompMult(") {
                // glslang compiles `*` between matrices as a matrix product.
                out.push_str(MATRIX_COMP_MULT);
            } else if line.starts_with("float4x3 outerProduct(") {
                out.push_str(OUTER_PRODUCT);
            } else {
                out.push_str(line);
                out.push('\n');
            }
        }
    }

    /// Splits `static const float x = <run time expression>;` into type, name and initializer.
    fn parse<'a>(&self, line: &'a str) -> Option<(&'a str, &'a str, String)> {
        let code = line.split("//").next().unwrap().trim_end();
        let rest = code.strip_prefix("static ").or_else(|| code.strip_prefix("const static "))?;
        let rest = rest.trim_start();
        let rest = rest.strip_prefix("const ").unwrap_or(rest);
        let (decl, init) = rest.strip_suffix(';')?.split_once('=')?;
        let (ty, name) = decl.trim().split_once(char::is_whitespace)?;
        let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
        if !name.chars().all(is_ident) {
            return None;
        }
        let runtime = init.contains('?')
            || init.split(|c| !is_ident(c)).any(|w| w.starts_with("Get") || self.names.iter().any(|n| n == w));
        let init = init.trim();
        let init = match init.strip_prefix('{').and_then(|i| i.strip_suffix('}')) {
            Some(list) => format!("{ty}({list})"),
            None => init.to_owned(),
        };
        runtime.then_some((ty, name, init))
    }
}

const MATRIX_COMP_MULT: &str = "\
float4x3 matrixCompMult(float4x3 a, float4x3 b) {
	return float4x3(a[0] * b[0], a[1] * b[1], a[2] * b[2], a[3] * b[3]);
}
";
const OUTER_PRODUCT: &str = "\
float4x3 outerProduct(float3 l, float4 r) { return float4x3(r.x * l, r.y * l, r.z * l, r.w * l); }
";

/// Each thread shades four pixels, 8 apart, of its 16x16 block.
fn write_ps_entry(s: &mut String, fx: &Effect, pass: &Pass, index: usize) {
    let n = index + 1;
    let _ = writeln!(s, "\tuint2 lvp_base = (gid.xy << 4u) + Rmp8x8(tid.x);");
    for (dx, dy) in [(0, 0), (8, 0), (8, 8), (0, 8)] {
        let _ = writeln!(
            s,
            "\t{{\n\t\tuint2 gxy = lvp_base + uint2({dx}, {dy});\n\
             \t\tif (gxy.x < lvp_pass{index}Size.x && gxy.y < lvp_pass{index}Size.y) {{\n\
             \t\t\tfloat2 lvp_pos = (float2(gxy) + 0.5f) * lvp_pass{index}Pt;"
        );
        if let [out] = pass.outputs[..] {
            let _ = writeln!(s, "\t\t\t{}[gxy] = Pass{n}(lvp_pos);", fx.textures[out].name);
        } else {
            let mut args = String::new();
            for (i, &t) in pass.outputs.iter().enumerate() {
                let _ = writeln!(s, "\t\t\t{} lvp_c{i};", fx.textures[t].format.srv);
                let _ = write!(args, ", lvp_c{i}");
            }
            let _ = writeln!(s, "\t\t\tPass{n}(lvp_pos{args});");
            for (i, &t) in pass.outputs.iter().enumerate() {
                let _ = writeln!(s, "\t\t\t{}[gxy] = lvp_c{i};", fx.textures[t].name);
            }
        }
        s.push_str("\t\t}\n\t}\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_effect_compiles() {
        let names = super::super::list();
        assert!(names.len() > 100, "effects directory not found");
        let failures: Vec<String> = names
            .par_iter()
            .filter_map(|name| {
                super::super::load(name)
                    .and_then(|fx| compile(&fx))
                    .err()
                   .map(|e| format!("{name}: {}", format!("{e:#}").chars().take(500).collect::<String>()))
            })
            .collect();
        assert!(failures.is_empty(), "{} of {} failed:\n{}", failures.len(), names.len(), failures.join("\n"));
    }
}
