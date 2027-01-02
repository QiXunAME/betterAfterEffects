//! General plug-ins that stay while BAE runs ([`bae_aex_host::stay`]): those that ask AE for idle
//! time. Which ones do is known once each was started; what they asked for is kept with the file's
//! stamp. A new runner probes pre-AEIO cache entries once for formats.
//! Those with no formats and no idle hook need no further background starts.
//!
//! FX Console, which is one, is not started while BAE's own window for what it does is used
//! ([`use_quick_search`]), which takes over what is set in it ([`console_settings`]).
//!
//! Those that only have commands in the menus are started when the user chooses one: what the
//! commands are is known from the first start.
//!
//! They start once BAE's window is there, on the thread that read the plug-in folders. One
//! that crashes is gone until BAE starts again, and says so once.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bae_aex_host::ipc::{PluginScript, Runner, RunnerError, ScriptOutcome};
pub use bae_aex_host::stay::{Keys, MenuCommand};
use bae_aex_host::stay::{Now, Resident, Serves, Stays};
use bae_plugin::{Notice, NoticeKind, Notices};
use bae_render::effect::CompFacts;
pub use fx_console::{ConsoleFavorite, ConsoleItem, ConsoleSettings, ConsoleShortcut};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};

use crate::catalog::stamp;
use crate::effect::comp_info;

mod fx_console;

/// What is known of a general plug-in's file from when it was started.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Known {
    /// The file's stamp then.
    stamp: (u64, u64),
    /// The runner it was started in.
    runner: (u64, u64),
    /// What it asked for, or why it did not start.
    stays: Result<Stays, String>,
    /// How often in a row it did not start, or crashed soon.
    #[serde(default)]
    crashes: u32,
}

/// Of these is none started any more until its file or BAE changes.
const CRASHES_BEFORE_GIVING_UP: u32 = 3;
/// One that crashes later did not crash "soon".
const SOON: Duration = Duration::from_secs(600);

const ADOBES: &str = "one of Adobe's own";

/// The file that is kept in.
#[derive(Default)]
struct Kept {
    path: PathBuf,
    files: BTreeMap<PathBuf, Known>,
}

impl Kept {
    fn save(&self) {
        let saved = serde_json::to_vec(&self.files)
            .map_err(std::io::Error::other)
            .and_then(|bytes| bae_platform::settings::write_atomic(&self.path, &bytes));
        if let Err(e) = saved {
            tracing::warn!("What the AE plug-ins that stay asked for is not kept: {e}");
        }
    }
}

/// Whether a plug-in is started, going by what is known of it. (One of Adobe's never is.)
fn is_started(known: Option<&Known>, runner: (u64, u64)) -> bool {
    let Some(known) = known else {
        return true;
    };
    let wants = match &known.stays {
        Ok(stays) => {
            stays.idle
                || (known.runner != runner
                    && stays
                        .formats
                        .as_ref()
                        .is_none_or(|formats| !formats.is_empty()))
        }
        Err(why) => why != ADOBES,
    };
    wants && (known.runner != runner || known.crashes < CRASHES_BEFORE_GIVING_UP)
}

/// The After Effects executable path reported to resident general plug-ins
/// (`bae-aex-runner` `GetModuleFileName` / `_NSGetExecutablePath`). CEP panels
/// use the same path for `SystemPath.HOST_APPLICATION` so companion plug-ins
/// that key IPC files on its hash find each other.
pub fn host_program() -> PathBuf {
    bae_aex_host::scan::ae_program(2026)
}

/// The commands of a plug-in in the menus.
#[derive(Clone, Debug)]
pub struct Menu {
    /// Its file, which says whose command is chosen ([`choose`]).
    pub plugin: PathBuf,
    /// Two effects in the same file can both use the same command number.
    pub effect: Option<u32>,
    pub commands: Vec<MenuCommand>,
}

/// The menus of all, and how often they were others.
static MENUS: Mutex<(u64, Vec<Menu>)> = Mutex::new((0, Vec::new()));

static MENU_CHANGED: AtomicBool = AtomicBool::new(false);

/// One pending refresh for the native menu bar, including state-only changes.
pub fn take_menu_change() -> bool {
    MENU_CHANGED.load(Ordering::Acquire) && MENU_CHANGED.swap(false, Ordering::AcqRel)
}

/// The commands of plug-ins in the menus, with a number that changes when they do: not when
/// one can be chosen or is checked ([`state`]).
pub fn menus() -> (u64, Vec<Menu>) {
    MENUS.lock().clone()
}

/// The number of [`menus`].
pub fn menus_number() -> u64 {
    MENUS.lock().0
}

/// Whether command `id` of `plugin` can be chosen now, and is checked.
pub fn state(plugin: &Path, id: i32) -> (bool, bool) {
    command_state(plugin, None, id)
}

pub fn command_state(plugin: &Path, effect: Option<u32>, id: i32) -> (bool, bool) {
    let menus = MENUS.lock();
    let own = menus
        .1
        .iter()
        .find(|m| m.plugin == plugin && m.effect == effect);
    let command = own.and_then(|m| m.commands.iter().find(|c| c.id == id));
    command.map_or((false, false), |c| (c.enabled, c.checked))
}

/// The first load of an effect can announce its commands. A restarted
/// renderer must not replace the live state of an open panel.
pub(crate) fn effect_commands(plugin: &Path, index: u32, name: &str, commands: Vec<MenuCommand>) {
    let mut bae = BAE.lock();
    let id = bae_render::effect::registry_id(name).into_owned();
    bae.usage.insert((plugin.to_owned(), index), (id, None));
    if !bae
        .residents
        .iter()
        .any(|(_, path, effect, _)| path == plugin && *effect == Some(index))
    {
        show(plugin, Some(index), commands);
    }
}

/// `plugin` has `commands` in the menus now.
fn show(plugin: &Path, effect: Option<u32>, commands: Vec<MenuCommand>) {
    if !update_menus(&mut MENUS.lock(), plugin, effect, commands) {
        return;
    }
    // The command list may be unchanged while an idle callback enables
    // a command. Do not wait for the user to move the pointer to repaint.
    if !MENU_CHANGED.swap(true, Ordering::AcqRel) {
        crate::effect::scripts::wake();
    }
}

/// Return whether the native menu needs a refresh, including state-only changes.
fn update_menus(
    menus: &mut (u64, Vec<Menu>),
    plugin: &Path,
    effect: Option<u32>,
    commands: Vec<MenuCommand>,
) -> bool {
    let same = |a: &MenuCommand, b: &MenuCommand| {
        (a.id, &a.name, a.menu, a.after) == (b.id, &b.name, b.menu, b.after)
    };
    match menus
        .1
        .binary_search_by(|m| (m.plugin.as_path(), m.effect).cmp(&(plugin, effect)))
    {
        Ok(index) => {
            let m = &mut menus.1[index];
            if m.commands == commands {
                return false;
            }
            let other = m.commands.len() != commands.len()
                || m.commands.iter().zip(&commands).any(|(a, b)| !same(a, b));
            m.commands = commands;
            menus.0 += u64::from(other);
        }
        Err(_) if commands.is_empty() => return false,
        Err(index) => {
            menus.1.insert(
                index,
                Menu {
                    plugin: plugin.to_owned(),
                    effect,
                    commands,
                },
            );
            menus.0 += 1;
        }
    }
    true
}

#[test]
fn menu_order_and_revision_do_not_depend_on_plugin_start_order() {
    let mut menus = (0, Vec::new());
    let commands = |enabled| {
        vec![MenuCommand {
            id: 1,
            name: "Open".into(),
            menu: 1,
            after: 0,
            enabled,
            checked: false,
        }]
    };
    for path in ["b", "c", "a"] {
        assert!(update_menus(
            &mut menus,
            Path::new(path),
            None,
            commands(true)
        ));
    }
    assert!(update_menus(
        &mut menus,
        Path::new("b"),
        None,
        commands(false)
    ));
    assert!(!update_menus(
        &mut menus,
        Path::new("b"),
        None,
        commands(false)
    ));
    assert!(!update_menus(&mut menus, Path::new("d"), None, Vec::new()));
    assert_eq!(menus.0, 3);
    assert!(menus.1.iter().map(|m| &m.plugin).is_sorted());
    assert!(!menus.1[1].commands[0].enabled);
    assert!(update_menus(&mut menus, Path::new("b"), None, Vec::new()));
    assert_eq!(menus.0, 4);
    assert!(menus.1[1].commands.is_empty());
}

/// The user chose command `id` of `plugin`: it runs there, and the plug-in is started for it
/// if it is not there yet. Waits for nothing.
pub fn choose(plugin: &Path, id: i32) {
    choose_command(plugin, None, id);
}

/// Only an installed effect's advertised command can start its menu process.
pub fn choose_command(plugin: &Path, effect: Option<u32>, id: i32) {
    if effect.is_some() && !command_state(plugin, effect, id).0 {
        return;
    }
    crate::effect::scripts::hurry();
    let mut bae = BAE.lock();
    if let Some(i) = effect
        && let Some((_, since)) = bae.usage.get_mut(&(plugin.to_owned(), i))
    {
        *since = None;
    }
    if let Some((.., resident)) = bae
        .residents
        .iter()
        .find(|(_, path, which, _)| path == plugin && *which == effect)
    {
        return resident.choose(id);
    }
    drop(bae);
    let Some(starts) = STARTS.get().cloned() else {
        tracing::warn!(
            id,
            "AE plug-in command unavailable: plug-in discovery has not started"
        );
        return;
    };
    let path = plugin.to_owned();
    let started = std::thread::Builder::new()
        .name("bae-aex-command".into())
        .spawn(move || starts.start(path, effect, Some(id)));
    if let Err(e) = started {
        tracing::warn!("an AE plug-in cannot start: {e}");
    }
}

/// BAE as the plug-ins see it.
#[derive(Default)]
struct Bae {
    /// Its main window ([`tell`]), once it is there.
    owner: Option<usize>,
    /// What `now` was made of: in front, the active comp's id, the project's stamp, what is
    /// selected, in Chinese.
    of: Option<(bool, Option<u32>, u64, u64, bool)>,
    now: Now,
    /// By number, with the file.
    residents: Vec<(u64, PathBuf, Option<u32>, Resident)>,
    /// Registry id and first check without a layer or a window.
    usage: BTreeMap<(PathBuf, u32), (String, Option<Instant>)>,
}

static BAE: Mutex<Bae> = Mutex::new(Bae {
    owner: None,
    of: None,
    now: Now {
        front: false,
        active_comp: None,
        stamp: 0,
        selected: 0,
        chinese: false,
        kept: Vec::new(),
        rests: false,
    },
    residents: Vec::new(),
    usage: BTreeMap::new(),
});

static CHECK_USAGE: AtomicBool = AtomicBool::new(false);

/// Reuse the renderer's five-second maintenance interval.
pub(crate) fn check_menu_usage() {
    if BAE.lock().residents.iter().any(|r| r.2.is_some())
        && !CHECK_USAGE.swap(true, Ordering::AcqRel)
    {
        crate::effect::scripts::wake();
    }
}

/// Only inspect the project when an effect has a live command process.
pub fn menu_usage(used: impl FnOnce() -> std::collections::HashSet<String>) {
    if !CHECK_USAGE.swap(false, Ordering::Acquire) {
        return;
    }
    let used = used();
    let mut bae = BAE.lock();
    let Bae {
        residents, usage, ..
    } = &mut *bae;
    for ((path, index), (id, since)) in usage {
        let live = residents
            .iter()
            .find(|r| &r.1 == path && r.2 == Some(*index));
        if let Some((.., resident)) = live
            && !id.is_empty()
            && !used.contains(id)
        {
            resident.check_menu_window();
        } else {
            *since = None;
        }
    }
}

fn expired(since: &mut Option<Instant>, open: bool, now: Instant) -> bool {
    if open {
        *since = None;
        return false;
    }
    now.duration_since(*since.get_or_insert(now)) >= Duration::from_secs(30)
}

fn count_menus(bae: &Bae) {
    let count = bae.residents.iter().filter(|r| r.2.is_some()).count();
    tracing::info!("AE effect menu processes: {count}");
}

/// BAE's window is there.
static THERE: Condvar = Condvar::new();
/// There are plug-ins that stay, or that may: they want to know what [`tell`] says.
static WANTED: AtomicBool = AtomicBool::new(false);

/// What BAE's window does, before each time it waits for the user: whether it is the one in
/// front, the active comp, the project's stamp, and a number of what is selected. `owner` is
/// its handle on Windows. What changed goes to the plug-ins that stay.
pub fn tell(
    owner: usize,
    front: bool,
    active_comp: Option<&CompFacts>,
    stamp: u64,
    selected: impl FnOnce() -> u64,
) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !WANTED.load(Ordering::Acquire) && SAID.load(Ordering::Relaxed) {
        return;
    }
    let mut bae = BAE.lock();
    if bae.owner.replace(owner).is_none() {
        SAID.store(true, Ordering::Relaxed);
        THERE.notify_all();
    }
    let selected = selected();
    let chinese = bae_i18n::lang() == bae_i18n::Lang::Zh;
    let of = Some((
        front,
        active_comp.map(|c| c.ae_id),
        stamp,
        selected,
        chinese,
    ));
    if bae.of == of {
        return;
    }
    bae.of = of;
    bae.now = Now {
        front,
        active_comp: active_comp.map(|c| comp_info(c, 1.0)),
        stamp,
        selected,
        chinese,
        kept: std::mem::take(&mut bae.now.kept),
        rests: false,
    };
    for (.., resident) in &bae.residents {
        resident.tell(bae.now.clone());
    }
}

/// BAE is in a window of the system's (`rests`), or no longer ([`crate::effect::scripts::away`]).
pub(crate) fn rest(rests: bool) {
    let mut bae = BAE.lock();
    bae.now.rests = rests;
    for (.., resident) in &bae.residents {
        resident.tell(bae.now.clone());
    }
}

/// BAE acts on these combinations of keys itself from here on, and on no others: plug-ins that
/// stay do not see them. They look at the keyboard on their own, some thirty times a second, so
/// that what BAE makes of a key does not keep it from them (one that finds effects by name, like
/// BAE's own window, may open with the same Ctrl+Space). May be said at any time, before there are
/// any too.
pub fn keep_keys(keys: Vec<Keys>) {
    let mut bae = BAE.lock();
    if bae.now.kept == keys {
        return;
    }
    bae.now.kept = keys;
    for (.., resident) in &bae.residents {
        resident.tell(bae.now.clone());
    }
}

/// BAE's own Quick Search is used, in the place of FX Console.
static BUILT_IN: AtomicBool = AtomicBool::new(true);
/// FX Console, if it is installed.
static FX_CONSOLE: Mutex<Option<PathBuf>> = Mutex::new(None);

pub(crate) fn found_fx_console(path: PathBuf) {
    *FX_CONSOLE.lock() = Some(path);
}

/// Whether BAE's own Quick Search is used (Preferences), also while BAE runs: FX Console, if it is
/// installed, is ended then, and started when it is not.
pub fn use_quick_search(on: bool) {
    if BUILT_IN.swap(on, Ordering::AcqRel) == on {
        return;
    }
    if on {
        end_fx_console();
        return;
    }
    // (While the folders are still looked through it starts with the others.)
    let (Some(starts), Some(path)) = (STARTS.get().cloned(), FX_CONSOLE.lock().clone()) else {
        return;
    };
    if !is_started(starts.kept.lock().files.get(&path), starts.runner) {
        return;
    }
    let started = std::thread::Builder::new()
        .name("bae-aex-fx-console".into())
        .spawn(move || starts.start(path, None, None));
    if let Err(e) = started {
        tracing::warn!("FX Console cannot start: {e}");
    }
}

/// Whether `path` is FX Console, and BAE's own is used in its place.
fn is_replaced(path: &Path) -> bool {
    BUILT_IN.load(Ordering::Acquire) && FX_CONSOLE.lock().as_deref() == Some(path)
}

/// Drop only processes and menu items owned by the removed or updated files.
pub fn unload(paths: &[PathBuf]) {
    let mut bae = BAE.lock();
    bae.usage.retain(|(path, _), _| !paths.contains(path));
    let gone: Vec<_> = bae
        .residents
        .extract_if(.., |(_, p, ..)| paths.contains(p))
        .collect();
    drop(bae);
    drop(gone);
    let mut console = FX_CONSOLE.lock();
    if console.as_ref().is_some_and(|p| paths.contains(p)) {
        *console = None;
    }
    drop(console);
    let mut menus = MENUS.lock();
    let before = menus.1.len();
    menus.1.retain(|m| !paths.contains(&m.plugin));
    if before != menus.1.len() {
        menus.0 += 1;
        MENU_CHANGED.store(true, Ordering::Release);
    }
}

fn end_fx_console() {
    let (gone, owner) = {
        let mut bae = BAE.lock();
        let is_it = |(_, path, _, _): &mut (u64, PathBuf, Option<u32>, Resident)| is_replaced(path);
        let gone: Vec<_> = bae.residents.extract_if(.., is_it).collect();
        (gone, bae.owner)
    };
    if gone.is_empty() {
        return;
    }
    // (Its process ends with it. It may have had a window open that BAE's waited for.)
    drop(gone);
    bae_platform::process::take_input_again(owner.unwrap_or_default());
}

/// The keys FX Console opens its window with in After Effects, if it is installed and BAE's own
/// window takes its place. Reads a small file.
pub fn console_keys() -> Option<Keys> {
    let takes = BUILT_IN.load(Ordering::Acquire) && FX_CONSOLE.lock().is_some();
    takes.then(fx_console::window_keys)
}

/// What the user has set in FX Console, if it is installed: shortcuts, favourites, blacklist, for
/// BAE's own window. Only read. `effects`: all there are, once for each language their names can be
/// in; by those names the match names are found (its files have no others).
pub fn console_settings(
    effects: impl IntoIterator<Item = bae_app::InstalledEffect>,
) -> Option<ConsoleSettings> {
    if FX_CONSOLE.lock().is_none() {
        return None;
    }
    let mut names = std::collections::HashMap::new();
    for effect in effects {
        // (Two of one name: the one in a menu, which is the one FX Console shows.)
        let shown = effect.category != bae_model::effect::UNLISTED;
        let known = names.entry(effect.name.to_lowercase());
        let known = known.or_insert_with(|| (false, effect.match_name.clone()));
        if shown && !known.0 {
            *known = (true, effect.match_name);
        }
    }
    let names = names.into_iter().map(|(name, (_, is))| (name, is));
    Some(fx_console::settings(&names.collect()))
}

/// The processes of the plug-ins that stay, with their names.
pub fn processes() -> Vec<(u32, String)> {
    let named = |path: &Path| {
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into()
    };
    let bae = BAE.lock();
    let all = bae.residents.iter();
    all.map(|(_, path, _, r)| (r.process(), named(path)))
        .collect()
}

/// What starting one takes.
#[derive(Clone)]
struct Starts {
    runner_exe: PathBuf,
    /// The runner's stamp.
    runner: (u64, u64),
    kept: Arc<Mutex<Kept>>,
    notices: Notices,
}

static STARTS: OnceLock<Starts> = OnceLock::new();

fn readers(runner_exe: &Path, known: &BTreeMap<PathBuf, Known>) {
    let mut found = Vec::new();
    for (path, k) in known {
        if k.crashes < CRASHES_BEFORE_GIVING_UP
            && let Ok(stays) = &k.stays
            && let Some(formats) = &stays.formats
        {
            found.extend(formats.iter().cloned().map(|m| (path.clone(), m)));
        }
    }
    crate::reader::publish(runner_exe, found);
}

fn known_files(files: &[PathBuf], kept: &Path) -> BTreeMap<PathBuf, Known> {
    let mut known = std::fs::read(kept)
        .ok()
        .and_then(|b| bae_model::read_json::<BTreeMap<PathBuf, Known>>(&b).ok())
        .unwrap_or_default();
    known.retain(|path, known| files.contains(path) && known.stamp == stamp(path));
    known
}

/// A command without a window can use readers discovered by the desktop.
/// It must not start residents or wait for a window owner.
pub(crate) fn cached_readers(files: &[PathBuf], runner_exe: &Path, kept: &Path) {
    readers(runner_exe, &known_files(files, kept));
}

/// Starts those of the general plug-ins in `files` that stay, once BAE's window is there, and FX
/// Console where the user wants it; what they ask for is kept at `kept`.
pub(crate) fn start(
    mut files: Vec<PathBuf>,
    runner_exe: &Path,
    kept: &Path,
    notices: &Notices,
    startup: &crate::startup::Startup,
) {
    let runner = stamp(runner_exe);
    files.extend(FX_CONSOLE.lock().clone());
    let known = known_files(&files, kept);
    let starts = STARTS.get_or_init(|| Starts {
        runner_exe: runner_exe.to_owned(),
        runner,
        kept: Arc::new(Mutex::new(Kept {
            path: kept.to_owned(),
            files: known,
        })),
        notices: notices.clone(),
    });
    let kept = &starts.kept;
    files.dedup();
    let mut probes = Vec::new();
    files.retain_mut(|path| {
        // (From here on the user starts it with the preference, or ends it.)
        if is_replaced(path) {
            return false;
        }
        let mut kept = kept.lock();
        let known = kept.files.get(path);
        if let Some(known) = known
            && let Ok(stays) = &known.stays
            && known.crashes < CRASHES_BEFORE_GIVING_UP
        {
            show(path, None, stays.commands.clone());
        }
        if !is_started(known, runner) {
            return false;
        }
        if known.is_some_and(|k| k.stays.as_ref().is_ok_and(|s| !s.idle)) {
            probes.push(std::mem::take(path));
            return false;
        }
        let adobes = known.is_none() && bae_aex_host::scan::is_adobes(path);
        if adobes {
            let known = Known {
                stamp: stamp(path),
                runner,
                stays: Err(ADOBES.into()),
                crashes: 0,
            };
            kept.files.insert(path.clone(), known);
        }
        !adobes
    });
    kept.lock().save();
    let any = !files.is_empty() || !probes.is_empty();
    // On the scan thread, after the window and the usual resident starts.
    // TURN and Runner::drop limit extra discovery processes to one at a time.
    for path in files.into_iter().chain(probes) {
        starts.start(path, None, None);
    }
    readers(runner_exe, &kept.lock().files);
    starts.report(startup, |_| true, any);
}

/// Only retry re-enabled general plug-ins still present in this search.
pub(crate) fn retry(files: &[PathBuf], startup: &crate::startup::Startup) {
    let Some(starts) = STARTS.get() else { return };
    let mut any = false;
    for path in startup.take_retries() {
        if files.contains(&path) {
            starts.start(path, None, None);
            any = true;
        }
    }
    starts.report(startup, |path| files.contains(path), any);
}

impl Starts {
    /// Each synchronous start has already written its result to kept, including first failures.
    fn report(
        &self,
        startup: &crate::startup::Startup,
        included: impl Fn(&PathBuf) -> bool,
        tried: bool,
    ) {
        for (path, file) in &self.kept.lock().files {
            if let Err(why) = &file.stays
                && why != ADOBES
                && included(path)
            {
                startup.failed(path, why, &[]);
            }
        }
        if tried && BAE.lock().residents.is_empty() {
            WANTED.store(false, Ordering::Release);
        }
    }

    /// Starts the plug-in file `path`, for its `command` if there is one: it stays if it asks
    /// for idle time, or for its command.
    fn start(&self, path: PathBuf, effect: Option<u32>, command: Option<i32>) {
        /// One at a time: chosen twice, a command starts its plug-in once.
        static TURN: Mutex<()> = Mutex::new(());
        let _turn = TURN.lock();
        WANTED.store(true, Ordering::Release);
        // (BAE may be waiting for the user since nobody wanted to know.)
        crate::effect::scripts::wake();
        let owner = {
            let mut bae = BAE.lock();
            while bae.owner.is_none() && !crate::effect::scripts::closing() {
                THERE.wait_for(&mut bae, Duration::from_millis(200));
            }
            if crate::effect::scripts::closing() {
                return;
            }
            let there = bae
                .residents
                .iter()
                .find(|(_, p, which, _)| *p == path && *which == effect);
            if let Some((.., resident)) = there {
                if let Some(id) = command {
                    resident.choose(id);
                }
                return;
            }
            bae.owner.unwrap_or_default()
        };
        let (runner, kept) = (self.runner, &self.kept);
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let began = Instant::now();
        // What one opens that stays is for the user. (Of those not known yet most do not.)
        let known = command.is_some()
            || (kept.lock().files.get(&path))
                .is_some_and(|k| k.stays.as_ref().is_ok_and(|s| s.idle));
        let started = started(&self.runner_exe, &path, effect, owner, known);
        // A shutdown during an entry script is not a plug-in crash.
        if crate::effect::scripts::closing() {
            return;
        }
        let (stays, left) = match started {
            Ok((stays, runner)) => (Ok(stays), Some(runner)),
            Err(e) => (Err(e), None),
        };
        match &stays {
            Ok(stays) => tracing::info!(
                "AE plug-in {name} started in {:?}: idle time {}, commands {:?}",
                began.elapsed(),
                stays.idle,
                stays.commands.iter().map(|c| &c.name).collect::<Vec<_>>()
            ),
            Err(e) => tracing::warn!("AE plug-in {name} did not start: {e}"),
        }
        let stays_on = command.is_some() || stays.as_ref().is_ok_and(|s| s.idle);
        if let Ok(stays) = &stays {
            show(&path, effect, stays.commands.clone());
            if effect.is_some()
                && command.is_some_and(|id| !stays.commands.iter().any(|c| c.id == id))
            {
                tracing::warn!("AE effect {name} no longer offers the chosen command");
                return;
            }
        }
        if effect.is_none() {
            let mut kept = kept.lock();
            let before = kept.files.get(&path).filter(|known| known.runner == runner);
            let crashes = before.map_or(0, |known| known.crashes) + u32::from(stays.is_err());
            let known = Known {
                stamp: stamp(&path),
                runner,
                stays: stays.map_err(|e| e.to_string()),
                crashes,
            };
            kept.files.insert(path.clone(), known);
            kept.save();
        }
        let Some(left) = left.filter(|_| stays_on) else {
            return;
        };
        static NUMBER: AtomicU64 = AtomicU64::new(0);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        let host = Host {
            number,
            effect,
            name: name.into_owned(),
            path: path.clone(),
            began: Instant::now(),
            kept: kept.clone(),
            notices: self.notices.clone(),
        };
        // (Under the lock: what BAE says from here on reaches it, and its end finds it.)
        let mut bae = BAE.lock();
        // (The user may have taken BAE's own again meanwhile.)
        if is_replaced(&path) {
            return;
        }
        match Resident::new(left, host) {
            Ok(resident) => {
                resident.tell(bae.now.clone());
                if let Some(id) = command {
                    resident.choose(id);
                }
                bae.residents.push((number, path, effect, resident));
                if effect.is_some() {
                    count_menus(&bae);
                }
            }
            Err(e) => tracing::warn!("an AE plug-in cannot stay: {e}"),
        }
    }
}

/// The plug-in file `path`, started: what it asks for, and its process, which is one whose
/// windows the user sees if it stays, or is `known` to.
fn started(
    runner_exe: &Path,
    path: &Path,
    effect: Option<u32>,
    owner: usize,
    known: bool,
) -> Result<(Stays, Runner), RunnerError> {
    let start = |seen: bool| {
        let mut runner = match seen {
            true => Runner::start_for_user(runner_exe, path)?,
            false => Runner::start_for(runner_exe, path)?,
        };
        let owner = match runner.is_unseen() {
            true => bae_aex_host::windows::unseen_owner(),
            false => owner,
        };
        let stays = runner.stay_for_commands(path, effect, owner, |asked| {
            let name = path.file_stem().unwrap_or_default().to_string_lossy();
            crate::effect::scripts::run(&name, asked)
        })?;
        Ok((stays, runner))
    };
    match start(known) {
        Ok((stays, runner)) if stays.idle && runner.is_unseen() => {
            drop(runner);
            start(true)
        }
        // It asks something, and the user wants to see it.
        Err(RunnerError::Unseen) => start(false),
        // The discovery process did not execute any script. This is the one
        // which will keep running if the plug-in registers an idle hook.
        Err(RunnerError::NeedsStartupScript) => start(true),
        done => done,
    }
}

/// BAE for one of them.
struct Host {
    number: u64,
    effect: Option<u32>,
    name: String,
    path: PathBuf,
    began: Instant,
    kept: Arc<Mutex<Kept>>,
    notices: Notices,
}

impl Serves for Host {
    fn menu_window(&mut self, open: bool) {
        let Some(index) = self.effect else { return };
        let mut bae = BAE.lock();
        if let Some((_, since)) = bae.usage.get_mut(&(self.path.clone(), index))
            && expired(since, open, Instant::now())
        {
            *since = None;
            bae.residents.retain(|(n, ..)| *n != self.number);
            tracing::info!("AE effect menu {} unused for 30 s, closing", self.name);
            count_menus(&bae);
        }
    }

    fn script(&mut self, asked: &PluginScript) -> ScriptOutcome {
        crate::effect::scripts::run(&self.name, asked)
    }

    fn commands(&mut self, all: Vec<MenuCommand>) {
        show(&self.path, self.effect, all);
    }

    fn in_front(&mut self, process: u32, window: usize) {
        bae_platform::process::bring_forward(process, window);
    }

    fn ended(self, why: RunnerError) {
        let owner = {
            let mut bae = BAE.lock();
            bae.residents.retain(|(n, ..)| *n != self.number);
            bae.owner
        };
        // (It may have had a window open that BAE's waited for.)
        bae_platform::process::take_input_again(owner.unwrap_or_default());
        let mut kept = self.kept.lock();
        if self.effect.is_none()
            && let Some(known) = kept.files.get_mut(&self.path)
        {
            let soon = self.began.elapsed() < SOON;
            known.crashes = if soon { known.crashes + 1 } else { 1 };
            kept.save();
        }
        self.notices.post(Notice {
            kind: NoticeKind::Disabled,
            plugin: self.name,
            detail: why.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static MENU_TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn a_menu_process_gets_thirty_seconds_after_its_last_window_closes() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut since = None;
        assert!(!expired(&mut since, false, at(0)));
        assert!(!expired(&mut since, true, at(40)));
        assert!(!expired(&mut since, false, at(45)));
        assert!(!expired(&mut since, false, at(74)));
        assert!(expired(&mut since, false, at(75)));
    }

    #[test]
    fn idle_menu_changes_ask_for_one_refresh_without_rebuilding_the_menu() {
        let _menu = MENU_TEST.lock();
        let plugin = Path::new("idle-menu.aex");
        let mut item = MenuCommand {
            id: 7,
            name: "Idle command".into(),
            enabled: true,
            ..Default::default()
        };
        show(plugin, None, vec![item.clone()]);
        let number = menus_number();
        let _ = take_menu_change();
        item.enabled = false;
        show(plugin, None, vec![item.clone()]);
        assert!(take_menu_change());
        assert_eq!(state(plugin, item.id), (false, false));
        show(plugin, None, vec![item.clone()]);
        assert!(!take_menu_change());
        item.enabled = true;
        show(plugin, None, vec![item.clone()]);
        item.checked = true;
        show(plugin, None, vec![item.clone()]);
        assert!(take_menu_change());
        assert!(!take_menu_change());
        assert_eq!(state(plugin, item.id), (true, true));
        assert_eq!(menus_number(), number);
        show(plugin, None, Vec::new());
        assert!(take_menu_change());
    }

    #[test]
    fn menus_in_one_file_have_independent_states() {
        let _menu = MENU_TEST.lock();
        let plugin = Path::new("Several menus.plugin");
        let item = |enabled, checked| MenuCommand {
            id: 8,
            name: "Panel".into(),
            menu: 7,
            after: -1,
            enabled,
            checked,
        };
        show(plugin, None, vec![item(true, false)]);
        effect_commands(plugin, 0, "One", vec![item(false, true)]);
        effect_commands(plugin, 1, "Two", vec![item(true, true)]);
        assert_eq!(state(plugin, 8), (true, false));
        assert_eq!(command_state(plugin, Some(0), 8), (false, true));
        assert_eq!(command_state(plugin, Some(1), 8), (true, true));
        assert_eq!(command_state(plugin, Some(2), 8), (false, false));
        MENUS.lock().1.retain(|m| m.plugin != plugin);
    }

    /// One is started to see what it asks for, then only if it asks for idle time, and not
    /// one that crashes every time.
    #[test]
    fn those_that_ask_for_idle_time_are_started() {
        let bae = (1, 1);
        let known = |stays, runner, crashes| Known {
            stamp: (0, 0),
            runner,
            stays,
            crashes,
        };
        let idle = |idle| {
            Ok(Stays {
                idle,
                commands: Vec::new(),
                formats: Some(Vec::new()),
            })
        };
        assert!(is_started(None, bae));
        assert!(is_started(Some(&known(idle(true), bae, 2)), bae));
        assert!(!is_started(Some(&known(idle(false), bae, 0)), bae));
        assert!(!is_started(Some(&known(idle(true), bae, 3)), bae));
        // Another BAE: what failed is tried again, what it asks for stays known.
        assert!(is_started(Some(&known(idle(true), (2, 2), 3)), bae));
        assert!(!is_started(Some(&known(idle(false), (2, 2), 0)), bae));
        // A pre-AEIO cache has no record of the file formats. Probe it once.
        let cached: Stays = serde_json::from_str(r#"{"idle":false,"commands":[]}"#).unwrap();
        assert!(is_started(Some(&known(Ok(cached), (2, 2), 0)), bae));
        let failed = || Err("it crashed".to_owned());
        assert!(is_started(Some(&known(failed(), bae, 1)), bae));
        assert!(!is_started(Some(&known(failed(), bae, 3)), bae));
        assert!(is_started(Some(&known(failed(), (2, 2), 3)), bae));
        assert!(!is_started(
            Some(&known(Err(ADOBES.into()), (2, 2), 0)),
            bae
        ));
    }
}
