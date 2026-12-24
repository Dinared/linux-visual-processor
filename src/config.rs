//! User configuration, stored as TOML in `~/.config/linux-visual-processor/config.toml`.

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(fallback))
        .join("linux-visual-processor")
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
}

pub fn cache_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// How an effect with a free output size picks that size. Same meaning as in Magpie.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scaling {
    /// Multiply the input size.
    Factor { x: f32, y: f32 },
    /// Multiply the largest size that fits the window with the aspect ratio kept.
    Fit { x: f32, y: f32 },
    /// Exact size in pixels.
    Absolute { width: u32, height: u32 },
    /// Stretch to the window.
    #[default]
    Fill,
}

impl Scaling {
    pub const FIT: Scaling = Scaling::Fit { x: 1.0, y: 1.0 };

    pub fn size(self, input: (u32, u32), window: (u32, u32)) -> (u32, u32) {
        let scaled = |x: f32, y: f32| {
            let px = |v: u32, s: f32| (v as f32 * s).round().clamp(1.0, 16384.0) as u32;
            (px(input.0, x), px(input.1, y))
        };
        match self {
            Scaling::Factor { x, y } => scaled(x, y),
            Scaling::Fit { x, y } => {
                let k = fit_factor(input, window);
                scaled(k * x, k * y)
            }
            Scaling::Absolute { width, height } => (width.clamp(1, 16384), height.clamp(1, 16384)),
            Scaling::Fill => window,
        }
    }
}

/// Largest scale at which `size` still fits in `window`.
pub fn fit_factor(size: (u32, u32), window: (u32, u32)) -> f32 {
    (window.0 as f32 / size.0 as f32).min(window.1 as f32 / size.1 as f32)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectOptions {
    pub name: String,
    /// Ignored by effects that dictate their output size.
    #[serde(default)]
    pub scaling: Scaling,
    /// Overrides of the effect's default parameter values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, f32>,
}

impl EffectOptions {
    pub fn new(name: &str, scaling: Scaling) -> Self {
        Self { name: name.into(), scaling, params: BTreeMap::new() }
    }
}

pub const DEFAULT_DOWNSCALER: &str = "Bilinear";

fn default_downscaler() -> EffectOptions {
    EffectOptions::new(DEFAULT_DOWNSCALER, Scaling::Fill)
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// `base`, with a number appended if it is taken.
pub fn unique_name(base: &str, taken: &[String]) -> String {
    let numbered = (2..).map(|i| format!("{base} {i}"));
    std::iter::once(base.to_owned()).chain(numbered).find(|n| !taken.contains(n)).unwrap()
}

fn yes() -> bool {
    true
}

/// A named chain of effects; Magpie calls this a scaling mode.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mode {
    pub name: String,
    #[serde(default)]
    pub effects: Vec<EffectOptions>,
    /// Scale the result down when it is larger than the window. Otherwise it is cropped.
    #[serde(default = "yes")]
    pub fit: bool,
    #[serde(default = "default_downscaler")]
    pub downscaler: EffectOptions,
}

impl Mode {
    pub fn new(name: &str, effects: Vec<EffectOptions>) -> Self {
        Self { name: name.into(), effects, fit: true, downscaler: default_downscaler() }
    }
}

/// The program that generates frames. All are Vulkan layers that users install themselves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Generator {
    /// lsfg-vk 2, which needs Lossless Scaling.
    #[default]
    Lsfg,
    /// MAKO FG from MAKO Renderer, which is free for non-commercial use.
    Mako,
    /// OpenFG, which is free software.
    #[serde(rename = "openfg")]
    #[value(name = "openfg")]
    OpenFg,
}

/// The largest multiplier of any generator.
pub const MAX_MULTIPLIER: u32 = 10;

impl Generator {
    pub const ALL: [Self; 3] = [Self::Lsfg, Self::Mako, Self::OpenFg];

    pub fn name(self) -> &'static str {
        match self {
            Self::Lsfg => "lsfg-vk",
            // Its license asks for exactly this name in settings.
            Self::Mako => "MAKO FG",
            Self::OpenFg => "OpenFG",
        }
    }

    /// Whether [`FrameGen::flow_scale`] means anything to it.
    pub fn has_flow_scale(self) -> bool {
        self != Self::OpenFg
    }

    /// The largest [`FrameGen::multiplier`] it accepts.
    pub fn max_multiplier(self) -> u32 {
        match self {
            // It has no limit of its own, but more is of no use.
            Self::Lsfg => MAX_MULTIPLIER,
            Self::Mako => 5,
            Self::OpenFg => 4,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FrameGen {
    pub enabled: bool,
    pub generator: Generator,
    /// Frames on the screen for each one of the game, at least 2. See [`Self::frames`].
    pub multiplier: u32,
    /// Resolution scale of the motion estimation, 0.25 to 1.
    pub flow_scale: f32,
    pub performance_mode: bool,
}

impl Default for FrameGen {
    fn default() -> Self {
        Self { enabled: true, generator: Generator::default(), multiplier: 2, flow_scale: 1.0, performance_mode: false }
    }
}

impl FrameGen {
    /// Frames on the screen for each one of the game: 1 if disabled, otherwise the multiplier within
    /// the limits of the generator.
    pub fn frames(&self) -> u32 {
        if self.enabled { self.multiplier.clamp(2, self.generator.max_multiplier()) } else { 1 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Runner {
    #[default]
    Native,
    /// A Windows program, run through umu-launcher.
    Proton,
    /// A game installed in Steam, identified by [`Game::app_id`].
    Steam,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Game {
    pub name: String,
    pub runner: Runner,
    /// Steam's number for the game.
    #[serde(skip_serializing_if = "is_zero")]
    pub app_id: u32,
    /// Which of the ways to start a Steam game to use. Empty for the usual one.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub launch_option: String,
    /// Program or .exe to run. Unused for Steam games.
    pub program: String,
    /// Arguments, split like a shell would.
    pub args: String,
    /// Extra `KEY=value` variables, split like a shell would.
    pub env: String,
    /// Proton version. For umu a path or a name such as `GE-Proton`, for Steam games the name of a
    /// compatibility tool. Empty for the default.
    pub proton: String,
    /// Wine prefix. Empty for umu's default.
    pub prefix: String,
    /// Name of the [`Mode`] to use. Empty for the first one.
    pub mode: String,
    /// Size of the virtual screen the game sees.
    pub screen: (u32, u32),
    pub fullscreen: bool,
    /// Hold the game to 60 fps, whatever the monitor and the multiplier.
    pub sixty_fps: bool,
    pub frame_gen: FrameGen,
}

impl Default for Game {
    fn default() -> Self {
        Self {
            name: String::new(),
            runner: Runner::Native,
            app_id: 0,
            launch_option: String::new(),
            program: String::new(),
            args: String::new(),
            env: String::new(),
            proton: String::new(),
            prefix: String::new(),
            mode: String::new(),
            screen: (1280, 720),
            fullscreen: false,
            sixty_fps: false,
            frame_gen: FrameGen::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Path to the Lossless Scaling library. Empty to let lsfg-vk find it.
    pub lsfg_dll: String,
    pub modes: Vec<Mode>,
    pub games: Vec<Game>,
}

impl Default for Config {
    fn default() -> Self {
        let modes = presets().into_iter().map(|p| p.mode).collect();
        Self { lsfg_dll: String::new(), modes, games: vec![] }
    }
}

/// A ready-made mode. New configurations start with all of them.
pub struct Preset {
    pub mode: Mode,
    pub description: &'static str,
}

/// The 3D presets were chosen by comparing upscaled renderings with a clean one of full size:
/// smoothing edges first helps every scaler, and strong sharpening moves away from the original.
pub fn presets() -> Vec<Preset> {
    let fit = Scaling::FIT;
    let double = Scaling::Factor { x: 2.0, y: 2.0 };
    let effect = |name: &str| EffectOptions::new(name, fit);
    let sharpen = |name: &str, sharpness: f32| {
        let mut options = EffectOptions::new(name, Scaling::Factor { x: 1.0, y: 1.0 });
        options.params.insert("sharpness".into(), sharpness);
        options
    };
    let smaa = || EffectOptions::new("SMAA/SMAA_High", Scaling::Factor { x: 1.0, y: 1.0 });
    let easu = || effect("FSR/FSR_EASU");
    let lanczos = || effect("libretro/interpolation/lanczos6");
    let preset = |name: &str, description, effects| Preset { mode: Mode::new(name, effects), description };
    vec![
        preset("3D Balanced", "Smooths edges, then FSR 1 with light sharpening. Very fast.",
            vec![smaa(), easu(), sharpen("FSR/FSR_RCAS", 0.5)]),
        preset("3D Quality", "Smooths edges, then the RAVU upscaler. Cleaner than FSR 1 and still fast.",
            vec![smaa(), effect("RAVU/ravu-zoom-ar-r3-rgb"), sharpen("FSR/FSR_RCAS", 0.5)]),
        preset("3D Neural 2x", "Smooths edges, then a neural upscaler. Best if the game runs at half the window's size. Heavier.",
            vec![smaa(), EffectOptions::new("CuNNy/CuNNy-4x16-SOFT", double), lanczos()]),
        preset("3D Sharp", "Like 3D Balanced, but crisper and less faithful.",
            vec![smaa(), easu(), sharpen("FSR/FSR_RCAS", 0.9)]),
        preset("3D Native", "For games that already run at the window's size: smooths edges and sharpens, without scaling.",
            vec![smaa(), sharpen("CAS/CAS", 0.4)]),
        preset("FSR", "FSR 1 as AMD intends it. For games with good anti-aliasing of their own.",
            vec![easu(), EffectOptions::new("FSR/FSR_RCAS", Scaling::Factor { x: 1.0, y: 1.0 })]),
        preset("NIS", "NVIDIA Image Scaling, which works on any graphics card.", vec![effect("NIS/NIS")]),
        preset("Lanczos", "Conventional scaling without special treatment of edges.", vec![lanczos()]),
        preset("Anime4K", "For anime and drawn graphics.",
            vec![EffectOptions::new("Anime4K/Anime4K_Upscale_CNN_x2_L", double)]),
        preset("CuNNy", "For visual novels and drawn graphics.", vec![EffectOptions::new("CuNNy/CuNNy-fast-DS", double)]),
        preset("Integer 2x", "Doubles every pixel. For pixel art.", vec![EffectOptions::new("Nearest", double)]),
        preset("Sharp Bilinear", "Fills the window and keeps pixels crisp. For pixel art.",
            vec![effect("SharpBilinear")]),
        preset("No effects", "Shows the game as it is, for example to only generate frames.", vec![]),
    ]
}

impl Config {
    /// Loads the configuration, or the defaults if there is none yet.
    pub fn load() -> Result<Self> {
        Self::load_from(&config_path())
    }

    fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path();
        std::fs::create_dir_all(config_dir())?;
        // Never leave a half-written file behind.
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)
            .and_then(|_| std::fs::rename(&tmp, &path))
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Finds a mode by name; an empty name means the first one.
    pub fn mode(&self, name: &str) -> Result<&Mode> {
        if name.is_empty() {
            return self.modes.first().ok_or_else(|| anyhow!("no scaling modes are configured"));
        }
        self.modes.iter().find(|m| m.name == name).ok_or_else(|| {
            let known: Vec<_> = self.modes.iter().map(|m| m.name.as_str()).collect();
            anyhow!("no scaling mode named `{name}` (available: {})", known.join(", "))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_names() {
        let taken = ["Game".to_owned(), "Game 2".to_owned()];
        assert_eq!(unique_name("Game", &taken), "Game 3");
        assert_eq!(unique_name("Other", &taken), "Other");
    }

    #[test]
    fn multiplier_stays_within_limits() {
        let frames = |generator, multiplier| FrameGen { generator, multiplier, ..Default::default() }.frames();
        assert_eq!(FrameGen::default().frames(), 2);
        assert_eq!(frames(Generator::Lsfg, 0), 2);
        assert_eq!(frames(Generator::Lsfg, 6), 6);
        assert_eq!(frames(Generator::Mako, 6), 5);
        assert_eq!(frames(Generator::OpenFg, 6), 4);
        assert_eq!(FrameGen { enabled: false, multiplier: 3, ..Default::default() }.frames(), 1);
        // Configurations from before there was a choice.
        assert_eq!(toml::from_str::<FrameGen>("enabled = true").unwrap().frames(), 2);
    }

    #[test]
    fn scaling_sizes() {
        let (input, window) = ((640, 480), (1920, 1080));
        assert_eq!(Scaling::Factor { x: 2.0, y: 2.0 }.size(input, window), (1280, 960));
        assert_eq!(Scaling::FIT.size(input, window), (1440, 1080));
        assert_eq!(Scaling::Fit { x: 0.5, y: 0.5 }.size(input, window), (720, 540));
        assert_eq!(Scaling::Absolute { width: 800, height: 600 }.size(input, window), (800, 600));
        assert_eq!(Scaling::Fill.size(input, window), window);
    }

    #[test]
    fn config_round_trips_and_defaults_are_valid() {
        let mut config = Config::default();
        config.games.push(Game { name: "g".into(), ..Default::default() });
        let text = toml::to_string_pretty(&config).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
        for effect in config.modes.iter().flat_map(|m| &m.effects) {
            let fx = crate::fx::load(&effect.name).unwrap();
            assert!(effect.params.keys().all(|name| fx.params.iter().any(|p| p.name == *name)));
        }
        assert!(crate::fx::load(DEFAULT_DOWNSCALER).unwrap().free_size());
    }
}
