//! User settings (no secrets) in `config.toml`.

use serde::{Deserialize, Serialize};

use crate::paths::Paths;

/// Relay used when the user has not chosen one: the project's relay on
/// Fly.io (deploy/fly). A build can name another with `POLYPH_DEFAULT_RELAY`.
pub const DEFAULT_RELAY: &str = match option_env!("POLYPH_DEFAULT_RELAY") {
    Some(v) if !v.is_empty() => v,
    _ => "wss://polyph-relay.fly.dev/ws",
};

/// Polyph's hosted account service (`polyph login`). Set at build time with
/// `POLYPH_DEFAULT_CLOUD`; the product domain is not final (see STUBS.md).
pub const DEFAULT_CLOUD: &str = match option_env!("POLYPH_DEFAULT_CLOUD") {
    Some(v) if !v.is_empty() => v,
    _ => "https://api.polyph.dev",
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UserConfig {
    /// Display name shown to teammates.
    pub name: Option<String>,
    /// Relay URL for new rooms.
    pub relay: String,
    /// This person's member id (hex). Generated once; shared by linked devices.
    pub member: Option<String>,
    /// UI language override, e.g. "th".
    pub lang: Option<String>,
    /// "dark", "light" or "system".
    pub theme: String,
    /// Local API port; 0 picks a free port.
    pub api_port: u16,
    /// Agent hosts: the directory (a git checkout) agents run in.
    pub host_workdir: Option<String>,
    /// Agent hosts: rooms this daemon joined as an agent host.
    pub host_rooms: Vec<String>,
    /// The hosted account service `polyph login` signs in to.
    pub cloud: String,
    /// Minutes between background fetches of folders linked to rooms; 0 turns
    /// them off (see `sync`).
    pub auto_fetch: u32,
    /// Port for rooms hosted with `--lan`, so a firewall rule can name it; 0
    /// takes any free port.
    pub lan_port: u16,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            name: None,
            relay: DEFAULT_RELAY.into(),
            member: None,
            lang: None,
            theme: "dark".into(),
            api_port: 47_850,
            host_workdir: None,
            host_rooms: vec![],
            cloud: DEFAULT_CLOUD.into(),
            auto_fetch: 5,
            lan_port: 0,
        }
    }
}

impl UserConfig {
    pub fn load(paths: &Paths) -> anyhow::Result<Self> {
        match std::fs::read_to_string(paths.config()) {
            Ok(s) => toml::from_str(&s).map_err(|e| anyhow::anyhow!("{} is not valid: {e}", paths.config().display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, paths: &Paths) -> anyhow::Result<()> {
        std::fs::write(paths.config(), toml::to_string_pretty(self)?)?;
        Ok(())
    }

    /// Sets one key from a string, as `polyph config set <key> <value>` does.
    pub fn set(&mut self, key: &str, value: &str) -> anyhow::Result<()> {
        match key {
            "name" => self.name = Some(value.to_string()),
            "relay" => {
                if !(value.starts_with("ws://") || value.starts_with("wss://")) {
                    anyhow::bail!("relay must be a ws:// or wss:// URL, for example wss://relay.example.com/ws");
                }
                self.relay = value.to_string();
            }
            "lang" => self.lang = Some(value.to_string()),
            "theme" => {
                if !["dark", "light", "system"].contains(&value) {
                    anyhow::bail!("theme must be dark, light or system");
                }
                self.theme = value.to_string();
            }
            "api_port" => self.api_port = value.parse().map_err(|_| anyhow::anyhow!("api_port must be a number"))?,
            "auto_fetch" => {
                self.auto_fetch = value
                    .parse()
                    .map_err(|_| anyhow::anyhow!("auto_fetch is minutes between fetches, or 0 for never"))?
            }
            "lan_port" => {
                self.lan_port = value
                    .parse()
                    .map_err(|_| anyhow::anyhow!("lan_port must be a port number, or 0 for any free port"))?
            }
            "cloud" => {
                if !(value.starts_with("https://") || value.starts_with("http://")) {
                    anyhow::bail!("cloud must be an https:// URL, for example https://api.example.com");
                }
                self.cloud = value.trim_end_matches('/').to_string();
            }
            "host_workdir" => {
                let p = std::path::Path::new(value);
                if !p.is_dir() {
                    anyhow::bail!("{value} is not a directory");
                }
                self.host_workdir = Some(polyph_git::canonical(p)?.to_string_lossy().into_owned());
            }
            other => {
                anyhow::bail!(
                    "unknown setting {other}; known: name, relay, lang, theme, api_port, host_workdir, cloud, auto_fetch, lan_port"
                )
            }
        }
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<String> {
        match key {
            "name" => self.name.clone(),
            "relay" => Some(self.relay.clone()),
            "member" => self.member.clone(),
            "lang" => self.lang.clone(),
            "theme" => Some(self.theme.clone()),
            "api_port" => Some(self.api_port.to_string()),
            "auto_fetch" => Some(self.auto_fetch.to_string()),
            "lan_port" => Some(self.lan_port.to_string()),
            "cloud" => Some(self.cloud.clone()),
            "host_workdir" => self.host_workdir.clone(),
            _ => None,
        }
    }
}
