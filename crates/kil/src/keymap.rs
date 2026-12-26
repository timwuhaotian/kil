//! Default bindings plus `~/.config/kil/keymap.toml` overrides (DESIGN.md §8).

use std::collections::BTreeMap;

use gpui::{KeyBinding, Keystroke};
use serde::Deserialize;

use crate::{terminal_pane, workspace};

/// What a key can be bound to. Names in the file are `snake_case`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    NewTab,
    CloseTab,
    PinTab,
    UnpinTab,
    ClosePane,
    SplitRight,
    SplitDown,
    FocusLeft,
    FocusRight,
    FocusUp,
    FocusDown,
    NextTab,
    PrevTab,
    SelectTab(u8),
    Copy,
    Paste,
    ClearScrollback,
    FontBigger,
    FontSmaller,
    FontReset,
    OpenSettings,
    Hide,
    HideOthers,
    Quit,
    Unbind,
}

const NAMED: &[(&str, Command)] = &[
    ("new_tab", Command::NewTab),
    ("close_tab", Command::CloseTab),
    ("pin_tab", Command::PinTab),
    ("unpin_tab", Command::UnpinTab),
    ("close_pane", Command::ClosePane),
    ("split_right", Command::SplitRight),
    ("split_down", Command::SplitDown),
    ("focus_left", Command::FocusLeft),
    ("focus_right", Command::FocusRight),
    ("focus_up", Command::FocusUp),
    ("focus_down", Command::FocusDown),
    ("next_tab", Command::NextTab),
    ("prev_tab", Command::PrevTab),
    ("copy", Command::Copy),
    ("paste", Command::Paste),
    ("clear_scrollback", Command::ClearScrollback),
    ("font_bigger", Command::FontBigger),
    ("font_smaller", Command::FontSmaller),
    ("font_reset", Command::FontReset),
    ("open_settings", Command::OpenSettings),
    ("hide", Command::Hide),
    ("hide_others", Command::HideOthers),
    ("quit", Command::Quit),
    ("unbind", Command::Unbind),
];

const DEFAULTS: &[(&str, &str)] = &[
    ("cmd-t", "new_tab"),
    ("cmd-shift-w", "close_tab"),
    ("cmd-shift-p", "pin_tab"),
    ("cmd-alt-shift-p", "unpin_tab"),
    ("cmd-shift-c", "close_pane"),
    ("cmd-shift-d", "split_right"),
    ("cmd-d", "split_down"),
    ("cmd-alt-left", "focus_left"),
    ("cmd-alt-right", "focus_right"),
    ("cmd-alt-up", "focus_up"),
    ("cmd-alt-down", "focus_down"),
    ("cmd-shift-]", "next_tab"),
    ("cmd-shift-[", "prev_tab"),
    ("ctrl-tab", "next_tab"),
    ("ctrl-shift-tab", "prev_tab"),
    ("cmd-1", "select_tab_1"),
    ("cmd-2", "select_tab_2"),
    ("cmd-3", "select_tab_3"),
    ("cmd-4", "select_tab_4"),
    ("cmd-5", "select_tab_5"),
    ("cmd-6", "select_tab_6"),
    ("cmd-7", "select_tab_7"),
    ("cmd-8", "select_tab_8"),
    ("cmd-9", "select_tab_9"),
    ("cmd-c", "copy"),
    ("cmd-v", "paste"),
    ("cmd-k", "clear_scrollback"),
    ("cmd-=", "font_bigger"),
    ("cmd--", "font_smaller"),
    ("cmd-0", "font_reset"),
    ("cmd-,", "open_settings"),
    ("cmd-h", "hide"),
    ("cmd-alt-h", "hide_others"),
    ("cmd-q", "quit"),
];

impl Command {
    /// Every command the Settings window lists; the tab selectors sit after the tab cyclers.
    pub fn all() -> Vec<Self> {
        let mut all = Vec::new();
        for (_, command) in NAMED {
            if *command == Self::Unbind {
                continue;
            }
            all.push(*command);
            if *command == Self::PrevTab {
                all.extend((1..=9).map(Self::SelectTab));
            }
        }
        all
    }

    pub fn parse(name: &str) -> Option<Self> {
        if let Some(n) = name.strip_prefix("select_tab_") {
            return n
                .parse::<u8>()
                .ok()
                .filter(|n| (1..=9).contains(n))
                .map(Self::SelectTab);
        }
        NAMED
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, command)| *command)
    }

    fn binding(self, keys: &str) -> Option<KeyBinding> {
        use workspace as w;
        let cx = self.context();
        Some(match self {
            Self::NewTab => KeyBinding::new(keys, w::NewTab, cx),
            Self::CloseTab => KeyBinding::new(keys, w::CloseTab, cx),
            Self::PinTab => KeyBinding::new(keys, w::PinTab, cx),
            Self::UnpinTab => KeyBinding::new(keys, w::UnpinTab, cx),
            Self::ClosePane => KeyBinding::new(keys, w::ClosePane, cx),
            Self::SplitRight => KeyBinding::new(keys, w::SplitRight, cx),
            Self::SplitDown => KeyBinding::new(keys, w::SplitDown, cx),
            Self::FocusLeft => KeyBinding::new(keys, w::FocusLeft, cx),
            Self::FocusRight => KeyBinding::new(keys, w::FocusRight, cx),
            Self::FocusUp => KeyBinding::new(keys, w::FocusUp, cx),
            Self::FocusDown => KeyBinding::new(keys, w::FocusDown, cx),
            Self::NextTab => KeyBinding::new(keys, w::NextTab, cx),
            Self::PrevTab => KeyBinding::new(keys, w::PrevTab, cx),
            Self::SelectTab(1) => KeyBinding::new(keys, w::SelectTab1, cx),
            Self::SelectTab(2) => KeyBinding::new(keys, w::SelectTab2, cx),
            Self::SelectTab(3) => KeyBinding::new(keys, w::SelectTab3, cx),
            Self::SelectTab(4) => KeyBinding::new(keys, w::SelectTab4, cx),
            Self::SelectTab(5) => KeyBinding::new(keys, w::SelectTab5, cx),
            Self::SelectTab(6) => KeyBinding::new(keys, w::SelectTab6, cx),
            Self::SelectTab(7) => KeyBinding::new(keys, w::SelectTab7, cx),
            Self::SelectTab(8) => KeyBinding::new(keys, w::SelectTab8, cx),
            Self::SelectTab(n) => {
                debug_assert!((1..=9).contains(&n), "SelectTab({n}) has no binding");
                KeyBinding::new(keys, w::SelectTab9, cx)
            }
            Self::Copy => KeyBinding::new(keys, terminal_pane::Copy, cx),
            Self::Paste => KeyBinding::new(keys, terminal_pane::Paste, cx),
            Self::ClearScrollback => KeyBinding::new(keys, terminal_pane::ClearScrollback, cx),
            Self::FontBigger => KeyBinding::new(keys, w::FontBigger, cx),
            Self::FontSmaller => KeyBinding::new(keys, w::FontSmaller, cx),
            Self::FontReset => KeyBinding::new(keys, w::FontReset, cx),
            Self::OpenSettings => KeyBinding::new(keys, crate::OpenSettings, cx),
            Self::Hide => KeyBinding::new(keys, crate::Hide, cx),
            Self::HideOthers => KeyBinding::new(keys, crate::HideOthers, cx),
            Self::Quit => KeyBinding::new(keys, w::Quit, cx),
            Self::Unbind => return None,
        })
    }

    /// App-level commands bind in every window, Settings included.
    fn context(self) -> Option<&'static str> {
        match self {
            Self::Copy | Self::Paste | Self::ClearScrollback => Some("Terminal"),
            Self::OpenSettings | Self::Hide | Self::HideOthers | Self::Quit => None,
            _ => Some("Workspace"),
        }
    }

    /// The name it has in the Settings list and in a conflict message.
    pub fn title(self) -> String {
        match self {
            Self::NewTab => "New tab".into(),
            Self::CloseTab => "Close tab".into(),
            Self::PinTab => "Pin tab".into(),
            Self::UnpinTab => "Unpin tab".into(),
            Self::ClosePane => "Close pane".into(),
            Self::SplitRight => "Split right".into(),
            Self::SplitDown => "Split down".into(),
            Self::FocusLeft => "Focus Left Pane".into(),
            Self::FocusRight => "Focus Right Pane".into(),
            Self::FocusUp => "Focus Upper Pane".into(),
            Self::FocusDown => "Focus Lower Pane".into(),
            Self::NextTab => "Next tab".into(),
            Self::PrevTab => "Previous tab".into(),
            Self::SelectTab(n) => format!("Select tab {n}"),
            Self::Copy => "Copy".into(),
            Self::Paste => "Paste".into(),
            Self::ClearScrollback => "Clear scrollback".into(),
            Self::FontBigger => "Bigger Text".into(),
            Self::FontSmaller => "Smaller Text".into(),
            Self::FontReset => "Actual Size".into(),
            Self::OpenSettings => "Settings…".into(),
            Self::Hide => "Hide Kil".into(),
            Self::HideOthers => "Hide Others".into(),
            Self::Quit => "Quit Kil".into(),
            Self::Unbind => "Unbind".into(),
        }
    }

    /// The name it has in `keymap.toml`.
    pub fn key(self) -> String {
        match self {
            Self::SelectTab(n) => format!("select_tab_{n}"),
            _ => NAMED
                .iter()
                .find(|(_, command)| *command == self)
                .map_or_else(|| self.title(), |(name, _)| (*name).to_owned()),
        }
    }

    /// Every default it runs on; some commands have two (`next_tab`, `prev_tab`).
    pub fn all_default_keys(self) -> Vec<&'static str> {
        DEFAULTS
            .iter()
            .filter(|(_, name)| Command::parse(name) == Some(self))
            .map(|(keys, _)| *keys)
            .collect()
    }
}

/// A user entry that was skipped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeymapError {
    pub key: String,
    pub reason: String,
}

/// What Kil ▸ Keyboard Shortcuts… writes when there is no `keymap.toml` yet.
pub const TEMPLATE: &str = r#"# Kil key bindings. Each entry replaces the default for its keys; "unbind" removes one.
# Saved changes apply when Kil's window is focused again, and the menus show them.
#
# Commands: new_tab, close_tab, pin_tab, unpin_tab, close_pane, split_right, split_down,
#   focus_left, focus_right, focus_up, focus_down, next_tab, prev_tab, select_tab_1 … select_tab_9,
#   copy, paste, clear_scrollback, font_bigger, font_smaller, font_reset,
#   open_settings, hide, hide_others, quit, unbind
# Keys: cmd, ctrl, alt, shift and a key, joined with "-" ("cmd-shift-d"); "ctrl-a |" is two strokes.

[bindings]
# Panes and tabs, as they are by default:
# "cmd-shift-d" = "split_right"
# "cmd-d"       = "split_down"
# "cmd-shift-c" = "close_pane"
# "cmd-shift-w" = "close_tab"
# "cmd-t"       = "new_tab"
# "cmd-shift-p" = "pin_tab"
# "cmd-alt-shift-p" = "unpin_tab"
"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeymapFile {
    #[serde(default)]
    bindings: BTreeMap<String, String>,
}

/// Merges the defaults with `user` (the file's contents). A user entry replaces whatever
/// the default bound to the same keys; invalid entries are reported and skipped.
pub fn resolve(user: Option<&str>) -> (Vec<(String, Command)>, Vec<KeymapError>) {
    let mut table: BTreeMap<String, Command> = DEFAULTS
        .iter()
        .filter_map(|(keys, name)| Some((normalize(keys).ok()?, Command::parse(name)?)))
        .collect();
    let mut errors = Vec::new();
    let file = match user.map(toml::from_str::<KeymapFile>) {
        None => None,
        Some(Ok(file)) => Some(file),
        Some(Err(err)) => {
            errors.push(KeymapError {
                key: "keymap.toml".into(),
                reason: err.message().to_owned(),
            });
            None
        }
    };
    for (keys, name) in file.map(|file| file.bindings).unwrap_or_default() {
        let keys = match normalize(&keys) {
            Ok(keys) => keys,
            Err(reason) => {
                errors.push(KeymapError { key: keys, reason });
                continue;
            }
        };
        match Command::parse(&name) {
            Some(Command::Unbind) => {
                table.remove(&keys);
            }
            Some(command) => {
                table.insert(keys, command);
            }
            None => errors.push(KeymapError {
                key: keys,
                reason: format!("unknown command \"{name}\""),
            }),
        }
    }
    (table.into_iter().collect(), errors)
}

/// GPUI bindings for a resolved table. Keys were validated by `resolve`.
pub fn bindings(table: &[(String, Command)]) -> Vec<KeyBinding> {
    table
        .iter()
        .filter_map(|(keys, command)| command.binding(keys))
        .collect()
}

/// Parses and re-prints each stroke so `shift-cmd-d` and `cmd-shift-d` are the same key.
fn normalize(keys: &str) -> Result<String, String> {
    let strokes = keys
        .split_whitespace()
        .map(|stroke| {
            Keystroke::parse(stroke)
                .map(|k| k.unparse())
                .map_err(|err| err.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    if strokes.is_empty() {
        return Err("empty key".into());
    }
    Ok(strokes.join(" "))
}

/// The keys a pressed chord runs on, as the file writes them: `cmd-shift-d`.
pub fn keystroke_of(event: &Keystroke) -> Option<String> {
    let keys = event.unparse();
    // Releasing a lone modifier arrives as a keystroke named after it; that is not a shortcut.
    let alone = matches!(
        keys.as_str(),
        "shift" | "control" | "alt" | "platform" | "fn" | "function"
    );
    (!alone).then_some(keys)
}

/// The same keys as macOS writes them in a menu: `cmd-shift-d` → `⇧⌘D`.
pub fn display(keys: &str) -> String {
    keys.split(' ')
        .map(|stroke| {
            // A trailing `-` is the key itself (`cmd--`), not a separator.
            let (modifiers, key) = if stroke.ends_with('-') && stroke.len() > 1 {
                (
                    stroke[..stroke.len() - 1].strip_suffix('-').unwrap_or(""),
                    "-",
                )
            } else {
                stroke.rsplit_once('-').unwrap_or(("", stroke))
            };
            let written: Vec<&str> = modifiers
                .split('-')
                .filter(|modifier| !modifier.is_empty())
                .collect();
            let has = |name: &str| written.contains(&name);
            let mut symbols = String::new();
            if has("fn") {
                symbols.push_str("fn");
            }
            if has("ctrl") {
                symbols.push('^');
            }
            if has("alt") {
                symbols.push('⌥');
            }
            if has("shift") {
                symbols.push('⇧');
            }
            if has("cmd") {
                symbols.push('⌘');
            }
            let key = match key {
                "left" => "←",
                "right" => "→",
                "up" => "↑",
                "down" => "↓",
                "enter" | "return" => "↩",
                "space" => "Space",
                "tab" => "⇥",
                "escape" => "⎋",
                "backspace" => "⌫",
                "delete" => "⌦",
                "home" => "↖",
                "end" => "↘",
                "pageup" | "page_up" => "⇞",
                "pagedown" | "page_down" => "⇟",
                "insert" => "Insert",
                "shift" => "⇧",
                "control" | "ctrl" => "^",
                "alt" => "⌥",
                "platform" => "⌘",
                _ if key.chars().count() == 1 => return format!("{symbols}{}", key.to_uppercase()),
                _ if key.strip_prefix('f').is_some_and(|rest| {
                    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                }) =>
                {
                    return format!("{symbols}{}", key.to_uppercase());
                }
                _ => key,
            };
            format!("{symbols}{key}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Drops every line in `[bindings]` that gives `command` its keys, so it runs on its default
/// again. Only the lines naming that command are touched.
pub fn clear_command(text: &str, command: Command) -> String {
    edit_command(text, command, None)
}

/// `text` with `command` running on `keys` and nowhere else: whatever the file said about it
/// goes, and its default is unbound unless it is the key pressed.
pub fn rebind(text: &str, command: Command, keys: &str) -> String {
    edit_command(text, command, Some(keys))
}

fn same_keys(left: &str, right: &str) -> bool {
    left == right || normalize(left).is_ok_and(|keys| normalize(right) == Ok(keys))
}

fn edit_command(text: &str, command: Command, keys: Option<&str>) -> String {
    let mut defaults = command.all_default_keys();
    let keys = keys.filter(|keys| !defaults.iter().any(|default| same_keys(default, keys)));
    let name = command.key();
    let mut out = String::with_capacity(text.len());
    let mut in_bindings = false;
    for line in text.lines() {
        if line.trim_start().starts_with('[') {
            in_bindings = is_bindings_header(line);
        }
        if in_bindings && let Some((written, bound, _)) = parses(line) {
            if bound == name && keys.is_none_or(|keys| !same_keys(&written, keys)) {
                continue;
            }
            if keys.is_some() {
                defaults.retain(|default| !same_keys(default, &written));
            } else if bound == "unbind"
                && defaults.iter().any(|default| same_keys(default, &written))
            {
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    let Some(keys) = keys else {
        return out;
    };
    for default in defaults {
        out = set_binding(&out, default, "unbind");
    }
    set_binding(&out, keys, &name)
}

/// Binds `keys` to `name` in `[bindings]`: an existing line for those keys is replaced, else
/// one is added to the table, which is written if the file has none. Comments are kept.
pub fn set_binding(text: &str, keys: &str, name: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_bindings = false;
    let mut found = false;
    for line in text.lines() {
        let header = line.trim();
        if header.starts_with('[') {
            in_bindings = is_bindings_header(line);
        }
        if in_bindings
            && !found
            && let Some((written, _, comment)) = parses(line)
            && same_keys(&written, keys)
        {
            out.push_str(&assignment(&written, name));
            out.push_str(comment);
            found = true;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if !found {
        if !in_bindings {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("[bindings]\n");
        }
        out.push_str(&assignment(keys, name));
        out.push('\n');
    }
    out
}

/// The line a `[bindings]` entry is written as.
fn assignment(keys: &str, name: &str) -> String {
    format!("{} = {}", toml::Value::from(keys), toml::Value::from(name))
}

/// Whether `line` opens the `[bindings]` table; a trailing comment is ignored.
fn is_bindings_header(line: &str) -> bool {
    let Some(rest) = line.trim().strip_prefix('[') else {
        return false;
    };
    rest.split_once(']')
        .is_some_and(|(name, _)| name.trim() == "bindings")
}

fn parses(line: &str) -> Option<(String, String, &str)> {
    let mut entry = toml::from_str::<BTreeMap<String, toml::Spanned<String>>>(line).ok()?;
    let (keys, name) = entry.pop_first()?;
    let comment = line.get(name.span().end..)?;
    Some((keys, name.into_inner(), comment))
}

#[cfg(test)]
mod tests {
    use gpui::Modifiers;

    use super::*;

    fn command_for(table: &[(String, Command)], keys: &str) -> Option<Command> {
        table
            .iter()
            .find(|(k, _)| k == keys)
            .map(|(_, command)| *command)
    }

    #[test]
    fn template_should_parse_and_change_nothing() {
        assert_eq!(resolve(Some(TEMPLATE)), resolve(None));
    }

    #[test]
    fn resolve_should_bind_the_split_keys_as_documented() {
        let (table, _) = resolve(None);
        assert_eq!(
            (
                command_for(&table, "cmd-d"),
                command_for(&table, "cmd-shift-d"),
                command_for(&table, "cmd-shift-c")
            ),
            (
                Some(Command::SplitDown),
                Some(Command::SplitRight),
                Some(Command::ClosePane)
            )
        );
    }

    #[test]
    fn resolve_should_let_user_rebind_split_keys() {
        let (table, _) = resolve(Some("[bindings]\n\"cmd-y\" = \"split_down\"\n"));
        assert_eq!(command_for(&table, "cmd-y"), Some(Command::SplitDown));
    }

    #[test]
    fn resolve_should_treat_modifier_order_as_same_key() {
        let (table, _) = resolve(Some("[bindings]\n\"shift-cmd-c\" = \"copy\"\n"));
        assert_eq!(command_for(&table, "cmd-shift-c"), Some(Command::Copy));
    }

    #[test]
    fn resolve_should_remove_default_on_unbind() {
        let (table, _) = resolve(Some("[bindings]\n\"cmd-k\" = \"unbind\"\n"));
        assert_eq!(command_for(&table, "cmd-k"), None);
    }

    #[test]
    fn resolve_should_report_unknown_command_and_keep_the_rest() {
        let (table, errors) = resolve(Some(
            "[bindings]\n\"cmd-x\" = \"splt\"\n\"cmd-y\" = \"new_tab\"\n",
        ));
        assert_eq!(
            (errors.len(), command_for(&table, "cmd-y")),
            (1, Some(Command::NewTab))
        );
    }

    #[test]
    fn resolve_should_accept_multi_stroke_bindings() {
        let (table, errors) = resolve(Some("[bindings]\n\"ctrl-a |\" = \"split_right\"\n"));
        assert_eq!(
            (errors, command_for(&table, "ctrl-a |")),
            (vec![], Some(Command::SplitRight))
        );
    }

    #[test]
    fn bindings_should_build_one_per_bound_key() {
        let (table, _) = resolve(None);
        assert_eq!(bindings(&table).len(), DEFAULTS.len());
    }

    #[test]
    fn keystroke_should_ignore_a_lone_modifier() {
        let shift = Keystroke {
            key: "shift".into(),
            key_char: None,
            modifiers: Modifiers::default(),
        };
        assert_eq!(keystroke_of(&shift), None);
        let chord = Keystroke {
            key: "d".into(),
            key_char: Some("d".into()),
            modifiers: Modifiers {
                platform: true,
                ..Default::default()
            },
        };
        assert_eq!(keystroke_of(&chord).as_deref(), Some("cmd-d"));
    }

    #[test]
    fn display_should_write_keys_as_macos_shows_them() {
        assert_eq!(
            ["cmd-d", "cmd-shift-]", "ctrl-tab", "cmd-alt-left"]
                .map(display)
                .join(" "),
            "⌘D ⇧⌘] ^⇥ ⌥⌘←"
        );
    }

    #[test]
    fn set_binding_should_replace_the_line_and_keep_comments() {
        let text = "# mine\n[bindings]\n\"cmd-x\" = \"new_tab\" # note\nfont_size = 1\n";
        assert_eq!(
            set_binding(text, "cmd-x", "split_right"),
            "# mine\n[bindings]\n\"cmd-x\" = \"split_right\" # note\nfont_size = 1\n"
        );
    }

    #[test]
    fn set_binding_should_replace_escaped_keys_and_keep_their_comments() {
        for (line, keys) in [
            (r#""cmd-\\" = "unbind""#, "cmd-\\"),
            (r#""cmd-\"" = "unbind""#, "cmd-\""),
        ] {
            let text = format!("[bindings]\n{line}  # note\n");
            let edited = set_binding(&text, keys, "copy");
            let edited = set_binding(&edited, keys, "paste");
            let (table, errors) = resolve(Some(&edited));
            assert_eq!(
                (errors, command_for(&table, keys)),
                (vec![], Some(Command::Paste))
            );
            assert!(edited.ends_with("  # note\n"), "{edited}");
        }
    }

    #[test]
    fn set_binding_should_add_a_key_to_the_table() {
        assert_eq!(
            set_binding(
                "# mine\n[bindings]\n\"cmd-x\" = \"new_tab\"\n",
                "cmd-k",
                "copy"
            ),
            "# mine\n[bindings]\n\"cmd-x\" = \"new_tab\"\n\"cmd-k\" = \"copy\"\n"
        );
    }

    #[test]
    fn set_binding_should_write_the_table_when_the_file_has_none() {
        assert_eq!(
            set_binding("# mine\n", "cmd-k", "copy"),
            "# mine\n\n[bindings]\n\"cmd-k\" = \"copy\"\n"
        );
    }

    #[test]
    fn clear_command_should_leave_other_commands_alone() {
        let text =
            "[bindings]\n\"cmd-x\" = \"new_tab\"\n\"cmd-y\" = \"copy\"\n\"cmd-z\" = \"unbind\"\n";
        assert_eq!(
            clear_command(text, Command::Copy),
            "[bindings]\n\"cmd-x\" = \"new_tab\"\n\"cmd-z\" = \"unbind\"\n"
        );
    }

    #[test]
    fn clear_command_should_take_the_unbind_of_a_default_away_too() {
        let text = "[bindings]\n\"cmd-k\" = \"unbind\"\n\"cmd-y\" = \"copy\"\n";
        assert_eq!(
            clear_command(text, Command::ClearScrollback),
            "[bindings]\n\"cmd-y\" = \"copy\"\n"
        );
    }

    #[test]
    fn rebind_should_round_trip_backslash_and_quotes_without_losing_other_bindings() {
        let original = "[bindings]\n\"cmd-x\" = \"copy\"\n";
        let mut text = original.to_owned();
        for keys in ["cmd-\\", "cmd-\"", "cmd-'", "cmd-\\"] {
            text = rebind(&text, Command::SplitDown, keys);
            let (table, errors) = resolve(Some(&text));
            assert!(errors.is_empty(), "{errors:?}: {text}");
            assert_eq!(command_for(&table, keys), Some(Command::SplitDown));
            assert_eq!(command_for(&table, "cmd-x"), Some(Command::Copy));
            assert_eq!(clear_command(&text, Command::SplitDown), original);
        }
    }

    #[test]
    fn recording_the_same_escaped_key_should_keep_its_comment() {
        let text = r#"[bindings]
"cmd-\\" = "split_down"  # note
"#;
        let edited = rebind(text, Command::SplitDown, "cmd-\\");
        assert!(edited.contains("\"split_down\"  # note\n"), "{edited}");
    }

    #[test]
    fn rebind_should_leave_a_reassigned_default_with_its_new_command() {
        let text = rebind(TEMPLATE, Command::SplitDown, "cmd-y");
        let text = rebind(&text, Command::NewTab, "cmd-d");
        let text = rebind(&text, Command::SplitDown, "cmd-b");
        let (table, errors) = resolve(Some(&text));
        assert!(errors.is_empty(), "{errors:?}: {text}");
        assert_eq!(command_for(&table, "cmd-d"), Some(Command::NewTab));
        assert_eq!(command_for(&table, "cmd-b"), Some(Command::SplitDown));
        assert_eq!(command_for(&table, "cmd-y"), None);
    }

    #[test]
    fn rebind_should_recognize_aliases_of_taken_and_unbound_keys() {
        let text = "[bindings]\n'CMD-d' = 'new_tab' # mine\n'super-b' = 'unbind'\n";
        let edited = rebind(text, Command::SplitDown, "cmd-b");
        let (table, errors) = resolve(Some(&edited));
        assert!(errors.is_empty(), "{errors:?}: {edited}");
        assert_eq!(command_for(&table, "cmd-d"), Some(Command::NewTab));
        assert_eq!(command_for(&table, "cmd-b"), Some(Command::SplitDown));
        assert_eq!(
            clear_command(&edited, Command::SplitDown),
            "[bindings]\n'CMD-d' = 'new_tab' # mine\n"
        );
    }

    #[test]
    fn clearing_should_restore_a_default_unbound_by_an_alias() {
        let text = "[bindings]\n'shift-cmd-d' = 'unbind'\n";
        let cleared = clear_command(text, Command::SplitRight);
        assert_eq!(resolve(Some(&cleared)), resolve(None));
    }

    #[test]
    fn rebind_should_move_a_default_key_off_and_onto_the_pressed_one() {
        let rebound = rebind(TEMPLATE, Command::SplitRight, "cmd-shift-k");
        let (table, errors) = resolve(Some(&rebound));
        assert_eq!(
            (
                errors,
                command_for(&table, "cmd-shift-d"),
                command_for(&table, "cmd-shift-k")
            ),
            (vec![], None, Some(Command::SplitRight))
        );
    }

    #[test]
    fn rebind_should_replace_a_binding_the_user_wrote() {
        let once = rebind(TEMPLATE, Command::SplitRight, "cmd-shift-k");
        let twice = rebind(&once, Command::SplitRight, "cmd-k");
        let (table, _) = resolve(Some(&twice));
        assert_eq!(
            (
                command_for(&table, "cmd-shift-d"),
                command_for(&table, "cmd-shift-k"),
                command_for(&table, "cmd-k")
            ),
            (None, None, Some(Command::SplitRight))
        );
    }

    #[test]
    fn clearing_a_rebound_command_should_give_it_the_default_back() {
        let rebound = rebind(TEMPLATE, Command::SplitRight, "cmd-shift-k");
        let (table, _) = resolve(Some(&clear_command(&rebound, Command::SplitRight)));
        assert_eq!(
            (
                command_for(&table, "cmd-shift-d"),
                command_for(&table, "cmd-shift-k")
            ),
            (Some(Command::SplitRight), None)
        );
    }

    #[test]
    fn all_default_keys_should_have_two_entries_when_next_tab() {
        assert_eq!(
            Command::NextTab.all_default_keys(),
            vec!["cmd-shift-]", "ctrl-tab"]
        );
    }

    #[test]
    fn rebind_should_unbind_both_defaults_when_command_has_two() {
        let rebound = rebind(TEMPLATE, Command::NextTab, "cmd-y");
        let (table, errors) = resolve(Some(&rebound));
        assert_eq!(
            (
                errors,
                command_for(&table, "cmd-shift-]"),
                command_for(&table, "ctrl-tab"),
                command_for(&table, "cmd-y")
            ),
            (vec![], None, None, Some(Command::NextTab))
        );
    }

    #[test]
    fn display_should_show_the_dash_when_key_is_dash() {
        assert_eq!(display("cmd--"), "⌘-");
    }

    #[test]
    fn set_binding_should_replace_single_quotes_when_header_has_comment() {
        let text = "[bindings] # comment\n'cmd-x' = 'new_tab'\n";
        assert_eq!(
            set_binding(text, "cmd-x", "split_right"),
            "[bindings] # comment\n\"cmd-x\" = \"split_right\"\n"
        );
    }

    #[test]
    fn display_should_join_with_comma_when_multi_stroke() {
        assert_eq!(display("ctrl-a |"), "^A, |");
    }
}
