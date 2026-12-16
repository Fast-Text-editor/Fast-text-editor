//! End-to-end tests for the DAP client against a mock adapter.
//!
//! The mock is a tiny Python program speaking the real wire protocol, so the
//! whole path (spawn, framing, handshake, breakpoints, stopped → threads →
//! stack → scopes → variables, evaluate, registers and disassembly) is
//! exercised without a debugger installed.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fast_text_tui::debug::{
    candidates_for, AdapterConfig, DebugSession, DebugUpdate, Phase, Transport,
};
use serde_json::json;

const MOCK_ADAPTER: &str = r#"
import json, os, sys

FILE = sys.argv[1] if len(sys.argv) > 1 else ""

def read_message():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.strip()
        if not line:
            break
        if line.lower().startswith(b"content-length:"):
            length = int(line.split(b":", 1)[1])
    body = sys.stdin.buffer.read(length)
    return json.loads(body)

def send(message):
    body = json.dumps(message).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()

seq = 0
def event(name, body):
    global seq
    seq += 1
    send({"seq": seq, "type": "event", "event": name, "body": body})

def response(request, body, success=True):
    global seq
    seq += 1
    send({"seq": seq, "type": "response", "request_seq": request["seq"],
          "command": request["command"], "success": success, "body": body})

while True:
    request = read_message()
    if request is None:
        break
    command = request.get("command")
    args = request.get("arguments") or {}
    if command == "initialize":
        response(request, {
            "supportsConfigurationDoneRequest": True,
            "supportsDisassembleRequest": True,
            "supportsEvaluateForHovers": True,
        })
        event("initialized", {})
    elif command == "launch":
        response(request, {})
    elif command == "setBreakpoints":
        points = args.get("breakpoints") or []
        response(request, {"breakpoints": [{"verified": True, "line": p["line"]} for p in points]})
    elif command == "configurationDone":
        response(request, {})
        event("stopped", {"threadId": 1, "reason": "breakpoint", "allThreadsStopped": True})
    elif command == "threads":
        response(request, {"threads": [{"id": 1, "name": "main thread"}]})
    elif command == "stackTrace":
        response(request, {"stackFrames": [
            {"id": 100, "name": "main", "source": {"path": FILE}, "line": 3,
             "column": 1, "instructionPointerReference": "0x1000"},
            {"id": 101, "name": "helper", "source": {"path": FILE}, "line": 8,
             "column": 5},
        ]})
    elif command == "scopes":
        response(request, {"scopes": [
            {"name": "Locals", "variablesReference": 10, "expensive": False},
            {"name": "Registers", "variablesReference": 20, "expensive": False},
        ]})
    elif command == "variables":
        ref = args.get("variablesReference")
        if ref == 10:
            response(request, {"variables": [
                {"name": "x", "value": "42", "type": "int", "variablesReference": 11},
            ]})
        elif ref == 11:
            response(request, {"variables": [
                {"name": "inner", "value": "7", "type": "int", "variablesReference": 0},
            ]})
        elif ref == 20:
            response(request, {"variables": [
                {"name": "pc", "value": "0x1000", "variablesReference": 0},
            ]})
        else:
            response(request, {"variables": []})
    elif command == "evaluate":
        expression = args.get("expression", "")
        frame = args.get("frameId")
        response(request, {"result": "%s=%s" % (expression, frame), "type": "str",
                           "variablesReference": 0})
    elif command == "disassemble":
        response(request, {"instructions": [
            {"address": "0x1000", "instruction": "nop", "symbol": "main"},
            {"address": "0x1001", "instruction": "ret"},
        ]})
    elif command == "disconnect":
        response(request, {})
        break
    else:
        response(request, {})
"#;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ft-debug-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn python_available() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn wait_for<F: FnMut() -> bool>(mut condition: F, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    condition()
}

#[test]
fn drives_a_mock_adapter_through_a_stopped_session() {
    if !python_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = TempDir::new("session");
    let script = dir.path().join("mock_dap.py");
    let mut file = std::fs::File::create(&script).unwrap();
    file.write_all(MOCK_ADAPTER.as_bytes()).unwrap();
    file.flush().unwrap();

    let source = dir.path().join("main.txt");
    std::fs::write(&source, "one\ntwo\nthree\n").unwrap();

    let adapter = AdapterConfig {
        name: "mock".into(),
        command: "python3".into(),
        args: vec![
            script.to_string_lossy().into_owned(),
            source.to_string_lossy().into_owned(),
        ],
        transport: Transport::Stdio,
        address: None,
        languages: vec!["txt".into()],
        launch: json!({ "request": "launch" }),
        attach: json!({ "request": "attach" }),
        build: None,
    };
    assert_eq!(
        candidates_for(&source, std::slice::from_ref(&adapter)).len(),
        1
    );

    let mut breakpoints = std::collections::BTreeMap::new();
    breakpoints.insert(source.clone(), [1usize].into_iter().collect());

    let mut session = DebugSession::launch(&adapter, &source, dir.path(), &breakpoints, false)
        .expect("launch mock adapter");

    let mut updates = Vec::new();
    let ready = wait_for(
        || {
            updates.extend(session.poll());
            !session.frames.is_empty() && !session.variables.is_empty()
        },
        Duration::from_secs(10),
    );
    assert!(ready, "session did not stop at a frame: {updates:?}");

    assert_eq!(session.phase, Phase::Stopped);
    assert_eq!(session.threads.len(), 1);
    assert_eq!(session.frames.len(), 2);
    assert_eq!(session.frames[0].name, "main");

    // The top frame's source is reported for the editor to jump to.
    assert!(
        updates.iter().any(|u| matches!(
            u,
            DebugUpdate::SourceJump { path, line } if path == &source && *line == 2
        )),
        "{updates:?}"
    );

    // Capabilities gated the disassembly request, and the Registers scope
    // populated the register list.
    let has_disasm = wait_for(
        || {
            updates.extend(session.poll());
            !session.disassembly.is_empty()
        },
        Duration::from_secs(5),
    );
    assert!(has_disasm, "disassembly was not requested: {updates:?}");
    assert_eq!(session.disassembly[0].address, "0x1000");

    let has_registers = wait_for(
        || {
            updates.extend(session.poll());
            !session.registers.is_empty()
        },
        Duration::from_secs(5),
    );
    assert!(has_registers, "registers were not loaded");
    assert_eq!(session.registers[0].name, "pc");

    // Lazy variables: expanding `x` loads its child.
    let x = session
        .variables
        .iter()
        .position(|n| n.variable.name == "x")
        .unwrap();
    assert_eq!(session.variables[x].variable.value, "42");
    session.toggle_variable(x);
    let expanded = wait_for(
        || {
            updates.extend(session.poll());
            session.variables.iter().any(|n| n.variable.name == "inner")
        },
        Duration::from_secs(5),
    );
    assert!(expanded, "child variable was not loaded lazily");
    assert!(session.variables[x].expanded);

    // Watches are evaluated with the active frame id.
    session.add_watch("x + 1");
    let watched = wait_for(
        || {
            updates.extend(session.poll());
            session.watches.first().is_some_and(|w| w.value.is_some())
        },
        Duration::from_secs(5),
    );
    assert!(watched, "watch was not evaluated");
    assert_eq!(session.watches[0].value.as_deref(), Some("x + 1=100"));

    // The panel renders every supported section.
    let mut app = fast_text_tui::app::App::new(vec![source.clone()]);
    app.set_terminal_size(120, 40);
    app.debug = Some(session);
    app.debug_ui.open = true;
    let backend = ratatui::backend::TestBackend::new(120, 40);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| fast_text_tui::ui::draw(&mut app, frame))
        .unwrap();
    let out = format!("{}", terminal.backend());
    for expected in [
        "Threads",
        "Call Stack",
        "Variables",
        "Registers",
        "Disassembly",
        "main thread",
        "x = 42",
        "0x1000",
    ] {
        assert!(out.contains(expected), "missing {expected}:\n{out}");
    }

    // F9 toggles a breakpoint in the open file and the gutter shows it.
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    app.debug_ui.focus = false;
    app.debug_ui.open = false;
    app.handle_key(KeyEvent::new(KeyCode::F(9), KeyModifiers::NONE));
    // Breakpoints are keyed by canonical path (Windows adds a `\\?\` prefix,
    // macOS resolves /var to /private/var).
    let key = std::fs::canonicalize(&source).unwrap_or_else(|_| source.clone());
    assert!(
        app.breakpoints
            .get(&key)
            .is_some_and(|lines| lines.contains(&0)),
        "{:?}",
        app.breakpoints
    );
    let backend = ratatui::backend::TestBackend::new(120, 40);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| fast_text_tui::ui::draw(&mut app, frame))
        .unwrap();
    let out = format!("{}", terminal.backend());
    assert!(out.contains('●'), "breakpoint marker missing:\n{out}");

    // Stepping requests are accepted and the session can be torn down.
    let session = app.debug.as_mut().unwrap();
    session.next();
    session.disconnect();
    assert!(session.is_terminated());
}
