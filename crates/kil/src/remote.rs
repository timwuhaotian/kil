//! The Agent on Edge bridge, owned by the app rather than the Settings window:
//! the QR it shows stays valid until the bridge is switched off, not until the
//! panel that showed it is closed (DESIGN.md §14.4). Kil ▸ Quit and Kil ▸
//! Restart stop it like any other job.

use std::sync::Arc;

use gpui::{App, AppContext as _, Global};
use kil_remote::{Bridge, Config};

use crate::{restore, settings::Settings};

/// The running bridge, if any. A global, so the Settings window can start and
/// stop it without holding it: closing the panel leaves the tunnel up.
#[derive(Default)]
pub struct Remote {
    bridge: Option<Arc<Bridge>>,
    /// A deferred start ([`start_deferred`]) is under way; see [`Self::landed`].
    starting: bool,
}

impl Global for Remote {}

impl Remote {
    /// Whether the bridge runs.
    pub fn on(&self) -> bool {
        self.bridge.is_some()
    }

    /// The bridge to read the QR, the pairing state and the server's answers
    /// from; `None` while it is off.
    pub fn bridge(&self) -> Option<&Arc<Bridge>> {
        self.bridge.as_ref()
    }

    /// Starts the bridge, replacing any running one.
    ///
    /// # Errors
    /// Why it could not start, for the Settings panel to show.
    pub fn start(&mut self, config: &Config) -> Result<(), String> {
        self.stop();
        match Bridge::start(config) {
            Ok(bridge) => {
                self.bridge = Some(bridge);
                Ok(())
            }
            Err(err) => Err(format!("{err:#}")),
        }
    }

    /// Stops the bridge: every phone hangs up, and the tunnel (`--public`)
    /// is closed rather than left behind.
    pub fn stop(&mut self) {
        self.starting = false;
        if let Some(bridge) = self.bridge.take() {
            bridge.stop();
        }
    }

    /// A [`Bridge::start`] under way on the background executor has finished: keep the
    /// bridge if it is still the wanted one. A `stop` (or a `start`, which stops first)
    /// while it ran drops it here and stops it, so a start that lost the race never
    /// leaves a listener behind.
    fn landed(&mut self, started: Result<Arc<Bridge>, String>) {
        if !self.starting {
            if let Ok(bridge) = started {
                bridge.stop();
            }
            return;
        }
        self.starting = false;
        match started {
            Ok(bridge) => self.bridge = Some(bridge),
            Err(err) => log::error!("Agent on Edge bridge did not auto-start: {err}"),
        }
    }
}

/// The app's bridge config from its settings: the standard session dir, the
/// remembered default port (a remembered phone dials the one in its QR), and
/// this binary as launcher. Shared by startup and the Settings panel.
pub fn bridge_config(settings: &Settings, public: bool, reset_pairing: bool) -> Option<Config> {
    let dir = restore::Store::standard().map(|store| store.dir().to_owned())?;
    Some(Config {
        dir,
        port: kil_remote::DEFAULT_PORT,
        host: None,
        launcher: std::env::current_exe().ok(),
        public,
        tunnel_hostname: settings.tunnel_hostname.clone(),
        tunnel_token: settings.tunnel_token.clone(),
        reset_pairing,
    })
}

/// Starts the bridge on a background executor, for the launch-time auto-start: the key
/// generation and file reads in `Bridge::start` must not sit on the first-paint path
/// (DESIGN.md §6.4). The Settings panel's own starts stay synchronous, so its toggle
/// reports the outcome at once. [`Remote::stop`] while this is under way keeps the bridge
/// off when it lands.
fn start_deferred(config: &Config, cx: &mut App) {
    cx.global_mut::<Remote>().starting = true;
    let config = config.clone();
    let started = cx.background_spawn(async move { Bridge::start(&config) });
    cx.spawn(async move |cx| {
        let started = started.await;
        let _ = cx.update(|cx| {
            cx.global_mut::<Remote>()
                .landed(started.map_err(|err| format!("{err:#}")));
        });
    })
    .detach();
}

/// Owns the bridge for the app's lifetime and stops it on quit, so a public
/// tunnel never outlives Kil. Runs after `config::apply` and after the window
/// is open; a remembered `remote_enabled` starts the bridge here, off the UI
/// thread (`start_deferred`) and logging rather than crashing on failure
/// (Settings shows the same error path when toggled by hand).
pub fn init(cx: &mut App) {
    cx.set_global(Remote::default());
    let settings = if cx.has_global::<Settings>() {
        cx.global::<Settings>().clone()
    } else {
        Settings::default()
    };
    if settings.remote_enabled {
        match bridge_config(&settings, settings.remote_public, false) {
            Some(config) => start_deferred(&config, cx),
            None => log::error!("Agent on Edge bridge did not auto-start: no session dir"),
        }
    }
    cx.on_app_quit(|cx| {
        cx.global_mut::<Remote>().stop();
        async {}
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &std::path::Path) -> Config {
        Config {
            dir: dir.to_owned(),
            port: 0,
            host: None,
            launcher: None,
            public: false,
            tunnel_hostname: None,
            tunnel_token: None,
            reset_pairing: false,
        }
    }

    #[test]
    fn the_bridge_runs_until_it_is_stopped_and_a_start_replaces_one() {
        let dir = std::env::temp_dir().join(format!("kil-remote-{}", std::process::id()));
        kil_term::server::serve_in_thread(&dir).unwrap();
        let mut remote = Remote::default();
        assert!(!remote.on(), "nothing runs at first");

        remote.start(&config(&dir)).unwrap();
        // Kept alive: a freed first bridge's address could be reused.
        let first = remote.bridge().unwrap().clone();
        assert!(remote.on());

        // Starting again replaces the running bridge rather than leaking it.
        remote.start(&config(&dir)).unwrap();
        assert!(remote.on());
        assert!(!Arc::ptr_eq(remote.bridge().unwrap(), &first));
        drop(first);

        remote.stop();
        assert!(!remote.on());
        assert!(remote.bridge().is_none());
    }

    #[test]
    fn a_deferred_start_should_stay_off_when_the_bridge_was_switched_off_while_it_ran() {
        let dir = std::env::temp_dir().join(format!("kil-remote-deferred-{}", std::process::id()));
        kil_term::server::serve_in_thread(&dir).unwrap();
        // `starting` as `start_deferred` marks it.
        let mut remote = Remote {
            starting: true,
            ..Default::default()
        };
        remote.stop();
        remote.landed(Bridge::start(&config(&dir)).map_err(|err| format!("{err:#}")));
        assert!(!remote.on(), "a cancelled start stays off");
        assert!(remote.bridge().is_none());
        // One that lands while it is still wanted comes on.
        remote.starting = true;
        remote.landed(Bridge::start(&config(&dir)).map_err(|err| format!("{err:#}")));
        assert!(remote.on(), "a start that lands while wanted comes on");
        remote.stop();
    }
}
