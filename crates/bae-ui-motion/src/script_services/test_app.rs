//! The app's scripts without its window: what a script answers.

use bae_model::{AuthorId, CommandRegistry, DynCommand, Stage};
use bae_script::{RUN_SCRIPT, ScriptReport};
use serde_json::{Value, json};

pub(crate) struct App {
    pub app: bae_app::App,
    reg: CommandRegistry,
    pub stage: Stage,
}

impl App {
    /// `setup` is run first.
    pub fn new(setup: &str) -> Self {
        let mut b = bae_app::AppBuilder::new();
        b.add_module(bae_motion::MotionModule)
            .add_module(bae_ui::UiModule)
            .add_module(crate::MotionUiModule);
        let mut app = b.build();
        let mut reg = CommandRegistry::with_builtins();
        for e in app.registry::<dyn DynCommand>().snapshot().iter() {
            let _ = reg.register_dyn(e.item().clone());
        }
        let mut this = Self {
            app,
            reg,
            stage: Stage::new(),
        };
        this.run(setup);
        this
    }

    pub fn script(&mut self, source: &str) -> ScriptReport {
        let source = format!(
            r#"function no(f) {{ try {{ f(); return "taken"; }} catch (e) {{ return e.message.replace("After Effects error: ", ""); }} }}
               {source}"#
        );
        let author = AuthorId::new("user:test").unwrap();
        let out = self
            .reg
            .execute(
                &mut self.stage,
                &author,
                RUN_SCRIPT,
                json!({"source": source}),
            )
            .unwrap();
        serde_json::from_value(out.output).unwrap()
    }

    pub fn run(&mut self, source: &str) -> Value {
        let r = self.script(source);
        assert_eq!(r.error, None, "{source}");
        r.result
    }
}

/// Numbers alike, whether whole or not.
fn same(got: &Value, want: &Value) -> bool {
    match (got, want) {
        (Value::Number(a), Value::Number(b)) => {
            (a.as_f64().unwrap() - b.as_f64().unwrap()).abs() < 1e-6
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same(v, w)))
        }
        _ => got == want,
    }
}

#[track_caller]
pub(crate) fn check(got: &Value, want: &Value) {
    assert!(same(got, want), "got {got}\nwant {want}");
}

#[test]
fn scripts_find_registered_plugin_commands() {
    use super::{Desktop, Menus};
    use bae_app::Owner;
    use bae_script::ScriptApplication;
    use bae_ui::MenuItemSpec;
    let mut a = App::new("");
    let items = a.app.registry::<MenuItemSpec>();
    let action = "motion.plugin.command";
    let add = |key: &str, title: &str, effect: u32, enabled: bool| {
        let spec = MenuItemSpec::new(&["Layer"], title, action)
            .params(json!({"plugin":"Sample.plugin","effect":effect,"id":16}))
            .enabled_when(move |_| enabled);
        items.register(Owner::plugin("test"), key, spec).unwrap();
    };
    add("one", "Sample A", 1, true);
    add("two", "Sample B", 2, false);
    add("separator", "-", 3, true);
    let lookup = "app.findMenuCommandId('Sample A')";
    let start = std::time::Instant::now();
    let id = a.run(lookup).as_f64().unwrap() as u64;
    println!("lookup with script startup: {:?}", start.elapsed());
    assert_ne!(id, 0);
    assert_ne!(id, 16);
    let other = a.run("app.findMenuCommandId('Sample B')").as_f64().unwrap() as u64;
    assert_ne!(other, 0);
    assert_ne!(other, id);
    check(&a.run("app.findMenuCommandId('-')"), &json!(0));
    check(&a.run("app.findMenuCommandId('Undo')"), &json!(16));
    let author = AuthorId::new("user:test").unwrap();
    let mut args = json!({"source": "app.executeCommand(app.findMenuCommandId('Sample A')); 42", "waits":true, "interactive":true});
    let mut run = |args: Value| {
        let out = a
            .reg
            .execute(&mut a.stage, &author, RUN_SCRIPT, args)
            .unwrap();
        serde_json::from_value::<ScriptReport>(out.output).unwrap()
    };
    let report = run(args.clone());
    let waits = report
        .waits
        .as_ref()
        .unwrap_or_else(|| panic!("{report:?}"));
    assert_eq!(waits.menu, id);
    waits.goes_on(&mut args);
    check(&run(args).result, &json!(42));
    let desktop = a.app.resource::<Desktop>().unwrap();
    let menus = a.app.resource::<Menus>().unwrap();
    let step = bae_model::UndoGroup::new();
    let choose = |number| menus.chosen(&a.stage, a.app.resources(), number, step);
    let scope = bae_script::RunScope::default();
    let call = |op, args| desktop.call(&scope, &a.stage, op, &args).unwrap();
    let find = || call("menuId", json!({"name":"Sample A"}));
    let start = std::time::Instant::now();
    for _ in 0..100 {
        assert_eq!(find(), id);
    }
    println!("100 lookups: {:?}", start.elapsed());
    assert_eq!(call("menuItem", json!({"id":id}))["action"], action);
    let chosen = choose(id).unwrap();
    assert_eq!(chosen.id, action);
    assert_eq!(chosen.params["effect"], 1);
    assert_eq!(chosen.params["id"], 16);
    assert_eq!(bae_ui::action::step_of(&chosen), Some(step));
    assert!(choose(other).is_none());
    let (send, received) = std::sync::mpsc::channel();
    desktop.use_actions(move |inv| send.send(inv).unwrap());
    let post = |id| call("post", json!({"op":"menu","args":{"id":id}}));
    post(other);
    post(id);
    assert_eq!(received.try_recv().unwrap().params["effect"], 1);
    assert!(received.try_recv().is_err());
    items.unregister("one");
    add("one", "Replacement", 4, true);
    assert_eq!(find(), 0);
    assert!(choose(id).is_none());
    assert!(call("menuItem", json!({"id":id})).is_null());
    add("moved", "Sample A", 1, true);
    assert_eq!(find(), id);
}

#[test]
fn scripts_find_cep_extension_and_scriptui_panel_commands() {
    use super::Menus;
    use bae_app::Owner;
    use bae_ui::MenuItemSpec;
    let mut a = App::new("");
    let items = a.app.registry::<MenuItemSpec>();
    let owner = Owner::plugin("test");
    items
        .register(
            owner.clone(),
            "menu.window.cep.ac",
            MenuItemSpec::new(
                &["Window", "Extensions"],
                "Animation Composer",
                bae_ui::action::ids::OPEN_PANEL,
            )
            .literal()
            .params(json!({"id": "cep.ac", "float": [636, 453]})),
        )
        .unwrap();
    items
        .register(
            owner.clone(),
            "menu.window.cep.modal",
            MenuItemSpec::new(&["Window", "Extensions"], "AC Modal", "cep.open_modal")
                .literal()
                .params(json!({"id": "cep.modal"})),
        )
        .unwrap();
    items
        .register(
            owner,
            "menu.window.scriptui.tool",
            MenuItemSpec::new(&["Window"], "MyTool.jsx", bae_ui::action::ids::OPEN_PANEL)
                .params(json!({"id": "scriptui.6d79"})),
        )
        .unwrap();

    let cep_id = a
        .run("app.findMenuCommandId('Animation Composer')")
        .as_f64()
        .unwrap() as u64;
    let modal_id = a.run("app.findMenuCommandId('AC Modal')").as_f64().unwrap() as u64;
    let panel_id = a.run("app.findMenuCommandId('MyTool.jsx')").as_f64().unwrap() as u64;
    assert_ne!(cep_id, 0);
    assert_ne!(modal_id, 0);
    assert_ne!(panel_id, 0);
    assert_ne!(cep_id, modal_id);
    assert_ne!(cep_id, panel_id);

    let menus = a.app.resource::<Menus>().unwrap();
    let step = bae_model::UndoGroup::new();
    let cep_inv = menus
        .chosen(&a.stage, a.app.resources(), cep_id, step)
        .unwrap();
    assert_eq!(cep_inv.id, bae_ui::action::ids::OPEN_PANEL);
    assert_eq!(cep_inv.params["id"], "cep.ac");
    let panel_inv = menus
        .chosen(&a.stage, a.app.resources(), panel_id, step)
        .unwrap();
    assert_eq!(panel_inv.id, bae_ui::action::ids::OPEN_PANEL);
    assert_eq!(panel_inv.params["id"], "scriptui.6d79");
}
