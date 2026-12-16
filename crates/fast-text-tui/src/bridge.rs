//! A local bridge between the running editor and OpenCode (or any client).
//!
//! The bridge is a loopback-only TCP server speaking one JSON object per line.
//! It is started explicitly from the command palette, writes a discovery file
//! (`bridge.json` next to `config.toml`) containing the port and a random
//! token, and stops when the editor exits or the palette command stops it.
//!
//! Requests are handed to the UI thread through a channel: the server thread
//! never touches editor state. Connected clients can also receive events such
//! as `file_changed`, which is how OpenCode sees external edits as they land.
//!
//! Request shape:
//!
//! ```json
//! {"token":"…","id":1,"method":"state","params":{}}
//! ```
//!
//! Response shape:
//!
//! ```json
//! {"id":1,"result":{…}}
//! {"id":1,"error":"unsupported method `nope`"}
//! ```
//!
//! Event shape:
//!
//! ```json
//! {"event":"file_changed","data":{"path":"/work/a.rs","reloaded":true}}
//! ```

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// File name of the discovery document, beside `config.toml`.
pub const DISCOVERY_FILE: &str = "bridge.json";
/// How long the UI has to answer one request before the client is told it timed out.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// One request from a client, waiting for the UI thread to answer it.
pub struct BridgeRequest {
    pub id: u64,
    pub method: String,
    pub params: Value,
    pub reply: Sender<Value>,
}

/// A running bridge server.
pub struct BridgeHandle {
    pub port: u16,
    pub token: String,
    requests: Receiver<BridgeRequest>,
    clients: Arc<Mutex<Vec<TcpStream>>>,
    stop: Arc<AtomicBool>,
    discovery: PathBuf,
}

impl BridgeHandle {
    /// Starts the server on an ephemeral loopback port and publishes the
    /// discovery file.
    pub fn start() -> Result<Self, String> {
        Self::start_with(discovery_path())
    }

    /// Starts the server but publishes the discovery document at `discovery`
    /// (used by tests so they never touch the user's config directory).
    fn start_with(discovery: PathBuf) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("cannot start the OpenCode bridge: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("cannot read the bridge address: {e}"))?
            .port();
        let token = make_token();
        let (tx, requests) = mpsc::channel();
        let clients: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let document = json!({
            "port": port,
            "token": token,
            "pid": std::process::id(),
            "editor": "fast-text",
            "version": env!("CARGO_PKG_VERSION"),
        });
        if let Some(dir) = discovery.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        std::fs::write(
            &discovery,
            serde_json::to_vec_pretty(&document).unwrap_or_default(),
        )
        .map_err(|e| format!("cannot write {}: {e}", discovery.display()))?;
        restrict_permissions(&discovery);

        let thread_clients = clients.clone();
        let thread_stop = stop.clone();
        let thread_token = token.clone();
        std::thread::spawn(move || {
            if listener.set_nonblocking(true).is_err() {
                return;
            }
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stream.set_nonblocking(false).is_err() {
                            continue;
                        }
                        let tx = tx.clone();
                        let clients = thread_clients.clone();
                        let token = thread_token.clone();
                        let stop = thread_stop.clone();
                        std::thread::spawn(move || serve(stream, tx, clients, token, stop));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(40));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            port,
            token,
            requests,
            clients,
            stop,
            discovery,
        })
    }

    /// The next request, if one arrived.
    pub fn try_recv(&self) -> Option<BridgeRequest> {
        self.requests.try_recv().ok()
    }

    /// Sends an event to every connected client, dropping dead connections.
    pub fn broadcast(&self, event: &str, data: Value) {
        let line = format!("{}\n", json!({ "event": event, "data": data }));
        let mut clients = self.clients.lock().unwrap();
        clients.retain_mut(|stream| {
            stream
                .write_all(line.as_bytes())
                .and_then(|_| stream.flush())
                .is_ok()
        });
    }

    /// The discovery document this bridge published.
    pub fn discovery_path(&self) -> &std::path::Path {
        &self.discovery
    }

    /// Stops the server and removes the discovery file.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_file(&self.discovery);
    }
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Serves one client connection until it closes.
fn serve(
    stream: TcpStream,
    requests: Sender<BridgeRequest>,
    clients: Arc<Mutex<Vec<TcpStream>>>,
    token: String,
    stop: Arc<AtomicBool>,
) {
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut write_stream = stream;
    if let Ok(events) = write_stream.try_clone() {
        clients.lock().unwrap().push(events);
    }
    let reader = BufReader::new(read_stream);
    for line in reader.lines() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            let _ = writeln!(&mut write_stream, "{}", json!({ "error": "invalid JSON" }));
            continue;
        };
        let id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
        if value.get("token").and_then(Value::as_str) != Some(token.as_str()) {
            let _ = writeln!(
                &mut write_stream,
                "{}",
                json!({ "id": id, "error": "unauthorized: bad bridge token" })
            );
            continue;
        }
        let method = value
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        let (reply, answer) = mpsc::channel();
        if requests
            .send(BridgeRequest {
                id,
                method,
                params,
                reply,
            })
            .is_err()
        {
            break;
        }
        let response = match answer.recv_timeout(REPLY_TIMEOUT) {
            Ok(response) => response,
            Err(_) => json!({ "error": "the editor did not answer in time" }),
        };
        let mut message = response;
        if let Some(object) = message.as_object_mut() {
            object.insert("id".into(), json!(id));
        }
        if writeln!(&mut write_stream, "{message}").is_err() {
            break;
        }
    }
}

/// Where the discovery document lives: beside `config.toml`.
pub fn discovery_path() -> PathBuf {
    crate::config::Config::path()
        .and_then(|path| path.parent().map(|dir| dir.join(DISCOVERY_FILE)))
        .unwrap_or_else(|| std::env::temp_dir().join(DISCOVERY_FILE))
}

/// A random-ish token from the process, clock and thread, without a `rand`
/// dependency. It only has to be unguessable on the local machine.
fn make_token() -> String {
    let mut hasher = DefaultHasher::new();
    std::process::id().hash(&mut hasher);
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .hash(&mut hasher);
    std::thread::current().id().hash(&mut hasher);
    (&hasher as *const _ as usize).hash(&mut hasher);
    let first = hasher.finish();
    first.hash(&mut hasher);
    format!("{first:016x}{:016x}", hasher.finish())
}

/// Tightens the discovery file to owner-only where the platform allows it.
fn restrict_permissions(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A client that speaks the line protocol, for tests.
    fn call(port: u16, token: &str, id: u64, method: &str, params: Value) -> Value {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        writeln!(
            stream,
            "{}",
            json!({"token": token, "id": id, "method": method, "params": params})
        )
        .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn tokens_are_unique_and_long_enough() {
        let a = make_token();
        let b = make_token();
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn discovery_lives_beside_the_config() {
        let path = discovery_path();
        assert!(path.ends_with(DISCOVERY_FILE));
    }

    #[test]
    fn requests_round_trip_and_bad_tokens_are_refused() {
        let dir = std::env::temp_dir().join(format!("ft-bridge-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut bridge = BridgeHandle::start_with(dir.join(DISCOVERY_FILE)).unwrap();
        assert!(bridge.discovery_path().exists());
        let port = bridge.port;
        let token = bridge.token.clone();

        // A wrong token is refused without involving the editor.
        let refused = call(port, "wrong", 8, "state", json!(null));
        assert_eq!(refused["id"], 8);
        assert!(refused["error"].as_str().unwrap().contains("unauthorized"));

        // A valid request blocks on the client side until the UI answers.
        let client = std::thread::spawn(move || {
            call(port, &token, 7, "state", json!({"include_text": true}))
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut answered = false;
        while Instant::now() < deadline {
            if let Some(request) = bridge.try_recv() {
                assert_eq!(request.id, 7);
                assert_eq!(request.method, "state");
                let response = json!({ "method": request.method, "echo": request.params });
                let _ = request.reply.send(response);
                answered = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(answered, "no request arrived");

        let answer = client.join().unwrap();
        assert_eq!(answer["id"], 7);
        assert_eq!(answer["method"], "state");
        assert_eq!(answer["echo"]["include_text"], true);

        bridge.stop();
        assert!(!dir.join(DISCOVERY_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
