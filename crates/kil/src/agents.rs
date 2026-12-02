//! Installation and payload handling for coding-agent notification hooks.

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(not(test))]
use std::sync::Mutex;
use std::{
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::{Map, Value, json};

const HOOK_TIMEOUT_SECONDS: u64 = 2;
const CLAUDE_NOTIFICATION_MATCHER: &str =
    "permission_prompt|elicitation_dialog|elicitation_url_dialog|agent_needs_input|idle_prompt";
const OMP_MARKER: &str = "// kil --agent-hook omp";
#[cfg(not(test))]
static DECLINE_WRITE: Mutex<()> = Mutex::new(());
static TEMP_FILE: AtomicU64 = AtomicU64::new(0);

/// A coding agent whose lifecycle hooks can post notifications to Kil.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Agent {
    /// killi.
    Killi,
    /// Claude Code.
    Claude,
    /// Oh My Pi.
    Omp,
}

impl Agent {
    /// Recognizes an exact foreground-job name.
    #[must_use]
    pub fn from_job(job: &str) -> Option<Self> {
        match job {
            "killi" => Some(Self::Killi),
            "claude" => Some(Self::Claude),
            "omp" => Some(Self::Omp),
            _ => None,
        }
    }

    /// The command-line and configuration name of this agent.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Killi => "killi",
            Self::Claude => "claude",
            Self::Omp => "omp",
        }
    }

    /// The human-readable notification title.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Killi => "killi",
            Self::Claude => "Claude",
            Self::Omp => "OMP",
        }
    }

    /// Whether all of this agent's Kil hooks are installed.
    #[must_use]
    pub fn hooks_installed(self) -> bool {
        match self {
            Self::Omp => {
                let exe = std::env::current_exe().ok();
                omp_path()
                    .zip(exe)
                    .is_some_and(|(path, exe)| omp_hooks_installed_at(&path, &exe).unwrap_or(false))
            }
            Self::Killi | Self::Claude => {
                let exe = std::env::current_exe().ok();
                json_path(self).zip(exe).is_some_and(|(path, exe)| {
                    json_hooks_installed_at(&path, self, &exe).unwrap_or(false)
                })
            }
        }
    }

    /// Installs or updates this agent's done, error and blocked hooks.
    ///
    /// Settings are replaced atomically; permissions and symbolic links survive.
    ///
    /// # Errors
    /// The executable or configuration path is unavailable, an existing file is malformed or
    /// has an unsupported shape, an unmarked OMP extension already exists, or writing fails.
    pub fn install(self) -> Result<(), String> {
        let exe =
            std::env::current_exe().map_err(|err| format!("current Kil executable: {err}"))?;
        if !exe.is_absolute() {
            return Err(format!(
                "current Kil executable is not absolute: {}",
                exe.display()
            ));
        }
        match self {
            Self::Omp => {
                let path =
                    omp_path().ok_or_else(|| String::from("OMP extension: no home directory"))?;
                install_omp_at(&path, &exe)
            }
            Self::Killi | Self::Claude => {
                let path = json_path(self)
                    .ok_or_else(|| format!("{} settings: no home directory", self.label()))?;
                install_json_at(&path, self, &exe)
            }
        }
    }

    /// Converts one hook's JSON payload into a done, error or blocked notification.
    #[must_use]
    pub fn notification(self, json: &str) -> Option<kil_term::Notification> {
        let payload: Value = serde_json::from_str(json).ok()?;
        let event = ["hook_event_name", "event", "type"]
            .into_iter()
            .find_map(|key| payload.get(key)?.as_str())?;
        let kind = match (self, event) {
            (Self::Killi | Self::Claude, "Stop") | (Self::Omp, "done") => NoticeKind::Done,
            (Self::Claude, "StopFailure") | (Self::Omp, "error") => NoticeKind::Error,
            (Self::Claude, "Notification") => {
                const INPUT_NEEDED: &[&str] = &[
                    "permission_prompt",
                    "elicitation_dialog",
                    "elicitation_url_dialog",
                    "agent_needs_input",
                    "idle_prompt",
                ];
                if payload["notification_type"]
                    .as_str()
                    .is_some_and(|kind| !INPUT_NEEDED.contains(&kind))
                {
                    return None;
                }
                NoticeKind::Blocked
            }
            (Self::Omp, "blocked") => NoticeKind::Blocked,
            _ => return None,
        };
        let detail = [
            "message",
            "error_details",
            "errorMessage",
            "error",
            "reason",
        ]
        .into_iter()
        .find_map(|key| match payload.get(key)? {
            Value::String(text) => Some(text.as_str()),
            Value::Object(error) => error.get("message")?.as_str(),
            _ => None,
        })
        .and_then(concise_detail);
        let body = match (kind, detail) {
            (NoticeKind::Done, _) => "Done".to_string(),
            (NoticeKind::Error, None) => "Error".to_string(),
            (NoticeKind::Blocked, None) => "Blocked".to_string(),
            (NoticeKind::Error, Some(detail)) => format!("Error: {detail}"),
            (NoticeKind::Blocked, Some(detail)) => format!("Blocked: {detail}"),
        };
        Some(kil_term::Notification {
            title: self.label().into(),
            body,
        })
    }
}

#[derive(Clone, Copy)]
enum NoticeKind {
    Done,
    Error,
    Blocked,
}

fn concise_detail(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

/// Agents whose installation offer the user dismissed.
#[must_use]
pub fn declined() -> std::collections::HashSet<Agent> {
    let Some(path) = crate::settings::config_dir().map(|dir| dir.join("agent-hooks.toml")) else {
        return std::collections::HashSet::new();
    };
    declined_at(&path).unwrap_or_default()
}

/// Remembers an agent whose installation offer the user dismissed.
///
/// # Errors
/// If Kil's configuration directory is unavailable or the preference file cannot be read or written.
#[cfg(not(test))]
pub fn decline(agent: Agent) -> Result<(), String> {
    let _writing = DECLINE_WRITE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = crate::settings::config_dir()
        .map(|dir| dir.join("agent-hooks.toml"))
        .ok_or_else(|| String::from("agent hook preference: no config directory"))?;
    decline_at(&path, agent)
}

#[derive(Default, serde::Deserialize, serde::Serialize)]
struct HookPreferences {
    #[serde(default)]
    declined: Vec<String>,
}

fn declined_at(path: &Path) -> Result<std::collections::HashSet<Agent>, String> {
    let Some(text) = read_optional(path)? else {
        return Ok(std::collections::HashSet::new());
    };
    let preferences: HookPreferences =
        toml::from_str(&text).map_err(|err| format!("{}: invalid TOML: {err}", path.display()))?;
    Ok(preferences
        .declined
        .iter()
        .filter_map(|name| Agent::from_job(name))
        .collect())
}

fn decline_at(path: &Path, agent: Agent) -> Result<(), String> {
    let existing = read_optional(path)?;
    let mut preferences: HookPreferences = match existing.as_deref() {
        Some(text) => toml::from_str(text)
            .map_err(|err| format!("{}: invalid TOML: {err}", path.display()))?,
        None => HookPreferences::default(),
    };
    if preferences.declined.iter().any(|name| name == agent.name()) {
        return Ok(());
    }
    preferences.declined.push(agent.name().to_owned());
    let text = toml::to_string_pretty(&preferences).map_err(|err| err.to_string())?;
    write_in_place(path, &text)
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn json_path(agent: Agent) -> Option<PathBuf> {
    match agent {
        Agent::Killi => Some(home()?.join(".killi/settings.json")),
        Agent::Claude => {
            let dir = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
                Some(dir) => PathBuf::from(dir),
                None => home()?.join(".claude"),
            };
            Some(dir.join("settings.json"))
        }
        Agent::Omp => None,
    }
}

fn omp_path() -> Option<PathBuf> {
    let home = home()?;
    let agent_dir = omp_agent_dir(
        &home,
        std::env::var_os("PI_CONFIG_DIR"),
        std::env::var_os("PI_CODING_AGENT_DIR"),
    );
    Some(agent_dir.join("extensions/kil-omp-session.ts"))
}

fn omp_agent_dir(
    home: &Path,
    config_dir: Option<OsString>,
    coding_agent_dir: Option<OsString>,
) -> PathBuf {
    if let Some(dir) = coding_agent_dir.filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    config_dir
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| home.join(".omp"), |dir| home.join(dir))
        .join("agent")
}

fn json_events(agent: Agent) -> &'static [&'static str] {
    match agent {
        Agent::Killi => &["Stop"],
        Agent::Claude => &["Notification", "Stop", "StopFailure"],
        Agent::Omp => &[],
    }
}

fn hook_command(exe: &Path, agent: Agent) -> Result<String, String> {
    let exe = exe
        .to_str()
        .ok_or_else(|| format!("Kil executable path is not UTF-8: {}", exe.display()))?;
    Ok(format!(
        "{} --agent-hook {}",
        shell_quote(exe),
        agent.name()
    ))
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn owned_command(command: &str, agent: Agent) -> bool {
    let Some(words) = shell_words(command) else {
        return false;
    };
    words.len() == 3
        && Path::new(&words[0])
            .file_name()
            .is_some_and(|name| name == "kil")
        && words[1] == "--agent-hook"
        && words[2] == agent.name()
}

/// Splits only shell words and quoting; expansions are deliberately not evaluated.
fn shell_words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = command.chars();
    let mut quote = None;
    let mut started = false;
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('"'), '\\') => word.push(chars.next()?),
            (Some(_), _) => word.push(ch),
            (None, '\'' | '"') => {
                quote = Some(ch);
                started = true;
            }
            (None, '\\') => {
                word.push(chars.next()?);
                started = true;
            }
            (None, ch) if ch.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, _) => {
                word.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        words.push(word);
    }
    Some(words)
}

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

fn write_in_place(path: &Path, text: &str) -> Result<(), String> {
    let target = if path.exists() {
        fs::canonicalize(path).map_err(|err| format!("{}: {err}", path.display()))?
    } else {
        if path
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            return Err(format!("{}: symbolic link is broken", path.display()));
        }
        path.to_path_buf()
    };
    let parent = target
        .parent()
        .ok_or_else(|| format!("{}: no parent directory", target.display()))?;
    fs::create_dir_all(parent).map_err(|err| format!("{}: {err}", parent.display()))?;
    let permissions = fs::metadata(&target).ok().map(|meta| meta.permissions());
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{}: invalid file name", target.display()))?;
    let sequence = TEMP_FILE.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(".{name}.kil-{}-{sequence}", std::process::id()));
    let write = (|| -> Result<(), String> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options
            .open(&temporary)
            .map_err(|err| format!("{}: {err}", temporary.display()))?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)
                .map_err(|err| format!("{}: {err}", temporary.display()))?;
        }
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|err| format!("{}: {err}", temporary.display()))?;
        fs::rename(&temporary, &target).map_err(|err| format!("{}: {err}", target.display()))
    })();
    if write.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write
}

fn validate_hooks(hooks: &Map<String, Value>) -> Result<(), String> {
    for (event, groups) in hooks {
        let groups = groups
            .as_array()
            .ok_or_else(|| format!("hooks.{event} must be an array"))?;
        for group in groups {
            let group = group
                .as_object()
                .ok_or_else(|| format!("hooks.{event} entries must be objects"))?;
            if group
                .get("matcher")
                .is_some_and(|matcher| !matcher.is_string())
            {
                return Err(format!("hooks.{event} matcher must be a string"));
            }
            let handlers = group
                .get("hooks")
                .and_then(Value::as_array)
                .ok_or_else(|| format!("hooks.{event} entries need a hooks array"))?;
            for handler in handlers {
                let handler = handler
                    .as_object()
                    .ok_or_else(|| format!("hooks.{event} handlers must be objects"))?;
                if handler.get("type").is_some_and(|kind| !kind.is_string()) {
                    return Err(format!("hooks.{event} handler type must be a string"));
                }
                if handler
                    .get("command")
                    .is_some_and(|command| !command.is_string())
                {
                    return Err(format!("hooks.{event} handler command must be a string"));
                }
            }
        }
    }
    Ok(())
}

fn install_json_at(path: &Path, agent: Agent, exe: &Path) -> Result<(), String> {
    let existing = read_optional(path)?;
    let mut root = match existing.as_deref() {
        Some(text) => serde_json::from_str::<Value>(text)
            .map_err(|err| format!("{}: invalid JSON: {err}", path.display()))?,
        None => json!({}),
    };
    let original = root.clone();
    let root_object = root
        .as_object_mut()
        .ok_or_else(|| format!("{}: settings must be a JSON object", path.display()))?;
    let hooks = root_object
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| format!("{}: hooks must be a JSON object", path.display()))?;
    validate_hooks(hooks).map_err(|err| format!("{}: {err}", path.display()))?;
    let handler = json!({
        "type": "command",
        "command": hook_command(exe, agent)?,
        "timeout": HOOK_TIMEOUT_SECONDS,
    });
    for &event in json_events(agent) {
        let groups = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| format!("{}: hooks.{event} must be an array", path.display()))?;
        let mut found = false;
        for group in groups.iter_mut() {
            let matches = group_matches(agent, event, group);
            let handlers = group
                .get_mut("hooks")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| {
                    format!(
                        "{}: hooks.{event} entries need a hooks array",
                        path.display()
                    )
                })?;
            handlers.retain_mut(|candidate| {
                let owned = candidate
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|command| {
                        candidate.get("type").and_then(Value::as_str) == Some("command")
                            && owned_command(command, agent)
                    });
                if !owned {
                    return true;
                }
                if !matches {
                    return false;
                }
                if found {
                    return false;
                }
                *candidate = handler.clone();
                found = true;
                true
            });
        }
        if !found {
            let group = if agent == Agent::Claude && event == "Notification" {
                json!({
                    "matcher": CLAUDE_NOTIFICATION_MATCHER,
                    "hooks": [handler.clone()]
                })
            } else {
                json!({"hooks": [handler.clone()]})
            };
            groups.push(group);
        }
    }
    if root == original {
        return Ok(());
    }
    let mut text = serde_json::to_string_pretty(&root)
        .map_err(|err| format!("{}: encode settings: {err}", path.display()))?;
    text.push('\n');
    write_in_place(path, &text)
}

fn group_matches(agent: Agent, event: &str, group: &Value) -> bool {
    if agent != Agent::Claude || event != "Notification" {
        return true;
    }
    group
        .get("matcher")
        .and_then(Value::as_str)
        .is_none_or(|matcher| {
            matcher.is_empty() || matcher == "*" || matcher == CLAUDE_NOTIFICATION_MATCHER
        })
}

fn json_hooks_installed_at(path: &Path, agent: Agent, exe: &Path) -> Result<bool, String> {
    let expected = hook_command(exe, agent)?;
    let Some(text) = read_optional(path)? else {
        return Ok(false);
    };
    let root: Value = serde_json::from_str(&text)
        .map_err(|err| format!("{}: invalid JSON: {err}", path.display()))?;
    let Some(hooks) = root.get("hooks").and_then(Value::as_object) else {
        return Ok(false);
    };
    for &event in json_events(agent) {
        let installed = hooks
            .get(event)
            .and_then(Value::as_array)
            .is_some_and(|groups| {
                groups.iter().any(|group| {
                    group_matches(agent, event, group)
                        && group
                            .get("hooks")
                            .and_then(Value::as_array)
                            .is_some_and(|handlers| {
                                handlers.iter().any(|handler| {
                                    handler.get("type").and_then(Value::as_str) == Some("command")
                                        && handler
                                            .get("command")
                                            .and_then(Value::as_str)
                                            .is_some_and(|command| command == expected)
                                })
                            })
                })
            });
        if !installed {
            return Ok(false);
        }
    }
    Ok(true)
}

fn omp_source(exe: &Path) -> Result<String, String> {
    let exe = exe
        .to_str()
        .ok_or_else(|| format!("Kil executable path is not UTF-8: {}", exe.display()))?;
    let exe = serde_json::to_string(exe).map_err(|err| err.to_string())?;
    Ok(format!(
        r#"// Kil-owned: update only files carrying this marker.
{OMP_MARKER}
import {{ spawn }} from "node:child_process";
import type {{ ExtensionAPI }} from "@oh-my-pi/pi-coding-agent";

const KIL = {exe};

export default function (pi: ExtensionAPI) {{
	function send(payload: Record<string, unknown>, ctx: {{ agent: {{ kind: string }} }}): void {{
		if (process.env.TERM_PROGRAM !== "kil" || ctx.agent.kind !== "main") return;
		try {{
			const child = spawn(KIL, ["--agent-hook", "omp"], {{ stdio: ["pipe", "ignore", "ignore"] }});
			child.on("error", () => {{}});
			child.stdin.on("error", () => {{}});
			child.stdin.end(JSON.stringify(payload));
		}} catch {{
			// Notifications must never interrupt the agent.
		}}
	}}

	pi.on("tool_approval_requested", (event, ctx) => {{
		send({{ event: "blocked", message: `Approval: ${{event.toolName}}` }}, ctx);
	}});
	pi.on("tool_execution_start", (event, ctx) => {{
		if (event.toolName === "ask") send({{ event: "blocked", message: "Question" }}, ctx);
	}});
	pi.on("plan_review_requested", (event, ctx) => {{
		send({{ event: "blocked", message: event.title || "Plan review" }}, ctx);
	}});
	pi.on("agent_end", (event, ctx) => {{
		if (event.willContinue) return;
		const last = [...event.messages].reverse().find(message => message.role === "assistant");
		if (last?.role === "assistant" && last.stopReason === "error") {{
			send({{ event: "error", message: last.errorMessage || "Agent failed" }}, ctx);
		}} else if (last?.role === "assistant" && last.stopReason !== "aborted") {{
			send({{ event: "done" }}, ctx);
		}}
	}});
}}
"#
    ))
}

fn install_omp_at(path: &Path, exe: &Path) -> Result<(), String> {
    let source = omp_source(exe)?;
    if let Some(existing) = read_optional(path)? {
        if existing == source {
            return Ok(());
        }
        if !existing.contains(OMP_MARKER) {
            return Err(format!(
                "{} already exists and is not Kil's extension; leaving it unchanged",
                path.display()
            ));
        }
    }
    write_in_place(path, &source)
}

fn omp_hooks_installed_at(path: &Path, exe: &Path) -> Result<bool, String> {
    Ok(read_optional(path)?
        .is_some_and(|source| omp_source(exe).is_ok_and(|expected| source == expected)))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("kil-agents-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn join(&self, path: &str) -> PathBuf {
            self.0.join(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn exe() -> PathBuf {
        PathBuf::from("/Applications/Kil.app/Contents/MacOS/kil")
    }

    fn handlers(text: &str, event: &str) -> Vec<Value> {
        let root: Value = serde_json::from_str(text).unwrap();
        root["hooks"][event]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|group| group["hooks"].as_array().unwrap().clone())
            .collect()
    }

    #[test]
    fn agent_names_are_exact_and_labels_are_readable() {
        assert_eq!(Agent::from_job("killi"), Some(Agent::Killi));
        assert_eq!(Agent::from_job("claude"), Some(Agent::Claude));
        assert_eq!(Agent::from_job("omp"), Some(Agent::Omp));
        for job in ["Killi", "claude --resume", "/usr/local/bin/omp", "", "pi"] {
            assert_eq!(Agent::from_job(job), None);
        }
        assert_eq!(Agent::Killi.name(), "killi");
        assert_eq!(Agent::Claude.label(), "Claude");
        assert_eq!(Agent::Omp.label(), "OMP");
    }

    #[test]
    fn declined_agents_are_remembered_once_and_bad_preferences_survive() {
        let scratch = Scratch::new("declined");
        let path = scratch.join("agent-hooks.toml");
        assert!(declined_at(&path).unwrap().is_empty());
        decline_at(&path, Agent::Claude).unwrap();
        decline_at(&path, Agent::Claude).unwrap();
        assert_eq!(declined_at(&path).unwrap(), [Agent::Claude].into());
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("claude").count(), 1);

        fs::write(&path, "not = [valid").unwrap();
        assert!(decline_at(&path, Agent::Killi).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "not = [valid");
    }

    #[test]
    fn hook_commands_are_shell_quoted_and_owned_by_the_stable_marker() {
        let agent = Agent::Claude;
        let command = hook_command(Path::new("/tmp/Kil's app/kil"), agent).unwrap();
        assert_eq!(command, r"'/tmp/Kil'\''s app/kil' --agent-hook claude");
        assert!(owned_command(&command, agent));
        assert!(owned_command("kil --agent-hook claude", agent));
        assert!(owned_command("/old/kil --agent-hook claude", agent));
        assert!(!owned_command("/old/kil --agent-hook killi", agent));
        assert!(!owned_command("echo kil --agent-hook claude", agent));
        assert!(!owned_command("/old/not-kil --agent-hook claude", agent));
    }

    #[test]
    fn json_install_is_idempotent_and_preserves_unrelated_hooks() {
        let scratch = Scratch::new("json-preserve");
        let path = scratch.join("settings.json");
        let old = json!({
            "theme": "mine",
            "hooks": {
                "Stop": [
                    {"matcher": "", "hooks": [
                        {"type": "command", "command": "echo keep", "timeout": 99},
                        {"type": "command", "command": "/old/kil --agent-hook claude"}
                    ]},
                    {"hooks": [
                        {"type": "command", "command": "kil --agent-hook claude"}
                    ]}
                ],
                "PreToolUse": [{"matcher": "Bash", "hooks": [
                    {"type": "command", "command": "echo pre"}
                ]}]
            }
        });
        fs::write(&path, serde_json::to_string_pretty(&old).unwrap()).unwrap();
        install_json_at(&path, Agent::Claude, &exe()).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        let root: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(root["theme"], "mine");
        assert_eq!(root["hooks"]["PreToolUse"], old["hooks"]["PreToolUse"]);
        let stop = handlers(&first, "Stop");
        assert_eq!(stop.len(), 2, "one user hook and one deduplicated Kil hook");
        assert!(stop.iter().any(|hook| hook["command"] == "echo keep"));
        let owned: Vec<_> = stop
            .iter()
            .filter(|hook| owned_command(hook["command"].as_str().unwrap(), Agent::Claude))
            .collect();
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0]["timeout"], HOOK_TIMEOUT_SECONDS);
        assert!(
            owned[0]["command"]
                .as_str()
                .unwrap()
                .contains("/Applications/Kil.app")
        );
        assert_eq!(handlers(&first, "Notification").len(), 1);
        assert_eq!(handlers(&first, "StopFailure").len(), 1);
        assert!(root["hooks"].get("PreToolUse").is_some());
        assert!(root["hooks"].get("PostToolUse").is_none());

        install_json_at(&path, Agent::Claude, &exe()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), first);
        assert!(json_hooks_installed_at(&path, Agent::Claude, &exe()).unwrap());
        assert!(!json_hooks_installed_at(&path, Agent::Claude, Path::new("/old/kil")).unwrap());
        assert!(!json_hooks_installed_at(&path, Agent::Killi, &exe()).unwrap());
    }

    #[test]
    fn a_claude_handler_with_the_wrong_notification_matcher_is_repaired() {
        let scratch = Scratch::new("claude-matcher");
        let path = scratch.join("settings.json");
        let old = json!({"hooks": {"Notification": [{
            "matcher": "auth_success",
            "hooks": [
                {"type": "command", "command": "echo keep"},
                {"type": "command", "command": hook_command(&exe(), Agent::Claude).unwrap()}
            ]
        }]}});
        fs::write(&path, serde_json::to_string(&old).unwrap()).unwrap();
        assert!(!json_hooks_installed_at(&path, Agent::Claude, &exe()).unwrap());
        install_json_at(&path, Agent::Claude, &exe()).unwrap();
        assert!(json_hooks_installed_at(&path, Agent::Claude, &exe()).unwrap());
        let root: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let groups = root["hooks"]["Notification"].as_array().unwrap();
        assert_eq!(groups[0]["hooks"].as_array().unwrap().len(), 1);
        assert_eq!(groups[0]["hooks"][0]["command"], "echo keep");
        assert_eq!(groups[1]["matcher"], CLAUDE_NOTIFICATION_MATCHER);
    }

    #[test]
    fn killi_install_only_adds_stop() {
        let scratch = Scratch::new("killi-stop");
        let path = scratch.join("settings.json");
        install_json_at(&path, Agent::Killi, &exe()).unwrap();
        let root: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(handlers(&root.to_string(), "Stop").len(), 1);
        assert_eq!(root["hooks"].as_object().unwrap().len(), 1);
        assert!(json_hooks_installed_at(&path, Agent::Killi, &exe()).unwrap());
    }

    #[test]
    fn malformed_and_wrong_shaped_json_are_left_unchanged() {
        let scratch = Scratch::new("json-invalid");
        for (name, text) in [
            ("bad", "{not json"),
            ("array", "[]"),
            ("hooks", r#"{"hooks":[]}"#),
            ("event", r#"{"hooks":{"Stop":{}}}"#),
            ("group", r#"{"hooks":{"Stop":[[]]}}"#),
            ("handlers", r#"{"hooks":{"Stop":[{"hooks":{}}]}}"#),
            (
                "command",
                r#"{"hooks":{"Stop":[{"hooks":[{"command":3}]}]}}"#,
            ),
        ] {
            let path = scratch.join(&format!("{name}.json"));
            fs::write(&path, text).unwrap();
            assert!(
                install_json_at(&path, Agent::Claude, &exe()).is_err(),
                "{name}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), text, "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn new_json_is_private_and_existing_symlink_and_permissions_survive() {
        let scratch = Scratch::new("json-file-mode");
        let new_path = scratch.join("new/settings.json");
        install_json_at(&new_path, Agent::Killi, &exe()).unwrap();
        assert_eq!(
            fs::metadata(&new_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let target = scratch.join("real-settings.json");
        let link = scratch.join("linked-settings.json");
        fs::write(&target, r#"{"custom":true}"#).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&target, &link).unwrap();
        install_json_at(&link, Agent::Killi, &exe()).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let root: Value = serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(root["custom"], true);
    }

    #[test]
    fn omp_paths_honor_the_two_directory_variables() {
        let home = Path::new("/home/me");
        assert_eq!(
            omp_agent_dir(home, None, None),
            PathBuf::from("/home/me/.omp/agent")
        );
        assert_eq!(
            omp_agent_dir(home, Some(".config/omp".into()), None),
            PathBuf::from("/home/me/.config/omp/agent")
        );
        assert_eq!(
            omp_agent_dir(home, Some(".omp".into()), Some("/tmp/agent".into())),
            PathBuf::from("/tmp/agent")
        );
    }

    #[test]
    fn omp_install_is_idempotent_and_updates_only_marked_files() {
        let scratch = Scratch::new("omp-install");
        let path = scratch.join("extensions/kil-omp-session.ts");
        install_omp_at(&path, &exe()).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        assert!(first.contains(OMP_MARKER));
        assert!(first.contains(r#"spawn(KIL, ["--agent-hook", "omp"]"#));
        assert!(first.contains(r#"process.env.TERM_PROGRAM !== "kil""#));
        assert!(first.contains(r#"ctx.agent.kind !== "main""#));
        assert!(first.contains(r#"pi.on("tool_approval_requested""#));
        assert!(first.contains(r#"pi.on("tool_execution_start""#));
        assert!(first.contains(r#"pi.on("plan_review_requested""#));
        assert!(first.contains(r#"pi.on("agent_end""#));
        assert!(first.contains(r#"find(message => message.role === "assistant")"#));
        assert!(!first.contains(r#"message.stopReason === "error""#));
        assert!(first.contains("node:child_process"));
        install_omp_at(&path, &exe()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), first);
        assert!(omp_hooks_installed_at(&path, &exe()).unwrap());
        assert!(!omp_hooks_installed_at(&path, Path::new("/old/kil")).unwrap());

        install_omp_at(&path, Path::new("/new/kil")).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains(r#"const KIL = "/new/kil""#));
        assert!(!updated.contains("/Applications/Kil.app"));
        assert!(omp_hooks_installed_at(&path, Path::new("/new/kil")).unwrap());
    }

    #[test]
    fn an_unmarked_omp_extension_is_never_overwritten() {
        let scratch = Scratch::new("omp-unmarked");
        let path = scratch.join("kil-omp-session.ts");
        let existing = "export default function () { /* mine */ }\n";
        fs::write(&path, existing).unwrap();
        assert!(install_omp_at(&path, &exe()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), existing);
        assert!(!omp_hooks_installed_at(&path, &exe()).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn omp_new_file_is_private_and_marked_symlink_permissions_survive() {
        let scratch = Scratch::new("omp-file-mode");
        let path = scratch.join("new/kil-omp-session.ts");
        install_omp_at(&path, &exe()).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let target = scratch.join("target.ts");
        let link = scratch.join("link.ts");
        fs::write(&target, omp_source(&exe()).unwrap()).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&target, &link).unwrap();
        install_omp_at(&link, Path::new("/new/kil")).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert!(fs::read_to_string(&target).unwrap().contains("/new/kil"));
    }

    fn notification(agent: Agent, json: &str) -> kil_term::Notification {
        agent.notification(json).unwrap()
    }

    #[test]
    fn payloads_map_to_done_error_and_blocked_only() {
        assert_eq!(
            notification(Agent::Killi, r#"{"hook_event_name":"Stop"}"#),
            kil_term::Notification {
                title: "killi".into(),
                body: "Done".into()
            }
        );
        assert_eq!(
            notification(Agent::Claude, r#"{"hook_event_name":"Stop"}"#).body,
            "Done"
        );
        assert_eq!(
            notification(
                Agent::Claude,
                r#"{"hook_event_name":"StopFailure","error":"server_error","error_details":"  API down\nretry later"}"#
            )
            .body,
            "Error: API down"
        );
        assert_eq!(
            Agent::Claude.notification(
                r#"{"hook_event_name":"Notification","notification_type":"auth_success","message":"Logged in"}"#
            ),
            None
        );
        assert_eq!(
            notification(
                Agent::Claude,
                r#"{"hook_event_name":"Notification","notification_type":"permission_prompt","message":"Permission needed"}"#
            ),
            kil_term::Notification {
                title: "Claude".into(),
                body: "Blocked: Permission needed".into()
            }
        );
        assert_eq!(notification(Agent::Omp, r#"{"event":"done"}"#).body, "Done");
        assert_eq!(
            notification(Agent::Omp, r#"{"event":"error","message":"Model failed"}"#).body,
            "Error: Model failed"
        );
        assert_eq!(
            notification(
                Agent::Omp,
                r#"{"event":"blocked","message":"Approval: bash"}"#
            ),
            kil_term::Notification {
                title: "OMP".into(),
                body: "Blocked: Approval: bash".into()
            }
        );
    }

    #[test]
    fn malformed_unrelated_and_activity_payloads_are_ignored() {
        for agent in [Agent::Killi, Agent::Claude, Agent::Omp] {
            assert_eq!(agent.notification("not json"), None);
            assert_eq!(agent.notification(r#"{"event":"working"}"#), None);
            assert_eq!(agent.notification(r#"{"event":"tool_activity"}"#), None);
            assert_eq!(
                agent.notification(r#"{"event":"status","message":"idle"}"#),
                None
            );
            assert_eq!(agent.notification(r#"{"message":"missing event"}"#), None);
        }
        assert_eq!(Agent::Killi.notification(r#"{"event":"error"}"#), None);
        assert_eq!(
            Agent::Claude.notification(r#"{"hook_event_name":"PostToolUse"}"#),
            None
        );
        assert_eq!(
            Agent::Omp.notification(r#"{"hook_event_name":"Stop"}"#),
            None
        );
    }
}
