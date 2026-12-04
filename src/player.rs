use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use librespot_core::authentication::Credentials;
use librespot_core::cache::Cache;
use librespot_core::config::SessionConfig;
use librespot_core::session::Session;
use librespot_core::spotify_uri::SpotifyUri;
use librespot_core::{FileId, SpotifyId};
use librespot_metadata::audio::{AudioFileFormat, AudioItem};
use librespot_playback::audio_backend;
use librespot_playback::config::{AudioFormat, PlayerConfig};
use librespot_playback::mixer::softmixer::SoftMixer;
use librespot_playback::mixer::{Mixer, MixerConfig};
use librespot_playback::player::{Player, PlayerEvent, PlayerEventChannel};
use tokio::sync::{RwLock, mpsc};
use tokio::time;

use crate::config::{Config, Paths};
use crate::eq::{EqHandle, EqSink};

/// librespot's default `Bitrate160` format order. The key preflight must ask for
/// the same file ID the player itself will pick, or a successful check would not
/// protect the actual load.
const PLAYBACK_FORMATS: [AudioFileFormat; 7] = [
    AudioFileFormat::OGG_VORBIS_160,
    AudioFileFormat::MP3_160,
    AudioFileFormat::OGG_VORBIS_96,
    AudioFileFormat::MP3_96,
    AudioFileFormat::MP3_256,
    AudioFileFormat::OGG_VORBIS_320,
    AudioFileFormat::MP3_320,
];
const METADATA_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

fn reconnect_delay(failed_attempts: u32) -> Duration {
    Duration::from_secs(
        2u64.saturating_pow(failed_attempts.saturating_sub(1))
            .min(30),
    )
}

/// Check that Spotify will actually give us an audio key before asking
/// librespot to load a track.
///
/// librespot 0.8 gives up on a key request after 1.5 seconds and then feeds the
/// still-encrypted CDN bytes to Symphonia "to be safe". Ogg probing fails, but
/// the MP3 demuxer happily scans ciphertext and floods the log with "skipping
/// junk" warnings while producing no sound. Retrying the small key request here
/// (with the same backoff as downloads) both hides that transient case and lets
/// us report a permanent key refusal clearly instead of silently stalling.
pub async fn preflight_audio_key(session: &Session, uri: &str) -> Result<()> {
    let parsed =
        SpotifyUri::from_uri(uri).map_err(|err| anyhow::anyhow!("invalid Spotify URI: {err}"))?;
    let requested_id: SpotifyId = (&parsed)
        .try_into()
        .map_err(|err| anyhow::anyhow!("invalid track ID: {err}"))?;
    let item = tokio::time::timeout(METADATA_TIMEOUT, AudioItem::get_file(session, parsed))
        .await
        .with_context(|| format!("timed out reading metadata for {uri}"))?
        .with_context(|| format!("could not read track metadata for {uri}"))?;
    if let Err(reason) = &item.availability {
        bail!("track is not available for playback: {reason}");
    }
    // Metadata can resolve to a different ID (for example, an alternative
    // version of a track). Spotify's key service expects that ID.
    let track_id: SpotifyId = (&item.track_id).try_into().unwrap_or(requested_id);
    let file_id: FileId = PLAYBACK_FORMATS
        .iter()
        .find_map(|format| item.files.get(format).copied())
        .context("track has no audio format supported by librespot")?;
    crate::offline::request_audio_key(session, track_id, file_id, uri).await?;
    Ok(())
}

#[derive(Debug)]
enum PlayerCommand {
    Load {
        uri: SpotifyUri,
        start_playing: bool,
        position_ms: u32,
    },
    Play,
    Pause,
    Stop,
    Seek(u32),
    SetVolume(u16),
    Preload(SpotifyUri),
    Shutdown,
}

pub struct LocalPlayer {
    /// Shared so reconnects can swap the active session without invalidating
    /// in-flight preflight/download code that cloned it.
    session: Arc<RwLock<Session>>,
    mixer: Arc<SoftMixer>,
    commands: mpsc::UnboundedSender<PlayerCommand>,
}

impl LocalPlayer {
    /// Connect a librespot session using the Web API access token. This is the
    /// go/no-go point for the whole local-playback approach.
    pub async fn connect(
        access_token: &str,
        config: &Config,
        paths: &Paths,
        eq: &EqHandle,
    ) -> Result<(Self, mpsc::UnboundedReceiver<PlayerEvent>)> {
        // librespot's login5/keymaster exchange needs its built-in desktop client
        // ID for audio keys; the custom ID is only for OAuth and the Web API.
        let session_config = SessionConfig {
            tmp_dir: paths.cache_dir.clone(),
            ..Default::default()
        };
        let cache = Cache::new::<PathBuf>(
            None,
            None,
            Some(paths.cache_dir.join("audio")),
            Some(512 * 1024 * 1024),
        )
        .context("creating librespot cache")?;

        let session = Session::new(session_config.clone(), Some(cache.clone()));
        let credentials = Credentials::with_access_token(access_token.to_string());
        session.connect(credentials.clone(), true).await?;
        tracing::info!(username = %session.username(), "librespot session connected");

        let mixer = Arc::new(SoftMixer::open(MixerConfig::default())?);
        mixer.set_volume((u32::from(config.volume) * u32::from(u16::MAX) / 100) as u16);

        let sink_builder = audio_backend::find(Some(config.audio_backend.clone()))
            .with_context(|| format!("unknown audio backend '{}'", config.audio_backend))?;
        let sink_eq = eq.clone();
        let player = Player::new(
            PlayerConfig {
                // Ask librespot for periodic authoritative positions so a
                // buffer underrun can be corrected instead of drifting.
                position_update_interval: Some(std::time::Duration::from_secs(1)),
                ..PlayerConfig::default()
            },
            session.clone(),
            mixer.get_soft_volume(),
            move || {
                let sink = sink_builder(None, AudioFormat::default());
                Box::new(EqSink::new(sink, sink_eq.clone()))
            },
        );

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let session = Arc::new(RwLock::new(session));
        tokio::spawn(run_worker(Worker {
            commands: cmd_rx,
            events_out: event_tx,
            player_events: player.get_player_event_channel(),
            session: session.clone(),
            player: player.clone(),
            mixer: mixer.clone(),
            session_config,
            cache: Some(cache),
            credentials,
        }));

        Ok((
            Self {
                session,
                mixer,
                commands: cmd_tx,
            },
            event_rx,
        ))
    }

    /// Current session. Cloned so callers can run metadata/key requests while a
    /// reconnect swaps the active session.
    pub async fn session(&self) -> Session {
        self.session.read().await.clone()
    }

    pub fn play_uri(&self, uri: &str) -> Result<()> {
        self.play_uri_at(uri, 0)
    }

    pub fn play_uri_at(&self, uri: &str, position_ms: u32) -> Result<()> {
        self.load_uri(uri, position_ms, true)
    }

    /// Load a track without starting it, for when the user paused while the
    /// audio key preflight was still running.
    pub fn play_uri_at_paused(&self, uri: &str, position_ms: u32) -> Result<()> {
        self.load_uri(uri, position_ms, false)
    }

    fn load_uri(&self, uri: &str, position_ms: u32, start_playing: bool) -> Result<()> {
        let parsed = SpotifyUri::from_uri(uri)
            .map_err(|err| anyhow::anyhow!("invalid Spotify URI: {err}"))?;
        anyhow::ensure!(parsed.is_playable(), "URI is not playable: {uri}");
        let _ = self.commands.send(PlayerCommand::Load {
            uri: parsed,
            start_playing,
            position_ms,
        });
        Ok(())
    }

    pub fn play(&self) {
        let _ = self.commands.send(PlayerCommand::Play);
    }

    pub fn pause(&self) {
        let _ = self.commands.send(PlayerCommand::Pause);
    }

    pub fn seek(&self, position_ms: u32) {
        let _ = self.commands.send(PlayerCommand::Seek(position_ms));
    }

    /// Cancel a load that never produced audio. Unlike `pause`, `stop` moves
    /// librespot out of its terminated `Loading` state so a later `play()` can
    /// actually work again.
    pub fn stop(&self) {
        let _ = self.commands.send(PlayerCommand::Stop);
    }

    pub fn set_volume(&self, percent: u16) {
        let percent = percent.min(100);
        let value = (u32::from(percent) * u32::from(u16::MAX) / 100) as u16;
        self.mixer.set_volume(value);
        let _ = self.commands.send(PlayerCommand::SetVolume(value));
    }

    pub fn preload_uri(&self, uri: &str) -> Result<()> {
        let parsed = SpotifyUri::from_uri(uri)
            .map_err(|err| anyhow::anyhow!("invalid Spotify URI: {err}"))?;
        if parsed.is_playable() {
            let _ = self.commands.send(PlayerCommand::Preload(parsed));
        }
        Ok(())
    }
}

impl Drop for LocalPlayer {
    fn drop(&mut self) {
        let _ = self.commands.send(PlayerCommand::Shutdown);
    }
}

struct Worker {
    commands: mpsc::UnboundedReceiver<PlayerCommand>,
    events_out: mpsc::UnboundedSender<PlayerEvent>,
    player_events: PlayerEventChannel,
    session: Arc<RwLock<Session>>,
    player: Arc<Player>,
    mixer: Arc<SoftMixer>,
    session_config: SessionConfig,
    cache: Option<Cache>,
    credentials: Credentials,
}

async fn run_worker(mut worker: Worker) {
    let mut reconnect: Option<tokio::task::JoinHandle<Result<Session, librespot_core::Error>>> =
        None;
    let mut failed_attempts: u32 = 0;
    let mut loading: Option<(SpotifyUri, bool, u32)> = None;
    let mut load_failed = false;
    let mut preload: Option<SpotifyUri> = None;
    let mut preload_retried = false;

    loop {
        let session_invalid = { worker.session.read().await.is_invalid() };
        if session_invalid && reconnect.is_none() {
            let delay = reconnect_delay(failed_attempts);
            tracing::warn!("librespot session invalidated, reconnecting in {delay:?}");
            let session_config = worker.session_config.clone();
            let cache = worker.cache.clone();
            let credentials = worker.credentials.clone();
            reconnect = Some(tokio::spawn(async move {
                time::sleep(delay).await;
                let session = Session::new(session_config, cache);
                time::timeout(CONNECT_TIMEOUT, session.connect(credentials, true))
                    .await
                    .unwrap_or_else(|e| Err(librespot_core::Error::deadline_exceeded(e)))
                    .map(|_| session)
            }));
        }

        tokio::select! {
            result = async { reconnect.as_mut().unwrap().await }, if reconnect.is_some() => {
                reconnect = None;
                match result {
                    Ok(Ok(session)) => {
                        tracing::info!("librespot session reconnected");
                        worker.player.set_session(session.clone());
                        *worker.session.write().await = session;
                        failed_attempts = 0;
                        load_failed = false;
                        preload_retried = false;
                        if let Some((uri, start_playing, position_ms)) = loading.clone() {
                            worker.player.load(uri, start_playing, position_ms);
                        }
                        if let Some(uri) = preload.clone() {
                            worker.player.preload(uri);
                        }
                    }
                    Ok(Err(err)) => {
                        failed_attempts += 1;
                        tracing::error!("librespot reconnect failed: {err}");
                    }
                    Err(err) => {
                        failed_attempts += 1;
                        tracing::error!("librespot reconnect task failed: {err}");
                    }
                }
            }
            Some(cmd) = worker.commands.recv() => match cmd {
                PlayerCommand::Load { uri, start_playing, position_ms } => {
                    preload = None;
                    loading = Some((uri.clone(), start_playing, position_ms));
                    load_failed = false;
                    worker.player.load(uri, start_playing, position_ms);
                }
                PlayerCommand::Play => {
                    if let Some((_, start_playing, _)) = loading.as_mut() {
                        *start_playing = true;
                    }
                    let session_invalid = { worker.session.read().await.is_invalid() };
                    if load_failed && !session_invalid {
                        if let Some((uri, _, position_ms)) = loading.clone() {
                            worker.player.load(uri, true, position_ms);
                        }
                    }
                    worker.player.play();
                }
                PlayerCommand::Pause => {
                    if let Some((_, start_playing, _)) = loading.as_mut() {
                        *start_playing = false;
                    }
                    worker.player.pause();
                }
                PlayerCommand::Stop => {
                    loading = None;
                    preload = None;
                    worker.player.stop();
                }
                PlayerCommand::Seek(pos) => {
                    if let Some((_, _, position_ms)) = loading.as_mut() {
                        *position_ms = pos;
                    }
                    worker.player.seek(pos);
                }
                PlayerCommand::SetVolume(volume) => {
                    worker.mixer.set_volume(volume);
                }
                PlayerCommand::Preload(uri) => {
                    preload = Some(uri.clone());
                    preload_retried = false;
                    worker.player.preload(uri);
                }
                PlayerCommand::Shutdown => {
                    worker.player.stop();
                    worker.session.read().await.shutdown();
                    break;
                }
            },
            event = worker.player_events.recv() => {
                let Some(event) = event else {
                    tracing::warn!("librespot player event channel closed");
                    break;
                };
                let forward = match &event {
                    PlayerEvent::Playing { track_id, .. } => {
                        loading.take_if(|(uri, ..)| uri == track_id);
                        // Audio is flowing again (possibly after a transparent
                        // retry), so a later Play must not re-issue the load.
                        load_failed = false;
                        true
                    }
                    PlayerEvent::Paused { track_id, .. } => {
                        loading.take_if(|(uri, ..)| uri == track_id);
                        load_failed = false;
                        true
                    }
                    PlayerEvent::EndOfTrack { track_id, .. } => {
                        loading.take_if(|(uri, ..)| uri == track_id);
                        preload = None;
                        true
                    }
                    PlayerEvent::Unavailable { track_id, .. } => {
                        if let Some((uri, start_playing, position_ms)) = loading.clone().filter(|(uri, ..)| uri == track_id) {
                            let session_invalid = { worker.session.read().await.is_invalid() };
                            if load_failed || session_invalid {
                                tracing::warn!("track unavailable, keeping paused state: {uri:?}");
                                true
                            } else {
                                tracing::warn!("track unavailable, retrying once: {uri:?}");
                                worker.player.load(uri, start_playing, position_ms);
                                load_failed = true;
                                // Don't forward the first transient unavailable; retry may succeed.
                                false
                            }
                        } else if let Some(uri) = preload.clone().filter(|uri| uri == track_id) {
                            let session_invalid = { worker.session.read().await.is_invalid() };
                            if !preload_retried && !session_invalid {
                                preload_retried = true;
                                worker.player.preload(uri);
                                false
                            } else {
                                true
                            }
                        } else {
                            true
                        }
                    }
                    _ => true,
                };
                if forward && worker.events_out.send(event).is_err() {
                    break;
                }
            }
        }
    }
}
