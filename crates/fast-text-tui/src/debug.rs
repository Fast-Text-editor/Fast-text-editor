//! Debug Adapter Protocol (DAP) support for the terminal frontend.
//!
//! The editor speaks DAP to any debug adapter over stdio or TCP. Adapters are
//! described by data ([`AdapterConfig`]) instead of hardcoded language
//! branches, so `[debug.<name>]` in `config.toml` can override the command,
//! transport, address, language list and launch/attach JSON of every entry in
//! the built-in registry.
//!
//! [`DebugSession`] owns the connection and a small state machine: on a
//! `stopped` event it asks for threads, then a stack trace for the stopped
//! thread, then scopes for the selected frame; variables load lazily as tree
//! nodes expand, watches are evaluated with `context: "watch"` and the active
//! `frameId`, and registers/disassembly appear only when the adapter supports
//! them.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Wire framing
// ---------------------------------------------------------------------------

/// Encodes one DAP message with its `Content-Length` header.
pub fn encode_message(message: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(message).expect("serialize");
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

/// Writes one framed DAP message.
pub fn write_message<W: Write>(writer: &mut W, message: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(message)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

/// Reads one framed DAP message.
pub fn read_message<R: BufRead>(reader: &mut R) -> std::io::Result<Value> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "debug adapter closed the connection",
            ));
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            content_length = rest.trim().parse::<usize>().ok();
        }
    }
    let len = content_length.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "missing Content-Length")
    })?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    serde_json::from_slice(&buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

// ---------------------------------------------------------------------------
// Adapter registry
// ---------------------------------------------------------------------------

/// How to reach the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// The adapter talks over its stdin/stdout.
    Stdio,
    /// The adapter listens on a TCP port.
    Tcp,
}

impl Transport {
    pub fn name(self) -> &'static str {
        match self {
            Transport::Stdio => "stdio",
            Transport::Tcp => "tcp",
        }
    }

    pub fn parse(text: &str) -> Option<Transport> {
        match text.trim().to_ascii_lowercase().as_str() {
            "stdio" | "pipe" => Some(Transport::Stdio),
            "tcp" | "socket" | "server" => Some(Transport::Tcp),
            _ => None,
        }
    }
}

/// One configured debug adapter.
#[derive(Debug, Clone, PartialEq)]
pub struct AdapterConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub transport: Transport,
    /// `host:port` for [`Transport::Tcp`].
    pub address: Option<String>,
    /// File extensions (without the dot) this adapter can debug.
    pub languages: Vec<String>,
    /// `launch` request template; `{file}`, `{root}`, `{file_stem}` and
    /// `{debug_binary}` are substituted.
    pub launch: Value,
    /// `attach` request template.
    pub attach: Value,
    /// Optional build command run before launching (`{debug_binary}` is the
    /// scratch output path).
    pub build: Option<Vec<String>>,
}

impl AdapterConfig {
    fn new(name: &str, command: &str) -> Self {
        Self {
            name: name.to_string(),
            command: command.to_string(),
            args: Vec::new(),
            transport: Transport::Stdio,
            address: None,
            languages: Vec::new(),
            launch: json!({}),
            attach: json!({}),
            build: None,
        }
    }

    /// Applies `[debug.<name>]` overrides, collecting human-readable warnings.
    fn apply(&mut self, values: &BTreeMap<String, String>, warnings: &mut Vec<String>) {
        for (key, value) in values {
            match key.to_ascii_lowercase().as_str() {
                "command" => self.command = value.clone(),
                "args" => self.args = split_list(value),
                "transport" => match Transport::parse(value) {
                    Some(t) => self.transport = t,
                    None => warnings.push(format!(
                        "{}: transport must be stdio or tcp, found `{value}`",
                        self.name
                    )),
                },
                "address" => self.address = Some(value.clone()),
                "languages" | "language" | "extensions" => {
                    self.languages = split_list(value)
                        .into_iter()
                        .map(|l| l.trim_start_matches('.').to_ascii_lowercase())
                        .collect()
                }
                "launch" => match serde_json::from_str(value) {
                    Ok(v) => self.launch = v,
                    Err(e) => warnings.push(format!("{}: launch JSON: {e}", self.name)),
                },
                "attach" => match serde_json::from_str(value) {
                    Ok(v) => self.attach = v,
                    Err(e) => warnings.push(format!("{}: attach JSON: {e}", self.name)),
                },
                "build" => {
                    let parts = split_list(value);
                    self.build = (!parts.is_empty()).then_some(parts);
                }
                other => warnings.push(format!("{}: unknown debug setting `{other}`", self.name)),
            }
        }
    }
}

/// Splits a comma/space separated config value.
fn split_list(value: &str) -> Vec<String> {
    value
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// The adapters Fast Text knows about out of the box.
///
/// Entries that need an executable which is not installed simply fail with a
/// clear message when chosen; [`resolve_adapter`] prefers an installed one.
pub fn default_adapters() -> Vec<AdapterConfig> {
    let mut list = Vec::new();

    let mut codelldb = AdapterConfig::new("codelldb", "codelldb");
    codelldb.languages = vec!["rs".into()];
    codelldb.build = Some(
        ["rustc", "-g", "-o", "{debug_binary}", "{file}"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    );
    codelldb.launch = json!({
        "request": "launch",
        "program": "{debug_binary}",
        "cwd": "{root}",
        "sourceLanguages": ["rust"],
    });
    codelldb.attach = json!({ "request": "attach" });
    list.push(codelldb);

    let c_languages = ["c", "h", "cc", "cpp", "cxx", "hpp", "hxx"]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();

    let mut lldb = AdapterConfig::new("lldb-dap", "lldb-dap");
    lldb.languages = c_languages.clone();
    lldb.build = Some(
        ["cc", "-g", "-o", "{debug_binary}", "{file}"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    );
    lldb.launch = json!({ "request": "launch", "program": "{debug_binary}", "cwd": "{root}" });
    lldb.attach = json!({ "request": "attach" });
    list.push(lldb);

    let mut gdb = AdapterConfig::new("gdb", "gdb");
    gdb.args = vec!["-i".into(), "dap".into(), "-q".into()];
    gdb.languages = c_languages;
    gdb.build = Some(
        ["cc", "-g", "-o", "{debug_binary}", "{file}"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    );
    gdb.launch = json!({ "request": "launch", "program": "{debug_binary}", "cwd": "{root}" });
    gdb.attach = json!({ "request": "attach" });
    list.push(gdb);

    let mut dlv = AdapterConfig::new("dlv", "dlv");
    dlv.args = vec!["dap".into(), "--listen=127.0.0.1:38697".into()];
    dlv.transport = Transport::Tcp;
    dlv.address = Some("127.0.0.1:38697".into());
    dlv.languages = vec!["go".into()];
    dlv.launch = json!({ "request": "launch", "mode": "debug", "program": "{root}" });
    dlv.attach = json!({ "request": "attach", "mode": "local", "processId": 0 });
    list.push(dlv);

    let mut debugpy =
        AdapterConfig::new("debugpy", if cfg!(windows) { "python" } else { "python3" });
    debugpy.args = vec!["-m".into(), "debugpy.adapter".into()];
    debugpy.languages = vec!["py".into(), "pyw".into()];
    debugpy.launch = json!({
        "request": "launch",
        "program": "{file}",
        "cwd": "{root}",
        "console": "internalConsole",
        "justMyCode": true,
    });
    debugpy.attach = json!({ "request": "attach" });
    list.push(debugpy);

    let mut js = AdapterConfig::new("js-debug", "js-debug-adapter");
    js.transport = Transport::Tcp;
    js.address = Some("127.0.0.1:9229".into());
    js.languages = ["js", "mjs", "cjs", "jsx", "ts", "tsx", "mts", "cts"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    js.launch = json!({
        "request": "launch",
        "program": "{file}",
        "cwd": "{root}",
        "console": "internalConsole",
    });
    js.attach = json!({ "request": "attach" });
    list.push(js);

    let mut netcoredbg = AdapterConfig::new("netcoredbg", "netcoredbg");
    netcoredbg.args = vec!["--interpreter=vscode".into()];
    netcoredbg.languages = vec!["cs".into()];
    netcoredbg.launch = json!({ "request": "launch", "program": "{file}", "cwd": "{root}" });
    netcoredbg.attach = json!({ "request": "attach" });
    list.push(netcoredbg);

    let mut php = AdapterConfig::new("php-debug", "php-debug-adapter");
    php.languages = vec!["php".into()];
    php.launch = json!({ "request": "launch", "program": "{file}", "port": 9003 });
    php.attach = json!({ "request": "attach", "port": 9003 });
    list.push(php);

    let mut bash = AdapterConfig::new("bash-debug-adapter", "bash-debug-adapter");
    bash.languages = vec!["sh".into(), "bash".into(), "zsh".into()];
    bash.launch = json!({ "request": "launch", "program": "{file}", "cwd": "{root}" });
    bash.attach = json!({ "request": "attach" });
    list.push(bash);

    list
}

/// The built-in registry with the `[debug.<name>]` overrides from config
/// applied. Unknown names add a new adapter.
pub fn adapters(
    overrides: &BTreeMap<String, BTreeMap<String, String>>,
) -> (Vec<AdapterConfig>, Vec<String>) {
    let mut list = default_adapters();
    let mut warnings = Vec::new();
    for (name, values) in overrides {
        if !list.iter().any(|a| &a.name == name) {
            list.push(AdapterConfig::new(name, name));
        }
        if let Some(adapter) = list.iter_mut().find(|a| &a.name == name) {
            adapter.apply(values, &mut warnings);
        }
    }
    (list, warnings)
}

/// The file extension of `path`, lowercased, without the dot.
pub fn extension_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Every adapter that claims `path`'s language, registry order preserved.
pub fn candidates_for<'a>(path: &Path, adapters: &'a [AdapterConfig]) -> Vec<&'a AdapterConfig> {
    let ext = extension_of(path);
    adapters
        .iter()
        .filter(|a| a.languages.contains(&ext))
        .collect()
}

/// Whether `program` can be found on `PATH`.
pub fn command_available(program: &str) -> bool {
    if program.contains('/') || program.contains('\\') {
        return Path::new(program).is_file();
    }
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".to_string())
            .split(';')
            .map(|e| e.to_ascii_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&path).any(|dir| {
        extensions
            .iter()
            .any(|ext| dir.join(format!("{program}{ext}")).is_file())
    })
}

/// Picks the adapter for `path`: the first installed candidate, else the first
/// candidate so the error message names something concrete.
pub fn resolve_adapter<'a>(
    path: &Path,
    adapters: &'a [AdapterConfig],
) -> Option<&'a AdapterConfig> {
    let candidates = candidates_for(path, adapters);
    candidates
        .iter()
        .find(|a| command_available(&a.command))
        .copied()
        .or_else(|| candidates.first().copied())
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// A connection to a running adapter.
pub struct DapClient {
    writer: Box<dyn Write + Send>,
    rx: Receiver<Value>,
    next_seq: i64,
    child: Option<Child>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl DapClient {
    /// Starts an adapter that speaks DAP over stdio.
    pub fn spawn_stdio(program: &str, args: &[String], cwd: &Path) -> Result<Self, String> {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start debug adapter `{program}`: {e}"))?;
        let stdin = child.stdin.take().ok_or("adapter has no stdin")?;
        let stdout = child.stdout.take().ok_or("adapter has no stdout")?;
        Ok(Self::from_reader_writer(
            BufReader::new(stdout),
            stdin,
            Some(child),
        ))
    }

    /// Starts an adapter and connects to the TCP port it listens on.
    pub fn spawn_tcp(
        program: &str,
        args: &[String],
        cwd: &Path,
        address: &str,
    ) -> Result<Self, String> {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start debug adapter `{program}`: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match TcpStream::connect(address) {
                Ok(stream) => break stream,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    let _ = child.kill();
                    return Err(format!("cannot connect to adapter at {address}: {e}"));
                }
            }
        };
        let read = stream
            .try_clone()
            .map_err(|e| format!("cannot clone the adapter socket: {e}"))?;
        Ok(Self::from_reader_writer(
            BufReader::new(read),
            stream,
            Some(child),
        ))
    }

    fn from_reader_writer<R, W>(reader: R, writer: W, child: Option<Child>) -> Self
    where
        R: BufRead + Send + 'static,
        W: Write + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut reader = reader;
            while let Ok(message) = read_message(&mut reader) {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        Self {
            writer: Box::new(writer),
            rx,
            next_seq: 1,
            child,
            reader: Some(reader),
        }
    }

    /// Sends a request and returns its sequence number.
    pub fn request(&mut self, command: &str, arguments: Value) -> Result<i64, String> {
        let seq = self.next_seq;
        self.next_seq += 1;
        let message = json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        });
        write_message(&mut self.writer, &message)
            .map_err(|e| format!("cannot talk to the debug adapter: {e}"))?;
        Ok(seq)
    }

    /// Answers a reverse request from the adapter.
    pub fn respond(
        &mut self,
        request_seq: i64,
        command: &str,
        success: bool,
        message: Option<&str>,
        body: Value,
    ) -> Result<(), String> {
        let seq = self.next_seq;
        self.next_seq += 1;
        let mut response = json!({
            "seq": seq,
            "type": "response",
            "request_seq": request_seq,
            "command": command,
            "success": success,
            "body": body,
        });
        if let Some(message) = message {
            response["message"] = json!(message);
        }
        write_message(&mut self.writer, &response)
            .map_err(|e| format!("cannot answer the debug adapter: {e}"))
    }

    /// Messages the adapter sent since the last poll.
    pub fn poll(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(message) = self.rx.try_recv() {
            out.push(message);
        }
        out
    }
}

impl Drop for DapClient {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // The reader thread exits on its own once the pipe closes.
        self.reader.take();
    }
}

// ---------------------------------------------------------------------------
// Session state
// ---------------------------------------------------------------------------

/// Adapter capabilities from the `initialize` response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdapterCapabilities {
    pub supports_configuration_done_request: bool,
    pub supports_disassemble_request: bool,
    pub supports_instruction_breakpoints: bool,
    pub supports_function_breakpoints: bool,
    pub supports_conditional_breakpoints: bool,
    pub supports_hit_conditional_breakpoints: bool,
    pub supports_evaluate_for_hovers: bool,
    pub supports_set_variable: bool,
    pub supports_terminate_request: bool,
    pub supports_restart_request: bool,
}

impl AdapterCapabilities {
    /// Reads capabilities from an `initialize` response body.
    pub fn from_value(value: &Value) -> Self {
        let flag = |name: &str| value.get(name).and_then(Value::as_bool).unwrap_or(false);
        Self {
            supports_configuration_done_request: flag("supportsConfigurationDoneRequest"),
            supports_disassemble_request: flag("supportsDisassembleRequest"),
            supports_instruction_breakpoints: flag("supportsInstructionBreakpoints"),
            supports_function_breakpoints: flag("supportsFunctionBreakpoints"),
            supports_conditional_breakpoints: flag("supportsConditionalBreakpoints"),
            supports_hit_conditional_breakpoints: flag("supportsHitConditionalBreakpoints"),
            supports_evaluate_for_hovers: flag("supportsEvaluateForHovers"),
            supports_set_variable: flag("supportsSetVariable"),
            supports_terminate_request: flag("supportsTerminateRequest"),
            supports_restart_request: flag("supportsRestartRequest"),
        }
    }
}

/// Where the session is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Starting,
    Running,
    Stopped,
    Terminated,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::Stopped => "stopped",
            Phase::Terminated => "terminated",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ThreadInfo {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FrameInfo {
    pub id: i64,
    pub name: String,
    pub source: Option<PathBuf>,
    /// 1-based line as reported by DAP.
    pub line: i64,
    pub column: i64,
    pub instruction_pointer_reference: Option<String>,
}

impl FrameInfo {
    /// The frame location as `file:line`, when it has a source.
    pub fn location(&self) -> Option<String> {
        self.source
            .as_ref()
            .map(|path| format!("{}:{}", path.display(), self.line))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScopeInfo {
    pub name: String,
    pub variables_reference: i64,
    pub expensive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VariableInfo {
    pub name: String,
    pub value: String,
    pub type_name: Option<String>,
    pub variables_reference: i64,
    pub evaluate_name: Option<String>,
}

/// One row of the (flattened) variables tree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VarNode {
    pub id: usize,
    pub depth: usize,
    pub variable: VariableInfo,
    pub expanded: bool,
    pub scope: usize,
    /// Id of the node whose variables produced this one.
    pub parent: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Watch {
    pub expression: String,
    pub value: Option<String>,
    pub type_name: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DisasmLine {
    pub address: String,
    pub instruction: String,
    pub symbol: Option<String>,
    pub line: Option<usize>,
    pub location: Option<PathBuf>,
}

/// Something the session wants the UI to do after a poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugUpdate {
    Output(String),
    SourceJump { path: PathBuf, line: usize },
    Stopped,
    Continued,
    Terminated,
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VarTarget {
    Scope(usize),
    Child(usize),
    Registers,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    Initialize,
    Launch,
    Attach,
    ConfigurationDone,
    Threads,
    StackTrace,
    Scopes,
    Variables(VarTarget),
    Evaluate(usize),
    Disassemble,
    SetBreakpoints,
    Continue,
    Next,
    StepIn,
    StepOut,
    Pause,
    Disconnect,
    Other,
}

impl Pending {
    fn label(&self) -> &str {
        match self {
            Pending::Initialize => "initialize",
            Pending::Launch => "launch",
            Pending::Attach => "attach",
            Pending::ConfigurationDone => "configurationDone",
            Pending::Threads => "threads",
            Pending::StackTrace => "stackTrace",
            Pending::Scopes => "scopes",
            Pending::Variables(_) => "variables",
            Pending::Evaluate(_) => "evaluate",
            Pending::Disassemble => "disassemble",
            Pending::SetBreakpoints => "setBreakpoints",
            Pending::Continue => "continue",
            Pending::Next => "next",
            Pending::StepIn => "stepIn",
            Pending::StepOut => "stepOut",
            Pending::Pause => "pause",
            Pending::Disconnect => "disconnect",
            Pending::Other => "request",
        }
    }
}

/// A live debug session: the adapter connection plus everything the panel
/// shows.
pub struct DebugSession {
    client: DapClient,
    pub adapter_name: String,
    pub caps: AdapterCapabilities,
    pub phase: Phase,
    pub threads: Vec<ThreadInfo>,
    pub thread_id: Option<i64>,
    pub frames: Vec<FrameInfo>,
    pub frame_index: usize,
    pub scopes: Vec<ScopeInfo>,
    pub variables: Vec<VarNode>,
    pub watches: Vec<Watch>,
    pub registers: Vec<VariableInfo>,
    pub disassembly: Vec<DisasmLine>,
    pub stop_reason: String,
    pub output: Vec<String>,
    pending: BTreeMap<i64, Pending>,
    breakpoints: BTreeMap<PathBuf, BTreeSet<usize>>,
    file: PathBuf,
    root: PathBuf,
    attach: bool,
    launch_template: Value,
    attach_template: Value,
    initialized: bool,
    target: Option<Child>,
    target_output: Arc<Mutex<Vec<String>>>,
    next_var_id: usize,
    pub errors: Vec<String>,
}

impl DebugSession {
    /// Starts an adapter for `file` and begins the DAP handshake.
    pub fn launch(
        adapter: &AdapterConfig,
        file: &Path,
        root: &Path,
        breakpoints: &BTreeMap<PathBuf, BTreeSet<usize>>,
        attach: bool,
    ) -> Result<Self, String> {
        let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let debug_binary = root.join(if cfg!(windows) {
            ".fast-text-debug.exe"
        } else {
            ".fast-text-debug"
        });
        let vars = BTreeMap::from([
            ("file".to_string(), file.to_string_lossy().into_owned()),
            ("root".to_string(), root.to_string_lossy().into_owned()),
            (
                "file_stem".to_string(),
                file.file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            (
                "debug_binary".to_string(),
                debug_binary.to_string_lossy().into_owned(),
            ),
        ]);

        if !attach {
            if let Some(build) = &adapter.build {
                let argv: Vec<String> = build
                    .iter()
                    .map(|part| substitute_str(part, &vars))
                    .collect();
                let output = Command::new(&argv[0])
                    .args(&argv[1..])
                    .current_dir(&root)
                    .output()
                    .map_err(|e| format!("cannot run build command `{}`: {e}", argv[0]))?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let tail: String = stderr.lines().rev().take(6).collect::<Vec<_>>().join("\n");
                    return Err(format!("build failed:\n{tail}"));
                }
            }
        }

        let client = match adapter.transport {
            Transport::Stdio => DapClient::spawn_stdio(&adapter.command, &adapter.args, &root)?,
            Transport::Tcp => {
                let address = adapter
                    .address
                    .clone()
                    .unwrap_or_else(|| "127.0.0.1:9000".to_string());
                DapClient::spawn_tcp(&adapter.command, &adapter.args, &root, &address)?
            }
        };

        let mut session = Self {
            client,
            adapter_name: adapter.name.clone(),
            caps: AdapterCapabilities::default(),
            phase: Phase::Starting,
            threads: Vec::new(),
            thread_id: None,
            frames: Vec::new(),
            frame_index: 0,
            scopes: Vec::new(),
            variables: Vec::new(),
            watches: Vec::new(),
            registers: Vec::new(),
            disassembly: Vec::new(),
            stop_reason: String::new(),
            output: Vec::new(),
            pending: BTreeMap::new(),
            breakpoints: breakpoints.clone(),
            launch_template: substitute(&adapter.launch, &vars),
            attach_template: substitute(&adapter.attach, &vars),
            file,
            root,
            attach,
            initialized: false,
            target: None,
            target_output: Arc::new(Mutex::new(Vec::new())),
            next_var_id: 1,
            errors: Vec::new(),
        };

        let initialize = json!({
            "clientID": "fast-text",
            "clientName": "Fast Text",
            "adapterID": adapter.name,
            "locale": "en-US",
            "pathFormat": "path",
            "linesStartAt1": true,
            "columnsStartAt1": true,
            "supportsVariableType": true,
            "supportsVariablePaging": false,
            "supportsRunInTerminalRequest": true,
        });
        session.send("initialize", initialize, Pending::Initialize);
        Ok(session)
    }

    fn send(&mut self, command: &str, arguments: Value, pending: Pending) {
        match self.client.request(command, arguments) {
            Ok(seq) => {
                self.pending.insert(seq, pending);
            }
            Err(e) => self.errors.push(e),
        }
    }

    /// Drains adapter messages and spawned-target output.
    pub fn poll(&mut self) -> Vec<DebugUpdate> {
        let mut updates = Vec::new();
        for message in self.client.poll() {
            self.handle_message(message, &mut updates);
        }
        let mut target = self.target_output.lock().unwrap();
        for line in target.drain(..) {
            self.output.push(line.clone());
            updates.push(DebugUpdate::Output(line));
        }
        drop(target);
        if let Some(child) = self.target.as_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                updates.push(DebugUpdate::Output(format!("debuggee exited ({status})")));
                self.target = None;
            }
        }
        updates
    }

    fn handle_message(&mut self, message: Value, updates: &mut Vec<DebugUpdate>) {
        match message.get("type").and_then(Value::as_str) {
            Some("response") => self.handle_response(&message, updates),
            Some("event") => self.handle_event(&message, updates),
            Some("request") => self.handle_reverse_request(&message, updates),
            _ => {}
        }
    }

    fn handle_response(&mut self, message: &Value, updates: &mut Vec<DebugUpdate>) {
        let seq = message
            .get("request_seq")
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        let success = message
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let body = message.get("body").cloned().unwrap_or(Value::Null);
        let text = message
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let pending = self.pending.remove(&seq).unwrap_or(Pending::Other);

        if !success {
            let label = pending.label().to_string();
            let error = if text.is_empty() {
                format!("{label} failed")
            } else {
                format!("{label} failed: {text}")
            };
            self.errors.push(error.clone());
            updates.push(DebugUpdate::Error(error));
            if matches!(&pending, Pending::Launch | Pending::Attach) {
                self.phase = Phase::Terminated;
            }
            return;
        }

        match pending {
            Pending::Initialize => {
                self.caps = AdapterCapabilities::from_value(&body);
            }
            Pending::Launch | Pending::Attach => {
                if self.caps.supports_configuration_done_request {
                    self.send("configurationDone", json!({}), Pending::ConfigurationDone);
                } else {
                    self.phase = Phase::Running;
                }
            }
            Pending::ConfigurationDone => {
                self.phase = Phase::Running;
            }
            Pending::Threads => {
                self.threads = body
                    .get("threads")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .map(|t| ThreadInfo {
                                id: t.get("id").and_then(Value::as_i64).unwrap_or(0),
                                name: t
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("thread")
                                    .to_string(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let thread = self
                    .thread_id
                    .or_else(|| self.threads.first().map(|t| t.id));
                if let Some(thread) = thread {
                    self.thread_id = Some(thread);
                    self.request_stack_trace(thread);
                }
            }
            Pending::StackTrace => {
                self.frames = body
                    .get("stackFrames")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().map(parse_frame).collect())
                    .unwrap_or_default();
                self.frame_index = 0;
                if let Some(frame) = self.frames.first() {
                    if let Some(path) = &frame.source {
                        updates.push(DebugUpdate::SourceJump {
                            path: path.clone(),
                            line: frame.line.saturating_sub(1).max(0) as usize,
                        });
                    }
                }
                self.request_scopes_for_selected();
            }
            Pending::Scopes => {
                self.scopes = body
                    .get("scopes")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .map(|s| ScopeInfo {
                                name: s
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("scope")
                                    .to_string(),
                                variables_reference: s
                                    .get("variablesReference")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0),
                                expensive: s
                                    .get("expensive")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.request_scope_variables();
                self.request_disassembly();
            }
            Pending::Variables(target) => {
                let vars = parse_variables(&body);
                self.apply_variables(target, vars);
            }
            Pending::Evaluate(watch) => {
                if let Some(entry) = self.watches.get_mut(watch) {
                    entry.value = body
                        .get("result")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    entry.type_name = body.get("type").and_then(Value::as_str).map(str::to_string);
                    entry.error = None;
                }
            }
            Pending::Disassemble => {
                self.disassembly = body
                    .get("instructions")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().map(parse_disasm).collect())
                    .unwrap_or_default();
            }
            Pending::SetBreakpoints | Pending::Continue | Pending::Pause => {}
            Pending::Next | Pending::StepIn | Pending::StepOut => {}
            Pending::Disconnect => {
                self.phase = Phase::Terminated;
            }
            Pending::Other => {}
        }
    }

    fn handle_event(&mut self, message: &Value, updates: &mut Vec<DebugUpdate>) {
        let event = message.get("event").and_then(Value::as_str).unwrap_or("");
        let body = message.get("body").cloned().unwrap_or(Value::Null);
        match event {
            "initialized" => {
                if self.initialized {
                    return;
                }
                self.initialized = true;
                let paths: Vec<PathBuf> = self.breakpoints.keys().cloned().collect();
                for path in paths {
                    self.sync_breakpoints(&path);
                }
                let request = if self.attach { "attach" } else { "launch" };
                let pending = if self.attach {
                    Pending::Attach
                } else {
                    Pending::Launch
                };
                let arguments = self.launch_arguments(request);
                self.send(request, arguments, pending);
            }
            "stopped" => {
                let reason = body
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("stopped")
                    .to_string();
                self.thread_id = body
                    .get("threadId")
                    .and_then(Value::as_i64)
                    .or(self.thread_id);
                self.stop_reason = reason;
                self.phase = Phase::Stopped;
                self.frames.clear();
                self.scopes.clear();
                self.variables.clear();
                self.registers.clear();
                self.disassembly.clear();
                self.send("threads", json!({}), Pending::Threads);
                updates.push(DebugUpdate::Stopped);
            }
            "continued" => {
                self.phase = Phase::Running;
                updates.push(DebugUpdate::Continued);
            }
            "terminated" => {
                self.phase = Phase::Terminated;
                updates.push(DebugUpdate::Terminated);
            }
            "exited" => {
                if let Some(code) = body.get("exitCode").and_then(Value::as_i64) {
                    updates.push(DebugUpdate::Output(format!(
                        "debuggee exited with code {code}"
                    )));
                }
            }
            "output" => {
                let text = body
                    .get("output")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !text.is_empty() {
                    self.output.push(text.clone());
                    updates.push(DebugUpdate::Output(text));
                }
            }
            "capabilities" => {
                self.caps = AdapterCapabilities::from_value(&body);
            }
            "breakpoint" | "thread" | "module" | "loadedSource" | "process" | "progress"
            | "invalidated" => {}
            other => {
                let _ = other;
            }
        }
    }

    /// Builds the launch/attach arguments from the adapter template.
    fn launch_arguments(&self, request: &str) -> Value {
        let template = if request == "attach" {
            &self.attach_template
        } else {
            &self.launch_template
        };
        let mut args = if template.is_object() {
            template.clone()
        } else {
            json!({})
        };
        if let Some(obj) = args.as_object_mut() {
            obj.entry("name")
                .or_insert(json!(format!("Fast Text: {}", self.adapter_name)));
            obj.entry("type").or_insert(json!(self.adapter_name));
            obj.entry("request").or_insert(json!(request));
            obj.entry("program").or_insert(json!(self.file));
            obj.entry("cwd").or_insert(json!(self.root));
        }
        args
    }

    fn request_stack_trace(&mut self, thread: i64) {
        let args = json!({ "threadId": thread, "startFrame": 0, "levels": 64 });
        self.send("stackTrace", args, Pending::StackTrace);
    }

    fn request_scopes_for_selected(&mut self) {
        let Some(frame) = self.frames.get(self.frame_index) else {
            return;
        };
        let frame_id = frame.id;
        self.send("scopes", json!({ "frameId": frame_id }), Pending::Scopes);
    }

    fn request_scope_variables(&mut self) {
        for (index, scope) in self.scopes.clone().iter().enumerate() {
            if scope.variables_reference <= 0 {
                continue;
            }
            let pending = if scope.name.eq_ignore_ascii_case("registers") {
                VarTarget::Registers
            } else {
                VarTarget::Scope(index)
            };
            self.request_variables(scope.variables_reference, pending);
        }
    }

    fn request_variables(&mut self, reference: i64, target: VarTarget) {
        let args = json!({ "variablesReference": reference, "filter": "indexed" });
        self.send("variables", args, Pending::Variables(target));
    }

    fn request_disassembly(&mut self) {
        if !self.caps.supports_disassemble_request {
            return;
        }
        let Some(frame) = self.frames.get(self.frame_index) else {
            return;
        };
        let Some(reference) = frame.instruction_pointer_reference.clone() else {
            return;
        };
        let args = json!({
            "memoryReference": reference,
            "instructionOffset": 0,
            "instructionCount": 80,
            "offset": 0,
        });
        self.send("disassemble", args, Pending::Disassemble);
    }

    fn apply_variables(&mut self, target: VarTarget, vars: Vec<VariableInfo>) {
        match target {
            VarTarget::Registers => self.registers = vars,
            VarTarget::Scope(scope) => {
                for variable in vars {
                    let id = self.next_var_id;
                    self.next_var_id += 1;
                    self.variables.push(VarNode {
                        id,
                        depth: 0,
                        variable,
                        expanded: false,
                        scope,
                        parent: None,
                    });
                }
            }
            VarTarget::Child(parent_id) => {
                let Some(index) = self.variables.iter().position(|n| n.id == parent_id) else {
                    return;
                };
                let depth = self.variables[index].depth + 1;
                let scope = self.variables[index].scope;
                let mut nodes = Vec::with_capacity(vars.len());
                for variable in vars {
                    let id = self.next_var_id;
                    self.next_var_id += 1;
                    nodes.push(VarNode {
                        id,
                        depth,
                        variable,
                        expanded: false,
                        scope,
                        parent: Some(parent_id),
                    });
                }
                self.variables[index].expanded = true;
                for (offset, node) in nodes.into_iter().enumerate() {
                    self.variables.insert(index + 1 + offset, node);
                }
            }
        }
    }

    // --- User actions ---------------------------------------------------

    /// Moves the caret back to the selected frame's source.
    pub fn jump_to_selected_frame(&mut self) -> Option<DebugUpdate> {
        let frame = self.frames.get(self.frame_index)?;
        let path = frame.source.clone()?;
        Some(DebugUpdate::SourceJump {
            path,
            line: frame.line.saturating_sub(1).max(0) as usize,
        })
    }

    /// Selects a thread and reloads its stack trace.
    pub fn select_thread(&mut self, index: usize) {
        let Some(thread) = self.threads.get(index).cloned() else {
            return;
        };
        self.thread_id = Some(thread.id);
        self.frames.clear();
        self.scopes.clear();
        self.variables.clear();
        self.registers.clear();
        self.disassembly.clear();
        self.request_stack_trace(thread.id);
    }

    /// Selects a stack frame and reloads its scopes.
    pub fn select_frame(&mut self, index: usize) {
        if index >= self.frames.len() {
            return;
        }
        self.frame_index = index;
        self.scopes.clear();
        self.variables.clear();
        self.registers.clear();
        self.disassembly.clear();
        self.request_scopes_for_selected();
    }

    /// Expands a variables-tree row (lazy-loading its children) or collapses it.
    pub fn toggle_variable(&mut self, index: usize) {
        let Some(node) = self.variables.get(index).cloned() else {
            return;
        };
        if node.expanded {
            self.collapse_variable(index);
        } else if node.variable.variables_reference > 0 {
            self.request_variables(node.variable.variables_reference, VarTarget::Child(node.id));
        }
    }

    /// Removes a node's loaded children and marks it collapsed.
    pub fn collapse_variable(&mut self, index: usize) {
        let Some(node) = self.variables.get(index) else {
            return;
        };
        let depth = node.depth;
        let start = index + 1;
        let mut end = start;
        while end < self.variables.len() && self.variables[end].depth > depth {
            end += 1;
        }
        self.variables.drain(start..end);
        if let Some(node) = self.variables.get_mut(index) {
            node.expanded = false;
        }
    }

    /// Adds a watch expression and evaluates it now.
    pub fn add_watch(&mut self, expression: impl Into<String>) {
        let expression = expression.into();
        if expression.trim().is_empty() {
            return;
        }
        self.watches.push(Watch {
            expression,
            ..Default::default()
        });
        self.evaluate_watch(self.watches.len() - 1);
    }

    /// Removes a watch and reindexes pending evaluations.
    pub fn remove_watch(&mut self, index: usize) {
        if index >= self.watches.len() {
            return;
        }
        self.watches.remove(index);
        for pending in self.pending.values_mut() {
            if let Pending::Evaluate(watch) = pending {
                if *watch > index {
                    *watch -= 1;
                } else if *watch == index {
                    *pending = Pending::Other;
                }
            }
        }
    }

    /// Re-evaluates every watch expression against the selected frame.
    pub fn evaluate_watches(&mut self) {
        for index in 0..self.watches.len() {
            self.evaluate_watch(index);
        }
    }

    fn evaluate_watch(&mut self, index: usize) {
        let Some(watch) = self.watches.get(index) else {
            return;
        };
        let mut args = json!({
            "expression": watch.expression,
            "context": "watch",
        });
        if let Some(frame) = self.frames.get(self.frame_index) {
            args["frameId"] = json!(frame.id);
        }
        self.send("evaluate", args, Pending::Evaluate(index));
    }

    /// Resends the full breakpoint list for one file.
    pub fn sync_breakpoints(&mut self, path: &Path) {
        if !self.initialized {
            return;
        }
        let lines = self.breakpoints.get(path).cloned().unwrap_or_default();
        let source = json!({ "path": path.to_string_lossy() });
        let points: Vec<Value> = lines
            .iter()
            .map(|line| json!({ "line": line + 1 }))
            .collect();
        let numbers: Vec<usize> = lines.iter().map(|line| line + 1).collect();
        let args = json!({
            "source": source,
            "lines": numbers,
            "breakpoints": points,
            "sourceModified": false,
        });
        self.send("setBreakpoints", args, Pending::SetBreakpoints);
    }

    /// Updates the breakpoint set for a file and tells the adapter.
    pub fn set_breakpoints(&mut self, path: &Path, lines: BTreeSet<usize>) {
        if lines.is_empty() {
            self.breakpoints.remove(path);
        } else {
            self.breakpoints.insert(path.to_path_buf(), lines);
        }
        self.sync_breakpoints(path);
    }

    pub fn continue_(&mut self) {
        let Some(thread) = self.thread_id else {
            return;
        };
        self.phase = Phase::Running;
        self.send("continue", json!({ "threadId": thread }), Pending::Continue);
    }

    pub fn next(&mut self) {
        let Some(thread) = self.thread_id else {
            return;
        };
        self.phase = Phase::Running;
        self.send("next", json!({ "threadId": thread }), Pending::Next);
    }

    pub fn step_in(&mut self) {
        let Some(thread) = self.thread_id else {
            return;
        };
        self.phase = Phase::Running;
        self.send("stepIn", json!({ "threadId": thread }), Pending::StepIn);
    }

    pub fn step_out(&mut self) {
        let Some(thread) = self.thread_id else {
            return;
        };
        self.phase = Phase::Running;
        self.send("stepOut", json!({ "threadId": thread }), Pending::StepOut);
    }

    pub fn pause(&mut self) {
        let Some(thread) = self.thread_id else {
            return;
        };
        self.send("pause", json!({ "threadId": thread }), Pending::Pause);
    }

    /// Ends the session, terminating the debuggee by default.
    pub fn disconnect(&mut self) {
        self.send(
            "disconnect",
            json!({ "terminateDebuggee": true }),
            Pending::Disconnect,
        );
        self.phase = Phase::Terminated;
    }

    /// The source file the adapter was started for.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The workspace root the adapter was started in.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// True once the process is gone.
    pub fn is_terminated(&self) -> bool {
        self.phase == Phase::Terminated
    }

    fn handle_reverse_request(&mut self, message: &Value, updates: &mut Vec<DebugUpdate>) {
        let seq = message.get("seq").and_then(Value::as_i64).unwrap_or(0);
        let command = message.get("command").and_then(Value::as_str).unwrap_or("");
        let arguments = message.get("arguments").cloned().unwrap_or(Value::Null);
        match command {
            "runInTerminal" => match self.spawn_target(&arguments) {
                Ok(pid) => {
                    let body = json!({ "processId": pid, "shellProcessId": pid });
                    let _ = self.client.respond(seq, command, true, None, body);
                }
                Err(e) => {
                    self.errors.push(e.clone());
                    updates.push(DebugUpdate::Error(e.clone()));
                    let _ = self
                        .client
                        .respond(seq, command, false, Some(&e), Value::Null);
                }
            },
            "startDebugging" => {
                let message = "child debug sessions are not supported yet";
                self.errors.push(message.to_string());
                updates.push(DebugUpdate::Error(message.to_string()));
                let _ = self
                    .client
                    .respond(seq, command, false, Some(message), Value::Null);
            }
            "handshake" => {
                let _ = self.client.respond(seq, command, true, None, Value::Null);
            }
            other => {
                let message = format!("unsupported reverse request: {other}");
                self.errors.push(message.clone());
                updates.push(DebugUpdate::Error(message.clone()));
                let _ = self
                    .client
                    .respond(seq, command, false, Some(&message), Value::Null);
            }
        }
    }

    /// Starts a command requested by the adapter (`runInTerminal`) and pumps
    /// its output into the debug console.
    fn spawn_target(&mut self, arguments: &Value) -> Result<u32, String> {
        let argv: Vec<String> = arguments
            .get("args")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let Some(program) = argv.first() else {
            return Err("runInTerminal: the adapter asked for an empty command".to_string());
        };
        let cwd = arguments
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| self.root.clone());
        let mut command = Command::new(program);
        command
            .args(&argv[1..])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(env) = arguments.get("env").and_then(Value::as_object) {
            for (key, value) in env {
                if let Some(value) = value.as_str() {
                    command.env(key, value);
                }
            }
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot start debuggee `{program}`: {e}"))?;
        let pid = child.id();
        let sink = self.target_output.clone();
        if let Some(stdout) = child.stdout.take() {
            pump(stdout, sink.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            pump(stderr, sink);
        }
        self.target = Some(child);
        Ok(pid)
    }
}

/// Reads a child pipe line by line into `sink`.
fn pump<R: std::io::Read + Send + 'static>(reader: R, sink: Arc<Mutex<Vec<String>>>) {
    std::thread::spawn(move || {
        let reader = BufReader::new(reader);
        for line in reader.lines().map_while(|line| line.ok()) {
            if let Ok(mut sink) = sink.lock() {
                if sink.len() < 5000 {
                    sink.push(line);
                }
            }
        }
    });
}

/// Substitutes `{placeholders}` in one string.
fn substitute_str(text: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = text.to_string();
    for (key, value) in vars {
        out = out.replace(&format!("{{{key}}}"), value);
    }
    out
}

/// Substitutes placeholders throughout a JSON value.
pub fn substitute(value: &Value, vars: &BTreeMap<String, String>) -> Value {
    match value {
        Value::String(text) => Value::String(substitute_str(text, vars)),
        Value::Array(items) => Value::Array(items.iter().map(|v| substitute(v, vars)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute(v, vars)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn parse_frame(value: &Value) -> FrameInfo {
    FrameInfo {
        id: value.get("id").and_then(Value::as_i64).unwrap_or(0),
        name: value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("frame")
            .to_string(),
        source: value
            .pointer("/source/path")
            .and_then(Value::as_str)
            .map(PathBuf::from),
        line: value.get("line").and_then(Value::as_i64).unwrap_or(1),
        column: value.get("column").and_then(Value::as_i64).unwrap_or(1),
        instruction_pointer_reference: value
            .get("instructionPointerReference")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

fn parse_variables(body: &Value) -> Vec<VariableInfo> {
    body.get("variables")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|v| VariableInfo {
                    name: v
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    value: v
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    type_name: v.get("type").and_then(Value::as_str).map(str::to_string),
                    variables_reference: v
                        .get("variablesReference")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    evaluate_name: v
                        .get("evaluateName")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_disasm(value: &Value) -> DisasmLine {
    DisasmLine {
        address: value
            .get("address")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        instruction: value
            .get("instruction")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        symbol: value
            .get("symbol")
            .and_then(Value::as_str)
            .map(str::to_string),
        line: value
            .pointer("/location/line")
            .and_then(Value::as_u64)
            .map(|n| n as usize),
        location: value
            .pointer("/location/path")
            .and_then(Value::as_str)
            .map(PathBuf::from),
    }
}

// ---------------------------------------------------------------------------
// Panel state
// ---------------------------------------------------------------------------

/// A section of the debug panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Section {
    #[default]
    Threads,
    Stack,
    Variables,
    Watches,
    Registers,
    Disassembly,
}

impl Section {
    pub const ALL: [Section; 6] = [
        Section::Threads,
        Section::Stack,
        Section::Variables,
        Section::Watches,
        Section::Registers,
        Section::Disassembly,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Section::Threads => "Threads",
            Section::Stack => "Call Stack",
            Section::Variables => "Variables",
            Section::Watches => "Watch",
            Section::Registers => "Registers",
            Section::Disassembly => "Disassembly",
        }
    }

    /// The next section in the cycle.
    pub fn next(self) -> Section {
        let index = Section::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Section::ALL[(index + 1) % Section::ALL.len()]
    }

    /// The previous section in the cycle.
    pub fn prev(self) -> Section {
        let index = Section::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Section::ALL[(index + Section::ALL.len() - 1) % Section::ALL.len()]
    }
}

/// Focus and selection state for the debug panel.
#[derive(Debug, Clone, Default)]
pub struct DebugUi {
    /// The panel is drawn.
    pub open: bool,
    /// Keys are routed to the panel rather than the editor.
    pub focus: bool,
    /// The section navigation keys act on.
    pub section: Section,
    /// Selected row per section.
    pub selected: BTreeMap<Section, usize>,
    /// First visible row of the panel.
    pub scroll: u16,
}

impl DebugUi {
    /// The selected row of `section`.
    pub fn selected(&self, section: Section) -> usize {
        self.selected.get(&section).copied().unwrap_or(0)
    }

    /// Moves the selection inside `section`, clamping to `len` rows.
    pub fn move_selection(&mut self, section: Section, delta: isize, len: usize) {
        if len == 0 {
            self.selected.insert(section, 0);
            return;
        }
        let current = self.selected(section) as isize;
        let next = (current + delta).clamp(0, len as isize - 1);
        self.selected.insert(section, next as usize);
    }

    /// Clamps every section's selection to the current row counts.
    pub fn clamp(&mut self, session: &DebugSession) {
        for section in Section::ALL {
            let len = row_count(session, section);
            let index = self.selected(section).min(len.saturating_sub(1));
            self.selected.insert(section, index);
        }
    }
}

/// Number of selectable rows in a section.
pub fn row_count(session: &DebugSession, section: Section) -> usize {
    match section {
        Section::Threads => session.threads.len(),
        Section::Stack => session.frames.len(),
        Section::Variables => session.variables.len(),
        Section::Watches => session.watches.len(),
        Section::Registers => session.registers.len(),
        Section::Disassembly => session.disassembly.len(),
    }
}

/// Whether a section has anything to show, including capability gating.
pub fn section_visible(session: &DebugSession, section: Section) -> bool {
    match section {
        Section::Threads | Section::Stack | Section::Variables | Section::Watches => true,
        Section::Registers => !session.registers.is_empty() || has_registers_scope(session),
        Section::Disassembly => session.caps.supports_disassemble_request,
    }
}

fn has_registers_scope(session: &DebugSession) -> bool {
    session
        .scopes
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case("registers"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_round_trips() {
        let message = json!({"seq": 1, "type": "request", "command": "initialize"});
        let wire = encode_message(&message);
        let mut reader = &wire[..];
        assert_eq!(read_message(&mut reader).unwrap(), message);
    }

    #[test]
    fn reads_consecutive_messages() {
        let mut wire = encode_message(&json!({"id": 1}));
        wire.extend(encode_message(&json!({"id": 2})));
        let mut reader = &wire[..];
        assert_eq!(read_message(&mut reader).unwrap()["id"], 1);
        assert_eq!(read_message(&mut reader).unwrap()["id"], 2);
    }

    #[test]
    fn missing_content_length_is_an_error() {
        let wire = b"Content-Type: application/vscode-jsonrpc\r\n\r\n".to_vec();
        assert!(read_message(&mut &wire[..]).is_err());
    }

    #[test]
    fn capabilities_are_read_from_the_initialize_body() {
        let caps = AdapterCapabilities::from_value(&json!({
            "supportsConfigurationDoneRequest": true,
            "supportsDisassembleRequest": true,
            "supportsRestartRequest": false,
        }));
        assert!(caps.supports_configuration_done_request);
        assert!(caps.supports_disassemble_request);
        assert!(!caps.supports_restart_request);
    }

    #[test]
    fn adapters_are_selected_by_extension() {
        let adapters = default_adapters();
        let python = resolve_adapter(Path::new("main.py"), &adapters).unwrap();
        assert_eq!(python.name, "debugpy");
        let rust = resolve_adapter(Path::new("main.rs"), &adapters).unwrap();
        assert_eq!(rust.name, "codelldb");
        assert!(resolve_adapter(Path::new("notes.md"), &adapters).is_none());
    }

    #[test]
    fn config_overrides_replace_adapter_fields() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "debugpy".to_string(),
            BTreeMap::from([
                ("command".to_string(), "py-debug".to_string()),
                ("transport".to_string(), "tcp".to_string()),
                ("address".to_string(), "127.0.0.1:5678".to_string()),
                (
                    "launch".to_string(),
                    r#"{"request":"launch","program":"{file}"}"#.to_string(),
                ),
            ]),
        );
        let (adapters, warnings) = adapters(&overrides);
        assert!(warnings.is_empty(), "{warnings:?}");
        let debugpy = adapters.iter().find(|a| a.name == "debugpy").unwrap();
        assert_eq!(debugpy.command, "py-debug");
        assert_eq!(debugpy.transport, Transport::Tcp);
        assert_eq!(debugpy.address.as_deref(), Some("127.0.0.1:5678"));
        assert_eq!(debugpy.launch["program"], "{file}");
    }

    #[test]
    fn unknown_overrides_are_reported() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "debugpy".to_string(),
            BTreeMap::from([("teleport".to_string(), "yes".to_string())]),
        );
        let (_, warnings) = adapters(&overrides);
        assert!(
            warnings.iter().any(|w| w.contains("teleport")),
            "{warnings:?}"
        );
    }

    #[test]
    fn placeholders_are_substituted_recursively() {
        let vars = BTreeMap::from([
            ("file".to_string(), "/work/a.py".to_string()),
            ("root".to_string(), "/work".to_string()),
        ]);
        let value = json!({"program": "{file}", "list": ["{root}", 3]});
        assert_eq!(
            substitute(&value, &vars),
            json!({"program": "/work/a.py", "list": ["/work", 3]})
        );
    }

    #[test]
    fn extension_lookup_is_case_insensitive() {
        assert_eq!(extension_of(Path::new("A.RS")), "rs");
        assert_eq!(extension_of(Path::new("Makefile")), "");
    }

    #[test]
    fn section_cycles_wrap() {
        assert_eq!(Section::Threads.prev(), Section::Disassembly);
        assert_eq!(Section::Disassembly.next(), Section::Threads);
        for section in Section::ALL {
            assert_eq!(section.next().prev(), section);
        }
    }
}
