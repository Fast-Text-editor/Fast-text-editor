//! Granular plugin capabilities.
//!
//! A plugin never touches the editor directly: it asks the host to perform
//! [`EditorAction`]s. That makes it possible to describe exactly what a plugin
//! may do and to refuse the rest, even though scripts run in the same process.
//!
//! Capabilities are deliberately coarse enough to be explained in one line and
//! cheap to check:
//!
//! | Capability | Grants |
//! |------------|--------|
//! | `read` | `selected_text`, `document_text` |
//! | `edit` | insert/delete/undo/redo |
//! | `navigate` | move the caret or change the selection |
//! | `save` | write the buffer to disk |
//! | `format` | run the language-server formatter |
//! | `theme` | switch or define themes |
//! | `language` | change the buffer language |
//! | `status` | replace the status line |
//! | `cursor` | change the cursor shape |
//! | `wait` | pause automated playback |
//! | `commands` | register commands and keybindings |
//! | `hooks` | run buffer lifecycle hooks |
//!
//! The default is [`Capabilities::all`] for backwards compatibility with
//! plugins that predate the permission model. A source comment such as
//! `// permissions: read, edit` or an `.ft` manifest narrows that set.

use crate::action::EditorAction;

/// One thing a plugin may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Capability {
    /// Read the buffer text (`selected_text`, `document_text`).
    Read,
    /// Modify the buffer.
    Edit,
    /// Move the caret or change the selection.
    Navigate,
    /// Write the buffer to disk.
    Save,
    /// Run the formatter.
    Format,
    /// Switch or define color themes.
    Theme,
    /// Change the buffer language.
    Language,
    /// Replace the status line.
    Status,
    /// Change the cursor shape.
    Cursor,
    /// Pause scripted playback.
    Wait,
    /// Register commands and keybindings.
    Commands,
    /// Run buffer lifecycle hooks.
    Hooks,
}

impl Capability {
    /// Every capability, in documentation order.
    pub const ALL: [Capability; 12] = [
        Capability::Read,
        Capability::Edit,
        Capability::Navigate,
        Capability::Save,
        Capability::Format,
        Capability::Theme,
        Capability::Language,
        Capability::Status,
        Capability::Cursor,
        Capability::Wait,
        Capability::Commands,
        Capability::Hooks,
    ];

    /// The single-bit representation used by [`Capabilities`].
    pub const fn bit(self) -> u32 {
        1 << (self as u32)
    }

    /// The canonical spelling used in source comments and manifests.
    pub fn name(self) -> &'static str {
        match self {
            Capability::Read => "read",
            Capability::Edit => "edit",
            Capability::Navigate => "navigate",
            Capability::Save => "save",
            Capability::Format => "format",
            Capability::Theme => "theme",
            Capability::Language => "language",
            Capability::Status => "status",
            Capability::Cursor => "cursor",
            Capability::Wait => "wait",
            Capability::Commands => "commands",
            Capability::Hooks => "hooks",
        }
    }

    /// A short human sentence for permission dialogs and docs.
    pub fn description(self) -> &'static str {
        match self {
            Capability::Read => "read the buffer text",
            Capability::Edit => "edit the buffer",
            Capability::Navigate => "move the caret and selection",
            Capability::Save => "save buffers to disk",
            Capability::Format => "run the formatter",
            Capability::Theme => "switch and define themes",
            Capability::Language => "change the buffer language",
            Capability::Status => "replace the status line",
            Capability::Cursor => "change the cursor shape",
            Capability::Wait => "pause scripted playback",
            Capability::Commands => "register commands and keybindings",
            Capability::Hooks => "run buffer lifecycle hooks",
        }
    }

    /// Parses a capability name, accepting a few friendly aliases.
    pub fn parse(name: &str) -> Option<Capability> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "read" | "read_buffer" | "buffer:read" | "selection" => Capability::Read,
            "edit" | "write" | "edit_buffer" | "buffer:write" => Capability::Edit,
            "navigate" | "move" | "selection:move" => Capability::Navigate,
            "save" | "file:write" => Capability::Save,
            "format" => Capability::Format,
            "theme" | "themes" => Capability::Theme,
            "language" | "lang" => Capability::Language,
            "status" => Capability::Status,
            "cursor" | "cursor_style" => Capability::Cursor,
            "wait" | "sleep" => Capability::Wait,
            "commands" | "register" | "keybindings" => Capability::Commands,
            "hooks" => Capability::Hooks,
            _ => return None,
        })
    }
}

/// A set of granted capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Capabilities(u32);

impl Capabilities {
    /// No capabilities at all.
    pub const fn none() -> Self {
        Self(0)
    }

    /// Every capability. This is the default for plugins without a declaration.
    pub fn all() -> Self {
        Self(Capability::ALL.iter().fold(0, |bits, cap| bits | cap.bit()))
    }

    /// Text access plus navigation: enough for a read-only inspector.
    pub fn read_only() -> Self {
        Self::none()
            .allow(Capability::Read)
            .allow(Capability::Navigate)
            .allow(Capability::Status)
    }

    /// Returns a copy with `cap` granted.
    pub const fn allow(mut self, cap: Capability) -> Self {
        self.0 |= cap.bit();
        self
    }

    /// Returns a copy with `cap` removed.
    pub const fn deny(mut self, cap: Capability) -> Self {
        self.0 &= !cap.bit();
        self
    }

    /// Whether `cap` is granted.
    pub const fn allows(self, cap: Capability) -> bool {
        self.0 & cap.bit() != 0
    }

    /// Whether no capability is granted.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The granted capabilities, in documentation order.
    pub fn iter(self) -> impl Iterator<Item = Capability> {
        Capability::ALL
            .into_iter()
            .filter(move |cap| self.allows(*cap))
    }

    /// The granted capability names, comma-separated (`none` when empty).
    pub fn names(self) -> String {
        let names: Vec<&str> = self.iter().map(Capability::name).collect();
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    }

    /// Parses a comma- or whitespace-separated list such as `read, edit, save`.
    ///
    /// `all`, `*` and `none` are accepted as whole-list shortcuts.
    pub fn parse_list(list: &str) -> Result<Capabilities, String> {
        let mut caps = Capabilities::none();
        let mut seen_any = false;
        for token in list.split(|c: char| c == ',' || c.is_whitespace()) {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            seen_any = true;
            match token.to_ascii_lowercase().as_str() {
                "all" | "*" | "default" => return Ok(Capabilities::all()),
                "none" => return Ok(Capabilities::none()),
                "read-only" | "readonly" => return Ok(Capabilities::read_only()),
                _ => match Capability::parse(token) {
                    Some(cap) => caps = caps.allow(cap),
                    None => {
                        return Err(format!(
                            "unknown permission `{token}`; expected one of {}",
                            Capability::ALL
                                .iter()
                                .map(|c| c.name())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))
                    }
                },
            }
        }
        if !seen_any {
            return Err("empty permission list".to_string());
        }
        Ok(caps)
    }

    /// Reads a `permissions:` directive from the first comment lines of a
    /// plugin source file.
    ///
    /// Accepted forms (the comment marker is irrelevant):
    ///
    /// ```text
    /// // permissions: read, edit
    /// # permissions: all
    /// -- permissions: none
    /// ```
    ///
    /// Returns `Ok(None)` when no directive is present.
    pub fn from_source_directive(source: &str) -> Result<Option<Capabilities>, String> {
        for line in source.lines().take(8) {
            let trimmed = line.trim();
            let body = trimmed
                .strip_prefix("//")
                .or_else(|| trimmed.strip_prefix('#'))
                .or_else(|| trimmed.strip_prefix("--"))
                .or_else(|| trimmed.strip_prefix(';'))
                .unwrap_or(trimmed)
                .trim();
            let Some(rest) = body.strip_prefix("permissions:") else {
                continue;
            };
            return Capabilities::parse_list(rest).map(Some);
        }
        Ok(None)
    }
}

/// The capability an action needs, or `None` when it is always allowed.
pub fn action_requirement(action: &EditorAction) -> Option<Capability> {
    match action {
        EditorAction::Insert(_)
        | EditorAction::InsertAt { .. }
        | EditorAction::DeleteRange { .. }
        | EditorAction::DeleteSelection
        | EditorAction::Backspace
        | EditorAction::DeleteForward
        | EditorAction::InsertNewline
        | EditorAction::Undo
        | EditorAction::Redo => Some(Capability::Edit),
        EditorAction::SetCursor(_)
        | EditorAction::Select { .. }
        | EditorAction::SelectAll
        | EditorAction::MoveLeft { .. }
        | EditorAction::MoveRight { .. }
        | EditorAction::MoveUp { .. }
        | EditorAction::MoveDown { .. }
        | EditorAction::MoveWordForward { .. }
        | EditorAction::MoveWordBackward { .. }
        | EditorAction::MoveLineStart { .. }
        | EditorAction::MoveLineEnd { .. }
        | EditorAction::MoveDocStart { .. }
        | EditorAction::MoveDocEnd { .. } => Some(Capability::Navigate),
        EditorAction::Save => Some(Capability::Save),
        EditorAction::Format => Some(Capability::Format),
        EditorAction::SetLanguage(_) => Some(Capability::Language),
        EditorAction::SetCursorStyle(_) => Some(Capability::Cursor),
        EditorAction::SetTheme(_) => Some(Capability::Theme),
        EditorAction::SetStatus(_) => Some(Capability::Status),
        EditorAction::Wait(_) => Some(Capability::Wait),
        // Messages are informational and never dangerous.
        EditorAction::Message(_) => None,
    }
}

/// Splits `actions` into the ones `caps` permits and a list of denied
/// capability names (deduplicated, in action order).
pub fn filter_actions(
    actions: Vec<EditorAction>,
    caps: Capabilities,
) -> (Vec<EditorAction>, Vec<Capability>) {
    let mut allowed = Vec::with_capacity(actions.len());
    let mut denied = Vec::new();
    for action in actions {
        match action_requirement(&action) {
            Some(cap) if !caps.allows(cap) => {
                if !denied.contains(&cap) {
                    denied.push(cap);
                }
            }
            _ => allowed.push(action),
        }
    }
    (allowed, denied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lists_and_aliases() {
        let caps = Capabilities::parse_list("read, buffer:write  save").unwrap();
        assert!(caps.allows(Capability::Read));
        assert!(caps.allows(Capability::Edit));
        assert!(caps.allows(Capability::Save));
        assert!(!caps.allows(Capability::Format));

        assert_eq!(
            Capabilities::parse_list("all").unwrap(),
            Capabilities::all()
        );
        assert_eq!(
            Capabilities::parse_list("none").unwrap(),
            Capabilities::none()
        );
        assert_eq!(
            Capabilities::parse_list("read-only").unwrap(),
            Capabilities::read_only()
        );
    }

    #[test]
    fn rejects_unknown_permissions() {
        let err = Capabilities::parse_list("read, teleport").unwrap_err();
        assert!(err.contains("teleport"), "{err}");
        assert!(Capabilities::parse_list("").is_err());
    }

    #[test]
    fn names_round_trip() {
        let caps = Capabilities::none()
            .allow(Capability::Read)
            .allow(Capability::Edit);
        assert_eq!(caps.names(), "read, edit");
        assert_eq!(Capabilities::none().names(), "none");
        assert_eq!(
            Capabilities::parse_list(&caps.names()).unwrap().names(),
            caps.names()
        );
    }

    #[test]
    fn reads_a_source_directive() {
        let caps = Capabilities::from_source_directive("// a plugin\n// permissions: read, edit\n")
            .unwrap()
            .unwrap();
        assert!(caps.allows(Capability::Read));
        assert!(caps.allows(Capability::Edit));
        assert!(!caps.allows(Capability::Save));

        assert_eq!(
            Capabilities::from_source_directive("// no directive here\n").unwrap(),
            None
        );
        assert!(Capabilities::from_source_directive("// permissions: nope\n").is_err());
    }

    #[test]
    fn maps_actions_to_capabilities() {
        assert_eq!(
            action_requirement(&EditorAction::Insert("x".into())),
            Some(Capability::Edit)
        );
        assert_eq!(
            action_requirement(&EditorAction::SetCursor(0)),
            Some(Capability::Navigate)
        );
        assert_eq!(
            action_requirement(&EditorAction::SetTheme("dark".into())),
            Some(Capability::Theme)
        );
        assert_eq!(
            action_requirement(&EditorAction::Message("hi".into())),
            None
        );
    }

    #[test]
    fn filters_denied_actions_and_reports_them_once() {
        let actions = vec![
            EditorAction::Insert("x".into()),
            EditorAction::Message("hi".into()),
            EditorAction::SetCursor(0),
            EditorAction::DeleteSelection,
            EditorAction::Save,
        ];
        let caps = Capabilities::none().allow(Capability::Navigate);
        let (allowed, denied) = filter_actions(actions, caps);
        assert_eq!(
            allowed,
            vec![
                EditorAction::Message("hi".into()),
                EditorAction::SetCursor(0)
            ]
        );
        assert_eq!(denied, vec![Capability::Edit, Capability::Save]);
    }
}
