use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rhai::{Dynamic, Engine, ImmutableString, Scope, AST};

use crate::action::{CursorStyle, EditorAction};
use crate::key::KeySpec;
use crate::permission::{filter_actions, Capabilities, Capability};

/// Metadata about a registered command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandInfo {
    pub title: String,
    pub description: String,
    pub fn_name: String,
}

/// A snapshot of the editor, exposed to scripts as global constants.
#[derive(Debug, Clone, Default)]
pub struct EditorContext {
    pub cursor: usize,
    pub selection_start: usize,
    pub selection_end: usize,
    pub has_selection: bool,
    pub selected_text: String,
    pub line: usize,
    pub col: usize,
    pub doc_len: usize,
    pub line_count: usize,
    pub file_name: String,
    pub language: String,
    /// The name of the active color theme, e.g. `dark` or `monokai`.
    pub theme: String,
    /// The whole buffer as text (not just the selection).
    pub doc_text: String,
}

type Queue = Arc<Mutex<Vec<EditorAction>>>;
type Commands = Arc<Mutex<BTreeMap<String, CommandInfo>>>;
type Keybinds = Arc<Mutex<Vec<(KeySpec, String)>>>;
type ActiveCaps = Arc<Mutex<Capabilities>>;
type Registered = Arc<Mutex<Vec<String>>>;

/// One compiled plugin, kept separate so its capability grant can be enforced
/// when one of its commands runs.
struct LoadedPlugin {
    name: String,
    ast: AST,
    caps: Capabilities,
}

/// Loads Rhai plugins and runs their commands against the editor.
pub struct PluginHost {
    engine: Engine,
    plugins: Vec<LoadedPlugin>,
    sources: Vec<(String, String, Capabilities)>,
    commands: Commands,
    keybindings: Keybinds,
    queue: Queue,
    /// Capabilities active while plugin top-level code runs (registration).
    active_caps: ActiveCaps,
    /// Command titles registered by the plugin currently being loaded.
    registered_here: Registered,
    /// Command title → index into `plugins`.
    owners: BTreeMap<String, usize>,
    /// Errors encountered while loading or running plugins.
    pub errors: Vec<String>,
    /// Capabilities requested but denied during the last run.
    pub denied: Vec<Capability>,
}

impl Default for PluginHost {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginHost {
    /// Creates a host with the editor API installed but no plugins loaded.
    pub fn new() -> Self {
        let queue: Queue = Arc::new(Mutex::new(Vec::new()));
        let commands: Commands = Arc::new(Mutex::new(BTreeMap::new()));
        let keybindings: Keybinds = Arc::new(Mutex::new(Vec::new()));
        let active_caps: ActiveCaps = Arc::new(Mutex::new(Capabilities::all()));
        let registered_here: Registered = Arc::new(Mutex::new(Vec::new()));
        let engine = build_engine(
            queue.clone(),
            commands.clone(),
            keybindings.clone(),
            active_caps.clone(),
            registered_here.clone(),
        );
        Self {
            engine,
            plugins: Vec::new(),
            sources: Vec::new(),
            commands,
            keybindings,
            queue,
            active_caps,
            registered_here,
            owners: BTreeMap::new(),
            errors: Vec::new(),
            denied: Vec::new(),
        }
    }

    /// Adds (or replaces) a named plugin from source and rebuilds.
    ///
    /// The plugin receives every capability; use [`PluginHost::add_plugin_with`]
    /// to narrow the grant.
    pub fn add_plugin(&mut self, name: &str, source: &str) {
        self.add_plugin_with(name, source, Capabilities::all());
    }

    /// Adds a plugin with an explicit capability grant and rebuilds.
    pub fn add_plugin_with(&mut self, name: &str, source: &str, caps: Capabilities) {
        self.sources.retain(|(n, _, _)| n != name);
        self.sources
            .push((name.to_string(), source.to_string(), caps));
        self.rebuild();
    }

    /// Loads every `.rhai` file in a directory.
    ///
    /// A `// permissions: ...` directive in the first few lines narrows the
    /// grant; a malformed directive loads the plugin with no capabilities.
    pub fn load_dir(&mut self, dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "rhai"))
            .collect();
        paths.sort();
        for path in paths {
            match std::fs::read_to_string(&path) {
                Ok(source) => {
                    let name = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    let caps = match Capabilities::from_source_directive(&source) {
                        Ok(Some(caps)) => caps,
                        Ok(None) => Capabilities::all(),
                        Err(e) => {
                            self.errors.push(format!("{}: {e}", path.display()));
                            Capabilities::none()
                        }
                    };
                    self.add_plugin_with(&name, &source, caps);
                }
                Err(e) => self.errors.push(format!("{}: {e}", path.display())),
            }
        }
    }

    fn rebuild(&mut self) {
        self.errors.clear();
        self.denied.clear();
        self.commands.lock().unwrap().clear();
        self.keybindings.lock().unwrap().clear();
        self.plugins.clear();
        self.owners.clear();

        for (name, source, caps) in self.sources.clone() {
            match self.engine.compile(&source) {
                Ok(ast) => {
                    let index = self.plugins.len();
                    self.registered_here.lock().unwrap().clear();
                    *self.active_caps.lock().unwrap() = caps;
                    let mut scope = Scope::new();
                    if let Err(e) = self.engine.run_ast_with_scope(&mut scope, &ast) {
                        self.errors.push(format!("{name}: {e}"));
                    }
                    for title in self.registered_here.lock().unwrap().drain(..) {
                        self.owners.insert(title, index);
                    }
                    self.plugins.push(LoadedPlugin { name, ast, caps });
                }
                Err(e) => self.errors.push(format!("{name}: compile error: {e}")),
            }
        }
        *self.active_caps.lock().unwrap() = Capabilities::all();
    }

    /// All registered commands, sorted by title.
    pub fn commands(&self) -> Vec<CommandInfo> {
        self.commands.lock().unwrap().values().cloned().collect()
    }

    pub fn command_titles(&self) -> Vec<String> {
        self.commands.lock().unwrap().keys().cloned().collect()
    }

    /// All registered keybindings.
    pub fn keybindings(&self) -> Vec<(KeySpec, String)> {
        self.keybindings.lock().unwrap().clone()
    }

    /// Finds the command title bound to a key, if any.
    pub fn lookup_key(&self, key: &KeySpec) -> Option<String> {
        self.keybindings
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, title)| title.clone())
    }

    /// Runs a command by title, returning the actions it requested.
    ///
    /// Actions that need a capability the plugin was not granted are dropped
    /// and recorded in [`PluginHost::denied`].
    pub fn run_command(&mut self, title: &str, ctx: &EditorContext) -> Vec<EditorAction> {
        self.queue.lock().unwrap().clear();
        self.denied.clear();

        let fn_name = {
            let commands = self.commands.lock().unwrap();
            match commands.get(title) {
                Some(c) => c.fn_name.clone(),
                None => {
                    return vec![EditorAction::Message(format!("No such command: {title}"))];
                }
            }
        };
        let Some(&index) = self.owners.get(title) else {
            return vec![EditorAction::Message(format!("No such command: {title}"))];
        };
        let caps = self.plugins[index].caps;

        let mut scope = Scope::new();
        push_context(&mut scope, ctx, caps);
        *self.active_caps.lock().unwrap() = caps;

        if let Err(e) =
            self.engine
                .call_fn::<Dynamic>(&mut scope, &self.plugins[index].ast, &fn_name, ())
        {
            self.errors.push(format!("{title}: {e}"));
            return vec![EditorAction::Message(format!(
                "Plugin error in '{title}': {e}"
            ))];
        }

        let actions = std::mem::take(&mut *self.queue.lock().unwrap());
        let (allowed, denied) = filter_actions(actions, caps);
        for cap in denied {
            if !self.denied.contains(&cap) {
                self.denied.push(cap);
            }
        }
        allowed
    }

    /// Drains the capabilities requested but denied during the last run.
    pub fn take_denied(&mut self) -> Vec<Capability> {
        std::mem::take(&mut self.denied)
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// True when a loaded plugin defines `name` as a function.
    pub fn has_hook(&self, name: &str) -> bool {
        self.plugins
            .iter()
            .any(|p| p.ast.iter_functions().any(|f| f.name == name))
    }

    /// Runs a lifecycle hook such as `on_buffer_open` or `on_buffer_save`.
    ///
    /// Every plugin defining the hook runs in its own capability context, and
    /// its actions are filtered against that grant. A missing hook is not an
    /// error; errors are collected in [`PluginHost::errors`] and returned as a
    /// message action so the frontend can surface them without crashing.
    pub fn run_hook(&mut self, name: &str, ctx: &EditorContext) -> Vec<EditorAction> {
        self.denied.clear();
        let mut out = Vec::new();
        for index in 0..self.plugins.len() {
            let caps = self.plugins[index].caps;
            if !caps.allows(Capability::Hooks) {
                continue;
            }
            if !self.plugins[index]
                .ast
                .iter_functions()
                .any(|f| f.name == name)
            {
                continue;
            }
            self.queue.lock().unwrap().clear();
            let mut scope = Scope::new();
            push_context(&mut scope, ctx, caps);
            if let Err(e) =
                self.engine
                    .call_fn::<Dynamic>(&mut scope, &self.plugins[index].ast, name, ())
            {
                let plugin = self.plugins[index].name.clone();
                self.errors.push(format!("{plugin} hook {name}: {e}"));
                out.push(EditorAction::Message(format!(
                    "{plugin}: {name} failed: {e}"
                )));
                continue;
            }
            let actions = std::mem::take(&mut *self.queue.lock().unwrap());
            let (allowed, denied) = filter_actions(actions, caps);
            out.extend(allowed);
            for cap in denied {
                if !self.denied.contains(&cap) {
                    self.denied.push(cap);
                }
            }
        }
        out
    }
}

fn push_context(scope: &mut Scope<'static>, ctx: &EditorContext, caps: Capabilities) {
    let can_read = caps.allows(Capability::Read);
    scope.push_constant("can_read_buffer", can_read);
    scope.push_constant("cursor", ctx.cursor as i64);
    scope.push_constant("selection_start", ctx.selection_start as i64);
    scope.push_constant("selection_end", ctx.selection_end as i64);
    scope.push_constant("has_selection", ctx.has_selection);
    scope.push_constant(
        "selected_text",
        if can_read {
            ctx.selected_text.clone()
        } else {
            String::new()
        },
    );
    scope.push_constant("line", ctx.line as i64);
    scope.push_constant("col", ctx.col as i64);
    scope.push_constant("doc_len", ctx.doc_len as i64);
    scope.push_constant("line_count", ctx.line_count as i64);
    scope.push_constant("file_name", ctx.file_name.clone());
    scope.push_constant("language", ctx.language.clone());
    scope.push_constant("theme", ctx.theme.clone());
    scope.push_constant(
        "document_text",
        if can_read {
            ctx.doc_text.clone()
        } else {
            String::new()
        },
    );
}

fn build_engine(
    queue: Queue,
    commands: Commands,
    keybindings: Keybinds,
    active_caps: ActiveCaps,
    registered_here: Registered,
) -> Engine {
    let mut engine = Engine::new();
    engine.set_max_operations(2_000_000);
    engine.set_max_call_levels(64);
    engine.set_max_expr_depths(64, 32);

    // --- Editing actions ---------------------------------------------------
    {
        let q = queue.clone();
        engine.register_fn("insert", move |text: ImmutableString| {
            q.lock()
                .unwrap()
                .push(EditorAction::Insert(text.to_string()));
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("insert_at", move |at: i64, text: ImmutableString| {
            q.lock().unwrap().push(EditorAction::InsertAt {
                at: at.max(0) as usize,
                text: text.to_string(),
            });
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("delete", move |start: i64, end: i64| {
            q.lock().unwrap().push(EditorAction::DeleteRange {
                start: start.max(0) as usize,
                end: end.max(0) as usize,
            });
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("delete_selection", move || {
            q.lock().unwrap().push(EditorAction::DeleteSelection);
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("backspace", move || {
            q.lock().unwrap().push(EditorAction::Backspace);
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("delete_forward", move || {
            q.lock().unwrap().push(EditorAction::DeleteForward);
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("newline", move || {
            q.lock().unwrap().push(EditorAction::InsertNewline);
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("set_cursor", move |at: i64| {
            q.lock()
                .unwrap()
                .push(EditorAction::SetCursor(at.max(0) as usize));
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("select", move |anchor: i64, head: i64| {
            q.lock().unwrap().push(EditorAction::Select {
                anchor: anchor.max(0) as usize,
                head: head.max(0) as usize,
            });
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("select_all", move || {
            q.lock().unwrap().push(EditorAction::SelectAll);
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("move_caret", move |dir: ImmutableString, extend: bool| {
            let mut q = q.lock().unwrap();
            match EditorAction::movement(dir.as_str(), extend) {
                Some(a) => q.push(a),
                None => q.push(EditorAction::Message(format!("unknown move: {dir}"))),
            }
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("undo", move || {
            q.lock().unwrap().push(EditorAction::Undo);
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("redo", move || {
            q.lock().unwrap().push(EditorAction::Redo);
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("save", move || {
            q.lock().unwrap().push(EditorAction::Save);
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("set_language", move |name: ImmutableString| {
            q.lock()
                .unwrap()
                .push(EditorAction::SetLanguage(name.to_string()));
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("set_cursor_style", move |name: ImmutableString| {
            let mut q = q.lock().unwrap();
            match CursorStyle::parse(&name) {
                Some(style) => q.push(EditorAction::SetCursorStyle(style)),
                None => q.push(EditorAction::Message(format!(
                    "unknown cursor style: {name}"
                ))),
            }
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("set_theme", move |name: ImmutableString| {
            q.lock()
                .unwrap()
                .push(EditorAction::SetTheme(name.to_string()));
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("set_status", move |text: ImmutableString| {
            q.lock()
                .unwrap()
                .push(EditorAction::SetStatus(Some(text.to_string())));
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("clear_status", move || {
            q.lock().unwrap().push(EditorAction::SetStatus(None));
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("format", move || {
            q.lock().unwrap().push(EditorAction::Format);
        });
    }
    {
        let q = queue.clone();
        engine.register_fn("message", move |text: ImmutableString| {
            q.lock()
                .unwrap()
                .push(EditorAction::Message(text.to_string()));
        });
    }

    // --- Registration API --------------------------------------------------
    {
        let cmds = commands.clone();
        let caps = active_caps.clone();
        let registered = registered_here.clone();
        engine.register_fn(
            "command",
            move |title: ImmutableString, fn_name: ImmutableString| {
                if !caps.lock().unwrap().allows(Capability::Commands) {
                    return;
                }
                cmds.lock().unwrap().insert(
                    title.to_string(),
                    CommandInfo {
                        title: title.to_string(),
                        description: String::new(),
                        fn_name: fn_name.to_string(),
                    },
                );
                registered.lock().unwrap().push(title.to_string());
            },
        );
    }
    {
        let cmds = commands.clone();
        let caps = active_caps.clone();
        let registered = registered_here.clone();
        engine.register_fn(
            "command_with_desc",
            move |title: ImmutableString,
                  description: ImmutableString,
                  fn_name: ImmutableString| {
                if !caps.lock().unwrap().allows(Capability::Commands) {
                    return;
                }
                cmds.lock().unwrap().insert(
                    title.to_string(),
                    CommandInfo {
                        title: title.to_string(),
                        description: description.to_string(),
                        fn_name: fn_name.to_string(),
                    },
                );
                registered.lock().unwrap().push(title.to_string());
            },
        );
    }
    {
        let binds = keybindings.clone();
        let caps = active_caps.clone();
        engine.register_fn(
            "bind",
            move |key: ImmutableString, title: ImmutableString| {
                if !caps.lock().unwrap().allows(Capability::Commands) {
                    return;
                }
                if let Some(spec) = KeySpec::parse(&key) {
                    binds.lock().unwrap().push((spec, title.to_string()));
                }
            },
        );
    }

    engine
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_a_simple_command() {
        let mut host = PluginHost::new();
        host.add_plugin(
            "test",
            r#"
                fn shout() {
                    insert("HELLO");
                }
                command("Shout", "shout");
            "#,
        );
        assert!(host.errors.is_empty(), "{:?}", host.errors);

        let ctx = EditorContext::default();
        let actions = host.run_command("Shout", &ctx);
        assert_eq!(actions, vec![EditorAction::Insert("HELLO".to_string())]);
    }

    #[test]
    fn sets_cursor_style() {
        let mut host = PluginHost::new();
        host.add_plugin(
            "test",
            r#"
                fn bar() { set_cursor_style("bar"); }
                command("Bar", "bar");
            "#,
        );
        let actions = host.run_command("Bar", &EditorContext::default());
        assert_eq!(
            actions,
            vec![EditorAction::SetCursorStyle(crate::CursorStyle::Bar)]
        );
    }

    #[test]
    fn sets_the_theme() {
        let mut host = PluginHost::new();
        host.add_plugin(
            "test",
            r#"
                fn mono() { set_theme("monokai"); }
                command("Monokai", "mono");
            "#,
        );
        let actions = host.run_command("Monokai", &EditorContext::default());
        assert_eq!(actions, vec![EditorAction::SetTheme("monokai".to_string())]);
    }

    #[test]
    fn exposes_editor_context_constants() {
        let mut host = PluginHost::new();
        host.add_plugin(
            "test",
            r#"
                fn wrap() {
                    insert("<" + selected_text + ">");
                }
                command("Wrap", "wrap");
            "#,
        );
        let ctx = EditorContext {
            selected_text: "hi".to_string(),
            has_selection: true,
            ..Default::default()
        };
        let actions = host.run_command("Wrap", &ctx);
        assert_eq!(actions, vec![EditorAction::Insert("<hi>".to_string())]);
    }

    #[test]
    fn registers_keybindings() {
        let mut host = PluginHost::new();
        host.add_plugin(
            "test",
            r#"
                fn upper() { insert("x"); }
                command("Upper", "upper");
                bind("ctrl+shift+u", "Upper");
            "#,
        );
        let key = KeySpec::parse("ctrl+shift+u").unwrap();
        assert_eq!(host.lookup_key(&key).as_deref(), Some("Upper"));
        let titles = host.command_titles();
        assert!(titles.contains(&"Upper".to_string()));
    }

    #[test]
    fn movement_and_multi_actions() {
        let mut host = PluginHost::new();
        host.add_plugin(
            "test",
            r#"
                fn jump() {
                    set_cursor(0);
                    move_caret("word_right", false);
                }
                command("Jump", "jump");
            "#,
        );
        let actions = host.run_command("Jump", &EditorContext::default());
        assert_eq!(
            actions,
            vec![
                EditorAction::SetCursor(0),
                EditorAction::MoveWordForward { extend: false },
            ]
        );
    }

    #[test]
    fn runs_buffer_lifecycle_hooks() {
        let mut host = PluginHost::new();
        host.add_plugin(
            "hooks",
            r#"
                fn on_buffer_open() { message("opened"); }
                fn on_buffer_save() { format(); }
            "#,
        );
        assert!(host.has_hook("on_buffer_open"));
        assert!(host.has_hook("on_buffer_save"));
        assert!(!host.has_hook("on_buffer_close"));
        assert_eq!(
            host.run_hook("on_buffer_open", &EditorContext::default()),
            vec![EditorAction::Message("opened".to_string())]
        );
        assert_eq!(
            host.run_hook("on_buffer_save", &EditorContext::default()),
            vec![EditorAction::Format]
        );
        assert!(host
            .run_hook("on_buffer_close", &EditorContext::default())
            .is_empty());
    }

    #[test]
    fn compile_errors_are_reported() {
        let mut host = PluginHost::new();
        host.add_plugin("bad", "fn broken( {");
        assert!(!host.errors.is_empty());
    }

    #[test]
    fn permissions_drop_denied_actions() {
        let mut host = PluginHost::new();
        host.add_plugin_with(
            "locked",
            r#"
                fn poke() {
                    insert("nope");
                    message(selected_text);
                }
                command("Poke", "poke");
            "#,
            Capabilities::read_only().allow(Capability::Commands),
        );
        assert!(host.errors.is_empty(), "{:?}", host.errors);
        let ctx = EditorContext {
            selected_text: "hi".to_string(),
            ..Default::default()
        };
        assert_eq!(
            host.run_command("Poke", &ctx),
            vec![EditorAction::Message("hi".to_string())]
        );
        assert_eq!(host.take_denied(), vec![Capability::Edit]);
        // Draining is one-shot.
        assert!(host.take_denied().is_empty());
    }

    #[test]
    fn the_read_permission_controls_buffer_text() {
        let mut host = PluginHost::new();
        host.add_plugin_with(
            "blind",
            r#"
                fn show() { message(selected_text + "|" + document_text); }
                command("Show", "show");
            "#,
            Capabilities::none().allow(Capability::Commands),
        );
        let ctx = EditorContext {
            selected_text: "secret".to_string(),
            doc_text: "entire document".to_string(),
            ..Default::default()
        };
        assert_eq!(
            host.run_command("Show", &ctx),
            vec![EditorAction::Message("|".to_string())]
        );

        let mut host = PluginHost::new();
        host.add_plugin_with(
            "reader",
            r#"
                fn show() { message(document_text); }
                command("Show", "show");
            "#,
            Capabilities::none()
                .allow(Capability::Read)
                .allow(Capability::Commands),
        );
        let ctx = EditorContext {
            doc_text: "visible".to_string(),
            ..Default::default()
        };
        assert_eq!(
            host.run_command("Show", &ctx),
            vec![EditorAction::Message("visible".to_string())]
        );
    }

    #[test]
    fn registering_commands_requires_the_commands_permission() {
        let mut host = PluginHost::new();
        host.add_plugin_with(
            "quiet",
            r#"
                fn hello() { message("hi"); }
                command("Hello", "hello");
                bind("ctrl+shift+y", "Hello");
            "#,
            Capabilities::none().allow(Capability::Status),
        );
        assert!(host.command_titles().is_empty());
        assert!(host.keybindings().is_empty());

        let mut host = PluginHost::new();
        host.add_plugin_with(
            "loud",
            r#"
                fn hello() { message("hi"); }
                command("Hello", "hello");
                bind("ctrl+shift+y", "Hello");
            "#,
            Capabilities::none().allow(Capability::Commands),
        );
        assert_eq!(host.command_titles(), vec!["Hello".to_string()]);
        assert_eq!(host.keybindings().len(), 1);
    }

    #[test]
    fn hooks_respect_their_plugins_permissions() {
        let mut host = PluginHost::new();
        host.add_plugin_with(
            "hooked",
            r#"
                fn on_buffer_open() {
                    insert("x");
                    message("open");
                }
            "#,
            Capabilities::none().allow(Capability::Hooks),
        );
        assert_eq!(
            host.run_hook("on_buffer_open", &EditorContext::default()),
            vec![EditorAction::Message("open".to_string())]
        );
        assert_eq!(host.take_denied(), vec![Capability::Edit]);

        let mut host = PluginHost::new();
        host.add_plugin_with(
            "no-hooks",
            r#"
                fn on_buffer_open() { message("open"); }
            "#,
            Capabilities::none(),
        );
        assert!(host
            .run_hook("on_buffer_open", &EditorContext::default())
            .is_empty());
    }
}
