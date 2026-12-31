//! Applies `config.toml` and `keymap.toml`; re-applied when either file changes. The
//! Settings window writes `config.toml` through [`write_setting`].

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::SystemTime,
};

use gpui::{App, AppContext as _, SharedString};

use crate::{
    keymap, settings,
    settings::{Settings, config_dir},
    settings_window, text_field,
    theme::Theme,
    update_window,
};

/// Modification times of both files; a change triggers a reload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stamp {
    settings: Option<SystemTime>,
    keymap: Option<SystemTime>,
}

fn file(name: &str) -> Option<PathBuf> {
    config_dir().map(|dir| dir.join(name))
}

fn modified(name: &str) -> Option<SystemTime> {
    file(name)
        .and_then(|path| fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
}

pub fn stamp() -> Stamp {
    Stamp {
        settings: modified("config.toml"),
        keymap: modified("keymap.toml"),
    }
}

/// Reads `path`; a missing file is `Ok(None)`.
fn read_path(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn load(name: &str) -> Result<Option<String>, String> {
    file(name).map_or(Ok(None), |path| load_path(name, &path))
}

/// Reads `name` at `path`; a missing file is `Ok(None)`. `config.toml` is tightened to
/// owner-only when it exists with looser permissions: it can hold the tunnel token.
fn load_path(name: &str, path: &Path) -> Result<Option<String>, String> {
    if name == "config.toml" {
        tighten_config(path);
    }
    read_path(path).map_err(|err| format!("{name}: {err}"))
}

/// Reads `name`, reporting a failure as a notice.
fn read(name: &str, notices: &mut Vec<SharedString>) -> Option<String> {
    load(name).unwrap_or_else(|err| {
        notices.push(err.into());
        None
    })
}

/// What `config.toml` holds over the defaults; unlike the global, without the font zoom.
///
/// # Errors
/// If the file can't be read or doesn't parse.
pub fn read_settings() -> Result<Settings, String> {
    match load("config.toml")? {
        Some(text) => Settings::parse(&text).map_err(|err| format!("config.toml: {err}")),
        None => Ok(Settings::default()),
    }
}

/// Sets one key in `config.toml`, keeping the rest of the file, and returns what the file
/// now holds. Nothing is written if the result would not parse.
///
/// # Errors
/// If the file can't be read or written, or the new value is invalid.
pub fn write_setting(key: &str, value: &toml::Value) -> Result<Settings, String> {
    let path = file("config.toml").ok_or("config.toml: no home directory")?;
    write_setting_at(&path, key, value).map_err(|err| format!("config.toml: {err}"))
}

/// Removes `key` from `config.toml`, so its default applies again, and returns what the file
/// now holds.
///
/// # Errors
/// If the file can't be read or written.
pub fn unset_setting(key: &str) -> Result<Settings, String> {
    let path = file("config.toml").ok_or("config.toml: no home directory")?;
    edit_settings_at(&path, |text| settings::unset_key(text, key))
        .map_err(|err| format!("config.toml: {err}"))
}

fn write_setting_at(path: &Path, key: &str, value: &toml::Value) -> Result<Settings, String> {
    edit_settings_at(path, |text| settings::set_key(text, key, value))
}

fn edit_settings_at(path: &Path, edit: impl FnOnce(&str) -> String) -> Result<Settings, String> {
    let current = read_path(path).map_err(|err| err.to_string())?;
    let text = edit(&current.unwrap_or_default());
    let parsed = Settings::parse(&text)?;
    path.parent()
        .map_or(Ok(()), fs::create_dir_all)
        // In place, not write-and-rename: config.toml is often a symlink into dotfiles.
        .and_then(|()| fs::write(path, text))
        .and_then(|()| restrict_config(path))
        .map_err(|err| err.to_string())?;
    Ok(parsed)
}

/// `config.toml` can hold the Cloudflare Tunnel token: keep it owner-only.
#[cfg(unix)]
fn restrict_config(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict_config(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Tightens `config.toml` when it exists with group or other access. Best effort: a
/// failure is logged and the file still loads.
#[expect(
    clippy::verbose_bit_mask,
    reason = "the octal permission mask reads clearer than trailing_zeros"
)]
fn tighten_config(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(metadata) = fs::metadata(path) else {
            return;
        };
        if metadata.permissions().mode() & 0o077 == 0 {
            return;
        }
    }
    if let Err(err) = restrict_config(path) {
        log::warn!("config.toml: could not restrict permissions: {err}");
    }
}

/// Applies both files and returns problems to show the user. An invalid `config.toml`
/// keeps the settings already in effect; invalid keymap entries are skipped one by one.
pub fn apply(cx: &mut App) -> Vec<SharedString> {
    let mut notices = Vec::new();
    match read("config.toml", &mut notices).map(|text| Settings::parse(&text)) {
        Some(Ok(settings)) => cx.set_global(settings),
        Some(Err(err)) => notices.push(format!("config.toml: {err}").into()),
        None => cx.set_global(Settings::default()),
    }
    if !cx.has_global::<Settings>() {
        cx.set_global(Settings::default());
    }
    let settings = cx.global::<Settings>();
    cx.set_global(Theme::named(settings.theme).with_sidebar_opacity(settings.sidebar_opacity));
    let user_keymap = read("keymap.toml", &mut notices);
    let (table, errors) = keymap::resolve(user_keymap.as_deref());
    notices.extend(
        errors
            .into_iter()
            .map(|err| SharedString::from(format!("keymap.toml: {}: {}", err.key, err.reason))),
    );
    cx.clear_key_bindings();
    cx.bind_keys(
        keymap::bindings(&table)
            .into_iter()
            .chain(text_field::bindings())
            .chain(settings_window::bindings())
            .chain(update_window::bindings())
            .chain(crate::bindings()),
    );
    // A menu shows the keys bound when it was set, so it is set again with these.
    cx.set_menus(crate::menus(cx));
    notices
}

/// `keymap.toml`'s text, if there is one.
pub fn read_keymap() -> Result<Option<String>, String> {
    load("keymap.toml")
}

/// Rewrites `keymap.toml` with `edit` applied to its text — the template if there is no file
/// yet — and writes it in place, as `config.toml` is written.
///
/// # Errors
/// If the file can't be created or written.
pub fn update_keymap(edit: impl FnOnce(&str) -> String) -> Result<(), String> {
    let path = file("keymap.toml").ok_or("keymap.toml: no home directory")?;
    update_keymap_at(&path, edit).map_err(|err| format!("keymap.toml: {err}"))
}

fn update_keymap_at(path: &Path, edit: impl FnOnce(&str) -> String) -> io::Result<()> {
    let current = read_path(path)?;
    let text = edit(current.as_deref().unwrap_or(keymap::TEMPLATE));
    path.parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(path, text))
}

/// Opens `keymap.toml` in the default text editor, first writing a commented starting point
/// if there is none.
///
/// # Errors
/// If the file can't be written or the editor can't be started.
pub fn open_keymap(cx: &App) -> Result<(), String> {
    let path = file("keymap.toml").ok_or("keymap.toml: no home directory")?;
    if !path.exists() {
        path.parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&path, keymap::TEMPLATE))
            .map_err(|err| format!("keymap.toml: {err}"))?;
    }
    // `-t`: a text editor, whatever app claims `.toml`.
    let mut open = Command::new("/usr/bin/open")
        .arg("-t")
        .arg(&path)
        .spawn()
        .map_err(|err| format!("keymap.toml: {err}"))?;
    cx.background_spawn(async move {
        let _ = open.wait();
    })
    .detach();
    Ok(())
}

#[cfg(test)]
mod tests {
    use gpui::px;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kil-config-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("config.toml")
    }

    #[test]
    fn write_setting_should_create_the_file_and_return_what_it_holds() {
        let path = scratch("create");
        let settings = write_setting_at(&path, "font_size", &15.0.into()).unwrap();
        assert_eq!(
            (settings.font_size, fs::read_to_string(&path).unwrap()),
            (px(15.), "font_size = 15.0\n".to_owned())
        );
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn write_setting_should_restrict_config_toml_to_its_owner() {
        let path = scratch("mode");
        write_setting_at(&path, "font_size", &15.0.into()).unwrap();
        assert_eq!(mode(&path), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn loading_a_loose_config_toml_should_tighten_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let path = scratch("tighten");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "font_size = 14.0\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            load_path("config.toml", &path),
            Ok(Some("font_size = 14.0\n".to_owned()))
        );
        assert_eq!(mode(&path), 0o600);
        // A file without group or other access is left as it is.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(load_path("config.toml", &path).is_ok());
        assert_eq!(mode(&path), 0o400);
        // Only config.toml is tightened: keymap.toml has no secret.
        let keymap = path.with_file_name("keymap.toml");
        fs::write(&keymap, "").unwrap();
        fs::set_permissions(&keymap, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(load_path("keymap.toml", &keymap), Ok(Some(String::new())));
        assert_eq!(mode(&keymap), 0o644);
    }

    #[test]
    fn write_setting_should_leave_the_file_alone_when_the_value_is_invalid() {
        let path = scratch("invalid");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "# mine\nfont_size = 13.0\n").unwrap();
        assert!(write_setting_at(&path, "font_size", &400.0.into()).is_err());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# mine\nfont_size = 13.0\n"
        );
    }

    #[test]
    fn update_keymap_should_start_from_the_template_and_keep_the_comments() {
        let path = scratch("keymap-new").with_file_name("keymap.toml");
        update_keymap_at(&path, |text| {
            keymap::rebind(text, keymap::Command::SplitRight, "cmd-k")
        })
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(keymap::TEMPLATE), "{text}");
        let (table, errors) = keymap::resolve(Some(&text));
        let bound = |keys: &str| {
            table
                .iter()
                .find(|(bound, _)| bound == keys)
                .map(|(_, command)| *command)
        };
        assert_eq!(
            (errors, bound("cmd-shift-d"), bound("cmd-k")),
            (vec![], None, Some(keymap::Command::SplitRight))
        );
    }

    #[test]
    fn update_keymap_should_edit_the_file_that_is_already_there() {
        let path = scratch("keymap-edit").with_file_name("keymap.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "# mine\n[bindings]\n\"cmd-y\" = \"new_tab\"\n").unwrap();
        update_keymap_at(&path, |text| {
            keymap::rebind(text, keymap::Command::SplitRight, "cmd-k")
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# mine\n[bindings]\n\"cmd-y\" = \"new_tab\"\n\"cmd-shift-d\" = \"unbind\"\n\"cmd-k\" = \"split_right\"\n"
        );
    }
}
