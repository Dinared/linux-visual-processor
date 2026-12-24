//! The settings window: games, scaling modes and general options.

use crate::config::{self, Config, EffectOptions, FrameGen, Game, Generator, Mode, Runner, Scaling, unique_name};
use crate::{fx, launch, steam};
use anyhow::{Result, anyhow};
use eframe::egui::{self, Color32, ComboBox, DragValue, Grid, RichText, ScrollArea, Slider, TextEdit, Ui};
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::fs::File;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

/// What the window needs to know about an effect.
struct Info {
    params: Vec<fx::Param>,
    free_size: bool,
}

type SteamResult = Result<Option<steam::Library>>;

type Effects = BTreeMap<String, Result<Info, String>>;

#[derive(PartialEq)]
enum Tab {
    Games,
    Modes,
    General,
}

/// Text field of a game that a file dialog fills in.
#[derive(Clone, Copy)]
enum Field {
    Program,
    Prefix,
    LsfgDll,
}

struct App {
    config: Config,
    saved: Config,
    tab: Tab,
    game: usize,
    mode: usize,
    effects: Effects,
    loading: Option<Receiver<Effects>>,
    steam: Option<steam::Library>,
    steam_loading: Option<Receiver<SteamResult>>,
    /// Text typed into the search field of the games.
    game_filter: String,
    /// Text typed into the effect pickers.
    filter: String,
    dialog: Option<(Field, usize, Receiver<Option<PathBuf>>)>,
    running: Vec<(String, Child, PathBuf)>,
    error: Option<String>,
    generators: Vec<Generator>,
}

pub fn run() -> Result<()> {
    let config = Config::load()?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("linux-visual-processor")
            .with_inner_size([960.0, 680.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    let run = eframe::run_native("Linux Visual Processor", options, Box::new(|cc| Ok(Box::new(App::new(config, &cc.egui_ctx)))));
    run.map_err(|e| anyhow!("could not open the settings window: {e}"))
}

impl App {
    fn new(config: Config, ctx: &egui::Context) -> Self {
        let (send, receive) = channel();
        let steam_loading = Some(find_steam(ctx));
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let effects = fx::list().into_par_iter().map(|name| {
                let info = fx::load(&name).map_err(|e| format!("{e:#}"));
                (name, info.map(|e| Info { free_size: e.free_size(), params: e.params }))
            });
            let _ = send.send(effects.collect());
            ctx.request_repaint();
        });
        Self {
            saved: config.clone(),
            config,
            tab: Tab::Games,
            game: 0,
            mode: 0,
            effects: Effects::new(),
            loading: Some(receive),
            steam: None,
            steam_loading,
            game_filter: String::new(),
            filter: String::new(),
            dialog: None,
            running: vec![],
            error: None,
            generators: Generator::ALL.into_iter().filter(|g| launch::is_available(*g)).collect(),
        }
    }

    fn save(&mut self) {
        if self.config == self.saved {
            return;
        }
        match self.config.save() {
            Ok(()) => self.saved = self.config.clone(),
            Err(e) => self.error = Some(format!("Could not save the settings: {e:#}")),
        }
    }

    /// Starts the game in a process of its own, which outlives this window.
    fn launch(&mut self, name: &str) {
        self.save();
        let log = config::cache_dir().join("last-run.log");
        let start = || -> Result<Child> {
            std::fs::create_dir_all(config::cache_dir())?;
            let mut command = Command::new(std::env::current_exe()?);
            command.args(["launch", "--", name]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(File::create(&log)?);
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
            Ok(command.spawn()?)
        };
        self.error = None;
        match start() {
            Ok(child) => self.running.push((name.to_owned(), child, log)),
            Err(e) => self.error = Some(format!("Could not start {name}: {e:#}")),
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(Ok(effects)) = self.loading.as_ref().map(|r| r.try_recv()) {
            self.effects = effects;
            self.loading = None;
        }
        if let Some(Ok(result)) = self.steam_loading.as_ref().map(|r| r.try_recv()) {
            self.steam_loading = None;
            match result {
                Ok(library) => {
                    if let Some(library) = &library {
                        // Games that were only found are not worth saving until they are changed.
                        library.add_games(&mut self.config);
                        library.add_games(&mut self.saved);
                    }
                    self.steam = library;
                }
                Err(e) => self.error = Some(format!("Could not read the Steam library: {e:#}")),
            }
        }
        let mut error = None;
        self.running.retain_mut(|(name, child, log)| match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                if !status.success() {
                    let text = std::fs::read(&*log).unwrap_or_default();
                    error = Some(format!("{name} stopped with an error:\n{}", last_lines(&String::from_utf8_lossy(&text))));
                }
                false
            }
            Err(e) => {
                error = Some(format!("Lost track of {name}: {e}"));
                false
            }
        });
        self.error = error.or(self.error.take());
        if let Some((field, game, receiver)) = &self.dialog {
            match receiver.try_recv() {
                Ok(path) => {
                    let path = path.map(|p| p.to_string_lossy().into_owned());
                    match (field, path, self.config.games.get_mut(*game)) {
                        (Field::LsfgDll, Some(p), _) => self.config.lsfg_dll = p,
                        (Field::Prefix, Some(p), Some(g)) => g.prefix = p,
                        (Field::Program, Some(p), Some(g)) => {
                            if p.to_lowercase().ends_with(".exe") {
                                g.runner = Runner::Proton;
                            }
                            g.program = p;
                        }
                        _ => {}
                    }
                    self.dialog = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.dialog = None,
                Err(_) => {}
            }
        }
        if !self.running.is_empty() || self.dialog.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn browse(&mut self, field: Field) {
        let (send, receive) = channel();
        std::thread::spawn(move || {
            let dialog = rfd::FileDialog::new();
            let _ = send.send(if matches!(field, Field::Prefix) { dialog.pick_folder() } else { dialog.pick_file() });
        });
        self.dialog = Some((field, self.game, receive));
    }

    fn games(&mut self, ui: &mut Ui) {
        egui::Panel::left("games").default_size(200.0).show(ui, |ui| {
            self.game_list(ui);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            if self.config.games.is_empty() {
                ui.label("Add a game to run it through a scaling mode.");
                return;
            }
            self.game = self.game.min(self.config.games.len() - 1);
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.game_details(ui));
        });
    }

    fn game_list(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui.button("+ Add game").clicked() {
                let names: Vec<_> = self.config.games.iter().map(|g| g.name.clone()).collect();
                self.config.games.push(Game { name: unique_name("New game", &names), ..Default::default() });
                self.game = self.config.games.len() - 1;
                self.game_filter.clear();
            }
            let idle = self.steam_loading.is_none();
            if ui.add_enabled(idle, egui::Button::new("Refresh")).on_hover_text("Look for Steam games again").clicked() {
                self.steam_loading = Some(find_steam(ui.ctx()));
            }
        });
        ui.add_space(4.0);
        ui.add(TextEdit::singleline(&mut self.game_filter).hint_text("Search").desired_width(f32::INFINITY));
        ui.add_space(4.0);
        let filter = self.game_filter.to_lowercase();
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for (title, from_steam) in [("My games", false), ("Steam", true)] {
                let games = self.config.games.iter().enumerate();
                let mut shown: Vec<_> = games
                    .filter(|(_, g)| (g.runner == Runner::Steam) == from_steam)
                    .filter(|(_, g)| g.name.to_lowercase().contains(&filter))
                    .collect();
                if from_steam {
                    shown.sort_by_key(|(_, g)| g.name.to_lowercase());
                }
                let searching = from_steam && self.steam_loading.is_some();
                if shown.is_empty() && !searching {
                    continue;
                }
                ui.label(RichText::new(title).weak());
                if searching {
                    ui.spinner();
                }
                ui.with_layout(egui::Layout::top_down_justified(egui::Align::Min), |ui| {
                    for (i, game) in shown {
                        let name = if game.name.trim().is_empty() { "(no name)" } else { game.name.trim() };
                        let missing = self.steam.as_ref().is_some_and(|s| from_steam && s.game(game.app_id).is_none());
                        let text = if missing { RichText::new(name).weak() } else { RichText::new(name) };
                        if ui.add(egui::Button::selectable(self.game == i, text).truncate()).clicked() {
                            self.game = i;
                            drop_focus(ui);
                        }
                    }
                });
                ui.add_space(8.0);
            }
        });
    }

    fn game_details(&mut self, ui: &mut Ui) {
        let others: Vec<_> = names_except(self.config.games.iter().map(|g| &g.name), self.game);
        let mut browse = None;
        let mut action = None;
        let modes: Vec<_> = self.config.modes.iter().map(|m| m.name.clone()).collect();
        let game = &mut self.config.games[self.game];
        let problem = if game.name.trim().is_empty() {
            Some("Enter a name")
        } else if others.contains(&game.name) {
            Some("Another game has the same name")
        } else if game.runner == Runner::Steam {
            match self.steam.as_ref().map(|s| (s, s.game(game.app_id))) {
                _ if self.steam_loading.is_some() => Some("Looking for Steam games…"),
                Some((steam, Some(app))) => {
                    (!steam.has_files(app)).then_some("Its files are missing. Update or verify it in Steam")
                }
                Some((_, None)) => Some("Not installed in Steam"),
                None => Some("Steam was not found, or its list of games could not be read"),
            }
        } else if game.program.is_empty() {
            Some("Choose the program to run")
        } else if !game.mode.is_empty() && !modes.contains(&game.mode) {
            Some("Choose a scaling mode")
        } else {
            None
        };
        let from_steam = game.runner == Runner::Steam;
        // Installed games would come right back.
        let known = self.steam.as_ref().is_some_and(|s| s.game(game.app_id).is_some());
        let removable = !from_steam || (!known && self.steam_loading.is_none());
        let running = self.running.iter().any(|(name, ..)| *name == game.name);

        ui.horizontal(|ui| {
            let button = egui::Button::new(RichText::new(if running { "Running" } else { "Play" }).size(18.0));
            let response = ui.add_enabled(problem.is_none() && !running, button.min_size([110.0, 34.0].into()));
            if response.clicked() {
                action = Some(Action::Play);
            }
            if let Some(problem) = problem {
                ui.label(RichText::new(problem).color(ui.visuals().warn_fg_color));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if removable {
                    ui.menu_button("Remove", |ui| {
                        if ui.button("Remove this game from the list").clicked() {
                            action = Some(Action::Remove);
                        }
                    });
                }
            });
        });
        ui.add_space(8.0);

        section(ui, "Game", |ui| {
            row(ui, "Name", |ui| text(ui, &mut game.name, ""));
            if from_steam {
                steam_rows(ui, game, self.steam.as_ref());
            } else {
                row(ui, "Type", |ui| {
                    ui.radio_value(&mut game.runner, Runner::Native, "Linux program");
                    ui.radio_value(&mut game.runner, Runner::Proton, "Windows program (Proton)");
                });
                row(ui, "Program", |ui| {
                    text(ui, &mut game.program, "Path or command");
                    if ui.button("Browse…").clicked() {
                        browse = Some(Field::Program);
                    }
                });
            }
            row(ui, "Arguments", |ui| text(ui, &mut game.args, ""));
            row(ui, "Environment", |ui| text(ui, &mut game.env, "NAME=value NAME2=value"));
            if game.runner == Runner::Proton {
                row(ui, "Proton", |ui| text(ui, &mut game.proton, "Path or name, e.g. GE-Proton (empty: default)"));
                row(ui, "Prefix", |ui| {
                    text(ui, &mut game.prefix, "Empty: umu's default");
                    if ui.button("Browse…").clicked() {
                        browse = Some(Field::Prefix);
                    }
                });
            }
        });
        if game.runner == Runner::Proton && launch::find_in_path("umu-run").is_none() {
            warn(ui, "Windows programs need umu-launcher, which is not installed.");
        }
        if from_steam {
            if !steam::is_running() {
                warn(ui, "Steam is not running. Most games need it, so start it first.");
            }
            ui.add_space(4.0);
            ui.label("Play starts the game without Steam's cloud saves and overlay. To keep them, set these launch options in Steam and start the game there. It will use the settings on this page.");
            ui.horizontal(|ui| {
                let options = steam_launch_options();
                ui.code(&options);
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(options);
                }
            });
        }

        section(ui, "Display", |ui| {
            row(ui, "Scaling mode", |ui| {
                let shown = if game.mode.is_empty() { "First in the list" } else { game.mode.as_str() }.to_owned();
                ComboBox::from_id_salt("mode").width(220.0).selected_text(shown).show_ui(ui, |ui| {
                    ui.selectable_value(&mut game.mode, String::new(), "First in the list");
                    for mode in &modes {
                        ui.selectable_value(&mut game.mode, mode.clone(), mode);
                    }
                });
            });
            row(ui, "Game resolution", |ui| {
                ui.add(DragValue::new(&mut game.screen.0).range(160..=16384));
                ui.label("×");
                ui.add(DragValue::new(&mut game.screen.1).range(120..=16384));
                ui.menu_button("Common sizes", |ui| {
                    for (w, h) in [(640, 480), (800, 600), (1280, 720), (1280, 800), (1600, 900), (1920, 1080), (2560, 1440)] {
                        if ui.button(format!("{w} × {h}")).clicked() {
                            game.screen = (w, h);
                        }
                    }
                });
            });
            row(ui, "Window", |ui| {
                ui.checkbox(&mut game.fullscreen, "Start in fullscreen (Ctrl+Alt+F switches)");
            });
            row(ui, "Frame rate", |ui| {
                ui.checkbox(&mut game.sixty_fps, "This is a 60 FPS game").on_hover_text(
                    "The game always runs at 60 Hz, whatever the monitor and the multiplier. If 60 times the multiplier is more than the refresh rate, some of its frames are not shown.",
                );
            });
        });
        frame_gen_section(ui, &mut game.frame_gen, &self.generators);

        let name = game.name.clone();
        match action {
            Some(Action::Play) => self.launch(&name),
            Some(Action::Remove) => {
                self.config.games.remove(self.game);
            }
            None => {}
        }
        if let Some(field) = browse {
            self.browse(field);
        }
    }

    fn modes(&mut self, ui: &mut Ui) {
        egui::Panel::left("modes").default_size(200.0).show(ui, |ui| {
            let names: Vec<_> = self.config.modes.iter().map(|m| m.name.clone()).collect();
            ui.add_space(4.0);
            let mut new = None;
            ui.menu_button("+ Add mode", |ui| {
                if ui.button("Empty").clicked() {
                    new = Some(Mode::new("New mode", vec![]));
                }
                ui.separator();
                for preset in config::presets() {
                    if ui.button(&preset.mode.name).on_hover_text(preset.description).clicked() {
                        new = Some(preset.mode);
                    }
                }
            });
            if let Some(mode) = new {
                self.config.modes.push(Mode { name: unique_name(&mode.name, &names), ..mode });
                self.mode = self.config.modes.len() - 1;
                drop_focus(ui);
            }
            ui.add_space(4.0);
            list(ui, &names, &mut self.mode);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            if self.config.modes.is_empty() {
                ui.label("Games need a scaling mode. Add one to begin.");
                return;
            }
            self.mode = self.mode.min(self.config.modes.len() - 1);
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.mode_details(ui));
        });
    }

    fn mode_details(&mut self, ui: &mut Ui) {
        let others = names_except(self.config.modes.iter().map(|m| &m.name), self.mode);
        let Self { config, effects, filter, mode: index, .. } = self;
        let mode = &mut config.modes[*index];
        let old_name = mode.name.clone();
        let mut action = None;
        ui.horizontal(|ui| {
            ui.label("Name");
            ui.add(TextEdit::singleline(&mut mode.name).desired_width(240.0));
            if mode.name.is_empty() {
                ui.label(RichText::new("Enter a name").color(ui.visuals().warn_fg_color));
            } else if others.contains(&mode.name) {
                ui.label(RichText::new("Another mode has the same name").color(ui.visuals().warn_fg_color));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.menu_button("Remove", |ui| {
                    if ui.button("Remove this scaling mode").clicked() {
                        action = Some(ModeAction::Remove);
                    }
                });
                if ui.button("Duplicate").clicked() {
                    action = Some(ModeAction::Duplicate);
                }
            });
        });
        ui.add_space(8.0);
        ui.strong("Effects, applied from top to bottom");

        let count = mode.effects.len();
        let mut change = None;
        for (i, options) in mode.effects.iter_mut().enumerate() {
            ui.push_id(i, |ui| {
                ui.group(|ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(format!("{}.", i + 1));
                        ui.strong(&options.name);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Remove").clicked() {
                                change = Some(Change::Remove(i));
                            }
                            if ui.add_enabled(i + 1 < count, egui::Button::new("⬇")).on_hover_text("Move down").clicked() {
                                change = Some(Change::Swap(i, i + 1));
                            }
                            if ui.add_enabled(i > 0, egui::Button::new("⬆")).on_hover_text("Move up").clicked() {
                                change = Some(Change::Swap(i, i - 1));
                            }
                        });
                    });
                    effect_options(ui, options, effects, true);
                });
            });
        }
        match change {
            Some(Change::Remove(i)) => drop(mode.effects.remove(i)),
            Some(Change::Swap(a, b)) => mode.effects.swap(a, b),
            None => {}
        }
        if let Some(name) = effect_picker(ui, "Add effect", effects, filter, false) {
            // Effects that pick their size freely usually are the ones meant to reach the window.
            mode.effects.push(EffectOptions::new(&name, Scaling::FIT));
        }

        ui.add_space(12.0);
        ui.strong("When the result is larger than the window");
        ui.radio_value(&mut mode.fit, true, "Fit: scale it down to the window");
        if mode.fit {
            ui.indent("downscaler", |ui| {
                ui.horizontal(|ui| {
                    ui.label("Downscaler");
                    ui.strong(&mode.downscaler.name);
                    if let Some(name) = effect_picker(ui, "Change", effects, filter, true) {
                        mode.downscaler = EffectOptions::new(&name, Scaling::Fill);
                    }
                    if mode.downscaler.name != config::DEFAULT_DOWNSCALER && ui.button("Use default").clicked() {
                        mode.downscaler = EffectOptions::new(config::DEFAULT_DOWNSCALER, Scaling::Fill);
                    }
                });
                effect_options(ui, &mut mode.downscaler, effects, false);
            });
        }
        ui.radio_value(&mut mode.fit, false, "Crop: show the middle at full size");

        // Games refer to modes by name.
        let new_name = mode.name.clone();
        if new_name != old_name {
            config.games.iter_mut().filter(|g| g.mode == old_name).for_each(|g| g.mode.clone_from(&new_name));
        }
        match action {
            Some(ModeAction::Remove) => drop(config.modes.remove(*index)),
            Some(ModeAction::Duplicate) => {
                let names: Vec<_> = config.modes.iter().map(|m| m.name.clone()).collect();
                let copy = Mode { name: unique_name(&new_name, &names), ..config.modes[*index].clone() };
                config.modes.insert(*index + 1, copy);
                *index += 1;
            }
            None => {}
        }
    }

    fn general(&mut self, ui: &mut Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            section(ui, "Frame generation", |ui| {
                row(ui, "Lossless.dll", |ui| {
                    text(ui, &mut self.config.lsfg_dll, "Empty: lsfg-vk finds it in your Steam library");
                    if ui.button("Browse…").clicked() {
                        self.browse(Field::LsfgDll);
                    }
                });
            });
            if self.generators.is_empty() {
                warn(ui, "None of lsfg-vk 2, MAKO Renderer and OpenFG is installed, so no frames will be generated.");
            }
            let broken: Vec<_> = self.effects.iter().filter_map(|(n, e)| Some((n, e.as_ref().err()?))).collect();
            ui.add_space(12.0);
            ui.strong("Effects");
            ui.label(format!("{} effects found. Add your own in", self.effects.len()));
            ui.code(config::config_dir().join("effects").display().to_string());
            ScrollArea::vertical().show(ui, |ui| {
                for (name, error) in broken {
                    warn(ui, &format!("{name}: {error}"));
                }
            });
        });
    }
}


enum Action {
    Play,
    Remove,
}

enum ModeAction {
    Remove,
    Duplicate,
}

enum Change {
    Remove(usize),
    Swap(usize, usize),
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.poll(ui.ctx());
        egui::Panel::top("tabs").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Games, "Games");
                ui.selectable_value(&mut self.tab, Tab::Modes, "Scaling modes");
                ui.selectable_value(&mut self.tab, Tab::General, "General");
            });
            ui.add_space(2.0);
        });
        if let Some(error) = self.error.clone() {
            egui::Panel::bottom("error").show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Dismiss").clicked() {
                        self.error = None;
                    }
                    ui.label(RichText::new(error).color(ui.visuals().error_fg_color));
                });
            });
        }
        match self.tab {
            Tab::Games => self.games(ui),
            Tab::Modes => self.modes(ui),
            Tab::General => self.general(ui),
        }
        // Not while dragging or typing, which would write the file for every step.
        let busy = ui.ctx().input(|i| i.pointer.any_down()) || ui.ctx().memory(|m| m.focused().is_some());
        if !busy {
            self.save();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save();
    }
}

fn list(ui: &mut Ui, names: &[String], selected: &mut usize) {
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        ui.with_layout(egui::Layout::top_down_justified(egui::Align::Min), |ui| {
            for (i, name) in names.iter().enumerate() {
                let shown = if name.trim().is_empty() { "(no name)" } else { name };
                if ui.selectable_label(*selected == i, shown).clicked() {
                    *selected = i;
                    drop_focus(ui);
                }
            }
        });
    });
}

/// To call when showing another entry: a focused text field would keep the text of the last one.
fn drop_focus(ui: &Ui) {
    ui.ctx().memory_mut(|m| m.focused().map(|id| m.surrender_focus(id)));
}

fn find_steam(ctx: &egui::Context) -> Receiver<SteamResult> {
    let (send, receive) = channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = send.send(steam::Library::find());
        ctx.request_repaint();
    });
    receive
}

fn steam_launch_options() -> String {
    let own = std::env::current_exe().and_then(|p| p.canonicalize()).unwrap_or_default();
    let in_path = launch::find_in_path("lvp").and_then(|p| p.canonicalize().ok()).is_some_and(|p| p == own);
    if in_path { "lvp run -- %command%".into() } else { format!("\"{}\" run -- %command%", own.display()) }
}

/// Steam-specific rows of a game's settings.
fn steam_rows(ui: &mut Ui, game: &mut Game, library: Option<&steam::Library>) {
    let Some(library) = library else { return };
    let proton = if game.proton.is_empty() { "As in Steam" } else { &game.proton }.to_owned();
    row(ui, "Proton", |ui| {
        ComboBox::from_id_salt("proton").width(300.0).selected_text(proton).show_ui(ui, |ui| {
            ui.selectable_value(&mut game.proton, String::new(), "As in Steam");
            for name in library.proton_versions() {
                ui.selectable_value(&mut game.proton, name.to_owned(), name);
            }
        });
    });
    let options = library.game(game.app_id).map(|a| a.options.as_slice()).unwrap_or_default();
    if options.len() > 1 {
        row(ui, "Start", |ui| {
            let label = |o: &steam::LaunchOption| format!("{} ({})", o.description, if o.windows { "Windows" } else { "Linux" });
            let chosen = options.iter().find(|o| o.id == game.launch_option).map_or("The usual version".into(), label);
            ComboBox::from_id_salt("option").width(300.0).selected_text(chosen).show_ui(ui, |ui| {
                ui.selectable_value(&mut game.launch_option, String::new(), "The usual version");
                for option in options {
                    ui.selectable_value(&mut game.launch_option, option.id.clone(), label(option));
                }
            });
        });
    }
}

fn effect_picker(ui: &mut Ui, label: &str, effects: &Effects, filter: &mut String, free_size: bool) -> Option<String> {
    let mut chosen = None;
    let config = egui::containers::menu::MenuConfig::new()
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
    egui::containers::menu::MenuButton::new(label).config(config).ui(ui, |ui| {
        ui.set_width(340.0);
        ui.add(TextEdit::singleline(filter).hint_text("Search").desired_width(f32::INFINITY)).request_focus();
        if effects.is_empty() {
            ui.label("Reading effects…");
        }
        let words: Vec<_> = filter.to_lowercase().split_whitespace().map(str::to_owned).collect();
        ScrollArea::vertical().max_height(380.0).auto_shrink([false, true]).show(ui, |ui| {
            let mut directory = None;
            for (name, info) in effects {
                let lower = name.to_lowercase();
                let usable = info.as_ref().is_ok_and(|i| i.free_size || !free_size);
                if !usable || !words.iter().all(|w| lower.contains(w)) {
                    continue;
                }
                let (dir, file) = name.rsplit_once('/').unwrap_or(("General", name));
                if directory != Some(dir) {
                    ui.add_space(4.0);
                    ui.label(RichText::new(dir).weak());
                    directory = Some(dir);
                }
                if ui.selectable_label(false, format!("   {file}")).clicked() {
                    chosen = Some(name.clone());
                    ui.close();
                }
            }
        });
    });
    if chosen.is_some() {
        filter.clear();
    }
    chosen
}

fn effect_options(ui: &mut Ui, options: &mut EffectOptions, effects: &Effects, sizes: bool) {
    let info = match effects.get(&options.name) {
        Some(Ok(info)) => info,
        Some(Err(e)) => return warn(ui, e),
        None if effects.is_empty() => return,
        None => return warn(ui, "This effect was not found."),
    };
    if sizes {
        if info.free_size {
            scaling(ui, &mut options.scaling);
        } else {
            ui.label(RichText::new("The effect sets its own output size").weak());
        }
    }
    if info.params.is_empty() {
        return;
    }
    let mut params = |ui: &mut Ui| {
        Grid::new("params").num_columns(3).show(ui, |ui| {
            for p in &info.params {
                // RetroArch shaders use parameters that cannot be changed as headings.
                if p.min == p.max {
                    ui.label(&p.label);
                    ui.end_row();
                    continue;
                }
                let mut value = options.params.get(&p.name).copied().unwrap_or(p.default);
                ui.label(&p.label);
                let step = if p.is_int { p.step.max(1.0) } else { p.step };
                if ui.add(Slider::new(&mut value, p.min..=p.max).step_by(step.into())).changed() {
                    options.params.insert(p.name.clone(), value);
                }
                let changed = options.params.contains_key(&p.name);
                if ui.add_enabled(changed, egui::Button::new("Reset")).clicked() {
                    options.params.remove(&p.name);
                }
                ui.end_row();
            }
        });
    };
    if info.params.len() <= 4 {
        params(ui);
    } else {
        ui.collapsing(format!("{} parameters", info.params.len()), params);
    }
}

fn scaling(ui: &mut Ui, scaling: &mut Scaling) {
    ui.horizontal(|ui| {
        ui.label("Scale");
        const KINDS: [(&str, Scaling); 4] = [
            ("Factor", Scaling::Factor { x: 2.0, y: 2.0 }),
            ("Fit", Scaling::FIT),
            ("Absolute", Scaling::Absolute { width: 1920, height: 1080 }),
            ("Fill", Scaling::Fill),
        ];
        const HELP: [&str; 4] = [
            "Multiply the size of the input",
            "Relative to the largest size that fits the window with the aspect ratio kept",
            "Exact size in pixels",
            "Stretch to the whole window",
        ];
        let same = |a: &Scaling, b: &Scaling| std::mem::discriminant(a) == std::mem::discriminant(b);
        let current = KINDS.iter().position(|(_, k)| same(k, scaling)).unwrap_or_default();
        ComboBox::from_id_salt("scaling").selected_text(KINDS[current].0).show_ui(ui, |ui| {
            for (i, (name, kind)) in KINDS.iter().enumerate() {
                if ui.selectable_label(i == current, *name).on_hover_text(HELP[i]).clicked() && i != current {
                    *scaling = *kind;
                }
            }
        });
        match scaling {
            Scaling::Factor { x, y } | Scaling::Fit { x, y } => {
                let id = ui.scope_id().with("linked");
                let mut linked = ui.data_mut(|d| *d.get_temp_mut_or(id, x == y));
                let drag = |v| DragValue::new(v).speed(0.01).range(0.05..=16.0).max_decimals(3).suffix("×");
                if linked {
                    if ui.add(drag(x)).changed() {
                        *y = *x;
                    }
                } else {
                    ui.add(drag(x)).on_hover_text("Horizontal");
                    ui.add(drag(y)).on_hover_text("Vertical");
                }
                if ui.checkbox(&mut linked, "Keep aspect ratio").changed() && linked {
                    *y = *x;
                }
                ui.data_mut(|d| d.insert_temp(id, linked));
            }
            Scaling::Absolute { width, height } => {
                ui.add(DragValue::new(width).range(1..=16384));
                ui.label("×");
                ui.add(DragValue::new(height).range(1..=16384));
            }
            Scaling::Fill => {}
        }
    });
}

fn frame_gen_section(ui: &mut Ui, frame_gen: &mut FrameGen, available: &[Generator]) {
    section(ui, "Frame generation", |ui| {
        row(ui, "", |ui| {
            ui.checkbox(&mut frame_gen.enabled, "Run below the refresh rate and generate the frames in between");
        });
        if frame_gen.enabled {
            row(ui, "Generator", |ui| {
                ComboBox::from_id_salt("generator").selected_text(frame_gen.generator.name()).show_ui(ui, |ui| {
                    for generator in Generator::ALL {
                        ui.selectable_value(&mut frame_gen.generator, generator, generator.name());
                    }
                });
            });
            row(ui, "Multiplier", |ui| {
                let range = 2..=frame_gen.generator.max_multiplier();
                ui.add(Slider::new(&mut frame_gen.multiplier, range).suffix("x")).on_hover_text(
                    "The game runs at the refresh rate divided by this. More means more delay and more visible errors.",
                );
            });
            if frame_gen.generator.has_flow_scale() {
                row(ui, "Flow scale", |ui| {
                    ui.add(Slider::new(&mut frame_gen.flow_scale, 0.25..=1.0).step_by(0.05))
                        .on_hover_text("Resolution of the motion estimation. Lower is faster.");
                });
            }
            row(ui, "", |ui| {
                ui.checkbox(&mut frame_gen.performance_mode, "Performance mode");
            });
        }
    });
    if frame_gen.enabled && !available.contains(&frame_gen.generator) {
        warn(ui, launch::missing(frame_gen.generator));
    }
}

fn section(ui: &mut Ui, title: &str, contents: impl FnOnce(&mut Ui)) {
    ui.add_space(8.0);
    ui.strong(title);
    ui.add_space(2.0);
    Grid::new(title).num_columns(2).min_col_width(120.0).spacing([16.0, 8.0]).show(ui, contents);
}

fn row(ui: &mut Ui, label: &str, contents: impl FnOnce(&mut Ui)) {
    ui.label(label);
    ui.horizontal(contents);
    ui.end_row();
}

fn text(ui: &mut Ui, value: &mut String, hint: &str) {
    ui.add(TextEdit::singleline(value).hint_text(hint).desired_width(360.0));
}

fn warn(ui: &mut Ui, message: &str) {
    let color: Color32 = ui.visuals().warn_fg_color;
    ui.label(RichText::new(message).color(color));
}

fn names_except<'a>(names: impl Iterator<Item = &'a String>, index: usize) -> Vec<String> {
    names.enumerate().filter(|(i, _)| *i != index).map(|(_, n)| n.clone()).collect()
}

fn last_lines(text: &str) -> String {
    let lines: Vec<_> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(6)..].join("\n")
}
