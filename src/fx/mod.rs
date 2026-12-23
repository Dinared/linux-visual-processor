//! Effects: finding and parsing effect files, and compiling their passes to SPIR-V.
//!
//! Supported formats: MagpieFX, parsed here, mpv user shaders ([`mpv`]) and RetroArch presets
//! ([`slang`]).
//!
//! MagpieFX reference: <https://github.com/Blinue/Magpie/blob/dev/docs/MagpieFX%20(EN).md>

pub mod compile;
pub mod dds;
pub mod expr;
pub mod format;
pub mod mpv;
pub mod slang;

use anyhow::{Context, Result, anyhow, bail};
use format::Format;
use std::path::{Path, PathBuf};

/// Index of the implicit INPUT / OUTPUT textures in [`Effect::textures`].
pub const INPUT: usize = 0;
pub const OUTPUT: usize = 1;

#[derive(Clone, Debug)]
pub struct Param {
    pub name: String,
    pub label: String,
    pub default: f32,
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub is_int: bool,
}

#[derive(Clone, Debug)]
pub struct Texture {
    pub name: String,
    /// Width and height expressions. `None` for INPUT, file textures, and a freely sized OUTPUT.
    pub size: Option<(String, String)>,
    pub format: Format,
    pub source: Option<Source>,
}

/// Where a texture that no pass writes gets its contents from.
#[derive(Clone, Debug)]
pub enum Source {
    File(PathBuf),
    Data(std::sync::Arc<dds::Image>),
}

/// Language and conventions of the passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    MagpieFx,
    Glsl,
}

#[derive(Clone, Debug)]
pub struct Sampler {
    pub name: String,
    pub linear: bool,
    pub wrap: bool,
}

#[derive(Clone, Debug)]
pub struct Pass {
    pub inputs: Vec<usize>,
    pub outputs: Vec<usize>,
    pub block: (u32, u32),
    pub threads: [u32; 3],
    pub ps_style: bool,
    /// Bind the inputs together with this sampler of the effect, as combined image samplers.
    pub combined: Option<usize>,
    body: String,
}

#[derive(Clone, Debug)]
pub struct Effect {
    /// Path relative to the effects directory, without extension, e.g. `FSR/FSR_EASU`.
    pub name: String,
    pub kind: Kind,
    pub params: Vec<Param>,
    pub textures: Vec<Texture>,
    pub samplers: Vec<Sampler>,
    pub passes: Vec<Pass>,
    pub uses_frame_count: bool,
    uses_mul_add: bool,
    common: String,
}

impl Effect {
    /// Whether the user picks the output size. Otherwise the effect dictates it (e.g. 2x).
    pub fn free_size(&self) -> bool {
        self.textures[OUTPUT].size.is_none()
    }

    pub fn output_size(&self, input: (u32, u32), requested: (u32, u32)) -> Result<(u32, u32)> {
        match &self.textures[OUTPUT].size {
            None => Ok(requested),
            Some((w, h)) => {
                let vars = expr::Vars { input, output: None };
                Ok((expr::eval_size(w, &vars)?, expr::eval_size(h, &vars)?))
            }
        }
    }
}

/// Directories searched for effects; earlier ones win.
pub fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os("LVP_EFFECTS") {
        dirs.push(PathBuf::from(d));
    }
    dirs.push(crate::config::config_dir().join("effects"));
    if let Some(prefix) = std::env::current_exe().ok().as_deref().and_then(|p| p.parent()?.parent()) {
        dirs.push(prefix.join("share/linux-visual-processor/effects"));
    }
    dirs.push(PathBuf::from("/usr/share/linux-visual-processor/effects"));
    dirs.push(PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/effects")));
    dirs
}

const EXTENSIONS: [&str; 4] = ["hlsl", "glsl", "hook", "slangp"];

/// Names of every available effect, sorted.
pub fn list() -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.extension().is_some_and(|e| EXTENSIONS.iter().any(|x| e == *x))
                && let Ok(rel) = path.strip_prefix(root)
            {
                let rel = rel.to_string_lossy();
                out.push(rel.rsplit_once('.').unwrap().0.to_owned());
            }
        }
    }
    let mut names = Vec::new();
    for dir in search_dirs() {
        walk(&dir, &dir, &mut names);
    }
    names.sort_by_key(|n| n.to_lowercase());
    names.dedup();
    names
}

pub fn load(name: &str) -> Result<Effect> {
    // Names come from config files, so keep them inside the effects directories.
    if Path::new(name).components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
        bail!("invalid effect name `{name}`");
    }
    let path = search_dirs()
        .into_iter()
        .flat_map(|d| EXTENSIONS.map(|e| d.join(format!("{name}.{e}"))))
        .find(|p| p.is_file())
        .ok_or_else(|| anyhow!("effect `{name}` not found"))?;
    match path.extension().and_then(|e| e.to_str()) {
        Some("hlsl") => parse(name, &path),
        Some("slangp") => slang::parse(name, &path),
        _ => mpv::parse(name, &path),
    }
    .with_context(|| format!("parsing effect `{name}`"))
}

fn read_text(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(text.trim_start_matches('\u{feff}').replace('\r', ""))
}

/// Appends `line`, expanding `#include "..."` relative to `dir`.
fn push_line(out: &mut String, line: &str, dir: &Path, depth: u32) -> Result<()> {
    // We generate the version of the final source ourselves.
    if line.trim_start().starts_with("#version") {
        out.push('\n');
        return Ok(());
    }
    let include = line
        .trim_start()
        .strip_prefix('#')
        .and_then(|l| l.trim_start().strip_prefix("include"))
        .and_then(|l| l.split('"').nth(1));
    let Some(file) = include else {
        out.push_str(line);
        out.push('\n');
        return Ok(());
    };
    // The stubs only exist to help editors.
    if file.contains("StubDefs") {
        return Ok(());
    }
    if depth > 16 {
        bail!("includes nested too deeply");
    }
    let path = dir.join(file);
    for l in read_text(&path)?.lines() {
        push_line(out, l, path.parent().unwrap_or(dir), depth + 1)?;
    }
    Ok(())
}

/// `//!KEY value` → (KEY, value)
fn directive(line: &str) -> Option<(String, &str)> {
    let rest = line.trim_start().strip_prefix("//!")?.trim();
    let (key, value) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    Some((key.to_uppercase(), value.trim()))
}

struct Block<'a> {
    kind: String,
    arg: &'a str,
    directives: Vec<(String, &'a str)>,
    body: Vec<&'a str>,
}

impl<'a> Block<'a> {
    fn get(&self, key: &str) -> Option<&'a str> {
        self.directives.iter().find(|(k, _)| k == key).map(|(_, v)| *v)
    }

    fn require(&self, key: &str) -> Result<&'a str> {
        self.get(key).ok_or_else(|| anyhow!("{} block is missing {key}", self.kind))
    }

    /// The declared (type, name), as in `float sharpness;`.
    fn declaration(&self) -> Result<(&'a str, &'a str)> {
        self.body
            .iter()
            .map(|l| l.split("//").next().unwrap().trim())
            .find(|l| !l.is_empty())
            .and_then(|l| l.split(';').next()?.trim().split_once(char::is_whitespace))
            .map(|(ty, name)| (ty, name.trim()))
            .ok_or_else(|| anyhow!("{} block has no declaration", self.kind))
    }
}

fn split_blocks(text: &str) -> Vec<Block<'_>> {
    let block = |kind: String, arg| Block { kind, arg, directives: vec![], body: vec![] };
    let mut blocks = vec![block("HEADER".into(), "")];
    for line in text.lines() {
        let current = blocks.last_mut().unwrap();
        match directive(line) {
            Some((key, value))
                if matches!(key.as_str(), "PARAMETER" | "TEXTURE" | "SAMPLER" | "COMMON" | "PASS") =>
            {
                blocks.push(block(key, value));
            }
            Some(d) => current.directives.push(d),
            None => current.body.push(line),
        }
    }
    blocks
}

fn list_of(s: &str) -> impl Iterator<Item = &str> {
    s.split(',').map(str::trim).filter(|s| !s.is_empty())
}

fn parse(name: &str, path: &Path) -> Result<Effect> {
    let text = read_text(path)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let blocks = split_blocks(&text);

    let header = &blocks[0];
    if header.get("MAGPIE").is_none_or(|v| !v.eq_ignore_ascii_case("EFFECT")) {
        bail!("not a MagpieFX file");
    }
    let version = header.require("VERSION")?;
    if version != "4" {
        bail!("MagpieFX version {version} is not supported (expected 4)");
    }

    let texture = |name: &str| Texture {
        name: name.into(),
        size: None,
        format: format::rgba8(),
        source: None,
    };
    let uses: Vec<String> = list_of(header.get("USE").unwrap_or("")).map(str::to_uppercase).collect();
    let mut fx = Effect {
        name: name.into(),
        kind: Kind::MagpieFx,
        params: vec![],
        textures: vec![texture("INPUT"), texture("OUTPUT")],
        samplers: vec![],
        passes: vec![],
        uses_frame_count: uses.iter().any(|u| u == "DYNAMIC"),
        uses_mul_add: uses.iter().any(|u| u == "MULADD"),
        common: String::new(),
    };

    // Passes refer to textures by name, so resolve everything else first.
    for b in &blocks[1..] {
        match b.kind.as_str() {
            "PARAMETER" => {
                let (ty, name) = b.declaration()?;
                let num = |key| -> Result<f32> {
                    let v = b.require(key)?;
                    v.trim_end_matches('f').parse().with_context(|| format!("bad {key} `{v}` for {name}"))
                };
                fx.params.push(Param {
                    name: name.into(),
                    label: b.get("LABEL").unwrap_or(name).into(),
                    default: num("DEFAULT")?,
                    min: num("MIN")?,
                    max: num("MAX")?,
                    step: num("STEP")?,
                    is_int: ty == "int",
                });
            }
            "TEXTURE" => {
                let (_, name) = b.declaration()?;
                let format = b
                    .get("FORMAT")
                    .map(|f| format::by_name(f).ok_or_else(|| anyhow!("unknown texture format {f}")))
                    .transpose()?;
                let size = match (b.get("WIDTH"), b.get("HEIGHT")) {
                    (Some(w), Some(h)) => Some((w.to_owned(), h.to_owned())),
                    (None, None) => None,
                    _ => bail!("texture {name} needs both WIDTH and HEIGHT"),
                };
                let source = b.get("SOURCE").map(|s| Source::File(dir.join(s)));
                match name {
                    "INPUT" => {}
                    "OUTPUT" => {
                        fx.textures[OUTPUT].size = size;
                        fx.textures[OUTPUT].format = format.unwrap_or_else(format::rgba8);
                    }
                    _ => {
                        if size.is_none() && source.is_none() {
                            bail!("texture {name} has neither a size nor a source");
                        }
                        let format = match (format, &source) {
                            (Some(f), _) => f,
                            (None, Some(_)) => format::rgba8(),
                            (None, None) => bail!("texture {name} has no format"),
                        };
                        fx.textures.push(Texture { name: name.into(), size, format, source });
                    }
                }
            }
            "SAMPLER" => {
                let (_, name) = b.declaration()?;
                let filter = b.require("FILTER")?;
                fx.samplers.push(Sampler {
                    name: name.into(),
                    linear: match filter.to_uppercase().as_str() {
                        "LINEAR" => true,
                        "POINT" => false,
                        _ => bail!("unknown filter {filter}"),
                    },
                    wrap: b.get("ADDRESS").is_some_and(|a| a.eq_ignore_ascii_case("WRAP")),
                });
            }
            "COMMON" => {
                for l in &b.body {
                    push_line(&mut fx.common, l, dir, 0)?;
                }
            }
            _ => {}
        }
    }

    let mut passes: Vec<&Block> = blocks.iter().filter(|b| b.kind == "PASS").collect();
    let number = |b: &Block| b.arg.parse::<usize>().unwrap_or(0);
    passes.sort_by_key(|b| number(b));
    for (i, b) in passes.iter().enumerate() {
        let n = i + 1;
        if number(b) != n {
            bail!("passes are not numbered consecutively from 1");
        }
        let find = |name: &str| {
            fx.textures
                .iter()
                .position(|t| t.name == name)
                .ok_or_else(|| anyhow!("pass {n} uses unknown texture {name}"))
        };
        let inputs = list_of(b.get("IN").unwrap_or("")).map(find).collect::<Result<Vec<_>>>()?;
        let outputs = list_of(b.require("OUT")?).map(find).collect::<Result<Vec<_>>>()?;
        let last = n == passes.len();
        if inputs.contains(&OUTPUT) || outputs.contains(&INPUT) {
            bail!("pass {n} reads OUTPUT or writes INPUT");
        }
        if outputs.is_empty() || outputs.contains(&OUTPUT) != last || (last && outputs.len() > 1) {
            bail!("only the last pass may write OUTPUT, and it may write nothing else");
        }
        if outputs.iter().any(|&t| fx.textures[t].source.is_some()) {
            bail!("pass {n} writes to a texture loaded from a file");
        }
        let nums = |key: &str| -> Result<Option<Vec<u32>>> {
            let Some(value) = b.get(key) else { return Ok(None) };
            let v = list_of(value)
                .map(|v| v.parse::<u32>().ok().filter(|v| *v > 0))
                .collect::<Option<Vec<_>>>()
                .filter(|v| !v.is_empty());
            v.map(Some).ok_or_else(|| anyhow!("bad {key} `{value}` in pass {n}"))
        };
        let ps_style = b.get("STYLE").is_some_and(|s| s.eq_ignore_ascii_case("PS"));
        let (block, threads) = if ps_style {
            ((16, 16), [64, 1, 1])
        } else {
            let bs = nums("BLOCK_SIZE")?.ok_or_else(|| anyhow!("pass {n} is missing BLOCK_SIZE"))?;
            let th = nums("NUM_THREADS")?.ok_or_else(|| anyhow!("pass {n} is missing NUM_THREADS"))?;
            let at = |i: usize| th.get(i).copied().unwrap_or(1);
            ((bs[0], *bs.get(1).unwrap_or(&bs[0])), [at(0), at(1), at(2)])
        };
        let mut body = String::new();
        for l in &b.body {
            push_line(&mut body, l, dir, 0)?;
        }
        fx.passes.push(Pass {
            inputs,
            outputs,
            block,
            threads,
            ps_style,
            combined: None,
            body,
        });
    }
    if fx.passes.is_empty() {
        bail!("effect has no passes");
    }
    Ok(fx)
}
