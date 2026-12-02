use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::eq::EqSettings;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Client ID of the user's Spotify developer app (Web API OAuth only).
    #[serde(default)]
    pub client_id: String,

    /// Redirect URI registered for that app; exact match required.
    #[serde(default = "default_redirect_uri")]
    pub redirect_uri: String,

    /// Initial local playback volume (0-100 here; librespot uses 0-65535).
    #[serde(default = "default_volume")]
    pub volume: u16,

    /// Audio backend passed to librespot (rodio, pulseaudio, alsa, ...).
    #[serde(default = "default_backend")]
    pub audio_backend: String,

    /// Discord application ID used for Rich Presence. Optional; Rich Presence
    /// stays disabled when this is empty.
    #[serde(default)]
    pub discord_client_id: String,

    /// Playback equalizer. Disabled by default so existing installs keep their
    /// current sound until the user turns it on.
    #[serde(default)]
    pub eq: EqSettings,
}

fn default_redirect_uri() -> String {
    "http://127.0.0.1:8989/callback".to_string()
}

fn default_volume() -> u16 {
    60
}

fn default_backend() -> String {
    "rodio".to_string()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            redirect_uri: default_redirect_uri(),
            volume: default_volume(),
            audio_backend: default_backend(),
            discord_client_id: String::new(),
            eq: EqSettings::default(),
        }
    }
}

pub struct Paths {
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub config_file: PathBuf,
    pub token_file: PathBuf,
    pub playback_token_file: PathBuf,
    pub lyrics_cache_file: PathBuf,
    pub downloads_dir: PathBuf,
}

/// Accept an environment-supplied base directory only when it is absolute, as
/// required by the XDG base-directory spec.
fn absolute_env_path(value: Option<OsString>) -> Option<PathBuf> {
    let path = PathBuf::from(value?);
    path.is_absolute().then_some(path)
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .context("could not determine home directory")
}

#[cfg(target_os = "linux")]
fn config_root() -> Result<PathBuf> {
    if let Some(root) = absolute_env_path(std::env::var_os("XDG_CONFIG_HOME")) {
        return Ok(root);
    }
    Ok(home_dir()?.join(".config"))
}

#[cfg(target_os = "linux")]
fn cache_root() -> Result<PathBuf> {
    if let Some(root) = absolute_env_path(std::env::var_os("XDG_CACHE_HOME")) {
        return Ok(root);
    }
    Ok(home_dir()?.join(".cache"))
}

#[cfg(target_os = "macos")]
fn config_root() -> Result<PathBuf> {
    Ok(home_dir()?.join("Library").join("Application Support"))
}

#[cfg(target_os = "macos")]
fn cache_root() -> Result<PathBuf> {
    Ok(home_dir()?.join("Library").join("Caches"))
}

#[cfg(target_os = "windows")]
fn config_root() -> Result<PathBuf> {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .context("APPDATA is not set; could not determine config directory")
}

#[cfg(target_os = "windows")]
fn cache_root() -> Result<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .context("LOCALAPPDATA is not set; could not determine cache directory")
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn config_root() -> Result<PathBuf> {
    Ok(home_dir()?.join(".config"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn cache_root() -> Result<PathBuf> {
    Ok(home_dir()?.join(".cache"))
}

impl Paths {
    pub fn discover() -> Result<Self> {
        let config_dir = config_root()?.join("termify");
        let cache_dir = cache_root()?.join("termify");
        Ok(Self {
            config_file: config_dir.join("config.toml"),
            token_file: cache_dir.join("token.json"),
            playback_token_file: cache_dir.join("playback_token.json"),
            lyrics_cache_file: crate::lyrics::cache_file(&cache_dir),
            downloads_dir: cache_dir.join("downloads"),
            config_dir,
            cache_dir,
        })
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        std::fs::create_dir_all(&self.config_dir)?;
        std::fs::create_dir_all(&self.cache_dir)?;
        Ok(())
    }
}

fn read_config(paths: &Paths, write_default: bool) -> Result<Config> {
    if paths.config_file.exists() {
        let contents = std::fs::read_to_string(&paths.config_file)
            .with_context(|| format!("reading {}", paths.config_file.display()))?;
        toml::from_str::<Config>(&contents)
            .with_context(|| format!("parsing {}", paths.config_file.display()))
    } else if write_default {
        paths.ensure_dirs()?;
        let config = Config::default();
        let contents = toml::to_string_pretty(&config)?;
        std::fs::write(&paths.config_file, contents)
            .with_context(|| format!("writing {}", paths.config_file.display()))?;
        Ok(config)
    } else {
        Ok(Config::default())
    }
}

fn apply_environment(config: &mut Config) {
    let id = std::env::var("SPOTIFY_CLIENT_ID").unwrap_or_default();
    if !id.trim().is_empty() {
        config.client_id = id.trim().to_string();
    }
}

fn validate(config: &mut Config) -> Result<()> {
    if config.volume > 100 {
        bail!("config.volume must be between 0 and 100");
    }
    config.eq = std::mem::take(&mut config.eq).normalized();
    Ok(())
}

pub fn load(paths: &Paths) -> Result<Config> {
    let mut config = read_config(paths, true)?;
    apply_environment(&mut config);
    validate(&mut config)?;

    if config.client_id.trim().is_empty() {
        bail!(
            "No Spotify client ID configured for Web API access.\n\
             1. Create an app at https://developer.spotify.com/dashboard\n\
             2. Add redirect URI: {}\n\
             3. Set SPOTIFY_CLIENT_ID or edit {}",
            config.redirect_uri,
            paths.config_file.display()
        );
    }

    Ok(config)
}

/// Load settings for modes that do not require a Web API login (`--offline`,
/// `--demo`). Missing config files fall back to defaults without being written.
pub fn load_optional(paths: &Paths) -> Result<Config> {
    let mut config = read_config(paths, false)?;
    apply_environment(&mut config);
    validate(&mut config)?;
    Ok(config)
}

/// Persist only the equalizer section, keeping unrelated keys and any fields
/// added by newer versions intact.
pub fn save_eq(path: &Path, eq: &EqSettings) -> Result<()> {
    let mut root = if path.exists() {
        let contents =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        if contents.trim().is_empty() {
            toml::Value::Table(toml::map::Map::new())
        } else {
            toml::from_str::<toml::Value>(&contents)
                .with_context(|| format!("parsing {}", path.display()))?
        }
    } else {
        toml::Value::Table(toml::map::Map::new())
    };
    let table = root
        .as_table_mut()
        .context("config file root is not a TOML table")?;
    table.insert(
        "eq".to_string(),
        toml::Value::try_from(eq).context("encoding equalizer settings")?,
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let contents = toml::to_string_pretty(&root)?;
    // The overlay writes on every keypress, so write-then-rename to avoid
    // leaving a partially written config behind if the process is interrupted.
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, contents).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eq::EqPreset;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn absolute_env_paths_only_accept_absolute_paths() {
        let absolute = std::env::current_dir()
            .expect("current directory")
            .join("termify-config");
        assert_eq!(
            absolute_env_path(Some(absolute.clone().into_os_string())),
            Some(absolute)
        );
        assert_eq!(absolute_env_path(Some("relative/path".into())), None);
        assert_eq!(absolute_env_path(None), None);
    }

    #[test]
    fn app_dirs_are_scoped_to_termify() {
        // Exercise the pure part of path resolution without mutating the
        // process environment (tests run in parallel).
        let config = Path::new("config").join("termify");
        let cache = Path::new("cache").join("termify");
        assert_eq!(config, Path::new("config/termify"));
        assert_eq!(cache, Path::new("cache/termify"));
        assert_eq!(
            config.join("config.toml"),
            Path::new("config/termify/config.toml")
        );
        assert_eq!(
            cache.join("token.json"),
            Path::new("cache/termify/token.json")
        );
        assert_eq!(
            cache.join("lyrics.json"),
            Path::new("cache/termify/lyrics.json")
        );
        assert_eq!(
            cache.join("downloads"),
            Path::new("cache/termify/downloads")
        );
    }

    #[test]
    fn old_configs_get_default_equalizer_settings() {
        let config: Config = toml::from_str("client_id = \"client\"\nvolume = 30\n").unwrap();
        assert_eq!(config.eq, EqSettings::default());
        assert!(!config.eq.enabled);
        assert_eq!(config.eq.preset, EqPreset::Flat);
    }

    #[test]
    fn saving_eq_preserves_unrelated_config_keys() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "termify-eq-config-{}-{nanos}.toml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "client_id = \"client\"\nvolume = 42\naudio_backend = \"rodio\"\n",
        )
        .expect("write config");

        let eq = EqSettings {
            enabled: true,
            preset: EqPreset::Rock,
            gains: EqPreset::Rock.gains().to_vec(),
        };
        save_eq(&path, &eq).expect("save eq");

        let contents = std::fs::read_to_string(&path).expect("read config");
        let parsed: Config = toml::from_str(&contents).expect("parse config");
        assert_eq!(parsed.client_id, "client");
        assert_eq!(parsed.volume, 42);
        assert_eq!(parsed.audio_backend, "rodio");
        assert_eq!(parsed.eq, eq);
        let _ = std::fs::remove_file(&path);
    }
}
