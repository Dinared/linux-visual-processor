//! Builds the game's command line and environment.

use crate::compositor::own_process_group;
use crate::config::{Config, FrameGen, Game, Generator, Runner};
use crate::steam;
use anyhow::{Context, Result, bail};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Environment of this program as it was started, before [`prepare_own_environment`].
pub struct Environment(Vec<(OsString, OsString)>);

impl Environment {
    pub fn capture() -> Self {
        Self(std::env::vars_os().collect())
    }
}

/// Configures the Vulkan layers of this process: the frame generator, and no overlays, which belong
/// into the game instead.
///
/// # Safety
/// Must be called before any other thread exists.
pub unsafe fn prepare_own_environment(frame_gen: &FrameGen, config: &Config) {
    let set = |k: &str, v: &str| unsafe { std::env::set_var(k, v) };
    for (name, _) in std::env::vars_os() {
        if is_generator_setting(&name) {
            unsafe { std::env::remove_var(name) };
        }
    }
    unsafe { std::env::remove_var("LD_PRELOAD") };
    set("DISABLE_VK_LAYER_VALVE_steam_overlay_1", "1");
    set("DISABLE_MANGOHUD", "1");
    DISABLE_GENERATORS.iter().for_each(|name| set(name, "1"));
    if !frame_gen.enabled {
        return;
    }
    let flow_scale = frame_gen.flow_scale.clamp(0.25, 1.0).to_string();
    let multiplier = frame_gen.frames().to_string();
    match frame_gen.generator {
        Generator::Lsfg => {
            unsafe { std::env::remove_var("DISABLE_LSFGVK") };
            set("LSFGVK_ENV", "1");
            set("LSFGVK_MULTIPLIER", &multiplier);
            set("LSFGVK_FLOW_SCALE", &flow_scale);
            set("LSFGVK_PERFORMANCE_MODE", if frame_gen.performance_mode { "1" } else { "0" });
            if !config.lsfg_dll.is_empty() {
                set("LSFGVK_DLL_PATH", &config.lsfg_dll);
            }
        }
        Generator::Mako => {
            unsafe { std::env::remove_var("DISABLE_MAKO") };
            set("ENABLE_MAKO", "1");
            set("MAKO_ENV", "1");
            set("MAKO_FRAME_GENERATION_MODEL", "mako-fg");
            set("MAKO_MULTIPLIER", &multiplier);
            set("MAKO_FLOW_SCALE", &flow_scale);
            set("MAKO_FG_MODE", if frame_gen.performance_mode { "performance" } else { "quality" });
        }
        Generator::OpenFg => {
            unsafe { std::env::remove_var("DISABLE_OPENFG") };
            // The user's settings for games should not matter here.
            set("OPENFG_CONFIG", "/dev/null");
            set("OPENFG_ENABLE", "1");
            set("OPENFG_MULTIPLIER", &multiplier);
            set("OPENFG_GENERATOR", "ffx");
            set("OPENFG_PERFORMANCE_MODE", if frame_gen.performance_mode { "1" } else { "0" });
            // Otherwise it stops near the game's share of the refresh rate, which is where we always are.
            set("OPENFG_TARGET_FPS", "0");
            set("OPENFG_MAX_PRESENTED_FPS", "0");
        }
    }
}

/// Makes the layers of all generators stay out of a process.
pub const DISABLE_GENERATORS: [&str; 3] = ["DISABLE_LSFGVK", "DISABLE_MAKO", "DISABLE_OPENFG"];

fn is_generator_setting(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    ["LSFGVK_", "MAKO_", "OPENFG_"].iter().any(|p| name.starts_with(p)) || name == "ENABLE_MAKO"
}

/// Whether the Vulkan loader knows the generator's layer.
pub fn is_available(generator: Generator) -> bool {
    let layer: &[u8] = match generator {
        Generator::Lsfg => b"VK_LAYER_LSFGVK",
        Generator::Mako => b"VK_LAYER_MAKO_render",
        Generator::OpenFg => b"VK_LAYER_OPENFG",
    };
    // SAFETY: only queries the loader.
    unsafe {
        let Ok(entry) = ash::Entry::load() else { return false };
        let layers = entry.enumerate_instance_layer_properties().unwrap_or_default();
        layers.iter().any(|l| l.layer_name_as_c_str().is_ok_and(|n| n.to_bytes().starts_with(layer)))
    }
}

pub fn missing(generator: Generator) -> &'static str {
    match generator {
        Generator::Lsfg => "lsfg-vk 2 is not installed, so no frames will be generated.",
        Generator::Mako => "MAKO Renderer is not installed, so no frames will be generated.",
        Generator::OpenFg => "OpenFG is not installed, so no frames will be generated.",
    }
}

const VSYNC: [(&str, &str); 2] = [("vblank_mode", "3"), ("__GL_SYNC_TO_VBLANK", "1")];

/// A command for `argv` with the environment a game should see.
pub fn command(argv: &[String], environment: &Environment) -> Result<Command> {
    let Some((program, args)) = argv.split_first() else { bail!("no command given") };
    let mut command = Command::new(program);
    command.args(args).env_clear();
    for (name, value) in &environment.0 {
        if !is_generator_setting(name) {
            command.env(name, value);
        }
    }
    // Frames are generated once, after scaling.
    command.envs(DISABLE_GENERATORS.map(|name| (name, "1")));
    // Vsync makes the game follow our pace exactly and with the least latency. Without it the
    // compositor still enforces the limit.
    for (name, value) in VSYNC {
        if std::env::var_os(name).is_none() {
            command.env(name, value);
        }
    }
    own_process_group(&mut command);
    Ok(command)
}

pub fn game_command(game: &Game, environment: &Environment) -> Result<Command> {
    let args = split(&game.args, true).context("in the arguments")?;
    let mut command = if game.runner == Runner::Steam {
        let library = steam::Library::find()?.context("Steam is not installed")?;
        let launch = library.launch(game)?;
        let mut command = command(&[launch.argv, args].concat(), environment)?;
        command.envs(launch.env).current_dir(launch.dir);
        command
    } else {
        program_command(game, args, environment)?
    };
    for assignment in split(&game.env, true).context("in the environment variables")? {
        let Some((name, value)) = assignment.split_once('=').filter(|(n, _)| !n.is_empty()) else {
            bail!("`{assignment}` is not of the form NAME=value");
        };
        command.env(name, value);
    }
    Ok(command)
}

fn program_command(game: &Game, args: Vec<String>, environment: &Environment) -> Result<Command> {
    let program = expand_home(&game.program);
    if game.program.is_empty() {
        bail!("`{}` has no program to run", game.name);
    }
    let mut argv = vec![program.to_string_lossy().into_owned()];
    argv.extend(args);
    if game.runner == Runner::Proton {
        if find_in_path("umu-run").is_none() {
            bail!("running Windows games needs umu-launcher (`umu-run` was not found)");
        }
        argv.insert(0, "umu-run".into());
    }
    let mut command = command(&argv, environment)?;
    if game.runner == Runner::Proton {
        for (name, value) in [("WINEPREFIX", &game.prefix), ("PROTONPATH", &game.proton)] {
            if !value.is_empty() {
                command.env(name, expand_home(value));
            }
        }
        if std::env::var_os("GAMEID").is_none() {
            command.env("GAMEID", "umu-default");
        }
    }
    if let Some(dir) = program.parent().filter(|d| d.is_absolute() && d.is_dir()) {
        command.current_dir(dir);
    }
    Ok(command)
}

pub fn find_in_path(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(program)).find(|p| p.is_file())
}

fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => path.into(),
    }
}

/// Splits like a shell: whitespace separates, quotes group, and backslashes escape if `escapes`,
/// which would destroy Windows paths.
pub fn split(s: &str, escapes: bool) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => word.get_or_insert_default().push(c),
            (_, '\\') if escapes => match chars.next() {
                Some(c) => word.get_or_insert_default().push(c),
                None => bail!("nothing follows the last backslash"),
            },
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, c) if c.is_whitespace() => words.extend(word.take()),
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        bail!("a quote is not closed");
    }
    words.extend(word);
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_like_a_shell() {
        assert_eq!(split(r#"-w "a b" 'c\d' e\ f """#, true).unwrap(), ["-w", "a b", r"c\d", "e f", ""]);
        assert!(split("\"open", true).is_err());
        assert!(split("  ", true).unwrap().is_empty());
    }

    #[test]
    fn games_never_get_frame_generation_themselves() {
        let env = Environment(vec![("LSFGVK_ENV".into(), "1".into()), ("KEEP".into(), "x".into())]);
        let command = command(&["true".into()], &env).unwrap();
        let envs: std::collections::HashMap<_, _> = command.get_envs().collect();
        assert_eq!(envs.get("LSFGVK_ENV".as_ref() as &std::ffi::OsStr).copied().flatten(), None);
        assert_eq!(envs["DISABLE_LSFGVK".as_ref() as &std::ffi::OsStr], Some("1".as_ref()));
        assert_eq!(envs["KEEP".as_ref() as &std::ffi::OsStr], Some("x".as_ref()));
    }
}
