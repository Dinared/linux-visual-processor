//! Loads RetroArch presets (`.slangp`) and their shaders (`.slang`), so that libretro's official
//! releases can be used unmodified.
//!
//! Format reference: <https://docs.libretro.com/development/shader/slang-shaders/>.
//!
//! RetroArch draws a rectangle with a vertex and a fragment stage. Here both run per pixel in a
//! compute shader: vertex stages only pass on values that vary linearly across the rectangle, so
//! evaluating them at the pixel gives what interpolation would. Lookup textures, feedback, history
//! and mipmaps are not supported.

use super::{Effect, INPUT, Kind, OUTPUT, Param, Pass, Sampler, Texture, format, push_line, read_text};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::fmt::Write;
use std::path::Path;

struct Preset(HashMap<String, String>);

impl Preset {
    fn parse(text: &str) -> Self {
        let entries = text.lines().filter_map(|l| {
            let l = l.split("//").next().unwrap().trim();
            let (key, value) = l.strip_prefix('#').map_or(l, |_| "").split_once('=')?;
            Some((key.trim().to_owned(), value.trim().trim_matches('"').to_owned()))
        });
        Self(entries.collect())
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn flag(&self, key: &str) -> bool {
        self.get(key).is_some_and(|v| v == "true" || v == "1")
    }

    /// Size expression of pass `i` along one axis.
    fn size(&self, i: usize, last: bool, axis: char, source: &str) -> Result<String> {
        let side = if axis == 'x' { "WIDTH" } else { "HEIGHT" };
        let kind = self.get(&format!("scale_type_{axis}{i}")).or_else(|| self.get(&format!("scale_type{i}")));
        let scale = self.get(&format!("scale_{axis}{i}")).or_else(|| self.get(&format!("scale{i}"))).unwrap_or("1.0");
        scale.parse::<f32>().with_context(|| format!("bad scale `{scale}`"))?;
        let times = |base: &str| match scale.parse() {
            Ok(1.0) => base.to_owned(),
            _ => format!("({base} * {scale})"),
        };
        Ok(match kind {
            Some("source") => times(source),
            Some("viewport") => times(&format!("OUTPUT_{side}")),
            Some("absolute") => scale.to_owned(),
            Some(k) => bail!("unknown scale type `{k}`"),
            None if last => format!("OUTPUT_{side}"),
            None => source.to_owned(),
        })
    }
}

pub fn parse(name: &str, path: &Path) -> Result<Effect> {
    let preset = Preset::parse(&read_text(path)?);
    let dir = path.parent().unwrap_or(Path::new("."));
    if preset.get("textures").is_some() {
        bail!("presets with lookup textures are not supported");
    }
    let count: usize = preset.get("shaders").context("no `shaders` entry")?.parse().context("bad `shaders` entry")?;

    let texture = |name: &str| Texture { name: name.into(), size: None, format: format::rgba8(), source: None };
    let mut fx = Effect {
        name: name.into(),
        kind: Kind::Glsl,
        params: vec![],
        textures: vec![texture("INPUT"), texture("OUTPUT")],
        samplers: vec![
            Sampler { name: "lvp_linear".into(), linear: true, wrap: false },
            Sampler { name: "lvp_point".into(), linear: false, wrap: false },
        ],
        passes: vec![],
        uses_frame_count: false,
        uses_mul_add: false,
        common: String::new(),
    };
    // Every texture a shader can name.
    let mut names = HashMap::from([("Original".to_owned(), INPUT)]);
    let mut source = INPUT;
    let mut source_size = ["INPUT_WIDTH".to_owned(), "INPUT_HEIGHT".to_owned()];
    for i in 0..count {
        let last = i + 1 == count;
        let file = preset.get(&format!("shader{i}")).with_context(|| format!("no `shader{i}` entry"))?;
        if preset.flag(&format!("mipmap_input{i}")) {
            bail!("pass {i} needs mipmaps, which are not supported");
        }
        let file = dir.join(file);
        let mut code = String::new();
        for line in read_text(&file)?.lines() {
            push_line(&mut code, line, file.parent().unwrap_or(dir), 0)?;
        }

        let size = [preset.size(i, last, 'x', &source_size[0])?, preset.size(i, last, 'y', &source_size[1])?];
        let output = if last {
            if !size.iter().any(|s| s.contains("OUTPUT_")) {
                fx.textures[OUTPUT].size = Some((size[0].clone(), size[1].clone()));
            }
            OUTPUT
        } else {
            // Values in sRGB framebuffers are linear when written and read, so with 16-bit floats
            // no conversion is needed.
            let precise = preset.flag(&format!("float_framebuffer{i}")) || preset.flag(&format!("srgb_framebuffer{i}"));
            fx.textures.push(Texture {
                name: format!("PassOutput{i}"),
                size: Some((size[0].clone(), size[1].clone())),
                format: if precise { format::by_name("R16G16B16A16_FLOAT").unwrap() } else { format::rgba8() },
                source: None,
            });
            fx.textures.len() - 1
        };
        names.insert("Source".into(), source);
        let linear = preset.flag(&format!("filter_linear{i}"));
        let shader = Shader { names: &names, output };
        let translated = shader.translate(&code, &mut fx.params).with_context(|| format!("shader {}", file.display()))?;
        fx.uses_frame_count |= translated.contains("lvp_frame");

        let mut inputs: Vec<usize> = names.values().copied().collect();
        inputs.sort();
        inputs.dedup();
        fx.passes.push(Pass {
            inputs,
            outputs: vec![output],
            block: (8, 8),
            threads: [8, 8, 1],
            ps_style: true,
            combined: Some(if linear { 0 } else { 1 }),
            body: translated,
        });
        names.insert(format!("PassOutput{i}"), output);
        if let Some(alias) = preset.get(&format!("alias{i}")).filter(|a| !a.is_empty()) {
            names.insert(alias.into(), output);
        }
        source = output;
        source_size = size;
    }
    if fx.passes.is_empty() {
        bail!("the preset has no shaders");
    }
    // Presets may change the defaults of parameters.
    for p in &mut fx.params {
        if let Some(value) = preset.get(&p.name).and_then(|v| v.parse::<f32>().ok()) {
            p.default = value.clamp(p.min, p.max);
        }
    }
    Ok(fx)
}

struct Shader<'a> {
    names: &'a HashMap<String, usize>,
    output: usize,
}

impl Shader<'_> {
    fn translate(&self, code: &str, params: &mut Vec<Param>) -> Result<String> {
        let mut body = String::new();
        let mut globals: Vec<String> = Vec::new();
        let mut stage = "";
        // Where the code used by both stages ends.
        let mut shared = None;
        let mut pragmas = String::new();
        // Parameters must be known before the uniform blocks are translated.
        for line in code.lines().filter_map(|l| l.trim_start().strip_prefix("#pragma parameter ")) {
            add_param(line, params).with_context(|| format!("bad parameter `{line}`"))?;
        }
        let code = without_comments(code);
        let mut rest = code.as_str();
        while !rest.is_empty() {
            let (line, tail) = rest.split_once('\n').unwrap_or((rest, ""));
            let trimmed = line.trim();
            if let Some(pragma) = trimmed.strip_prefix("#pragma ") {
                match pragma.split_whitespace().collect::<Vec<_>>()[..] {
                    ["stage", next @ ("vertex" | "fragment")] => {
                        // Both stages may define functions of the same name.
                        for name in functions(&body[shared.unwrap_or(body.len())..]) {
                            let _ = writeln!(body, "#define {name} lvp_{next}_{name}");
                        }
                        shared.get_or_insert(body.len());
                        stage = next;
                    }
                    _ => pragmas.push_str(pragma),
                }
            } else if trimmed.starts_with("layout") {
                // Declarations may span lines: take everything up to the final semicolon.
                let end = declaration_end(rest).context("unterminated layout declaration")?;
                self.declaration(&rest[..end], params, &mut globals, &mut body)?;
                rest = &rest[end..];
                continue;
            } else if let Some(at) = main_function(line) {
                let _ = write!(body, "{}void lvp_{stage}(){}", &line[..at.start], &line[at.end..]);
            } else {
                body.push_str(line);
            }
            body.push('\n');
            rest = tail;
        }
        if !body.contains("lvp_vertex()") || !body.contains("lvp_fragment()") {
            bail!("it lacks a vertex or a fragment stage");
        }
        let output = globals.iter().find(|g| g.as_str() == "FragColor").context("it has no output named FragColor")?;
        let _ = write!(
            body,
            "\nvec4 hook() {{\n\tPosition = vec4(lvp_pos, 0.0, 1.0);\n\tTexCoord = lvp_pos;\n\
             \tlvp_vertex();\n\tlvp_fragment();\n\treturn {output};\n}}\n"
        );
        let prologue = "vec4 lvp_position;\n#define gl_Position lvp_position\n\
                        #define gl_FragCoord vec4(vec2(lvp_id) + 0.5, 0.0, 1.0)\n";
        Ok(prologue.to_owned() + &body)
    }

    fn declaration(&self, decl: &str, params: &[Param], globals: &mut Vec<String>, out: &mut String) -> Result<()> {
        let after = decl.find(')').map(|i| decl[i + 1..].trim()).context("bad layout declaration")?;
        let after = after.trim_end_matches(';').trim_end();
        if let Some(uniform) = after.strip_prefix("uniform ") {
            if let Some((name, rest)) = uniform.split_once('{') {
                let (members, instance) = rest.rsplit_once('}').context("bad uniform block")?;
                return self.uniform_block(name.trim(), members, instance.trim(), params, out);
            }
            let name = uniform.trim().strip_prefix("sampler2D ").context("only sampler2D uniforms are supported")?.trim();
            let index = self.names.get(name).ok_or_else(|| anyhow!("unsupported texture {name}"))?;
            let _ = writeln!(out, "#define {name} lvp_t{index}");
            return Ok(());
        }
        // Stage inputs and outputs become plain globals shared by both stages.
        let words: Vec<&str> =
            after.split_whitespace().filter(|w| !matches!(*w, "in" | "out" | "flat" | "smooth" | "noperspective")).collect();
        let [ty, name] = words[..] else { bail!("unsupported declaration `{decl}`") };
        if !globals.iter().any(|g| g == name) {
            globals.push(name.to_owned());
            let _ = writeln!(out, "{ty} {name};");
        }
        Ok(())
    }

    /// Replaces a uniform block by a structure filled from our own constants. The instance is a
    /// macro so that initializers of globals can use it.
    fn uniform_block(&self, name: &str, members: &str, instance: &str, params: &[Param], out: &mut String) -> Result<()> {
        let mut values = Vec::new();
        for member in members.split(';').map(str::trim).filter(|m| !m.is_empty()) {
            let (ty, names) = member.split_once(char::is_whitespace).context("bad uniform block member")?;
            for member in names.split(',').map(str::trim) {
                values.push(format!("{ty}({})", self.uniform(member, params)?));
            }
        }
        if instance.is_empty() {
            bail!("uniform blocks without a name are not supported");
        }
        let _ = writeln!(out, "struct {name} {{ {members} }};\n#define {instance} {name}({})", values.join(", "));
        Ok(())
    }

    fn uniform(&self, name: &str, params: &[Param]) -> Result<String> {
        if params.iter().any(|p| p.name == name) {
            return Ok(format!("lvp_p_{name}"));
        }
        Ok(match name {
            "MVP" => "1.0".into(),
            "OutputSize" => format!("lvp_size[{}]", self.output),
            "FinalViewportSize" => format!("lvp_size[{OUTPUT}]"),
            "FrameCount" => "lvp_frame".into(),
            "FrameDirection" => "1".into(),
            "Rotation" => "0".into(),
            _ => {
                let texture = match name.strip_prefix("PassOutputSize") {
                    Some(n) => format!("PassOutput{n}"),
                    None => name.strip_suffix("Size").unwrap_or(name).to_owned(),
                };
                let index = self.names.get(&texture).ok_or_else(|| anyhow!("unsupported uniform {name}"))?;
                format!("lvp_size[{index}]")
            }
        })
    }
}

/// `NAME "Label" default minimum maximum [step]`
fn add_param(line: &str, params: &mut Vec<Param>) -> Result<()> {
    let (name, rest) = line.trim().split_once(char::is_whitespace).context("no label")?;
    let (label, numbers) = rest.trim().strip_prefix('"').and_then(|r| r.split_once('"')).context("no label")?;
    let numbers: Vec<f32> =
        numbers.split_whitespace().map_while(|n| n.trim_end_matches('f').parse().ok()).collect();
    let (default, min, max, step) = match numbers[..] {
        [default, min, max] => (default, min, max, (max - min) / 100.0),
        [default, min, max, step, ..] => (default, min, max, step),
        _ => bail!("expected a default, a minimum and a maximum"),
    };
    if !params.iter().any(|p| p.name == name) {
        let label = label.trim().to_owned();
        params.push(Param { name: name.into(), label, default, min, max: max.max(min), step, is_int: false });
    }
    Ok(())
}

fn without_comments(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut rest = code;
    while let Some(i) = rest.find("//").into_iter().chain(rest.find("/*")).min() {
        out.push_str(&rest[..i]);
        let comment = &rest[i..];
        rest = if comment.starts_with("//") {
            &comment[comment.find('\n').unwrap_or(comment.len())..]
        } else {
            let end = comment[2..].find("*/").map_or(comment.len(), |e| e + 4);
            // Keep separating the tokens around the comment, and the line count.
            out.push(' ');
            out.extend(comment[..end].matches('\n').map(|_| '\n'));
            &comment[end..]
        };
    }
    out + rest
}

/// Length of the declaration at the start of `code`, including its semicolon.
fn declaration_end(code: &str) -> Option<usize> {
    let mut depth = 0;
    code.char_indices().find_map(|(i, c)| {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ';' if depth == 0 => return Some(i + 1),
            _ => {}
        }
        None
    })
}

/// Names of the functions defined in `code`, apart from the entry points.
fn functions(code: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut depth = 0;
    for line in code.lines().filter(|l| !l.trim_start().starts_with('#')) {
        if depth == 0
            && let Some((head, _)) = line.split_once('(')
            && let [_, name] = head.split_whitespace().collect::<Vec<_>>()[..]
            && !name.starts_with("lvp_")
            && name.chars().all(|c| c.is_alphanumeric() || c == '_')
            && !names.iter().any(|n| n == name)
        {
            names.push(name.to_owned());
        }
        depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
    }
    names
}

fn main_function(line: &str) -> Option<std::ops::Range<usize>> {
    let start = line.find("void main")?;
    let open = start + line[start..].find('(')?;
    let close = open + line[open..].find(')')?;
    (line[start + 9..open].trim().is_empty() && matches!(line[open + 1..close].trim(), "" | "void"))
        .then_some(start..close + 1)
}
