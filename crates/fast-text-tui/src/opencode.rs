//! OpenCode CLI integration.
//!
//! Fast Text can hand the active buffer to [OpenCode](https://opencode.ai):
//! the editor builds a self-contained prompt (file, language, selection and
//! diagnostics), runs `opencode run <prompt>` in the workspace root, and shows
//! the captured output in the terminal panel. Edits OpenCode makes on disk are
//! picked up by the external-change watcher, so the buffer updates in place.
//!
//! The prompt builders are pure functions so the wording can be tested without
//! OpenCode installed.

use std::path::Path;

/// What the user asked OpenCode to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Task {
    /// Fix the bugs in the selected code.
    FixSelection,
    /// Fix the active file using its diagnostics.
    FixFile,
    /// Explain (and fix) the active file's diagnostics.
    ExplainDiagnostics,
}

impl Task {
    /// Short label for the status bar.
    pub fn label(self) -> &'static str {
        match self {
            Task::FixSelection => "OpenCode: fixing the selection",
            Task::FixFile => "OpenCode: fixing the file",
            Task::ExplainDiagnostics => "OpenCode: explaining diagnostics",
        }
    }
}

/// One diagnostic line included in a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticLine {
    /// 1-based line number.
    pub line: usize,
    /// `error`, `warning`, …
    pub severity: String,
    pub message: String,
}

impl DiagnosticLine {
    fn render(&self) -> String {
        format!("- line {}: {}: {}", self.line, self.severity, self.message)
    }
}

/// The language tag used inside a Markdown code fence.
fn fence_language(language: &str) -> String {
    language.trim().to_ascii_lowercase().replace(' ', "-")
}

/// Builds the prompt for `opencode run`.
pub fn prompt(
    task: Task,
    file: &Path,
    language: &str,
    selection: &str,
    diagnostics: &[DiagnosticLine],
) -> String {
    let file = file.display();
    let lang = fence_language(language);
    let mut out = String::new();
    match task {
        Task::FixSelection => {
            out.push_str(
                "You are helping inside the Fast Text editor. Fix the bugs in the selected code.\n",
            );
            out.push_str(&format!("File: {file} ({language})\n\n```{lang}\n"));
            out.push_str(selection.trim_end());
            out.push_str("\n```\n");
            if !diagnostics.is_empty() {
                out.push_str("\nDiagnostics in the file:\n");
                for diagnostic in diagnostics {
                    out.push_str(&diagnostic.render());
                    out.push('\n');
                }
            }
            out.push_str(
                "\nApply the fix directly to the file. Keep the change minimal and preserve the surrounding style.",
            );
        }
        Task::FixFile => {
            out.push_str(&format!(
                "You are helping inside the Fast Text editor. Fix the bugs in {file} ({language}).\n"
            ));
            if !diagnostics.is_empty() {
                out.push_str("\nDiagnostics:\n");
                for diagnostic in diagnostics {
                    out.push_str(&diagnostic.render());
                    out.push('\n');
                }
            } else {
                out.push_str("\nRead the file, find the bugs, and fix them.\n");
            }
            out.push_str(
                "Apply the fix directly to the file. Keep the change minimal and preserve the surrounding style.",
            );
        }
        Task::ExplainDiagnostics => {
            out.push_str(&format!(
                "You are helping inside the Fast Text editor. Explain and fix the diagnostics in {file} ({language}).\n"
            ));
            if diagnostics.is_empty() {
                out.push_str(
                    "\nThere are no reported diagnostics; review the file for bugs instead.\n",
                );
            } else {
                out.push_str("\nDiagnostics:\n");
                for diagnostic in diagnostics {
                    out.push_str(&diagnostic.render());
                    out.push('\n');
                }
            }
            out.push_str("\nFix the underlying problems in the file.");
        }
    }
    out
}

/// The `opencode run` argument vector for `prompt`.
pub fn run_args(prompt: &str) -> Vec<String> {
    vec!["run".to_string(), prompt.to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_selection_prompt_carries_the_code_and_diagnostics() {
        let text = prompt(
            Task::FixSelection,
            &PathBuf::from("/work/src/lib.rs"),
            "Rust",
            "fn broken() { let x = ; }",
            &[DiagnosticLine {
                line: 3,
                severity: "error".into(),
                message: "expected expression".into(),
            }],
        );
        assert!(text.contains("/work/src/lib.rs"));
        assert!(text.contains("```rust"));
        assert!(text.contains("fn broken()"));
        assert!(text.contains("line 3: error: expected expression"));
        assert!(text.contains("Apply the fix directly to the file"));
    }

    #[test]
    fn a_file_prompt_works_without_diagnostics() {
        let text = prompt(
            Task::FixFile,
            &PathBuf::from("/work/a.py"),
            "Python",
            "",
            &[],
        );
        assert!(text.contains("/work/a.py"));
        assert!(text.contains("Read the file, find the bugs"));
        assert!(!text.contains("```"));
    }

    #[test]
    fn an_explain_prompt_says_when_there_is_nothing_reported() {
        let text = prompt(
            Task::ExplainDiagnostics,
            &PathBuf::from("/work/a.go"),
            "Go",
            "",
            &[],
        );
        assert!(text.contains("no reported diagnostics"));
    }

    #[test]
    fn run_args_are_shell_free() {
        assert_eq!(
            run_args("fix it"),
            vec!["run".to_string(), "fix it".to_string()]
        );
    }
}
