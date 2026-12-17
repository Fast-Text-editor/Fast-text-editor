//! One-click "run the active file" support.
//!
//! The editor builds a shell line for the active buffer's language (compiling
//! ahead of time where the language needs it), runs it with the platform
//! shell, and prints the captured output in the terminal panel. Keeping the
//! line as plain data makes it testable and lets the console show exactly what
//! ran.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A command ready to run, with the directory it runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCommand {
    /// Shell line, e.g. `cargo run --quiet` or `python3 'main.py'`.
    pub line: String,
    /// Short label for the status bar, e.g. `cargo run`.
    pub label: String,
    pub cwd: PathBuf,
}

/// The shell used to execute a [`RunCommand`].
pub fn shell() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    }
}

/// Runs `command`, capturing stdout and stderr.
pub fn execute(command: &RunCommand) -> std::io::Result<Output> {
    let (program, flag) = shell();
    Command::new(program)
        .arg(flag)
        .arg(&command.line)
        .current_dir(&command.cwd)
        .output()
}

/// Runs one program with arguments and no shell, capturing its output.
pub fn execute_program(program: &str, args: &[String], cwd: &Path) -> std::io::Result<Output> {
    Command::new(program).args(args).current_dir(cwd).output()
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

/// A project-wide task the Run menu can start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectTask {
    Build,
    Test,
}

impl ProjectTask {
    /// Menu label.
    pub fn label(self) -> &'static str {
        match self {
            ProjectTask::Build => "Build project",
            ProjectTask::Test => "Run tests",
        }
    }
}

/// The build or test command for the project rooted at `root`, if the project
/// type is recognised.
pub fn project_command(root: &Path, task: ProjectTask) -> Option<RunCommand> {
    let has = |name: &str| root.join(name).exists();
    let python = if cfg!(windows) { "python" } else { "python3" };
    let (line, label): (String, &str) = if has("Cargo.toml") {
        match task {
            ProjectTask::Build => ("cargo build".to_string(), "cargo build"),
            ProjectTask::Test => ("cargo test".to_string(), "cargo test"),
        }
    } else if has("go.mod") {
        match task {
            ProjectTask::Build => ("go build ./...".to_string(), "go build"),
            ProjectTask::Test => ("go test ./...".to_string(), "go test"),
        }
    } else if has("package.json") {
        match task {
            ProjectTask::Build => ("npm run build".to_string(), "npm run build"),
            ProjectTask::Test => ("npm test".to_string(), "npm test"),
        }
    } else if has("pyproject.toml")
        || has("setup.py")
        || has("pytest.ini")
        || has("requirements.txt")
    {
        match task {
            ProjectTask::Build => (format!("{python} -m compileall -q ."), "compileall"),
            ProjectTask::Test => ("pytest".to_string(), "pytest"),
        }
    } else if has("Makefile") || has("makefile") {
        match task {
            ProjectTask::Build => ("make".to_string(), "make"),
            ProjectTask::Test => ("make test".to_string(), "make test"),
        }
    } else if has("CMakeLists.txt") {
        match task {
            ProjectTask::Build => ("cmake --build build".to_string(), "cmake build"),
            ProjectTask::Test => ("ctest --test-dir build".to_string(), "ctest"),
        }
    } else {
        return None;
    };
    Some(RunCommand {
        line,
        label: label.to_string(),
        cwd: root.to_path_buf(),
    })
}

/// Quotes a path for the platform shell.
fn quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// The nearest ancestor of `start` containing `Cargo.toml`.
fn cargo_root(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start);
    while let Some(current) = dir {
        if current.join("Cargo.toml").is_file() {
            return Some(current.to_path_buf());
        }
        dir = current.parent();
    }
    None
}

/// A scratch executable path for compiled run commands.
fn scratch(root: &Path, stem: &str) -> PathBuf {
    let name = if cfg!(windows) {
        format!(".fast-text-run-{stem}.exe")
    } else {
        format!(".fast-text-run-{stem}")
    };
    root.join(name)
}

/// Builds the run command for `path`, or `None` when the language has no
/// known runner. `root` is the workspace folder, used for scratch binaries.
pub fn command_for(path: &Path, root: &Path) -> Option<RunCommand> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let file = quote(path);
    let dir = path.parent().unwrap_or(root).to_path_buf();
    let cmd = |line: String, label: &str, cwd: PathBuf| RunCommand {
        line,
        label: label.to_string(),
        cwd,
    };

    let python = if cfg!(windows) { "python" } else { "python3" };
    Some(match ext.as_str() {
        "rs" => match cargo_root(&dir) {
            Some(crate_dir) => cmd("cargo run --quiet".to_string(), "cargo run", crate_dir),
            None => {
                let bin = scratch(root, "rust");
                cmd(
                    format!("rustc -g -o {} {} && {}", quote(&bin), file, quote(&bin)),
                    "rustc",
                    root.to_path_buf(),
                )
            }
        },
        "py" | "pyw" => cmd(format!("{python} {file}"), python, dir),
        "js" | "mjs" | "cjs" => cmd(format!("node {file}"), "node", dir),
        "ts" | "tsx" | "mts" | "cts" => cmd(format!("npx --yes tsx {file}"), "tsx", dir),
        "go" => cmd(format!("go run {file}"), "go run", dir),
        "rk" | "rusk" => cmd(format!("rusk {file}"), "rusk", dir),
        "sh" | "bash" => cmd(format!("bash {file}"), "bash", dir),
        "zsh" => cmd(format!("zsh {file}"), "zsh", dir),
        "rb" => cmd(format!("ruby {file}"), "ruby", dir),
        "php" => cmd(format!("php {file}"), "php", dir),
        "pl" | "pm" => cmd(format!("perl {file}"), "perl", dir),
        "lua" => cmd(format!("lua {file}"), "lua", dir),
        "java" => cmd(format!("java {file}"), "java", dir),
        "swift" => cmd(format!("swift {file}"), "swift", dir),
        "c" | "h" => {
            let bin = scratch(root, "c");
            cmd(
                format!("cc -g -o {} {} && {}", quote(&bin), file, quote(&bin)),
                "cc",
                root.to_path_buf(),
            )
        }
        "cc" | "cpp" | "cxx" | "hpp" | "hxx" => {
            let bin = scratch(root, "cpp");
            cmd(
                format!("c++ -g -o {} {} && {}", quote(&bin), file, quote(&bin)),
                "c++",
                root.to_path_buf(),
            )
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_languages_get_a_runner() {
        let root = Path::new("/work");
        let py = command_for(Path::new("/work/a.py"), root).unwrap();
        assert!(py.line.contains("a.py"));
        assert_eq!(py.cwd, Path::new("/work"));

        let js = command_for(Path::new("/work/a.js"), root).unwrap();
        assert!(js.line.starts_with("node "));

        let rusk = command_for(Path::new("/work/main.rk"), root).unwrap();
        assert_eq!(rusk.label, "rusk");
        assert!(rusk.line.contains("main.rk"));

        assert!(command_for(Path::new("/work/notes.md"), root).is_none());
        assert!(command_for(Path::new("/work/noext"), root).is_none());
    }

    #[test]
    fn rust_uses_cargo_when_a_manifest_is_nearby() {
        let dir = std::env::temp_dir().join(format!("ft-run-test-{}", std::process::id()));
        let project = dir.join("project/src");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(dir.join("project/Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let file = project.join("main.rs");

        let run = command_for(&file, &dir).unwrap();
        assert_eq!(run.label, "cargo run");
        assert_eq!(run.cwd, dir.join("project"));

        std::fs::remove_file(dir.join("project/Cargo.toml")).unwrap();
        let run = command_for(&file, &dir).unwrap();
        assert_eq!(run.label, "rustc");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paths_are_quoted_for_the_shell() {
        if cfg!(windows) {
            assert_eq!(quote(Path::new(r"C:\a b.rs")), r#""C:\a b.rs""#);
        } else {
            assert_eq!(quote(Path::new("/tmp/a b.rs")), "'/tmp/a b.rs'");
            assert_eq!(quote(Path::new("/tmp/it's.rs")), "'/tmp/it'\\''s.rs'");
        }
    }

    #[test]
    fn project_commands_are_detected() {
        let dir = std::env::temp_dir().join(format!("ft-project-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(project_command(&dir, ProjectTask::Build).is_none());

        std::fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        let build = project_command(&dir, ProjectTask::Build).unwrap();
        assert_eq!(build.line, "cargo build");
        let test = project_command(&dir, ProjectTask::Test).unwrap();
        assert_eq!(test.line, "cargo test");
        assert_eq!(test.cwd, dir);

        std::fs::write(dir.join("package.json"), "{}").unwrap();
        // Cargo wins because it is checked first.
        assert_eq!(
            project_command(&dir, ProjectTask::Test).unwrap().line,
            "cargo test"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_shell_matches_the_platform() {
        let (program, flag) = shell();
        if cfg!(windows) {
            assert_eq!((program, flag), ("cmd", "/C"));
        } else {
            assert_eq!((program, flag), ("sh", "-c"));
        }
    }

    #[test]
    fn executes_and_captures_output() {
        let root = std::env::temp_dir();
        let command = if cfg!(windows) {
            RunCommand {
                line: "echo hello".to_string(),
                label: "echo".to_string(),
                cwd: root,
            }
        } else {
            RunCommand {
                line: "printf hello".to_string(),
                label: "printf".to_string(),
                cwd: root,
            }
        };
        let out = execute(&command).unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello");
    }
}
