//! Finds installed Steam games and starts them the way Steam does: with the same Proton version,
//! prefix and container.
//!
//! Everything comes from files Steam keeps on disk, which are only read.

use crate::config::{Config, Game, Runner};
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The app whose metadata lists Valve's own compatibility tools.
const STEAM_PLAY: u32 = 891390;
/// Anti-cheat support files: the variable Proton looks at, and the app that contains them.
const RUNTIMES: [(&str, u32); 2] = [("PROTON_EAC_RUNTIME", 1826330), ("PROTON_BATTLEYE_RUNTIME", 1161040)];

/// One way to start a game, as defined by its developer.
#[derive(Clone, Debug, PartialEq)]
pub struct LaunchOption {
    pub id: String,
    pub description: String,
    pub windows: bool,
    executable: String,
    arguments: String,
    working_dir: String,
    kind: String,
}

#[derive(Clone, Debug)]
pub struct App {
    pub id: u32,
    pub name: String,
    pub options: Vec<LaunchOption>,
    /// The library folder that contains the game.
    library: PathBuf,
    dir: PathBuf,
}

/// A Proton version or runtime.
#[derive(Clone, Debug)]
struct Tool {
    dir: PathBuf,
    windows: bool,
}

pub struct Library {
    root: PathBuf,
    folders: Vec<PathBuf>,
    pub games: Vec<App>,
    /// Install directories of everything, including tools.
    installed: BTreeMap<u32, PathBuf>,
    tools: BTreeMap<String, Tool>,
    /// The tool chosen in Steam per game; 0 is the default for all others.
    chosen: BTreeMap<u32, String>,
}

/// What to run for a game.
pub struct Launch {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub dir: PathBuf,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").unwrap_or_default().into()
}

/// Whether the Steam client runs. Most games need it.
pub fn is_running() -> bool {
    let pid = std::fs::read_to_string(home().join(".steam/steam.pid")).unwrap_or_default();
    let name = std::fs::read_to_string(format!("/proc/{}/comm", pid.trim())).unwrap_or_default();
    name.starts_with("steam")
}

impl Library {
    /// Reads the libraries of the installed Steam. `None` if there is no Steam.
    pub fn find() -> Result<Option<Self>> {
        let candidates =
            [".steam/steam", ".local/share/Steam", ".var/app/com.valvesoftware.Steam/.local/share/Steam"];
        let root = candidates.iter().filter_map(|c| home().join(c).canonicalize().ok());
        root.into_iter().find(|r| r.join("steamapps").is_dir()).map(Self::read).transpose()
    }

    fn read(root: PathBuf) -> Result<Self> {
        let mut folders = vec![root.clone()];
        if let Ok(list) = read_vdf(&root.join("steamapps/libraryfolders.vdf")) {
            for (_, folder) in list.get("libraryfolders").entries() {
                let path = PathBuf::from(folder.get("path").text());
                // Drives may be unplugged.
                if path.join("steamapps").is_dir() && !folders.contains(&path) {
                    folders.push(path);
                }
            }
        }

        let mut manifests = Vec::new();
        for folder in &folders {
            let Ok(files) = std::fs::read_dir(folder.join("steamapps")) else { continue };
            for path in files.filter_map(|f| Some(f.ok()?.path())) {
                let file = path.file_name().unwrap_or_default().to_string_lossy();
                if !(file.starts_with("appmanifest_") && file.ends_with(".acf")) {
                    continue;
                }
                let Ok(manifest) = read_vdf(&path) else { continue };
                let state = manifest.get("AppState");
                let dir = folder.join("steamapps/common").join(state.get("installdir").text());
                if let Ok(id) = state.get("appid").text().parse::<u32>()
                    && !state.get("installdir").text().is_empty()
                    && dir.is_dir()
                {
                    let branch = state.get("UserConfig").get("BetaKey").text().to_owned();
                    manifests.push((id, state.get("name").text().trim().to_owned(), dir, folder.clone(), branch));
                }
            }
        }
        let installed: BTreeMap<_, _> = manifests.iter().map(|m| (m.0, m.2.clone())).collect();

        let info = read_app_info(&root.join("appcache"), |id| id == STEAM_PLAY || installed.contains_key(&id))
            .context("reading Steam's appinfo.vdf")?;

        let mut tools = custom_tools(&root);
        if let Some(play) = info.get(&STEAM_PLAY) {
            for (name, tool) in play.get("extended").get("compat_tools").entries() {
                if let Some(dir) = tool.get("appid").text().parse().ok().and_then(|id| installed.get(&id)) {
                    let windows = tool.get("from_oslist").text() == "windows";
                    tools.insert(name.clone(), Tool { dir: dir.clone(), windows });
                }
            }
        }
        let mut chosen = BTreeMap::new();
        if let Ok(config) = read_vdf(&root.join("config/config.vdf")) {
            let steam = config.get("InstallConfigStore").get("Software").get("Valve").get("Steam");
            for (id, tool) in steam.get("CompatToolMapping").entries() {
                let name = tool.get("name").text();
                if let (Ok(id), false) = (id.parse(), name.is_empty()) {
                    chosen.insert(id, name.to_owned());
                }
            }
        }

        let mut games = Vec::new();
        for (id, name, dir, library, branch) in manifests {
            let Some(info) = info.get(&id) else { continue };
            let kind = info.get("common").get("type").text().to_lowercase();
            if !matches!(kind.as_str(), "game" | "demo" | "beta" | "mod") {
                continue;
            }
            let options = launch_options(info.get("config").get("launch"), &branch);
            games.push(App { id, name, options, library, dir });
        }
        games.sort_by_key(|g| g.name.to_lowercase());
        games.dedup_by_key(|g| g.id);
        Ok(Self { root, folders, games, installed, tools, chosen })
    }

    pub fn game(&self, id: u32) -> Option<&App> {
        self.games.iter().find(|g| g.id == id)
    }

    /// Whether any of the game's programs exist. Steam also lists games it has yet to download.
    pub fn has_files(&self, app: &App) -> bool {
        app.options.iter().any(|o| self.executable(app, o).is_some())
    }

    /// Names of the installed Proton versions.
    pub fn proton_versions(&self) -> impl Iterator<Item = &str> {
        self.tools.iter().filter(|(_, t)| t.windows).map(|(name, _)| name.as_str())
    }

    /// Adds the games that `config` does not know yet, with default settings.
    pub fn add_games(&self, config: &mut Config) {
        for app in &self.games {
            if config.games.iter().any(|g| g.runner == Runner::Steam && g.app_id == app.id) {
                continue;
            }
            let taken: Vec<_> = config.games.iter().map(|g| g.name.clone()).collect();
            let name = if app.name.is_empty() { format!("Steam game {}", app.id) } else { app.name.clone() };
            let name = crate::config::unique_name(&name, &taken);
            config.games.push(Game { name, runner: Runner::Steam, app_id: app.id, ..Default::default() });
        }
    }

    /// The tool Steam would use for a game, or else the one that last ran it, or else any Proton.
    fn tool(&self, app: &App, wanted: &str) -> Result<Option<&Tool>> {
        if !wanted.is_empty() {
            return match self.tools.get(wanted) {
                Some(tool) => Ok(Some(tool)),
                None => bail!("the compatibility tool `{wanted}` is not installed"),
            };
        }
        if let Some(name) = self.chosen.get(&app.id) {
            return match self.tools.get(name) {
                Some(tool) => Ok(Some(tool)),
                None => bail!("Steam uses `{name}` for this game, which was not found"),
            };
        }
        if app.options.iter().any(|o| !o.windows && self.executable(app, o).is_some()) {
            return Ok(None);
        }
        let last = std::fs::read_to_string(self.compat_data(app).join("config_info")).unwrap_or_default();
        let last = last.lines().find_map(|l| self.tools.values().find(|t| t.windows && Path::new(l).starts_with(&t.dir)));
        let newest = || self.tools.iter().filter(|(_, t)| t.windows).max_by_key(|(name, _)| {
            (name.as_str() == "proton_experimental", name.starts_with("proton_"), name.as_str())
        });
        let tool = last
            .or_else(|| self.tools.get(self.chosen.get(&0)?).filter(|t| t.windows))
            .or_else(|| Some(newest()?.1));
        tool.map(Some).context("no Proton version is installed; install one in Steam")
    }

    fn compat_data(&self, app: &App) -> PathBuf {
        app.library.join("steamapps/compatdata").join(app.id.to_string())
    }

    fn executable(&self, app: &App, option: &LaunchOption) -> Option<PathBuf> {
        find_file(&app.dir, &option.executable)
    }

    /// Prepares starting a game with the settings of `game`.
    pub fn launch(&self, game: &Game) -> Result<Launch> {
        let app = self.game(game.app_id).with_context(|| format!("`{}` is not installed in Steam", game.name))?;
        if !self.has_files(app) {
            bail!("the files of `{}` are missing; update or verify it in Steam", game.name);
        }
        let tool = self.tool(app, &game.proton)?;
        let windows = tool.is_some_and(|t| t.windows);
        let mut options = app.options.iter().filter(|o| o.windows == windows);
        let option = if game.launch_option.is_empty() {
            let usual = |o: &&LaunchOption| matches!(o.kind.as_str(), "" | "default" | "none");
            options.clone().find(usual).or_else(|| options.next())
        } else {
            options.find(|o| o.id == game.launch_option)
        };
        let option = option.context("Steam does not say how to start this game with the chosen Proton version")?;
        let executable = self
            .executable(app, option)
            .with_context(|| format!("`{}` was not found in {}", option.executable, app.dir.display()))?;

        let mut argv = Vec::new();
        let mut tool_dirs = Vec::new();
        // Without a tool Steam runs Linux games in its oldest runtime.
        let scout = self.installed.get(&1070560).map(|dir| Tool { dir: dir.clone(), windows: false });
        if let Some(tool) = tool.or(scout.as_ref()) {
            self.wrap(&tool.dir, &mut argv, &mut tool_dirs, 0)?;
        }
        argv.push(path_text(&executable));
        argv.extend(crate::launch::split(&option.arguments, false).context("in the game's own arguments")?);

        let steamapps: Vec<_> = self.folders.iter().map(|f| path_text(&f.join("steamapps"))).collect();
        let id = app.id.to_string();
        let mut env = vec![
            ("SteamAppId", id.clone()),
            ("SteamGameId", id.clone()),
            ("STEAM_COMPAT_APP_ID", id.clone()),
            ("STEAM_COMPAT_CLIENT_INSTALL_PATH", path_text(&self.root)),
            ("STEAM_COMPAT_INSTALL_PATH", path_text(&app.dir)),
            ("STEAM_COMPAT_LIBRARY_PATHS", steamapps.join(":")),
            ("STEAM_COMPAT_TOOL_PATHS", tool_dirs.join(":")),
            ("STEAM_COMPAT_SHADER_PATH", path_text(&app.library.join("steamapps/shadercache").join(&id))),
        ];
        if windows {
            let data = self.compat_data(app);
            // Proton creates the prefix, but expects its parent to exist.
            std::fs::create_dir_all(&data).with_context(|| format!("creating {}", data.display()))?;
            env.push(("STEAM_COMPAT_DATA_PATH", path_text(&data)));
            env.push(("STEAM_COMPAT_PROTON", "1".into()));
            for (name, app) in RUNTIMES {
                env.extend(self.installed.get(&app).map(|dir| (name, path_text(dir))));
            }
        }
        // Steam changes to the game's directory unless told otherwise.
        let dir = match option.working_dir.is_empty() {
            true => app.dir.clone(),
            false => find_file(&app.dir, &option.working_dir).unwrap_or_else(|| app.dir.clone()),
        };
        Ok(Launch { argv, env: env.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(), dir })
    }

    /// Prepends the command of a tool, and that of the runtime it needs, which goes outside.
    fn wrap(&self, dir: &Path, argv: &mut Vec<String>, dirs: &mut Vec<String>, depth: u32) -> Result<()> {
        if depth > 4 {
            bail!("the compatibility tools need each other");
        }
        let manifest = read_vdf(&dir.join("toolmanifest.vdf"))?;
        let manifest = manifest.get("manifest");
        let command = manifest.get("commandline").text().replace("%verb%", "waitforexitandrun");
        let mut words = command.split_whitespace().map(str::to_owned);
        let program = words.next().with_context(|| format!("{} has no command", dir.display()))?;
        let mut command = vec![path_text(&dir.join(program.trim_start_matches('/')))];
        command.extend(words);
        argv.splice(0..0, command);
        dirs.push(path_text(dir));
        if let Ok(required) = manifest.get("require_tool_appid").text().parse::<u32>() {
            let runtime = self.installed.get(&required).with_context(|| {
                format!("{} needs a Steam Linux Runtime that is not installed (app {required})", dir.display())
            })?;
            // Every runtime goes in front of what it contains.
            self.wrap(runtime, argv, dirs, depth + 1)?;
        }
        Ok(())
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Finds a file named by a Windows program: with either slash and in any case.
fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let mut path = dir.to_path_buf();
    for part in name.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".") {
        if part == ".." {
            return None;
        }
        let exact = path.join(part);
        path = if exact.exists() {
            exact
        } else {
            let entries = std::fs::read_dir(&path).ok()?;
            entries.filter_map(|e| e.ok()).find(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(part))?.path()
        };
    }
    Some(path)
}

fn launch_options(launch: &Vdf, branch: &str) -> Vec<LaunchOption> {
    let all: Vec<_> = launch
        .entries()
        .iter()
        .filter(|(_, o)| {
            let systems = o.get("config").get("oslist").text();
            let executable = o.get("executable").text();
            (systems.is_empty() || systems.contains("windows") || systems.contains("linux"))
                && !executable.is_empty()
                && !executable.contains("://")
        })
        .map(|(id, o)| {
            let executable = o.get("executable").text().to_owned();
            let option = LaunchOption {
                id: id.clone(),
                description: match o.get("description").text() {
                    "" => executable.clone(),
                    d => d.to_owned(),
                },
                windows: !o.get("config").get("oslist").text().contains("linux"),
                executable,
                arguments: o.get("arguments").text().to_owned(),
                working_dir: o.get("workingdir").text().to_owned(),
                kind: o.get("type").text().to_lowercase(),
            };
            (o.get("config").get("BetaKey").text(), option)
        })
        .collect();
    let usable = |(beta, _): &&(&str, LaunchOption)| {
        beta.is_empty() || beta.split([' ', ',']).any(|b| !b.is_empty() && b == branch)
    };
    let public: Vec<_> = all.iter().filter(usable).map(|(_, o)| o.clone()).collect();
    // Some games only have entries for test versions, which start the public one just as well.
    if public.is_empty() { all.into_iter().map(|(_, o)| o).collect() } else { public }
}

/// Tools installed by the user or the distribution, by internal name.
fn custom_tools(root: &Path) -> BTreeMap<String, Tool> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/steam/compatibilitytools.d"),
        PathBuf::from("/usr/local/share/steam/compatibilitytools.d"),
    ];
    dirs.extend(std::env::var_os("STEAM_EXTRA_COMPAT_TOOLS_PATHS").iter().flat_map(std::env::split_paths));
    dirs.push(root.join("compatibilitytools.d"));
    let mut tools = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for path in entries.filter_map(|e| Some(e.ok()?.path())) {
            let file = if path.is_dir() { path.join("compatibilitytool.vdf") } else { path };
            let (Ok(list), Some(base)) = (read_vdf(&file), file.parent()) else { continue };
            for (name, tool) in list.get("compatibilitytools").get("compat_tools").entries() {
                let dir = match tool.get("install_path").text() {
                    "" | "." => base.to_owned(),
                    path => base.join(path),
                };
                if dir.join("toolmanifest.vdf").is_file() {
                    tools.insert(name.clone(), Tool { dir, windows: tool.get("from_oslist").text() == "windows" });
                }
            }
        }
    }
    tools
}

/// Valve's nested key-value format. Lookups of missing keys give an empty value.
#[derive(Clone, Debug, PartialEq)]
enum Vdf {
    Text(String),
    Map(Vec<(String, Vdf)>),
}

static MISSING: Vdf = Vdf::Map(Vec::new());

impl Vdf {
    fn entries(&self) -> &[(String, Vdf)] {
        match self {
            Vdf::Map(entries) => entries,
            Vdf::Text(_) => &[],
        }
    }

    fn get(&self, key: &str) -> &Vdf {
        self.entries().iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map_or(&MISSING, |(_, v)| v)
    }

    fn text(&self) -> &str {
        match self {
            Vdf::Text(text) => text,
            Vdf::Map(_) => "",
        }
    }
}

fn read_vdf(path: &Path) -> Result<Vdf> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    parse_text(&String::from_utf8_lossy(&bytes)).with_context(|| format!("reading {}", path.display()))
}

#[derive(PartialEq)]
enum Token {
    Open,
    Close,
    Text(String),
}

fn parse_text(text: &str) -> Result<Vdf> {
    let mut chars = text.chars().peekable();
    let mut next = move || -> Result<Option<Token>> {
        loop {
            let Some(c) = chars.next() else { return Ok(None) };
            match c {
                '{' => return Ok(Some(Token::Open)),
                '}' => return Ok(Some(Token::Close)),
                '/' if chars.peek() == Some(&'/') => while chars.next().is_some_and(|c| c != '\n') {},
                '"' => {
                    let mut s = String::new();
                    loop {
                        match chars.next().context("a quote is not closed")? {
                            '"' => return Ok(Some(Token::Text(s))),
                            '\\' => match chars.next().context("a quote is not closed")? {
                                'n' => s.push('\n'),
                                't' => s.push('\t'),
                                c => s.push(c),
                            },
                            c => s.push(c),
                        }
                    }
                }
                c if c.is_whitespace() => {}
                c => {
                    let mut s = String::from(c);
                    while let Some(c) = chars.next_if(|c| !c.is_whitespace() && !matches!(c, '{' | '}' | '"')) {
                        s.push(c);
                    }
                    return Ok(Some(Token::Text(s)));
                }
            }
        }
    };
    // Maps that are still open, each with the key it belongs to.
    let mut open = vec![(String::new(), Vec::new())];
    while let Some(token) = next()? {
        match token {
            Token::Text(key) => match next()?.context("the file is cut off")? {
                Token::Text(value) => open.last_mut().unwrap().1.push((key, Vdf::Text(value))),
                Token::Open => open.push((key, Vec::new())),
                Token::Close => bail!("`{key}` has no value"),
            },
            Token::Close if open.len() > 1 => {
                let (key, map) = open.pop().unwrap();
                open.last_mut().unwrap().1.push((key, Vdf::Map(map)));
            }
            _ => bail!("unexpected bracket"),
        }
    }
    if open.len() != 1 {
        bail!("the file is cut off");
    }
    Ok(Vdf::Map(open.pop().unwrap().1))
}

/// Reads little-endian values and fails at the end of the data.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).context("the file is cut off")?;
        self.0 = tail;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn string(&mut self) -> Result<String> {
        let end = self.0.iter().position(|&b| b == 0).context("the file is cut off")?;
        let text = String::from_utf8_lossy(self.take(end)?).into_owned();
        self.take(1)?;
        Ok(text)
    }

    /// `keys` is the table of key names, which older files lack.
    fn map(&mut self, keys: Option<&[String]>, depth: u32) -> Result<Vdf> {
        if depth > 64 {
            bail!("nested too deeply");
        }
        let mut map = Vec::new();
        loop {
            let kind = self.take(1)?[0];
            if kind == 8 {
                return Ok(Vdf::Map(map));
            }
            let key = match keys {
                Some(keys) => keys.get(self.u32()? as usize).context("unknown key")?.clone(),
                None => self.string()?,
            };
            let value = match kind {
                0 => self.map(keys, depth + 1)?,
                1 => Vdf::Text(self.string()?),
                2 => Vdf::Text((self.u32()? as i32).to_string()),
                3 => Vdf::Text(f32::from_bits(self.u32()?).to_string()),
                4 | 6 => Vdf::Text(self.u32()?.to_string()),
                7 => Vdf::Text(self.u64()?.to_string()),
                10 => Vdf::Text((self.u64()? as i64).to_string()),
                _ => bail!("unknown value type {kind}"),
            };
            map.push((key, value));
        }
    }
}

/// Reads the `wanted` apps from `appinfo.vdf`, or from the many files that replaced it in
/// December 2026.
fn read_app_info(cache: &Path, wanted: impl Fn(u32) -> bool) -> Result<BTreeMap<u32, Vdf>> {
    let single = cache.join("appinfo.vdf");
    let split = cache.join("appinfo");
    if single.exists() || !split.is_dir() {
        return app_info(&std::fs::read(single)?, wanted);
    }
    let mut apps = BTreeMap::new();
    let mut readable = false;
    let mut problem = None;
    for path in std::fs::read_dir(&split)?.filter_map(|f| Some(f.ok()?.path())) {
        if path.extension().is_none_or(|e| e != "vdf") {
            continue;
        }
        // Steam may be writing one of them right now, which should not hide the others.
        match std::fs::read(&path).map_err(Into::into).and_then(|file| split_app_info(&file, &wanted)) {
            Ok(some) => {
                readable = true;
                apps.extend(some);
            }
            Err(e) => {
                log::warn!("skipping {}: {e:#}", path.display());
                problem = Some(e);
            }
        }
    }
    match problem {
        Some(e) if !readable => Err(e),
        None if !readable => bail!("{} is empty", split.display()),
        _ => Ok(apps),
    }
}

/// Reads one of the files in `appinfo/`: a header, an index, the names of keys, and the data.
fn split_app_info(file: &[u8], wanted: impl Fn(u32) -> bool) -> Result<BTreeMap<u32, Vdf>> {
    let mut r = Reader(file);
    let version = r.u32()?;
    if version != 0x0756_442a {
        bail!("this version of the file is not supported ({version:#x})");
    }
    // The universe, the number of this file and that of all files.
    r.take(12)?;
    let count = r.u32()? as usize;
    let index_size = r.u32()? as usize;
    let key_count = r.u32()?;
    let keys_size = r.u32()? as usize;
    let data_size = r.u32()? as usize;
    r.take(8)?;
    let index = r.take(index_size)?;
    let mut keys = Reader(r.take(keys_size)?);
    let keys = (0..key_count).map(|_| keys.string()).collect::<Result<Vec<_>>>()?;
    let data = r.take(data_size)?;

    let mut apps = BTreeMap::new();
    if count == 0 {
        return Ok(apps);
    }
    let entry_size = index_size / count;
    if entry_size < 12 {
        bail!("the index is damaged");
    }
    for entry in index.chunks_exact(entry_size) {
        let mut entry = Reader(entry);
        let (id, offset, size) = (entry.u32()?, entry.u32()? as usize, entry.u32()? as usize);
        if !wanted(id) {
            continue;
        }
        let read = || {
            let mut app = Reader(data.get(offset..).context("the file is cut off")?);
            let mut app = Reader(app.take(size)?);
            // A checksum.
            app.take(20)?;
            app.map(Some(&keys), 0)
        };
        match read() {
            Ok(info) => drop(apps.insert(id, info.get("appinfo").clone())),
            Err(e) => log::warn!("skipping Steam app {id}: {e:#}"),
        }
    }
    Ok(apps)
}

/// Reads the `wanted` apps from `appinfo.vdf`.
fn app_info(file: &[u8], wanted: impl Fn(u32) -> bool) -> Result<BTreeMap<u32, Vdf>> {
    let mut r = Reader(file);
    let version = r.u32()?;
    r.u32()?;
    // Bytes of metadata in front of each app's data.
    let (header, keys) = match version {
        0x0756_4427 => (40, None),
        0x0756_4428 => (60, None),
        0x0756_4429 => {
            let offset = r.u64()? as usize;
            let mut table = Reader(file.get(offset..).context("the file is cut off")?);
            let count = table.u32()?;
            (60, Some((0..count).map(|_| table.string()).collect::<Result<Vec<_>>>()?))
        }
        _ => bail!("this version of the file is not supported ({version:#x})"),
    };
    let mut apps = BTreeMap::new();
    loop {
        let id = r.u32()?;
        if id == 0 {
            return Ok(apps);
        }
        let size = r.u32()? as usize;
        let mut app = Reader(r.take(size)?);
        if wanted(id) {
            app.take(header)?;
            // One unreadable app should not hide all others.
            match app.map(keys.as_deref(), 0) {
                Ok(info) => drop(apps.insert(id, info.get("appinfo").clone())),
                Err(e) => log::warn!("skipping Steam app {id}: {e:#}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn binary(value: &Vdf, keys: &mut Vec<String>, out: &mut Vec<u8>) {
        for (key, value) in value.entries() {
            out.push(matches!(value, Vdf::Text(_)) as u8);
            let index = keys.iter().position(|k| k == key).unwrap_or_else(|| {
                keys.push(key.clone());
                keys.len() - 1
            });
            out.extend((index as u32).to_le_bytes());
            match value {
                Vdf::Text(t) => out.extend(t.bytes().chain([0])),
                Vdf::Map(_) => binary(value, keys, out),
            }
        }
        out.push(8);
    }

    fn write_app_info(path: &Path, apps: &[(u32, &str)]) {
        let (mut keys, mut body) = (Vec::new(), Vec::new());
        for (id, text) in apps {
            let mut data = vec![0; 60];
            binary(&parse_text(&format!("appinfo {{ {text} }}")).unwrap(), &mut keys, &mut data);
            body.extend(id.to_le_bytes());
            body.extend((data.len() as u32).to_le_bytes());
            body.extend(data);
        }
        body.extend([0; 4]);
        let mut file = 0x0756_4429u32.to_le_bytes().to_vec();
        file.extend(1u32.to_le_bytes());
        file.extend((16 + body.len() as u64).to_le_bytes());
        file.extend(body);
        file.extend((keys.len() as u32).to_le_bytes());
        keys.iter().for_each(|k| file.extend(k.bytes().chain([0])));
        fs::write(path, file).unwrap();
    }

    fn write_split_app_info(path: &Path, apps: &[(u32, &str)]) {
        let (mut keys, mut index, mut data) = (Vec::new(), Vec::new(), Vec::new());
        for (id, text) in apps {
            let start = data.len();
            data.extend([0; 20]);
            binary(&parse_text(&format!("appinfo {{ {text} }}")).unwrap(), &mut keys, &mut data);
            for n in [*id, start as u32, (data.len() - start) as u32, 64] {
                index.extend(n.to_le_bytes());
            }
            index.extend([0; 64]);
        }
        let names: Vec<u8> = keys.iter().flat_map(|k| k.bytes().chain([0])).collect();
        let sizes = [apps.len(), index.len(), keys.len(), names.len(), data.len(), 0, 0];
        let header = [0x0756_442a, 1, 0, 256].into_iter().chain(sizes.map(|n| n as u32));
        let file = header.flat_map(u32::to_le_bytes).chain(index).chain(names).chain(data);
        fs::write(path, file.collect::<Vec<_>>()).unwrap();
    }

    #[test]
    fn reads_split_app_info() {
        let cache = std::env::temp_dir().join(format!("lvp-appinfo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&cache);
        assert!(read_app_info(&cache, |_| true).is_err());
        let split = cache.join("appinfo");
        fs::create_dir_all(&split).unwrap();
        assert!(read_app_info(&cache, |_| true).is_err());
        write_split_app_info(&split.join("appinfo_00.vdf"), &[(10, "common { name A }"), (20, "common { name B }")]);
        write_split_app_info(&split.join("appinfo_01.vdf"), &[(30, "common { name C }")]);
        write_split_app_info(&split.join("appinfo_02.vdf"), &[]);
        fs::write(split.join("appinfo_03.vdf"), b"damaged").unwrap();
        let apps = read_app_info(&cache, |id| id != 10).unwrap();
        let names: Vec<_> = apps.iter().map(|(id, a)| (*id, a.get("common").get("name").text())).collect();
        assert_eq!(names, [(20, "B"), (30, "C")]);
        // An older Steam brings the single file back.
        write_app_info(&cache.join("appinfo.vdf"), &[(40, "common { name D }")]);
        assert!(read_app_info(&cache, |_| true).unwrap().keys().eq(&[40]));
        fs::remove_dir_all(&cache).unwrap();
    }

    #[test]
    fn parses_text() {
        let v = parse_text("\"A\" // note\n{ b \"c \\\"d\\\"\" \"E\" { } }").unwrap();
        assert_eq!(v.get("a").get("B").text(), "c \"d\"");
        assert_eq!(v.get("a").get("missing").get("x").text(), "");
        assert!(parse_text("a { b").is_err());
    }

    /// Prints how every installed game would be started, without doing so.
    #[test]
    #[ignore = "needs an installed Steam"]
    fn installed_games_can_be_launched() {
        let library = Library::find().unwrap().expect("no Steam");
        let mut config = Config { games: vec![], ..Default::default() };
        library.add_games(&mut config);
        for game in &config.games {
            if !library.has_files(library.game(game.app_id).unwrap()) {
                println!("{}: files are missing", game.name);
                continue;
            }
            let launch = library.launch(game).unwrap();
            println!("{} in {}\n  {:#?}\n  {:#?}", game.name, launch.dir.display(), launch.argv, launch.env);
        }
    }

    #[test]
    fn finds_and_launches_games() {
        let root = std::env::temp_dir().join(format!("lvp-steam-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let manifest = |id: u32, name: &str| {
            let text = format!(r#""AppState" {{ "appid" "{id}" "name" "{name}" "installdir" "{name}" }}"#);
            write(&format!("steamapps/appmanifest_{id}.acf"), &text);
        };
        manifest(10, "Win");
        manifest(20, "Tux");
        manifest(30, "Runtime");
        write("steamapps/common/Win/Bin/Game.exe", "");
        write("steamapps/common/Tux/run", "");
        let runtime = r#"manifest { commandline "/entry --verb=%verb% --" }"#;
        write("steamapps/common/Runtime/toolmanifest.vdf", runtime);
        write("compatibilitytools.d/P/toolmanifest.vdf", r#"manifest { commandline "/proton %verb%" require_tool_appid 30 }"#);
        let tool = r#"compatibilitytools { compat_tools { TestProton { install_path . from_oslist windows } } }"#;
        write("compatibilitytools.d/P/compatibilitytool.vdf", tool);
        let mapping = r#"InstallConfigStore { Software { Valve { Steam { CompatToolMapping { 10 { name TestProton } } } } } }"#;
        write("config/config.vdf", mapping);
        fs::create_dir_all(root.join("appcache")).unwrap();
        write_app_info(&root.join("appcache/appinfo.vdf"), &[
            (10, r#"common { type Game } config { launch {
                0 { executable "debug.exe" config { BetaKey debug } }
                1 { executable "bin\\game.exe" arguments "-dir \"C:\\x y\"" workingdir "bin" config { oslist windows } } } }"#),
            (20, r#"common { type game } config { launch { 0 { executable run config { oslist linux } } } }"#),
            (30, "common { type Tool }"),
        ]);

        let library = Library::read(root.clone()).unwrap();
        let mut config = Config { games: vec![], ..Default::default() };
        library.add_games(&mut config);
        library.add_games(&mut config);
        let names: Vec<_> = config.games.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["Tux", "Win"]);

        let at = |p: &str| path_text(&root.join(p));
        let win = library.launch(&config.games[1]).unwrap();
        assert_eq!(win.argv, [
            &at("steamapps/common/Runtime/entry"), "--verb=waitforexitandrun", "--",
            &at("compatibilitytools.d/P/proton"), "waitforexitandrun",
            &at("steamapps/common/Win/Bin/Game.exe"), "-dir", r"C:\x y",
        ]);
        assert_eq!(win.dir, root.join("steamapps/common/Win/Bin"));
        assert!(win.env.contains(&("STEAM_COMPAT_DATA_PATH".into(), at("steamapps/compatdata/10"))));
        assert_eq!(library.launch(&config.games[0]).unwrap().argv, [at("steamapps/common/Tux/run")]);
        fs::remove_dir_all(&root).unwrap();
    }
}
