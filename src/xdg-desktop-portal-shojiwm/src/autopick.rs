//! Apps that always share one output, picked without the dialog. Read from
//! `$XDG_CONFIG_HOME/xdg-desktop-portal-shojiwm/screencast.toml` on every
//! request, so an edit applies to the next share:
//!
//! ```toml
//! [pick]
//! sunbird = "PA278CGV"
//! ```
//!
//! A key is the app id the portal frontend hands over, which for a host app
//! is the `<id>` of its `app-<launcher>-<id>-<random>.scope`. A value is a
//! connector name or a piece of the output's description (make, model,
//! serial), which survives the monitor moving to another port.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Deserialize;

use crate::sources::{OutputInfo, SourceInfo, SourceKind};

#[derive(Default, Deserialize)]
struct Config {
    #[serde(default)]
    pick: HashMap<String, String>,
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("xdg-desktop-portal-shojiwm/screencast.toml"))
}

/// The live output configured for `app_id`, if any. A missing output falls
/// through to the dialog.
pub fn output_for(app_id: &str, sources: &[SourceInfo]) -> Option<OutputInfo> {
    if app_id.is_empty() {
        return None;
    }
    let raw = std::fs::read_to_string(path()?).ok()?;
    let config = match toml::from_str::<Config>(&raw) {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!("screencast.toml: {error}");
            return None;
        }
    };
    pick(&config, app_id, sources)
}

fn pick(config: &Config, app_id: &str, sources: &[SourceInfo]) -> Option<OutputInfo> {
    let wanted = config.pick.get(app_id)?;
    sources.iter().find_map(|source| match &source.kind {
        SourceKind::Output(out) if out.name == *wanted || out.description.contains(wanted.as_str()) => {
            Some(out.clone())
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, description: &str) -> SourceInfo {
        SourceInfo {
            kind: SourceKind::Output(OutputInfo {
                name: name.to_string(),
                description: description.to_string(),
                position: (0, 0),
                width: 2560,
                height: 1440,
                refresh_mhz: 60_000,
                transform: wayland_client::protocol::wl_output::Transform::Normal,
            }),
            thumbnail: None,
        }
    }

    #[test]
    fn picks_by_model_or_connector() {
        let config: Config = toml::from_str("[pick]\nsunbird = \"PA278CGV\"\nobs = \"eDP-1\"\n").unwrap();
        let sources = [
            output("eDP-1", "BOE 0x0B9A (eDP-1)"),
            output("HDMI-A-1", "ASUSTek COMPUTER INC PA278CGV T1LMQS063802 (HDMI-A-1)"),
        ];
        assert_eq!(pick(&config, "sunbird", &sources).unwrap().name, "HDMI-A-1");
        assert_eq!(pick(&config, "obs", &sources).unwrap().name, "eDP-1");
        assert!(pick(&config, "firefox", &sources).is_none());
        assert!(pick(&config, "sunbird", &sources[..1]).is_none());
    }
}
