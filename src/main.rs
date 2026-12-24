mod compositor;
mod config;
mod fx;
mod gpu;
mod gui;
mod host;
mod keymap;
mod launch;
mod render;
mod scene;
mod steam;
mod video;

use anyhow::{Context, Result, anyhow};
use clap::{Args, Parser, Subcommand};
use config::{Config, Game, Runner};
use std::path::PathBuf;

/// Runs a game inside a window that scales it with a chain of effects and doubles its frame rate
/// with lsfg-vk, MAKO FG or OpenFG. Without a command it opens the settings window.
#[derive(Parser)]
#[command(name = "lvp", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run any command, e.g. as Steam launch options: lvp run -- %command%
    Run {
        #[command(flatten)]
        overrides: Overrides,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Start a game configured in the settings window or installed in Steam
    Launch {
        name: String,
        #[command(flatten)]
        overrides: Overrides,
    },
    /// Apply a scaling mode to a PNG image
    Render {
        input: PathBuf,
        output: PathBuf,
        /// Scaling mode; the first one by default
        #[arg(long, default_value = "")]
        mode: String,
        /// Size of the imaginary window
        #[arg(long, value_parser = parse_size, default_value = "1920x1080")]
        window: (u32, u32),
    },
    /// Make before and after videos from a recording (Ctrl+Alt+V records while playing)
    Compare {
        recording: PathBuf,
        /// Scaling mode for the "after" side; the first one by default
        #[arg(long, default_value = "")]
        mode: String,
        /// Size to scale to, like that of the window
        #[arg(long, value_parser = parse_size, default_value = "2560x1440")]
        window: (u32, u32),
        /// Second to begin at
        #[arg(long, default_value_t = 0.0)]
        start: f64,
        /// Seconds to use; everything by default
        #[arg(long)]
        duration: Option<f64>,
        /// Leave out generated frames
        #[arg(long)]
        no_frame_gen: bool,
        /// Program that generates frames
        #[arg(long, value_enum, default_value_t)]
        generator: config::Generator,
    },
    /// Show a recording like a game, with frame generation. Used by `compare`
    #[command(hide = true)]
    Replay {
        recording: PathBuf,
        #[arg(long)]
        mode: String,
        #[arg(long, value_parser = parse_size)]
        window: (u32, u32),
        #[arg(long)]
        start: f64,
        #[arg(long)]
        duration: Option<f64>,
        #[arg(long, value_enum)]
        generator: config::Generator,
    },
    /// List the games that `launch` can start
    Games,
    /// List the available effects
    Effects,
}

#[derive(Args)]
struct Overrides {
    /// Scaling mode; the first one by default
    #[arg(long)]
    mode: Option<String>,
    /// Size of the virtual screen the game sees, e.g. 1280x720
    #[arg(long, value_parser = parse_size)]
    screen: Option<(u32, u32)>,
    /// Initial size of the window
    #[arg(long, value_parser = parse_size)]
    window: Option<(u32, u32)>,
    #[arg(long)]
    fullscreen: bool,
    /// Do not generate frames; the game runs at the full refresh rate
    #[arg(long)]
    no_frame_gen: bool,
    /// Program that generates frames; the game's setting by default
    #[arg(long, value_enum)]
    generator: Option<config::Generator>,
    /// Frames on the screen for each one of the game, up to 10 with lsfg-vk, 5 with MAKO FG and 4
    /// with OpenFG; the game's setting by default
    #[arg(long, value_parser = clap::value_parser!(u32).range(2..=config::MAX_MULTIPLIER as i64))]
    multiplier: Option<u32>,
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    s.split_once('x')
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .filter(|&(w, h)| (1..=16384).contains(&w) && (1..=16384).contains(&h))
        .ok_or_else(|| "expected WIDTHxHEIGHT, e.g. 1280x720".into())
}

fn main() -> Result<()> {
    let default = "info,smithay=error,calloop=error";
    env_logger::Builder::from_env(env_logger::Env::new().filter_or("LVP_LOG", default)).init();
    match Cli::parse().command {
        None => gui::run(),
        Some(Cmd::Run { overrides, command }) => {
            let environment = launch::Environment::capture();
            let command = launch::command(&command, &environment)?;
            let config = Config::load()?;
            // Started by Steam: use the settings of that game.
            let app: Option<u32> = std::env::var("SteamAppId").ok().and_then(|id| id.parse().ok());
            let configured = |g: &&Game| g.runner == Runner::Steam && Some(g.app_id) == app;
            let game = config.games.iter().find(configured).cloned().unwrap_or_default();
            play(config, game, command, overrides)
        }
        Some(Cmd::Launch { name, overrides }) => {
            let environment = launch::Environment::capture();
            let mut config = Config::load()?;
            if !config.games.iter().any(|g| g.name == name)
                && let Some(library) = steam::Library::find()?
            {
                library.add_games(&mut config);
            }
            let game = config.games.iter().find(|g| g.name == name).cloned();
            let game = game.ok_or_else(|| anyhow!("no game named `{name}` is configured"))?;
            let command = launch::game_command(&game, &environment)?;
            play(config, game, command, overrides)
        }
        Some(Cmd::Render { input, output, mode, window }) => render(&Config::load()?, input, output, &mode, window),
        Some(Cmd::Compare { recording, mode, window, start, duration, no_frame_gen, generator }) => {
            let mode = find_mode(&Config::load()?, &mode)?;
            let found = launch::is_available(generator);
            if !found && !no_frame_gen {
                log::warn!("{}", launch::missing(generator));
            }
            let generator = (found && !no_frame_gen).then_some(generator);
            // Only the replay in a process of its own should use it.
            // SAFETY: no threads have been started yet.
            launch::DISABLE_GENERATORS.iter().for_each(|name| unsafe { std::env::set_var(name, "1") });
            video::compare(&recording, &mode, window, &video::Range { start, duration }, generator)
        }
        Some(Cmd::Replay { recording, mode, window, start, duration, generator }) => {
            let config = Config::load()?;
            let mode = find_mode(&config, &mode)?;
            let frame_gen = config::FrameGen { generator, ..Default::default() };
            // SAFETY: no threads have been started yet.
            unsafe { launch::prepare_own_environment(&frame_gen, &config) };
            host::run(host::Session {
                source: host::Source::Recording(recording, video::Range { start, duration }),
                mode,
                screen: window,
                window: Some(window),
                fullscreen: true,
                sixty_fps: false,
                frame_gen,
            })
        }
        Some(Cmd::Games) => {
            let mut config = Config::load()?;
            if let Some(library) = steam::Library::find()? {
                library.add_games(&mut config);
            }
            config.games.iter().for_each(|g| println!("{}", g.name));
            Ok(())
        }
        Some(Cmd::Effects) => {
            fx::list().iter().for_each(|e| println!("{e}"));
            Ok(())
        }
    }
}

/// Ready-made modes can be named even if the configuration lacks them.
fn find_mode(config: &Config, name: &str) -> Result<config::Mode> {
    let preset = config::presets().into_iter().map(|p| p.mode).find(|m| m.name == name);
    match (config.mode(name), preset) {
        (Err(_), Some(preset)) => Ok(preset),
        (found, _) => found.cloned(),
    }
}

fn play(config: Config, game: Game, command: std::process::Command, overrides: Overrides) -> Result<()> {
    let mode = config.mode(overrides.mode.as_deref().unwrap_or(&game.mode))?.clone();
    let mut frame_gen = game.frame_gen;
    frame_gen.enabled &= !overrides.no_frame_gen;
    frame_gen.generator = overrides.generator.unwrap_or(frame_gen.generator);
    frame_gen.multiplier = overrides.multiplier.unwrap_or(frame_gen.multiplier);
    if frame_gen.enabled && frame_gen.frames() != frame_gen.multiplier {
        log::warn!("{} cannot do {}x, using {}x", frame_gen.generator.name(), frame_gen.multiplier, frame_gen.frames());
    }
    // SAFETY: no threads have been started yet.
    unsafe { launch::prepare_own_environment(&frame_gen, &config) };
    if frame_gen.enabled && !launch::is_available(frame_gen.generator) {
        log::warn!("{}", launch::missing(frame_gen.generator));
        frame_gen.enabled = false;
    }
    host::run(host::Session {
        source: host::Source::Game(command),
        mode,
        screen: overrides.screen.unwrap_or(game.screen),
        window: overrides.window,
        fullscreen: overrides.fullscreen || game.fullscreen,
        sixty_fps: game.sixty_fps,
        frame_gen,
    })
}

fn render(config: &Config, input: PathBuf, output: PathBuf, mode: &str, window: (u32, u32)) -> Result<()> {
    let mode = config.mode(mode)?;
    let image = image::open(&input).with_context(|| format!("opening {}", input.display()))?.into_rgba8();
    let gpu = gpu::Gpu::new(None)?;
    let mut library = gpu::chain::Library::default();
    let mut chain = gpu::chain::Chain::new(&gpu, &mut library, mode, image.dimensions(), window)?;
    chain.input.upload(image.as_raw())?;
    gpu.run_once(|cmd| chain.record(cmd))?;
    let (w, h) = chain.output().size;
    let mut pixels = chain.output().download()?;
    pixels.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
    image::save_buffer(&output, &pixels, w, h, image::ExtendedColorType::Rgba8)
        .with_context(|| format!("writing {}", output.display()))
}
