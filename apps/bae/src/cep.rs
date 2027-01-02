//! CEP extension panels (`bae-cep`): found at startup in CEP's extension
//! folders, listed in Window ▸ Extensions, docked like BAE's own panels. A
//! panel only claims its area; the shell (`shell::cep_views`) shows the
//! extension's page there in the system WebView and answers the page.

#![cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]

use bae_model::ColdSort as _;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use bae_app::{AppBuilder, Owner, Registry};
use bae_cep::menu::MenuItem;
use bae_cep::{Bundle, Extension, Rules, UiKind};
use bae_platform::AppDirs;
use bae_ui::{Panel, PanelContext, PanelId, PanelKind};
use serde_json::json;

use crate::i18n::tr;

/// How long a page's `evalScript` (and its extension's host script) may run,
/// in seconds. AE sets them no limit, and a system dialog the script shows
/// (FMT's folder picker) waits for the user: a day stands for none.
pub const EVAL_TIME_LIMIT: f64 = 86_400.0;

/// Compatibility target for discovery. Choosing an AE settings folder
/// changes what pages report, never which panels qualify for loading.
pub const HOST_VERSION: &str = "26.2.0";

/// An extension BAE loaded.
#[derive(Debug)]
pub struct Loaded {
    /// Its panel kind (`cep.<hex of the extension id>`); a page without a
    /// panel (an invisible extension) goes by it too.
    pub key: String,
    pub bundle: Arc<Bundle>,
    pub extension: Extension,
    /// Market extensions ignore unsolicited start events.
    installed: bool,
    /// Whether its page may load: set once the bundle's files are checked
    /// against its signature (at once with PlayerDebugMode on); `Err` says
    /// why not.
    pub trust: Trust,
}

/// A bundle's [`Loaded::trust`], shared by its extensions.
pub type Trust = Arc<OnceLock<Result<(), String>>>;

impl Loaded {
    /// An extension without a window (`Invisible`, `Custom`): its page runs
    /// hidden once started ([`Self::starts_on`], `requestOpenExtension`).
    pub fn is_background(&self) -> bool {
        matches!(self.extension.kind, UiKind::Invisible | UiKind::Custom)
    }

    /// Whether event `kind` starts it (`<Lifecycle><StartOn>`).
    pub fn starts_on(&self, kind: &str) -> bool {
        !self.installed && self.extension.start_on.iter().any(|e| e == kind)
    }
}

/// AE's start event: extensions that start on it start with BAE (both
/// spellings CEP accepts).
pub const APPLICATION_ACTIVATE: [&str; 2] = [
    "com.adobe.csxs.events.ApplicationActivate",
    "applicationActivate",
];

/// Opens a `ModalDialog` extension's dialog (`{"id": <key>}`).
pub const OPEN_MODAL: &str = "cep.open_modal";

/// The action that opens `extension`'s window: its modal dialog, else its
/// panel (with [`open_params`]).
pub fn open_action(extension: &Extension) -> &'static str {
    match extension.kind {
        UiKind::ModalDialog => OPEN_MODAL,
        _ => bae_ui::action::ids::OPEN_PANEL,
    }
}

/// How large the page of a panel is the first time it opens, floating: AE 26.2.1 gives every
/// panel this much, whatever Size its manifest has.
const FIRST_SIZE: [u32; 2] = [636, 453];

/// Window ▸ Extensions' Open Panel parameters for the panel of `extension`: how large it floats
/// the first time ([`FIRST_SIZE`]; other windows at the manifest's size).
pub fn open_params(key: &str, extension: &Extension) -> serde_json::Value {
    let size = match extension.kind {
        UiKind::Panel => Some(FIRST_SIZE),
        _ => extension.size,
    };
    match size {
        Some([w, h]) => json!({ "id": key, "float": [w, h] }),
        None => json!({ "id": key }),
    }
}

/// The panel kind and page key of extension `id`.
pub(crate) fn key_of(id: &str) -> String {
    format!(
        "cep.{}",
        id.bytes().map(|b| format!("{b:02x}")).collect::<String>()
    )
}

/// What the scan found and why bundles were left out, for the log: the scan
/// runs while the app is assembled, before logging starts, so the shell
/// writes it ([`Discovery::log`]).
#[derive(Debug)]
pub struct Discovery(Vec<String>);

impl Discovery {
    pub fn log(&self) {
        for line in &self.0 {
            tracing::info!("{line}");
        }
    }
}

/// Every loaded extension (an app resource): those of plug-ins come and go.
#[derive(Debug, Default)]
pub struct Extensions(Mutex<(Vec<Arc<Loaded>>, usize)>);

impl Extensions {
    pub fn all(&self) -> Vec<Arc<Loaded>> {
        self.0.lock().unwrap().0.clone()
    }

    fn set(&self, all: Vec<Arc<Loaded>>) {
        let mut there = self.0.lock().unwrap();
        *there = (all, there.1 + 1);
    }

    /// How often they were others.
    #[cfg(any(target_os = "macos", windows))]
    pub fn changes(&self) -> usize {
        self.0.lock().unwrap().1
    }

    fn find(&self, is: impl Fn(&Loaded) -> bool) -> Option<Arc<Loaded>> {
        self.0.lock().unwrap().0.iter().find(|l| is(l)).cloned()
    }

    pub fn by_key(&self, key: &str) -> Option<Arc<Loaded>> {
        self.find(|l| l.key == key)
    }

    #[cfg(any(target_os = "macos", windows))]
    pub fn requested_by(&self, id: &str, from: &Loaded) -> Option<Arc<Loaded>> {
        // A user-opened panel may start its own helpers, never another installed bundle.
        self.find(|l| {
            l.extension.id == id && (!l.installed || Arc::ptr_eq(&l.bundle, &from.bundle))
        })
    }

    /// Whether `loaded` is one of them, and not one from before.
    #[cfg(any(target_os = "macos", windows))]
    pub fn has(&self, loaded: &Arc<Loaded>) -> bool {
        let all = self.0.lock().unwrap();
        all.0.iter().any(|l| Arc::ptr_eq(l, loaded))
    }
}

/// Where an open CEP panel was drawn in a frame.
#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
    pub panel: PanelId,
    pub key: String,
    /// The panel's area in egui points.
    pub rect: egui::Rect,
    /// The parts of it that something BAE draws lies over (a menu, a dialog, a
    /// floating panel): the WebView, always above, leaves them out.
    pub over: Vec<egui::Rect>,
    /// A modal dialog is open: the page is seen and takes nothing.
    pub inert: bool,
    /// The window it is in (a floating panel's is its own).
    pub viewport: egui::ViewportId,
}

/// What the CEP panels drew in a frame.
#[derive(Debug, Default)]
pub struct Drawn {
    pub placements: Vec<Placement>,
    pub refocus: Option<PanelId>,
    warning: Option<PageWarning>,
    /// The panels whose ☰ menu is open.
    pub menus: Vec<PanelId>,
    /// Flyout items chosen: panel, `menuId`, `menuName`.
    pub chosen: Vec<(PanelId, String, String)>,
}

/// A script warning is drawn by the page which raised it. A page may
/// disappear between the request and its next frame. In that case the
/// workspace must still ask the question, e.g. about unsaved changes.
#[derive(Debug)]
struct PageWarning {
    owner: Option<PanelId>,
    alert: Option<bae_ui::dialog::Alert>,
    shown: bool,
    answer: Option<usize>,
}

impl Frame {
    pub fn begin_warning(&self, owner: Option<&PanelId>, alert: &bae_ui::dialog::Alert) {
        self.drawn.lock().unwrap().warning = Some(PageWarning {
            owner: owner.cloned(),
            alert: owner.map(|_| alert.clone()),
            shown: false,
            answer: None,
        });
    }

    fn warning_over(&self, ctx: &egui::Context, panel: &PanelId) -> bool {
        let mut drawn = self.drawn.lock().unwrap();
        let Some(w) = drawn.warning.as_mut() else {
            return false;
        };
        if w.owner.as_ref() == Some(panel)
            && w.answer.is_none()
            && let Some(alert) = w.alert.as_ref()
        {
            let id = egui::Id::new("bae.alert");
            // egui only measures a new window on its first pass. Paint it
            // before the WebView exposes the hole, even on an idle desktop.
            if ctx.memory(|m| m.area_rect(id).is_none()) {
                ctx.request_discard("measure the first extension alert");
            }
            w.shown = true;
            w.answer = bae_ui::dialog::alert(ctx, id, alert);
        }
        true
    }

    pub fn end_warning(&self) -> Option<(bool, Option<usize>)> {
        let mut drawn = self.drawn.lock().unwrap();
        let w = drawn.warning.take()?;
        if w.answer.is_some() {
            drawn.refocus = w.owner;
        }
        Some((w.shown, w.answer))
    }
}

/// What a panel shows whose page is not opened any more.
pub const ENDED: &str = "The page of this panel ended by itself several times and is not opened again. Close the panel and open it to try once more.";

/// What a panel shows whose extension is not there any more.
pub const GONE: &str = "The extension of this panel is not installed any more.";

/// Between the CEP panels and the shell (an app resource): what the panels
/// drew in the frame, and the flyout menus their pages set.
#[derive(Debug, Default)]
pub struct Frame {
    pub pages: Mutex<HashMap<String, Arc<WebPage>>>,
    drawn: Mutex<Drawn>,
    flyouts: Mutex<HashMap<PanelId, Vec<MenuItem>>>,
    /// `setWindowTitle`: the tab's title.
    titles: Mutex<HashMap<PanelId, String>>,
    /// `resizeContent`: the content size (pixels) asked for.
    resize: Mutex<HashMap<PanelId, [f32; 2]>>,
    /// The open modal dialog of a `ModalDialog` extension: its panel id (the
    /// extension's key) and content size.
    modal: Mutex<Option<(PanelId, egui::Vec2)>>,
    /// The panels whose pages ended again and again: they are not opened any more.
    ended: Mutex<HashSet<PanelId>>,
}

/// Rectangles in fractions of the WebView's client area. Subtract the
/// page's own menus before cutting the native preview out of the web layer.
#[derive(Debug, Default)]
pub struct PanelSurface {
    area: [f64; 4],
    over: Vec<[f64; 4]>,
    pub image: Option<(u64, f32)>,
    pub transparent: bool,
}

impl PanelSurface {
    #[cfg(any(test, windows, target_os = "macos"))]
    pub fn parse(data: &mut serde_json::Value) -> Option<Self> {
        let area: [f64; 4] = serde_json::from_value(data.get_mut("area")?.take()).ok()?;
        let over: Vec<[f64; 4]> = serde_json::from_value(data.get_mut("over")?.take()).ok()?;
        let valid = over.len() <= 16
            && std::iter::once(&area)
                .chain(&over)
                .all(|r| r.iter().all(|n| n.abs() <= 64.) && r[2] >= 0. && r[3] >= 0.);
        valid.then_some(Self {
            area,
            over,
            ..Self::default()
        })
    }

    fn paint(&self, ui: &egui::Ui, rect: egui::Rect, cuts: &mut Vec<egui::Rect>) {
        let [x, y, w, h] = self.area;
        if w <= 0. || h <= 0. {
            return;
        }
        let bounds = |x: f64, y: f64, w: f64, h: f64| {
            egui::Rect::from_min_size(
                rect.min + egui::vec2(x as f32 * rect.width(), y as f32 * rect.height()),
                egui::vec2(w as f32 * rect.width(), h as f32 * rect.height()),
            )
        };
        let area = bounds(x, y, w, h);
        let clip = rect.intersect(area);
        if !clip.is_positive() {
            return;
        }
        let holes: Vec<_> = self
            .over
            .iter()
            .map(|&[a, b, c, d]| [a - x, b - y, c, d])
            .collect();
        cuts.extend(
            without([w, h], &holes)
                .into_iter()
                .map(|[a, b, c, d]| bounds(a + x, b + y, c, d).intersect(clip))
                .filter(|r| r.is_positive()),
        );
        let painter = ui.painter_at(clip);
        if !self.transparent {
            painter.rect_filled(area, 0., egui::Color32::BLACK);
        }
        if let Some((id, aspect)) = self.image {
            let height = area.height().min(area.width() / aspect);
            let dst =
                egui::Rect::from_center_size(area.center(), egui::vec2(height * aspect, height));
            painter.image(
                egui::TextureId::User(id),
                dst,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                egui::Color32::WHITE,
            );
        }
    }
}

/// Registration identity changes even when reinstalling the same version.
#[derive(Debug)]
pub struct WebPage {
    pub surface: Mutex<Option<PanelSurface>>,
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    pub plugin: String,
    pub revoked: std::sync::atomic::AtomicBool,
    pub key: String,
    pub title: String,
    pub root: PathBuf,
    pub entry: String,
    pub permissions: bae_plugin::manifest::Permissions,
}

impl Frame {
    pub fn update_pages(
        self: &Arc<Self>,
        id: &str,
        plugin: Option<&bae_plugin::LoadedPlugin>,
        panels: &bae_app::Registry<PanelKind>,
    ) -> Vec<(String, String)> {
        let owner = bae_app::Owner::plugin(id);
        let prefix = format!("extension.{}.", key_of(id));
        let mut pages = self.pages.lock().unwrap();
        pages.retain(|key, page| {
            if !key.starts_with(&prefix) {
                return true;
            }
            page.revoked
                .store(true, std::sync::atomic::Ordering::Release);
            false
        });
        let mut menu = Vec::new();
        panels.batch(|tx| {
            tx.unregister_owner(&owner);
            let Some(plugin) = plugin else { return };
            let Some(root) = &plugin.package.root else {
                return;
            };
            for panel in plugin.panels() {
                let key = format!("{prefix}{}", panel.id);
                let (frame, panel_key) = (self.clone(), key.clone());
                let kind = PanelKind::new(panel.name.clone(), move |_| {
                    Box::new(CepPanel {
                        key: panel_key.clone(),
                        frame: frame.clone(),
                        reopen: None,
                        source: PanelSource::Web,
                        min_size: None,
                        max_size: None,
                    })
                });
                if let Err(e) = tx.register(owner.clone(), key.clone(), kind) {
                    tracing::warn!("{e}");
                    continue;
                }
                pages.insert(
                    key.clone(),
                    Arc::new(WebPage {
                        surface: Mutex::default(),
                        plugin: id.to_owned(),
                        revoked: false.into(),
                        key: key.clone(),
                        title: panel.name.clone(),
                        root: root.clone(),
                        entry: panel.page.clone(),
                        permissions: plugin.package.manifest.permissions.clone(),
                    }),
                );
                menu.push((key, panel.name.clone()));
            }
        });
        menu
    }

    /// The pages of `panels` ended again and again: these say so until they are closed (are
    /// not among the `open` ones).
    #[cfg(windows)]
    pub fn set_ended(&self, panels: Vec<PanelId>, open: &[PanelId]) {
        let mut ended = self.ended.lock().unwrap();
        ended.extend(panels);
        ended.retain(|panel| open.contains(panel));
    }

    /// A frame begins: where the one before had the pages is over. (Nobody may have taken that:
    /// while an edge of the main window is dragged Windows lets only frames come.)
    pub fn begin(&self) {
        self.drawn.lock().unwrap().placements.clear();
    }

    /// Where this frame has the pages.
    pub fn placements(&self) -> Vec<Placement> {
        self.drawn.lock().unwrap().placements.clone()
    }

    /// This frame's, emptying it for the next.
    pub fn take(&self) -> Drawn {
        std::mem::take(&mut self.drawn.lock().unwrap())
    }

    /// The page of `panel` set its flyout menu.
    pub fn set_flyout(&self, panel: &PanelId, items: Vec<MenuItem>) {
        self.flyouts.lock().unwrap().insert(panel.clone(), items);
    }

    /// `setWindowTitle` of `panel`'s page.
    pub fn set_title(&self, panel: &PanelId, title: String) {
        self.titles.lock().unwrap().insert(panel.clone(), title);
    }

    /// `resizeContent` of `panel`'s page: a floating panel's window takes
    /// that content size (within the manifest's MinSize and MaxSize); a
    /// docked one keeps its size, as in AE.
    pub fn resize(&self, panel: &PanelId, size: [f32; 2]) {
        self.resize.lock().unwrap().insert(panel.clone(), size);
    }

    /// The panel id of the open modal dialog.
    pub fn modal_panel(&self) -> Option<PanelId> {
        self.modal
            .lock()
            .unwrap()
            .as_ref()
            .map(|(panel, _)| panel.clone())
    }

    /// Closes the modal dialog (its title bar's close button, its page's
    /// `closeExtension()`).
    pub fn close_modal(&self) {
        if let Some((panel, _)) = self.modal.lock().unwrap().take() {
            self.forget(&panel);
        }
    }

    /// `panel` closed: what its page set goes.
    pub fn forget(&self, panel: &PanelId) {
        self.flyouts.lock().unwrap().remove(panel);
        self.titles.lock().unwrap().remove(panel);
        self.resize.lock().unwrap().remove(panel);
    }

    /// `updatePanelMenuItem`: the items labelled `label`.
    pub fn update_flyout(&self, panel: &PanelId, label: &str, enabled: bool, checked: bool) {
        if let Some(items) = self.flyouts.lock().unwrap().get_mut(panel) {
            bae_cep::menu::update(items, &|i| i.label == label, enabled, checked);
        }
    }
}

/// The extension folders: CEP's, or for a relocated BAE (`BAE_HOME`, tests)
/// `<data>/CEP/extensions` only.
fn folders(dirs: &AppDirs) -> Vec<PathBuf> {
    if dirs.portable {
        return vec![dirs.data.join("CEP/extensions")];
    }
    let home = std::env::home_dir().unwrap_or_default();
    let app_data = std::env::var_os("APPDATA").map(PathBuf::from);
    bae_cep::discover::folders(&home, app_data.as_deref())
}

/// The locale menu names are read in.
pub fn locale() -> &'static str {
    bae_ui::i18n::lang().locale()
}

/// Puts the extensions that are found into the menus and the registry of panels (an app
/// resource). Those of plug-ins come and go while BAE runs.
pub struct Finder {
    discovered: bae_platform::discovered::Discoveries,
    turn: Mutex<()>,
    folders: Vec<PathBuf>,
    panels: Arc<Registry<PanelKind>>,
    menu: Arc<Registry<bae_ui::MenuItemSpec>>,
    owner: Owner,
    frame: Arc<Frame>,
    extensions: Arc<Extensions>,
    modals: Arc<Modals>,
    /// The bundles that plug-ins bring.
    plugged: Mutex<Vec<PathBuf>>,
}

/// Finds the extensions AE would load and registers a panel and a Window ▸
/// Extensions item for each one with a panel.
pub fn install(app: &mut AppBuilder) {
    let Some(dirs) = app.resource::<AppDirs>().cloned() else {
        return;
    };
    let frame = app.resource::<Arc<Frame>>().cloned().unwrap_or_default();
    let modals = Arc::new(Modals {
        frame: frame.clone(),
        dialogs: Mutex::default(),
    });
    let finder = Finder {
        discovered: app
            .resource::<bae_platform::discovered::Discoveries>()
            .cloned()
            .unwrap_or_default(),
        turn: Mutex::default(),
        folders: folders(&dirs),
        panels: app.registry::<PanelKind>(),
        menu: app.registry::<bae_ui::MenuItemSpec>(),
        owner: app.current_owner(),
        frame: frame.clone(),
        extensions: Arc::default(),
        modals: modals.clone(),
        plugged: Mutex::default(),
    };
    let discovery = finder.search();
    app.insert_resource(finder.extensions.clone());
    app.insert_resource(Arc::new(Discovery(discovery)));
    let _ = app.register_arc::<dyn bae_ui::DialogHost>("cep", modals.clone());
    let _ = app.register_arc::<dyn bae_ui::ActionHandler>("cep", modals);
    app.insert_resource(frame);
    app.insert_resource(Arc::new(finder));
}

impl Finder {
    /// `bundles`: the folders with a `CSXS/manifest.xml` that plug-ins bring now.
    pub fn set_plugged(&self, bundles: Vec<PathBuf>) {
        let mut plugged = self.plugged.lock().unwrap();
        if *plugged != bundles {
            *plugged = bundles;
            drop(plugged);
            Discovery(self.search()).log();
        }
    }

    /// Looks for them, and registers those there are, and no others. One that is as it was goes
    /// on, its page too. What was found, for the log.
    pub(crate) fn search(&self) -> Vec<String> {
        use bae_platform::discovered::{CEP, Product};
        let _turn = self.turn.lock().unwrap();
        let debug_mode = debug_mode();
        let rules = Rules {
            host_version: HOST_VERSION,
            debug_mode,
            locale: locale(),
        };
        let current = self.discovered.get();
        let removed = current.removed.iter().filter(|p| p.kind == CEP);
        let ids: HashSet<_> = removed
            .clone()
            .filter_map(|p| p.id.strip_prefix("cep:"))
            .collect();
        let paths: HashSet<_> = removed
            .clone()
            .flat_map(|p| p.files.iter().map(PathBuf::as_path))
            .collect();
        let unnamed: HashSet<_> = removed
            .filter(|p| !p.id.starts_with("cep:"))
            .flat_map(|p| p.files.iter().filter_map(|f| f.file_name()))
            .collect();

        // Revoke the running instance before a potentially slow search. The
        // market has a separate lifetime and permission check for its copies.
        let mut before = self.extensions.all();
        if !ids.is_empty() {
            let removed: Vec<_> = before
                .extract_if(.., |page| {
                    !page.installed && ids.contains(page.bundle.id.as_str())
                })
                .collect();
            if !removed.is_empty() {
                self.extensions.set(before.clone());
                for old in removed {
                    self.unregister(&old);
                }
            }
        }
        let mut found = bae_cep::discover::scan_if(&self.folders, &rules, |path| {
            !paths.contains(path) && !path.file_name().is_some_and(|name| unnamed.contains(name))
        });
        let mut rows = Vec::new();
        found.bundles.retain(|bundle| {
            if ids.contains(bundle.id.as_str()) {
                return false;
            }
            let mut row = Product::file(CEP, &bundle.folder);
            row.id = format!("cep:{}", bundle.id);
            row.version.clone_from(&bundle.version);
            if let Some(title) = bundle.extensions.iter().find_map(|e| e.menu.as_deref()) {
                row.name = title.to_owned();
            }
            rows.push(row);
            true
        });
        for skipped in &found.skipped {
            if skipped.reason == "not an After Effects extension" {
                continue;
            }
            let mut row = Product::file(CEP, &skipped.folder);
            if let Some((id, version)) = &skipped.identity {
                if ids.contains(id.as_str()) {
                    continue;
                }
                row.id = format!("cep:{id}");
                row.version.clone_from(version);
            }
            // Prefer a usable copy over a duplicate that failed to load.
            if let Some(product) = rows.iter_mut().find(|p| p.id == row.id) {
                product.files.push(skipped.folder.clone());
                continue;
            }
            row.problem = tr(if skipped.reason.starts_with("manifest.xml:") {
                "The extension manifest could not be read."
            } else if skipped.reason.starts_with("unsigned") {
                "This extension is unsigned."
            } else {
                "This extension requires another version of After Effects."
            })
            .to_owned();
            rows.push(row);
        }
        self.discovered.publish(&[CEP], rows);
        // (What the market has was looked at when it was installed: the signature is Adobe's
        // affair.)
        let plugged = self.plugged.lock().unwrap().clone();
        let trusted = found.add_newer(&plugged, &rules);
        let mut discovery = vec![format!(
            "CEP extension folders {:?}, PlayerDebugMode {}",
            self.folders,
            if debug_mode { "on" } else { "off" }
        )];
        discovery.extend(found.skipped.iter().map(|skipped| {
            format!(
                "CEP extension {} is not loaded: {}",
                skipped.folder.display(),
                skipped.reason
            )
        }));

        let mut to_check = Vec::new();
        let mut pages: Vec<Arc<Loaded>> = Vec::new();
        for bundle in found.bundles {
            let bundle = Arc::new(bundle);
            let trust = Trust::default();
            let mut new = false;
            for extension in &bundle.extensions {
                if extension.main_path.is_none() {
                    continue;
                }
                let key = key_of(&extension.id);
                let there = before.iter().find(|l| l.key == key && l.bundle == bundle);
                new |= there.is_none();
                pages.push(there.cloned().unwrap_or_else(|| {
                    Arc::new(Loaded {
                        key,
                        bundle: bundle.clone(),
                        extension: extension.clone(),
                        installed: trusted.contains(&bundle.id),
                        trust: trust.clone(),
                    })
                }));
            }
            if debug_mode || trusted.contains(&bundle.id) {
                let _ = trust.set(Ok(()));
            } else if new {
                to_check.push((bundle, trust));
            }
        }
        if !to_check.is_empty() {
            check_signatures(to_check, self.discovered.clone());
        }
        for loaded in &pages {
            let window = if loaded.is_background() {
                " without a window"
            } else {
                ""
            };
            discovery.push(format!(
                "CEP extension {}{window} ({})",
                loaded.extension.id,
                loaded.bundle.folder.display()
            ));
        }
        self.register(&before, &mut pages);
        self.extensions.set(pages);
        discovery
    }

    fn unregister(&self, old: &Loaded) {
        if old.extension.kind == UiKind::ModalDialog {
            let mut dialogs = self.modals.dialogs.lock().unwrap();
            dialogs.remove(&old.key);
            if self
                .frame
                .modal_panel()
                .is_some_and(|panel| panel.kind() == old.key)
            {
                self.frame.close_modal();
            }
        }
        self.panels.unregister(&old.key);
        self.menu.unregister(&format!("menu.window.{}", old.key));
    }

    /// The menu items and panels of `pages`, in place of those `before`.
    fn register(&self, before: &[Arc<Loaded>], pages: &mut [Arc<Loaded>]) {
        for old in before {
            if !pages.iter().any(|l| l.key == old.key) {
                self.unregister(old);
            }
        }
        let mut modals = HashMap::new();
        // Window ▸ Extensions lists those with a menu name by name, as AE does;
        // the others open from a page (`requestOpenExtension`).
        pages.cold_sort_by_key(|l| {
            l.extension
                .menu
                .as_deref()
                .unwrap_or_default()
                .to_lowercase()
        });
        for (order, loaded) in pages.iter().enumerate() {
            let (key, extension) = (&loaded.key, &loaded.extension);
            if loaded.is_background() {
                continue;
            }
            let title = extension.menu.as_ref().unwrap_or(&extension.id).clone();
            let item = format!("menu.window.{key}");
            if extension.menu.is_some() {
                let action = open_action(extension);
                let spec =
                    bae_ui::MenuItemSpec::new(&["Window", "Extensions"], title.as_str(), action)
                        .literal()
                        .params(open_params(key, extension))
                        .order(order as i32)
                        .workspace(bae_ui_motion::menus::WORKSPACE);
                let replaced = self.menu.replace(self.owner.clone(), item, Arc::new(spec));
                replaced.expect("valid menu id");
            } else {
                self.menu.unregister(&item);
            }
            let px = |size: Option<[u32; 2]>| size.map(|[w, h]| egui::vec2(w as f32, h as f32));
            let (min_size, max_size) = (px(extension.min_size), px(extension.max_size));
            if extension.kind == UiKind::ModalDialog {
                // Not a panel: BAE's modal dialog, at the manifest's size.
                let size =
                    px(extension.size.or(extension.min_size)).unwrap_or(egui::vec2(400.0, 300.0));
                let info = ModalInfo {
                    title,
                    size,
                    min_size,
                    max_size,
                    trust: loaded.trust.clone(),
                };
                modals.insert(key.clone(), Arc::new(info));
                continue;
            }
            if before.iter().any(|old| Arc::ptr_eq(old, loaded)) {
                continue;
            }
            let (panel, frame, extensions) =
                (key.clone(), self.frame.clone(), self.extensions.clone());
            let installed = loaded.installed;
            let kind = PanelKind::new(title, move |spawn| {
                Box::new(CepPanel {
                    reopen: installed.then(|| bae_ui::panel::reopen::Reopen::new(spawn.state)),
                    source: PanelSource::Cep(extensions.clone(), None),
                    key: panel.clone(),
                    frame: frame.clone(),
                    min_size,
                    max_size,
                })
            });
            self.panels
                .replace(self.owner.clone(), key.clone(), Arc::new(kind))
                .expect("valid panel id");
        }
        *self.modals.dialogs.lock().unwrap() = modals;
    }
}

/// A `ModalDialog` extension's window.
struct ModalInfo {
    /// The menu name (else the id): the title bar's text.
    title: String,
    /// The page's size: the manifest's Size (else MinSize).
    size: egui::Vec2,
    min_size: Option<egui::Vec2>,
    max_size: Option<egui::Vec2>,
    trust: Trust,
}

/// `ModalDialog` extensions open as BAE's modal dialogs, as AE opens them as
/// modal windows: AE's title bar (and a close button), the page below it,
/// BAE blocked behind (no shortcuts, the menu bar greyed) until the dialog
/// closes. The shell shows the page over the area it reports, as a panel's.
struct Modals {
    frame: Arc<Frame>,
    /// By extension key.
    dialogs: Mutex<HashMap<String, Arc<ModalInfo>>>,
}

impl bae_ui::ActionHandler for Modals {
    fn actions(&self) -> Vec<String> {
        vec![OPEN_MODAL.to_owned()]
    }

    fn handle(&self, inv: &bae_ui::Invocation, _: &mut PanelContext<'_>) -> bool {
        let dialogs = self.dialogs.lock().unwrap();
        let Some((key, info)) = inv.id_param().and_then(|k| dialogs.get_key_value(k)) else {
            return true;
        };
        let mut modal = self.frame.modal.lock().unwrap();
        // One modal dialog at a time.
        if modal.is_none() {
            *modal = Some((PanelId::new(key.as_str()), info.size));
        }
        true
    }
}

impl bae_ui::DialogHost for Modals {
    fn is_open(&self, _: &bae_app::Resources) -> bool {
        self.frame.modal.lock().unwrap().is_some()
    }

    fn ui(&self, ctx: &egui::Context, _: &mut PanelContext<'_>) {
        let Some((panel, mut size)) = self.frame.modal.lock().unwrap().clone() else {
            return;
        };
        let info = self.dialogs.lock().unwrap().get(panel.as_str()).cloned();
        let Some(info) = info else {
            self.frame.close_modal();
            return;
        };
        // `resizeContent`, within the manifest's MinSize and MaxSize.
        if let Some(asked) = self.frame.resize.lock().unwrap().remove(&panel) {
            size = egui::Vec2::from(asked);
            if let Some(min) = info.min_size {
                size = size.max(min);
            }
            if let Some(max) = info.max_size {
                size = size.min(max);
            }
            if let Some(modal) = self.frame.modal.lock().unwrap().as_mut() {
                modal.1 = size;
            }
        }
        let title = self.frame.titles.lock().unwrap().get(&panel).cloned();
        let id = egui::Id::new(("cep.modal", panel.as_str()));
        let inert = self.frame.warning_over(ctx, &panel);
        bae_ui::dialog::page_window(ctx, id, title.as_deref().unwrap_or(&info.title), |ui| {
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            if cfg!(target_os = "linux") {
                ui.put(
                    rect.shrink(12.0),
                    egui::Label::new(tr(bae_ui_market::PANEL_UNAVAILABLE)).wrap(),
                );
                return;
            }
            match info.trust.get() {
                Some(Ok(())) => {}
                Some(Err(why)) => {
                    ui.put(rect.shrink(12.0), egui::Label::new(why.as_str()).wrap());
                    return;
                }
                None => {
                    ui.put(
                        rect,
                        egui::Label::new(tr("Checking the extension’s signature…")),
                    );
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    return;
                }
            }
            self.frame.drawn.lock().unwrap().placements.push(Placement {
                panel: panel.clone(),
                key: panel.as_str().to_owned(),
                rect,
                over: over(ctx, rect, ui.layer_id()),
                inert,
                viewport: ctx.viewport_id(),
            });
        });
        if bae_ui::dialog::closed_by_title_bar(ctx, id) {
            self.frame.close_modal();
        }
    }
}

/// Checks the bundles' signatures and files on a thread of its own (it
/// reads every file) and sets their trust.
fn check_signatures(
    bundles: Vec<(Arc<Bundle>, Trust)>,
    discovered: bae_platform::discovered::Discoveries,
) {
    let spawned = std::thread::Builder::new()
        .name("bae-cep-signatures".into())
        .spawn(move || {
            for (bundle, trust) in bundles {
                use bae_cep::signature::{SIGNATURES, Signature, check};
                let why = match check(&bundle.folder) {
                    Signature::Matches => {
                        let _ = trust.set(Ok(()));
                        continue;
                    }
                    Signature::Missing => format!("{SIGNATURES} is missing"),
                    Signature::Broken(why) => why,
                };
                tracing::info!(
                    "CEP extension {} is not loaded: its signature does not match ({why})",
                    bundle.folder.display()
                );
                discovered.issue(&bundle.folder, tr("The extension’s signature does not match."));
                let _ = trust.set(Err(tr("This extension’s signature does not match ({}), so it is not loaded. After Effects loads it only when PlayerDebugMode is on.")
                    .replace("{}", &why)));
            }
        });
    if let Err(error) = spawned {
        tracing::warn!("CEP extensions' signatures cannot be checked: {error}");
    }
}

/// Keep only a weak identity so unregistering a page can release its resources.
enum PanelSource {
    Cep(Arc<Extensions>, Option<std::sync::Weak<Loaded>>),
    Web,
}

fn replaced<T>(last: &mut Option<std::sync::Weak<T>>, current: &Arc<T>) -> bool {
    if last
        .as_ref()
        .is_some_and(|p| std::ptr::eq(p.as_ptr(), Arc::as_ptr(current)))
    {
        return false;
    }
    last.replace(Arc::downgrade(current)).is_some()
}

/// A CEP panel: its area, for the WebView the shell puts over it, and its
/// page's flyout menu at the end of its ☰ menu.
struct CepPanel {
    reopen: Option<bae_ui::panel::reopen::Reopen>,
    source: PanelSource,
    key: String,
    frame: Arc<Frame>,
    /// The manifest's MinSize and MaxSize.
    min_size: Option<egui::Vec2>,
    max_size: Option<egui::Vec2>,
}

impl Panel for CepPanel {
    fn save_state(&self) -> Option<serde_json::Value> {
        self.reopen.as_ref()?.save()
    }

    fn tab(&self, cx: &PanelContext<'_>) -> bae_ui::TabInfo {
        let title = self.frame.titles.lock().unwrap().get(cx.panel).cloned();
        let tab = bae_ui::TabInfo::new(title.unwrap_or_else(|| cx.kind_title.to_owned()));
        match self.min_size {
            Some(size) => tab.min_size(size),
            None => tab,
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, cx: &mut PanelContext<'_>) {
        if cfg!(target_os = "linux") {
            ui.add(egui::Label::new(tr(bae_ui_market::PANEL_UNAVAILABLE)).wrap());
            return;
        }
        let trust = match &mut self.source {
            PanelSource::Web => {
                if !self.frame.pages.lock().unwrap().contains_key(&self.key) {
                    ui.add(egui::Label::new(tr(GONE)).wrap());
                    return;
                }
                None
            }
            PanelSource::Cep(extensions, last) => {
                let page = extensions.by_key(&self.key);
                let changed = match &page {
                    Some(page) => replaced(last, page),
                    None => last.take().is_some(),
                };
                if page.as_ref().is_some_and(|page| page.installed) || self.reopen.is_some() {
                    let gate = self.reopen.get_or_insert_with(Default::default);
                    if changed {
                        gate.reset();
                    }
                    let file = page
                        .as_ref()
                        .filter(|p| p.installed)
                        .map(|p| p.bundle.folder.as_path());
                    if !gate.ready(ui, cx.resources, file, "Open Extension") {
                        return;
                    }
                }
                let Some(page) = page else {
                    ui.add(egui::Label::new(tr(GONE)).wrap());
                    return;
                };
                Some(page.trust.clone())
            }
        };
        if let Some(trust) = trust {
            match trust.get() {
                Some(Ok(())) => {}
                Some(Err(why)) => {
                    ui.add(egui::Label::new(why.as_str()).wrap());
                    return;
                }
                None => {
                    ui.label(tr("Checking the extension’s signature…"));
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(100));
                    return;
                }
            }
        }
        if self.frame.ended.lock().unwrap().contains(cx.panel) {
            ui.add(egui::Label::new(tr(ENDED)).wrap());
            return;
        }
        let rect = ui.available_rect_before_wrap();
        if let Some(size) = self.frame.resize.lock().unwrap().remove(cx.panel) {
            let mut size = egui::Vec2::from(size);
            if let Some(min) = self.min_size {
                size = size.max(min);
            }
            if let Some(max) = self.max_size {
                size = size.min(max);
            }
            cx.grow_window(size - rect.size());
        }
        ui.allocate_rect(rect, egui::Sense::hover());
        let mut cuts = over(ui.ctx(), rect, ui.layer_id());
        if !matches!(self.source, PanelSource::Cep(..))
            && let Some(page) = self.frame.pages.lock().unwrap().get(&self.key).cloned()
            && let Some(surface) = page.surface.lock().unwrap().as_ref()
        {
            surface.paint(ui, rect, &mut cuts);
        }
        let inert =
            self.frame.warning_over(ui.ctx(), cx.panel) || bae_ui::panel::modal_open(ui.ctx());
        self.frame.drawn.lock().unwrap().placements.push(Placement {
            panel: cx.panel.clone(),
            key: self.key.clone(),
            rect,
            over: cuts,
            inert,
            viewport: ui.ctx().viewport_id(),
        });
    }

    fn menu(&mut self, ui: &mut egui::Ui, cx: &mut PanelContext<'_>) {
        let flyouts = self.frame.flyouts.lock().unwrap();
        let mut chosen = None;
        if let Some(items) = flyouts.get(cx.panel) {
            flyout_ui(ui, items, &mut chosen);
        }
        let mut drawn = self.frame.drawn.lock().unwrap();
        drawn.menus.push(cx.panel.clone());
        if let Some(item) = chosen {
            drawn.chosen.push((
                cx.panel.clone(),
                item.flyout_id().to_owned(),
                item.label.clone(),
            ));
            ui.close();
        }
    }
}

/// The items of a flyout menu; `chosen` gets the one clicked.
fn flyout_ui<'a>(ui: &mut egui::Ui, items: &'a [MenuItem], chosen: &mut Option<&'a MenuItem>) {
    for item in items {
        if item.is_separator() {
            ui.separator();
        } else if !item.children.is_empty() {
            ui.add_enabled_ui(item.enabled, |ui| {
                bae_ui::widgets::menu_button(ui, item.label.as_str(), |ui| {
                    flyout_ui(ui, &item.children, chosen);
                });
            });
        } else {
            let label = if item.checkable {
                format!("     {}", item.label)
            } else {
                item.label.clone()
            };
            let response = ui.add_enabled(item.enabled, egui::Button::new(label));
            if item.checkable && item.checked {
                let height = ui.text_style_height(&egui::TextStyle::Button);
                let left = response.rect.left() + ui.spacing().button_padding.x;
                bae_ui::widgets::paint_check(
                    ui.painter(),
                    egui::Rect::from_min_size(
                        egui::pos2(left, response.rect.center().y - height * 0.5),
                        egui::vec2(height, height),
                    ),
                    ui.visuals().text_color(),
                );
            }
            if response.clicked() {
                *chosen = Some(item);
            }
        }
    }
}

/// A key a page passed on as the window's events (its modifiers, then the
/// key): DOM codes name egui's keys; numpad keys become AE's numpad keys as
/// the window's own presses do (the shell's `numpad`).
pub fn page_key_events(press: &bae_cep::bridge::KeyPress) -> Option<[egui::Event; 2]> {
    use bae_ui::keymap::{NUMPAD, PAD_ENTER};
    let pad = |name: &str| NUMPAD.iter().find(|(n, ..)| *n == name).map(|(_, k, _)| *k);
    let (key, physical) = match press.code.as_str() {
        "NumpadEnter" => (egui::Key::Enter, PAD_ENTER),
        code => {
            let key = match code {
                "NumpadMultiply" => pad("PadMultiply"),
                "NumpadDivide" => pad("PadSlash"),
                "NumpadAdd" => pad("PadPlus"),
                "NumpadSubtract" => pad("PadMinus"),
                "NumpadDecimal" | "NumpadComma" => pad("PadDecimal"),
                #[cfg(target_os = "macos")]
                "NumLock" => pad("PadClear"),
                _ => match code.strip_prefix("Numpad") {
                    Some(digit) if digit.len() == 1 => pad(&format!("Pad{digit}")),
                    _ => egui::Key::from_name(code),
                },
            }?;
            (key, key)
        }
    };
    let mac = cfg!(target_os = "macos");
    let modifiers = egui::Modifiers {
        alt: press.alt,
        ctrl: press.ctrl,
        shift: press.shift,
        mac_cmd: mac && press.meta,
        command: if mac { press.meta } else { press.ctrl },
    };
    Some([
        egui::Event::ModifiersChanged(modifiers),
        egui::Event::Key {
            key,
            physical_key: Some(physical),
            pressed: press.down,
            repeat: press.repeat,
            modifiers,
        },
    ])
}

/// The parts of `rect` that menus, dialogs and floating panels lie over: the areas that
/// are drawn above `layer`.
fn over(ctx: &egui::Context, rect: egui::Rect, layer: egui::LayerId) -> Vec<egui::Rect> {
    let above: Vec<_> = ctx.memory(|m| {
        let visible = m.areas().visible_layer_ids();
        // From the lowest to the highest. (What is no area, as the dock, is below them all.)
        let own = m.layer_ids().position(|l| l == layer);
        m.layer_ids()
            .enumerate()
            .filter(|(i, l)| visible.contains(l) && own.map_or(*l != layer, |own| *i > own))
            .filter_map(|(_, l)| Some((l, m.area_rect(l.id)?)))
            .collect()
    });
    above
        .into_iter()
        .filter(|(l, _)| !bae_ui::panel::see_through(ctx, l.id))
        .map(|(l, area)| match ctx.layer_transform_to_global(l) {
            Some(moved) => (moved * area).intersect(rect),
            None => area.intersect(rect),
        })
        .filter(|area| area.width() >= 1.0 && area.height() >= 1.0)
        .collect()
}

/// `size` without `holes`, as rectangles beside each other: `[x, y, width, height]`.
pub fn without(size: [f64; 2], holes: &[[f64; 4]]) -> Vec<[f64; 4]> {
    let mut parts = vec![[0.0, 0.0, size[0], size[1]]];
    for &[hx, hy, hw, hh] in holes {
        let mut left = Vec::new();
        for [x, y, w, h] in parts {
            let (x0, y0) = (hx.clamp(x, x + w), hy.clamp(y, y + h));
            let (x1, y1) = ((hx + hw).clamp(x, x + w), (hy + hh).clamp(y, y + h));
            if x0 >= x1 || y0 >= y1 {
                left.push([x, y, w, h]);
                continue;
            }
            // Above it and below it, then at its sides.
            let around = [
                [x, y, w, y0 - y],
                [x, y1, w, y + h - y1],
                [x, y0, x0 - x, y1 - y0],
                [x1, y0, x + w - x1, y1 - y0],
            ];
            left.extend(around.into_iter().filter(|p| p[2] > 0.0 && p[3] > 0.0));
        }
        parts = left;
    }
    parts
}

/// `PlayerDebugMode` of CEP 12 is `1`: unsigned extensions load, as in AE.
#[cfg(target_os = "macos")]
fn debug_mode() -> bool {
    use objc2::AnyThread as _;
    use objc2_foundation::{NSString, NSUserDefaults};
    let defaults = NSUserDefaults::initWithSuiteName(
        NSUserDefaults::alloc(),
        Some(&NSString::from_str("com.adobe.CSXS.12")),
    );
    defaults
        .and_then(|d| d.stringForKey(&NSString::from_str("PlayerDebugMode")))
        .is_some_and(|v| v.to_string() == "1")
}

/// `PlayerDebugMode` of CEP 12 is `1` (`HKCU\Software\Adobe\CSXS.12`).
#[cfg(windows)]
fn debug_mode() -> bool {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::w;
    let mut buf = [0u16; 8];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: the buffer and its byte length are valid for the call.
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Adobe\CSXS.12"),
            w!("PlayerDebugMode"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    };
    read.is_ok() && buf[0] == u16::from(b'1') && buf[1] == 0
}

#[cfg(not(any(target_os = "macos", windows)))]
fn debug_mode() -> bool {
    false
}

/// What every page is told at the start: the host (version, UI locale,
/// skin from BAE's theme), where the system paths point, the loaded
/// extensions.
pub struct PageInfo {
    pub extensions: Arc<Extensions>,
    /// Answers the pages' synchronous calls.
    pub host: Arc<HostCalls>,
    environment: String,
    user_data: PathBuf,
    common_files: PathBuf,
    documents: PathBuf,
    executable: PathBuf,
    host_application: PathBuf,
}

impl PageInfo {
    pub fn new(extensions: Arc<Extensions>, host: Arc<HostCalls>, ae_version: &str) -> Self {
        use bae_ui::theme::color;
        // As the skin draws them (CEP panels match the host's colors).
        let rgb = |c: egui::Color32| {
            let c = bae_ui::theme::shade(c);
            [c.r(), c.g(), c.b()]
        };
        let described = bae_cep::host::Host {
            version: bae_cep::host::app_version(ae_version),
            locale: locale().to_owned(),
            skin: bae_cep::host::Skin {
                panel_background: rgb(color::PANEL),
                app_bar_background: rgb(color::TITLE_BAR),
                highlight: rgb(color::ACCENT),
                font_family: if cfg!(windows) {
                    "Segoe UI".to_owned()
                } else {
                    ".AppleSystemUIFont".to_owned()
                },
                font_size: 10.0,
            },
        };
        let home = std::env::home_dir().unwrap_or_default();
        let (user_data, common_files) = if cfg!(windows) {
            (
                std::env::var_os("APPDATA").map_or_else(|| home.clone(), PathBuf::from),
                std::env::var_os("CommonProgramFiles").map_or_else(
                    || PathBuf::from(r"C:\Program Files\Common Files"),
                    PathBuf::from,
                ),
            )
        } else {
            (
                home.join("Library/Application Support"),
                PathBuf::from("/Library/Application Support"),
            )
        };
        let executable = std::env::current_exe().unwrap_or_default();
        let host_application = if cfg!(any(target_os = "macos", windows)) {
            bae_aex::stay::host_program()
        } else {
            executable.clone()
        };
        PageInfo {
            environment: bae_cep::host::environment(&described),
            user_data,
            common_files,
            documents: home.join("Documents"),
            executable,
            host_application,
            extensions,
            host,
        }
    }

    /// `getHostEnvironment()`'s answer.
    pub fn environment(&self) -> String {
        self.environment.clone()
    }

    /// The constants of `loaded`'s page.
    pub fn constants(&self, loaded: &Loaded) -> bae_cep::bridge::PageConstants {
        use bae_cep::files::plain;
        let page = loaded
            .extension
            .main_path
            .clone()
            .unwrap_or_else(|| loaded.bundle.folder.clone());
        let curl = bae_platform::curl::program();
        bae_cep::bridge::PageConstants {
            extension_id: loaded.extension.id.clone(),
            host_environment: self.environment.clone(),
            system_paths: bae_cep::host::system_paths(
                &bae_cep::host::SystemPaths {
                    user_data: &self.user_data,
                    common_files: &self.common_files,
                    my_documents: &self.documents,
                    host_application: &self.host_application,
                },
                &loaded.bundle.folder,
            ),
            // PageInfo is prepared every frame. Build manifest JSON only
            // when a page actually needs the bridge.
            extensions: self
                .extensions
                .all()
                .iter()
                .map(|l| bae_cep::host::extension_info(&l.bundle, &l.extension))
                .collect(),
            resource_bundle: json!(loaded.bundle.messages),
            title: loaded.extension.menu.clone().unwrap_or_default(),
            host_origin: host_origin(),
            visible: !loaded.is_background(),
            node: loaded.extension.node(),
            file_access: loaded.extension.file_access(),
            platform: if cfg!(windows) { "win32" } else { "darwin" }.to_owned(),
            home: std::env::home_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            temp: std::env::temp_dir().to_string_lossy().into_owned(),
            extension_folder: plain(&loaded.bundle.folder),
            page_file: plain(&page),
            page_folder: plain(page.parent().unwrap_or(&loaded.bundle.folder)),
            arch: match std::env::consts::ARCH {
                "aarch64" => "arm64",
                "x86_64" => "x64",
                other => other,
            }
            .to_owned(),
            pid: std::process::id(),
            exec_path: plain(&self.executable),
            cwd: std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            curl: curl.to_string_lossy().into_owned(),
            curl_without_answer: bae_platform::curl::without_answer(&curl),
        }
    }
}

/// Where BAE answers pages (wry serves custom schemes as `http://<scheme>.<host>` on
/// Windows). Up to 0.2.4 the pages themselves were there.
pub const PAGE_ORIGIN: &str = if cfg!(windows) {
    "http://bae-cep.localhost"
} else {
    "bae-cep://localhost"
};

/// The first part of every path BAE answers: only the pages it opened know it, not what
/// they show from elsewhere.
pub fn page_token() -> &'static str {
    use std::hash::{BuildHasher as _, Hasher as _};
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TOKEN.get_or_init(|| {
        let one = || std::hash::RandomState::new().build_hasher().finish();
        format!("{:016x}{:016x}", one(), one())
    })
}

fn host_origin() -> String {
    format!("{PAGE_ORIGIN}/{}", page_token())
}

/// The path of the page that posts what pages kept at [`PAGE_ORIGIN`]
/// ([`bae_cep::bridge::stored_page`]).
pub const STORED_PATH: &str = "/__stored";

/// The address of the page in `file`, of the bundle in `folder`: its `file:` URL, as in CEP.
/// One with a Content Security Policy could reach nothing of BAE's from there
/// (`default-src 'self'`): BAE serves it.
pub fn page_url(folder: &std::path::Path, file: &std::path::Path) -> String {
    let policy = b"content-security-policy";
    let has_policy = |page: Vec<u8>| {
        let same = |part: &[u8]| part.eq_ignore_ascii_case(policy);
        page.windows(policy.len()).any(same)
    };
    let inside = file.strip_prefix(folder);
    match inside {
        Ok(inside) if std::fs::read(file).is_ok_and(has_policy) => {
            format!("{}/{}", host_origin(), encoded(&inside.to_string_lossy()))
        }
        _ => file_url(file),
    }
}

/// `path` with `/` between its parts, percent-encoded for a URL.
pub fn encoded(path: &str) -> String {
    let mut out = String::new();
    for b in path.replace('\\', "/").bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/:".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The address of `file` as in CEP: a `file:` URL. Pages cut their folder out of it.
fn file_url(file: &std::path::Path) -> String {
    let text = bae_cep::files::plain(file).replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    let start = match text {
        t if t.starts_with("//") => "file:",
        t if t.starts_with('/') => "file://",
        _ => "file:///",
    };
    start.to_owned() + &encoded(text)
}

/// The pages' synchronous calls (`cep.fs`, `cep.process`, `cep.util`,
/// Node's `fs` and `child_process`): `/__host/<path>` with a JSON body,
/// answered with CEP's `{err, data}`. Programs' output goes to their page
/// through the outbox, which the shell empties when woken.
pub struct HostCalls {
    #[cfg(any(target_os = "macos", windows))]
    owners: Mutex<HashMap<PanelId, std::sync::Weak<winit::window::Window>>>,
    #[cfg(any(target_os = "macos", windows))]
    pub refocus: Mutex<Option<PanelId>>,
    processes: bae_cep::process::Processes,
    outbox: Arc<Mutex<Vec<(PanelId, String)>>>,
    pub wake: Arc<dyn Fn() + Send + Sync>,
    /// What pages posted, in order.
    posted: Mutex<Vec<(PanelId, String)>>,
    /// What pages kept up to 0.2.4 ([`Self::keep_stored`]).
    stored: Option<PathBuf>,
}

/// The handles a page can use live only as long as its WebView.
pub struct PageCalls {
    host: Arc<HostCalls>,
    panel: PanelId,
    network: Option<Arc<bae_cep::net::Network>>,
    files: Option<bae_cep::descriptors::Descriptors>,
}

impl PageCalls {
    /// The page posted `message`: the shell takes it when woken.
    pub fn post(&self, message: String) {
        let mut posted = self.host.posted.lock().unwrap();
        posted.push((self.panel.clone(), message));
        drop(posted);
        (self.host.wake)();
    }

    pub fn call(&self, path: &str, body: &[u8]) -> Option<serde_json::Value> {
        if let Some(op) = path.strip_prefix("net/") {
            let net = self.network.as_ref()?;
            let args = bae_model::read_json(body).ok()?;
            return Some(net.call(op, &args));
        }
        if let Some(op) = path.strip_prefix("fd/") {
            let files = self.files.as_ref()?;
            let args = bae_model::read_json(body).ok()?;
            return Some(files.call(op, &args));
        }
        self.host.call(&self.panel, path, body)
    }
}

impl HostCalls {
    #[cfg(any(target_os = "macos", windows))]
    pub fn set_parent(&self, panel: &PanelId, parent: Option<&Arc<winit::window::Window>>) {
        let mut owners = self.owners.lock().unwrap();
        if let Some(window) = parent {
            owners.insert(panel.clone(), Arc::downgrade(window));
        } else {
            owners.remove(panel);
        }
    }

    pub fn page(self: &Arc<Self>, panel: &PanelId, node: bool) -> Arc<PageCalls> {
        let network = node.then(|| {
            let (outbox, wake, panel) = (self.outbox.clone(), self.wake.clone(), panel.clone());
            bae_cep::net::Network::new(move |event| {
                let script = format!("window.__baeSocket({event});");
                outbox.lock().unwrap().push((panel.clone(), script));
                wake();
            })
        });
        Arc::new(PageCalls {
            host: self.clone(),
            panel: panel.clone(),
            network,
            files: node.then(bae_cep::descriptors::Descriptors::default),
        })
    }

    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        HostCalls {
            #[cfg(any(target_os = "macos", windows))]
            owners: Mutex::default(),
            #[cfg(any(target_os = "macos", windows))]
            refocus: Mutex::default(),
            processes: Default::default(),
            outbox: Default::default(),
            wake: Arc::new(wake),
            posted: Mutex::default(),
            stored: None,
        }
    }

    /// Moves what pages kept at [`PAGE_ORIGIN`] through `file`, once.
    pub fn moving_stored(self, file: PathBuf) -> Self {
        HostCalls {
            stored: Some(file),
            ..self
        }
    }

    /// Whether what pages kept is still to be asked for.
    pub fn wants_stored(&self) -> bool {
        self.stored.as_ref().is_some_and(|f| !f.exists())
    }

    /// What pages kept at [`PAGE_ORIGIN`]: the first page of a file gets it (`stored/take`).
    pub fn keep_stored(&self, items: &std::collections::BTreeMap<String, String>) {
        let Some(file) = self.stored.as_ref().filter(|_| self.wants_stored()) else {
            return;
        };
        let text = json!(items).to_string();
        if let Err(error) = std::fs::write(file, text) {
            tracing::warn!("{}: {error}", file.display());
        }
    }

    /// What pages posted since the last call.
    pub fn take_posted(&self) -> Vec<(PanelId, String)> {
        std::mem::take(&mut self.posted.lock().unwrap())
    }

    /// Scripts to run in pages since the last call (programs' output).
    pub fn take_outbox(&self) -> Vec<(PanelId, String)> {
        std::mem::take(&mut self.outbox.lock().unwrap())
    }

    /// The answer to `path` (`fs/readFile`, `process/create`,
    /// `util/openURL`) from `panel`'s page; `None` for an unknown path.
    pub fn call(&self, panel: &PanelId, path: &str, body: &[u8]) -> Option<serde_json::Value> {
        let args: serde_json::Value = bae_model::read_json(body).unwrap_or(json!({}));
        if path == "stored/take" {
            let read = |file: &PathBuf| {
                let items = bae_model::read_json::<serde_json::Value>(&std::fs::read(file).ok()?);
                std::fs::write(file, "{}").ok()?;
                items.ok()
            };
            let items = self.stored.as_ref().and_then(read);
            return Some(json!({ "err": 0, "data": items.unwrap_or(json!({})) }));
        }
        if let Some(op) = path.strip_prefix("fs/") {
            let result = bae_cep::fs::call(op, &args);
            if op == "readFile" {
                tracing::debug!(target: "bae_cep_calls", panel = panel.as_str(),
                    err = result["err"].as_i64(), bytes = result["data"].as_str().map(str::len),
                    base64 = args["encoding"] == "Base64", "CEP readFile response");
            } else if result["err"] != 0
                && matches!(
                    op,
                    "writeFile"
                        | "makedir"
                        | "rename"
                        | "readdir"
                        | "stat"
                        | "deleteFile"
                        | "chmod"
                )
            {
                tracing::debug!(target: "bae_cep_calls", panel = panel.as_str(),
                    op, err = result["err"].as_i64(), "CEP file operation failed");
            }
            return Some(result);
        }
        if let Some(op) = path.strip_prefix("files/") {
            let result = bae_cep::files::call(op, &args);
            if let Some(err) = result["err"].as_str() {
                // Paths and even unknown method names are supplied by the page.
                tracing::debug!(target: "bae_cep_calls", panel = panel.as_str(),
                    checking = matches!(op, "access" | "stat" | "lstat"), err, "Node file operation failed");
            }
            return Some(result);
        }
        if let Some(op) = path.strip_prefix("process/") {
            return Some(self.process(panel, op, &args));
        }
        #[cfg(any(target_os = "macos", windows))]
        if let Some(kind) = path.strip_prefix("dialog/") {
            // The picker runs a nested OS event loop. Keep the owner alive,
            // but never hold a lock while waiting for the user.
            let owner = self
                .owners
                .lock()
                .unwrap()
                .get(panel)
                .and_then(std::sync::Weak::upgrade);
            let result = file_dialog(kind, &args, owner.as_deref());
            *self.refocus.lock().unwrap() = Some(panel.clone());
            (self.wake)();
            if kind == "open" {
                tracing::debug!(target: "bae_cep_calls", panel = panel.as_str(),
                    count = result["data"].as_array().map(Vec::len), "CEP open response");
            }
            return Some(result);
        }
        match path {
            "util/zlib" => Some(bae_cep::node::zlib(&args)),
            "util/hash" => Some(bae_cep::node::hash(&args)),
            "util/env" => Some(bae_cep::node::env()),
            "util/pbkdf2" => Some(bae_cep::node::pbkdf2(&args)),
            "util/scrypt" => Some(bae_cep::node::scrypt(&args)),
            "util/aes" => Some(bae_cep::node::aes(&args)),
            "util/power" => Some(bae_cep::node::power(&args)),
            "util/system" => Some(json!({ "err": 0, "data": computer() })),
            "util/openURL" => {
                let url = args.get("url").and_then(|u| u.as_str()).unwrap_or("");
                let web = ["http://", "https://", "mailto:"]
                    .iter()
                    .any(|scheme| url.starts_with(scheme));
                tracing::debug!(target: "bae_cep_calls", panel = panel.as_str(),
                    allowed = web, "CEP openURL request");
                if !web {
                    return Some(json!({ "err": 201 }));
                }
                bae_platform::open(std::path::Path::new(url));
                Some(json!({ "err": 0 }))
            }
            _ => None,
        }
    }
}

/// What Node's `os` says of the computer.
fn computer() -> serde_json::Value {
    use bae_platform::{memory, system};
    let about = system::system();
    let connections: Vec<_> = system::addresses()
        .iter()
        .map(|a| {
            let hardware = a.hardware.map(|b| format!("{b:02x}")).join(":");
            json!({
                "name": a.connection, "address": a.address.to_string(), "prefix": a.prefix,
                "v6": a.address.is_ipv6(), "mac": hardware, "internal": a.internal,
                "scope": a.scope,
            })
        })
        .collect();
    json!({
        "hostname": about.hostname, "release": about.release, "version": about.version,
        "processor": about.processor, "total": memory::total_bytes(),
        "free": memory::reclaimable_bytes(), "load": system::load(), "uptime": system::uptime(),
        "addresses": connections,
    })
}

/// `cep.fs.showOpenDialog(Ex)` / `showSaveDialogEx`: the system's file
/// picker (modal; the page waits for it). `kind` is `open` or `save`.
#[cfg(any(target_os = "macos", windows))]
fn file_dialog(
    kind: &str,
    args: &serde_json::Value,
    owner: Option<&winit::window::Window>,
) -> serde_json::Value {
    let text = |key: &str| args.get(key).and_then(|v| v.as_str()).unwrap_or("");
    let _away = crate::shell::in_a_window();
    let mut dialog = rfd::FileDialog::new();
    if let Some(owner) = owner {
        dialog = dialog.set_parent(owner);
    }
    if !text("title").is_empty() {
        dialog = dialog.set_title(text("title"));
    }
    if !text("initialPath").is_empty() {
        dialog = dialog.set_directory(text("initialPath"));
    }
    let types: Vec<String> = args
        .get("fileTypes")
        .and_then(|t| t.as_array())
        .map(|t| {
            t.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if !types.is_empty() {
        dialog = dialog.add_filter(text("friendlyFilePrefix"), &types);
    }
    let paths: Vec<std::path::PathBuf> = if kind == "save" {
        if !text("defaultName").is_empty() {
            dialog = dialog.set_file_name(text("defaultName"));
        }
        dialog.save_file().into_iter().collect()
    } else if args.get("chooseDirectory").and_then(|v| v.as_bool()) == Some(true) {
        dialog.pick_folder().into_iter().collect()
    } else if args.get("allowMultiple").and_then(|v| v.as_bool()) == Some(true) {
        dialog.pick_files().unwrap_or_default()
    } else {
        dialog.pick_file().into_iter().collect()
    };
    let paths: Vec<String> = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    if kind == "save" {
        json!({ "err": 0, "data": paths.first().cloned().unwrap_or_default() })
    } else {
        json!({ "err": 0, "data": paths })
    }
}

impl HostCalls {
    fn process(&self, panel: &PanelId, op: &str, args: &serde_json::Value) -> serde_json::Value {
        use bae_cep::process::{Characters, Output, Start};
        let pid = args.get("pid").and_then(|p| p.as_u64()).unwrap_or(0) as u32;
        let flag = |ok: bool| json!({ "err": if ok { 0 } else { 1 } });
        // Node's pages take what programs write as bytes, `cep.process` as text.
        let bytes = args["bytes"] == true;
        let encoded = |bytes: &[u8]| json!(bae_cep::fs::base64_encode(bytes));
        let failed = |start: &bae_cep::process::Start, error: std::io::Error| {
            tracing::info!("CEP panel: {:?}: {error}", start.args.first());
            json!({ "err": bae_cep::fs::err::NOT_FOUND, "code": bae_cep::files::code(&error) })
        };
        match op {
            "isRunning" => json!({ "err": 0, "data": self.processes.is_running(pid) }),
            "terminate" => flag(self.processes.terminate(pid)),
            "waitfor" => {
                self.processes.wait(pid);
                json!({ "err": 0 })
            }
            "signal" => {
                let signal = args["signal"].as_i64().and_then(|s| i32::try_from(s).ok());
                let done = bae_platform::process::signal(pid, signal.unwrap_or(15));
                match done {
                    Ok(()) => json!({ "err": 0 }),
                    Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                        json!({ "err": "EPERM" })
                    }
                    Err(_) => json!({ "err": "ESRCH" }),
                }
            }
            "stdin" => {
                let data = args["data"].as_str().unwrap_or("");
                let data = match bytes {
                    true => bae_cep::fs::base64_decode(data).unwrap_or_default(),
                    false => data.as_bytes().to_vec(),
                };
                flag(self.processes.write_stdin(pid, &data).is_ok())
            }
            "stdinEnd" => {
                self.processes.end_stdin(pid);
                json!({ "err": 0 })
            }
            "create" => {
                let start = Start::asked(args);
                let (outbox, wake, panel) = (self.outbox.clone(), self.wake.clone(), panel.clone());
                let text = Mutex::new([Characters::default(), Characters::default()]);
                let created = self.processes.create(&start, move |pid, output| {
                    let written = |i: usize, data: &[u8]| match bytes {
                        true => encoded(data),
                        false => json!(text.lock().unwrap()[i].text(data)),
                    };
                    let (kind, data) = match output {
                        Output::Stdout(data) => ("stdout", written(0, &data)),
                        Output::Stderr(data) => ("stderr", written(1, &data)),
                        Output::Quit { ended, open } if bytes => (
                            "quit",
                            json!({ "code": ended.code, "signal": ended.signal, "open": open }),
                        ),
                        Output::Quit { ended, .. } => ("quit", json!(ended.code.unwrap_or(-1))),
                        Output::Closed => ("closed", json!(null)),
                    };
                    let script = format!("window.__bae_cep.process({pid}, \"{kind}\", {data});");
                    outbox.lock().unwrap().push((panel.clone(), script));
                    wake();
                });
                match created {
                    Ok(pid) => json!({ "err": 0, "data": pid }),
                    Err(error) => failed(&start, error),
                }
            }
            "run" => {
                let start = Start::asked(args);
                let input = args["input"].as_str().and_then(bae_cep::fs::base64_decode);
                let limit = args["timeout"].as_u64().filter(|ms| *ms > 0);
                let limit = limit.map(std::time::Duration::from_millis);
                match bae_cep::process::run(&start, input.unwrap_or_default(), limit) {
                    Ok(ran) => json!({ "err": 0, "data": {
                        "pid": ran.pid, "code": ran.ended.code, "signal": ran.ended.signal,
                        "late": ran.late,
                        "stdout": encoded(&ran.stdout), "stderr": encoded(&ran.stderr),
                    } }),
                    Err(error) => failed(&start, error),
                }
            }
            _ => json!({ "err": bae_cep::fs::err::INVALID_PARAMS }),
        }
    }
}

/// The page's file for a request `path` (`/client/index.html`) inside the
/// extension's bundle, and its content type; `None` outside the bundle or
/// when it does not exist.
pub fn page_file(bundle: &std::path::Path, path: &str) -> Option<(Vec<u8>, &'static str)> {
    let decoded = percent_decode(path.trim_start_matches('/'));
    let relative = std::path::Path::new(&decoded);
    if relative
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    let file = bundle.join(relative);
    Some((std::fs::read(&file).ok()?, content_type(&file)))
}

/// A local file a page reads by `file:` URL (`/__file/<percent-encoded
/// path>`, manifests with `--allow-file-access-from-files`).
pub fn local_file(encoded: &str) -> Option<(Vec<u8>, &'static str)> {
    let file = std::path::PathBuf::from(percent_decode(encoded));
    Some((std::fs::read(&file).ok()?, content_type(&file)))
}

pub fn content_type(file: &std::path::Path) -> &'static str {
    let ext = file
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" | "jsx" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "xml" => "application/xml; charset=utf-8",
        "txt" | "properties" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = text
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_preview_geometry_is_bounded_and_leaves_page_menus_in_front() {
        let mut data = json!({"area":[0.25,0.25,0.5,0.5],"over":[[0.25,0.25,0.25,0.25]]});
        let surface = PanelSurface::parse(&mut data).unwrap();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let mut cuts = Vec::new();
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200., 100.));
            surface.paint(ui, rect, &mut cuts);
            assert!(cuts.iter().all(|r| rect.contains_rect(*r)));
            assert!(!cuts.iter().any(|r| r.contains(egui::pos2(60., 30.))));
            assert_eq!(cuts.iter().map(|r| r.area()).sum::<f32>(), 3750.);
        });
        output.textures_delta.clear();
        assert!(PanelSurface::parse(&mut json!({"area":[0,0,-1,1],"over":[]})).is_none());
        assert!(
            PanelSurface::parse(&mut json!({"area":[0,0,1,1],"over":vec![[0,0,1,1];17]})).is_none()
        );
    }

    #[test]
    fn the_first_page_warning_already_paints_its_message() {
        let ctx = bae_ui::testing::ctx_with_fonts();
        let frame = Frame::default();
        let panel = PanelId::new("cep.a");
        let alert = bae_ui::dialog::Alert::ok(bae_ui::dialog::AlertKind::Warning, "Panel notice");
        // A floating viewport can measure and paint in one outer frame.
        frame.begin_warning(Some(&panel), &alert);
        let mut out = ctx.run_ui(Default::default(), |ui| {
            assert!(frame.warning_over(ui.ctx(), &panel));
        });
        out.textures_delta.clear();
        assert_eq!(frame.end_warning(), Some((true, None)));
        assert!(out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == alert.message)
        }));
    }

    /// Frames that nobody took what they drew from, as while an edge of the window is dragged: only
    /// the last one's places are there, and what was chosen in any of them.
    #[test]
    fn a_frame_has_its_own_places_only() {
        let frame = Frame::default();
        let place = |x: f32| Placement {
            panel: "cep.a".into(),
            key: "cep.a".into(),
            rect: egui::Rect::from_min_size(egui::pos2(x, 0.0), egui::vec2(100.0, 50.0)),
            over: Vec::new(),
            inert: false,
            viewport: egui::ViewportId::ROOT,
        };
        for x in [10.0, 20.0, 30.0] {
            frame.begin();
            frame.drawn.lock().unwrap().placements.push(place(x));
        }
        let chosen = ("cep.a".into(), "one".to_owned(), "One".to_owned());
        frame.drawn.lock().unwrap().chosen.push(chosen);
        frame.begin();
        frame.drawn.lock().unwrap().placements.push(place(40.0));
        assert_eq!(frame.placements(), [place(40.0)]);
        let drawn = frame.take();
        assert_eq!(
            (drawn.placements, drawn.chosen.len()),
            (vec![place(40.0)], 1)
        );
    }

    /// AE 26.2.1: a panel of 420 × 300 and one of 900 × 600 both open with a page of 636 × 453.
    #[test]
    fn panels_open_at_one_size_the_first_time() {
        let of = |kind: &str, size: &str| {
            let text = format!(
                r#"<ExtensionManifest ExtensionBundleId="a"><ExtensionList><Extension Id="a.b"/></ExtensionList>
                <DispatchInfoList><Extension Id="a.b"><DispatchInfo><Resources><MainPath>./i.html</MainPath></Resources>
                <UI><Type>{kind}</Type><Menu>B</Menu><Geometry>{size}</Geometry></UI></DispatchInfo></Extension></DispatchInfoList>
                </ExtensionManifest>"#
            );
            let bundle = bae_cep::manifest::parse(
                std::path::Path::new("/a"),
                &text,
                &HashMap::new(),
                "AEFT",
            )
            .unwrap();
            open_params("k", &bundle.extensions[0])["float"].clone()
        };
        let sized = |w: u32, h: u32| format!("<Size><Width>{w}</Width><Height>{h}</Height></Size>");
        for size in [sized(420, 300), sized(900, 600), String::new()] {
            assert_eq!(of("Panel", &size), json!([636, 453]), "{size}");
        }
        assert_eq!(of("Modeless", &sized(512, 256)), json!([512, 256]));
    }

    #[test]
    fn a_page_keeps_what_nothing_lies_over() {
        let size = [100.0, 50.0];
        let area = |parts: &[[f64; 4]]| parts.iter().map(|p| p[2] * p[3]).sum::<f64>();
        assert_eq!(without(size, &[]), [[0.0, 0.0, 100.0, 50.0]]);
        // At a corner, and a second one over a part of it.
        let holes = [[80.0, -5.0, 40.0, 25.0], [90.0, 10.0, 10.0, 20.0]];
        let parts = without(size, &holes);
        assert_eq!(area(&parts), 5000.0 - 400.0 - 100.0, "{parts:?}");
        for [x, y, w, h] in &parts {
            assert!(*x >= 0.0 && *y >= 0.0 && x + w <= 100.0 && y + h <= 50.0);
        }
        // In the middle: four parts around it.
        assert_eq!(without(size, &[[40.0, 20.0, 10.0, 10.0]]).len(), 4);
        // Beside it, and all of it.
        assert_eq!(area(&without(size, &[[100.0, 0.0, 9.0, 9.0]])), 5000.0);
        assert!(without(size, &[[-1.0, -1.0, 200.0, 200.0]]).is_empty());
    }

    #[test]
    fn pages_have_file_addresses_as_in_cep() {
        let of = |p: &str| file_url(std::path::Path::new(p));
        assert_eq!(
            of("/Library/Application Support/客户 #1/index.html"),
            "file:///Library/Application%20Support/%E5%AE%A2%E6%88%B7%20%231/index.html"
        );
        assert_eq!(
            of(r"C:\Program Files\a\b.html"),
            "file:///C:/Program%20Files/a/b.html"
        );
        assert_eq!(of(r"\\nas\share\b.html"), "file://nas/share/b.html");
        assert_eq!(of(r"\\?\UNC\nas\share\b.html"), "file://nas/share/b.html");
        assert_eq!(
            of(r"\\?\c:\示例 1\a.html"),
            "file:///c:/%E7%A4%BA%E4%BE%8B%201/a.html"
        );

        // One that may reach only its own origin stays at BAE's.
        let dir = tempfile::tempdir().unwrap();
        let page = dir.path().join("panel 1/index.html");
        std::fs::create_dir(page.parent().unwrap()).unwrap();
        std::fs::write(&page, "<title>one</title>").unwrap();
        assert_eq!(page_url(dir.path(), &page), file_url(&page));
        let policy = r#"<meta http-equiv="content-security-policy" content="default-src 'self'">"#;
        std::fs::write(&page, policy).unwrap();
        let ours = format!("{PAGE_ORIGIN}/{}/panel%201/index.html", page_token());
        assert_eq!(page_url(dir.path(), &page), ours);
    }

    /// What pages kept at the address BAE served them from before goes to the first page
    /// of a file, once.
    #[test]
    fn what_pages_kept_is_moved_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cep-stored.json");
        let host = HostCalls::new(|| {}).moving_stored(file.clone());
        let take = || host.call(&PanelId::new("p"), "stored/take", b"{}").unwrap()["data"].clone();
        assert!(host.wants_stored());
        assert_eq!(take(), json!({}));
        assert!(host.wants_stored(), "nothing was asked for yet");
        let items = |v: &str| [("token".to_owned(), v.to_owned())].into();
        host.keep_stored(&items("a"));
        host.keep_stored(&items("b"));
        assert!(!host.wants_stored());
        assert_eq!((take(), take()), (json!({ "token": "a" }), json!({})));
        host.keep_stored(&items("c"));
        assert_eq!(take(), json!({}));
        assert!(!HostCalls::new(|| {}).wants_stored());
    }

    #[test]
    fn page_keys_are_window_keys() {
        let press = |code: &str| bae_cep::bridge::KeyPress {
            code: code.into(),
            down: true,
            repeat: false,
            alt: false,
            ctrl: false,
            shift: true,
            meta: false,
        };
        let key = |code: &str| match page_key_events(&press(code)) {
            Some(
                [
                    _,
                    egui::Event::Key {
                        key,
                        physical_key,
                        modifiers,
                        ..
                    },
                ],
            ) => {
                assert!(modifiers.shift);
                Some((key, physical_key.unwrap()))
            }
            _ => None,
        };
        assert_eq!(key("KeyV"), Some((egui::Key::V, egui::Key::V)));
        assert_eq!(key("Space"), Some((egui::Key::Space, egui::Key::Space)));
        assert_eq!(key("Numpad1"), Some((egui::Key::F27, egui::Key::F27)));
        assert_eq!(
            key("NumpadEnter"),
            Some((egui::Key::Enter, bae_ui::keymap::PAD_ENTER))
        );
        assert_eq!(key("Lang1"), None);
    }

    /// `file:` URLs of pages with `--allow-file-access-from-files` come as
    /// `/__file/<encodeURIComponent(path)>`.
    #[test]
    fn local_files_by_their_encoded_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("状态 1.json");
        std::fs::write(&file, "{}").unwrap();
        let encoded: String = file
            .to_string_lossy()
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        assert_eq!(
            local_file(&encoded),
            Some((b"{}".to_vec(), "application/json; charset=utf-8"))
        );
        assert_eq!(local_file("%2Fno%2Fsuch%20file"), None);
    }

    #[test]
    fn pages_are_served_from_their_bundle_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("client 1")).unwrap();
        std::fs::write(dir.path().join("client 1/索引.html"), "<p>hi</p>").unwrap();
        let (bytes, mime) = page_file(dir.path(), "/client%201/%E7%B4%A2%E5%BC%95.html").unwrap();
        assert_eq!(
            (bytes.as_slice(), mime),
            (b"<p>hi</p>".as_slice(), "text/html; charset=utf-8")
        );
        assert!(page_file(dir.path(), "/../secret.txt").is_none());
        assert!(page_file(dir.path(), "/client%201/missing.js").is_none());
    }

    /// As in CEP, a page reads and writes files whatever AE's scripting
    /// preference says (it governs ExtendScript only). `cep.util` opens web
    /// URLs only.
    #[test]
    fn host_calls_read_and_write_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "hi").unwrap();
        let host = HostCalls::new(|| {});
        let panel = PanelId::new("cep.70");
        let body = |v: serde_json::Value| v.to_string().into_bytes();
        let path = file.to_string_lossy().into_owned();
        let read = host.call(&panel, "fs/readFile", &body(json!({ "path": path })));
        assert_eq!(read, Some(json!({"err": 0, "data": "hi"})));
        let write = body(json!({ "path": path, "data": "new" }));
        assert_eq!(host.call(&panel, "fs/writeFile", &write).unwrap()["err"], 0);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        let url = body(json!({ "url": "file:///etc/passwd" }));
        assert_eq!(host.call(&panel, "util/openURL", &url).unwrap()["err"], 201);
        assert_eq!(host.call(&panel, "nope", b"{}"), None);
    }
}
