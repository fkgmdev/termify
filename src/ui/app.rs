use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures::StreamExt;
use ratatui::layout::{Rect, Size};
use ratatui::widgets::ListState;
use ratatui_image::picker::Picker;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::Sender;

use crate::art::{self, ArtStatus, CoverArt};
use crate::eq::{BAND_COUNT, EqHandle, MAX_GAIN_DB, MIN_GAIN_DB};
use crate::offline::{self, DownloadEntry, DownloadStore, OfflinePlayer};

/// Give a load this long before declaring it stuck. librespot's CDN wait can be
/// up to two minutes, but no audio after 25 seconds means the UI should stop
/// pretending the track is playing and offer a retry.
const LOAD_WATCHDOG: Duration = Duration::from_secs(25);
/// Key preflight already retries four times; one extra full load covers the
/// case where librespot's own single key request loses a race.
const MAX_LOAD_ATTEMPTS: u8 = 2;
/// How many upcoming queue tracks get their lyrics and translations preloaded.
/// Bounded so opening a large playlist does not flood LRCLIB/Google Translate.
const QUEUE_PRELOAD_LIMIT: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Search,
    Albums,
    Artists,
    Playlists,
    Queue,
    Lyrics,
    Downloads,
}

impl Tab {
    pub const ALL: [Tab; 7] = [
        Tab::Search,
        Tab::Albums,
        Tab::Artists,
        Tab::Playlists,
        Tab::Queue,
        Tab::Lyrics,
        Tab::Downloads,
    ];

    pub fn next(self) -> Self {
        match self {
            Tab::Search => Tab::Albums,
            Tab::Albums => Tab::Artists,
            Tab::Artists => Tab::Playlists,
            Tab::Playlists => Tab::Queue,
            Tab::Queue => Tab::Lyrics,
            Tab::Lyrics => Tab::Downloads,
            Tab::Downloads => Tab::Search,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Tab::Search => Tab::Downloads,
            Tab::Albums => Tab::Search,
            Tab::Artists => Tab::Albums,
            Tab::Playlists => Tab::Artists,
            Tab::Queue => Tab::Playlists,
            Tab::Lyrics => Tab::Queue,
            Tab::Downloads => Tab::Lyrics,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Tab::Search => "Search",
            Tab::Albums => "Albums",
            Tab::Artists => "Artists",
            Tab::Playlists => "Playlists",
            Tab::Queue => "Queue",
            Tab::Lyrics => "Lyrics",
            Tab::Downloads => "Offline",
        }
    }
}

/// Which backend is responsible for the current track.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlaybackMode {
    #[default]
    Online,
    Offline,
    /// `--controller` mode: commands go to the active Spotify device through
    /// the Web API; this process produces no audio of its own.
    Controller,
}

/// Repeat behaviour at the end of a track. `r` cycles through the modes; the
/// same three states are exposed as MPRIS `Loop_Status`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::All => "all",
            Self::One => "one",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: Duration,
    pub uri: String,
    /// Album-cover URL from the Web API, used for TUI and MPRIS artwork.
    pub art_url: Option<String>,
    /// Spotify user who added this track to the current playlist, when known.
    pub added_by: Option<String>,
}

impl Track {
    pub fn display(&self) -> String {
        let mins = self.duration.as_secs() / 60;
        let secs = self.duration.as_secs() % 60;
        format!(
            "{} — {}  [{:02}:{:02}]",
            self.title, self.artist, mins, secs
        )
    }
}

#[derive(Debug, Clone)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub description: String,
    pub track_count: Option<u32>,
    /// Playlist owner's display name (or Spotify ID).
    pub owner: Option<String>,
    pub collaborative: bool,
    pub is_public: Option<bool>,
    /// Distinct users who added items to the playlist (from item attribution).
    pub contributors: Vec<String>,
    /// Playlist cover image from Spotify, shown on the Playlists tab.
    pub art_url: Option<String>,
    /// Kept for future optimistic-concurrency checks; batch saves use positions.
    #[allow(dead_code)]
    pub snapshot_id: String,
}

impl Playlist {
    /// Spotify's `collaborative` flag is often stale or missing even when
    /// several people have added tracks, so infer a shared playlist too.
    pub fn is_shared(&self) -> bool {
        self.collaborative || self.contributors.len() > 1
    }

    /// Label used in the Details pane. The inferred case makes it clear that
    /// Spotify did not set the flag but the item attribution disagrees.
    pub fn collaboration_label(&self) -> &'static str {
        if self.collaborative {
            "Yes"
        } else if self.is_shared() {
            "Yes (inferred)"
        } else {
            "No"
        }
    }

    pub fn display(&self) -> String {
        let mut details = Vec::new();
        if let Some(count) = self.track_count {
            details.push(format!("{count} tracks"));
        }
        if self.collaborative {
            details.push("collaborative".to_string());
        } else if self.is_shared() {
            details.push("shared".to_string());
        }
        if details.is_empty() {
            self.name.clone()
        } else {
            format!("{}  ({})", self.name, details.join(", "))
        }
    }
}

/// A Spotify album shown on the Albums tab. Kept deliberately small: the
/// full track list is fetched only when the album is opened or downloaded.
#[derive(Debug, Clone)]
pub struct Album {
    pub id: String,
    pub name: String,
    pub artist: String,
    pub artists: Vec<String>,
    pub album_type: Option<String>,
    pub release_date: Option<String>,
    pub track_count: Option<u32>,
    pub art_url: Option<String>,
}

/// A Spotify artist shown on the Artists tab. Genres are best-effort: Spotify
/// has deprecated the artist popularity/follower fields this data came from.
#[derive(Debug, Clone)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub genres: Vec<String>,
    pub art_url: Option<String>,
}

/// Text input overlay used for playlist name editing.
#[derive(Debug, Clone)]
pub enum PromptKind {
    NewPlaylist,
    RenamePlaylist { id: String },
}

impl PromptKind {
    pub fn label(&self) -> &'static str {
        match self {
            PromptKind::NewPlaylist => "New playlist name",
            PromptKind::RenamePlaylist { .. } => "Rename playlist",
        }
    }
}

/// What a decoded cover image belongs to. Stale responses are ignored so a
/// slow track fetch cannot replace a playlist cover (or vice versa).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverArtTarget {
    Track { uri: String },
    Playlist { id: String },
    Album { id: String },
    Artist { id: String },
}

/// Locally staged edits for one playlist. Nothing is sent to Spotify until
/// `S` is pressed, so repeated reorders cost one batched save instead of one
/// request per keystroke.
#[derive(Debug, Clone)]
pub struct PlaylistDraft {
    pub original_name: String,
    pub name: String,
    pub original_uris: Vec<String>,
    pub original_tracks: Vec<Track>,
    pub tracks: Vec<Track>,
}

impl PlaylistDraft {
    fn new(playlist: &Playlist, tracks: &[Track]) -> Self {
        let original_uris = tracks.iter().map(|track| track.uri.clone()).collect();
        Self {
            original_name: playlist.name.clone(),
            name: playlist.name.clone(),
            original_uris,
            original_tracks: tracks.to_vec(),
            tracks: tracks.to_vec(),
        }
    }

    pub fn uris(&self) -> Vec<String> {
        self.tracks.iter().map(|track| track.uri.clone()).collect()
    }

    pub fn is_dirty(&self) -> bool {
        self.name != self.original_name || self.uris() != self.original_uris
    }
}

/// A recent download failure kept in memory so the Offline tab can show what
/// went wrong even after the status bar has moved on.
#[derive(Debug, Clone)]
pub struct DownloadFailure {
    pub track: String,
    pub message: String,
}

/// Progress of a whole-playlist download. The URI set lets ordinary
/// `DownloadFinished` actions update the playlist progress without adding a
/// second download path.
#[derive(Debug, Clone, Default)]
pub struct PlaylistDownload {
    pub name: String,
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
    /// URIs still being downloaded, used for progress and duplicate avoidance.
    pub uris: HashSet<String>,
    /// Every unique URI in the playlist, including tracks already on disk.
    pub members: Vec<String>,
}

/// A row in the Offline tab. Playlists and the "all tracks" row are queues
/// that can be played without a network connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfflineItem {
    Album {
        id: String,
        name: String,
        count: usize,
    },
    Playlist {
        id: String,
        name: String,
        count: usize,
    },
    AllTracks,
    Track {
        uri: String,
    },
}

/// Which offline queue was last loaded for playback. This is deliberately
/// separate from `current_playlist_id`: offline albums and playlists are local
/// groupings and must never be edited or renamed through the Web API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfflineQueue {
    All,
    Album { id: String, name: String },
    Playlist { id: String, name: String },
}

impl OfflineQueue {
    pub fn name(&self) -> String {
        match self {
            Self::All => "All downloaded tracks".to_string(),
            Self::Album { name, .. } | Self::Playlist { name, .. } => name.clone(),
        }
    }
}

/// Playlist selection overlay shown when adding a track.
#[derive(Debug, Clone)]
pub struct PlaylistPicker {
    pub cursor: usize,
    /// Full selected track so staging an add keeps all metadata (art, length).
    pub track: Track,
}

#[derive(Debug, Clone)]
pub struct NowPlaying {
    pub track: Track,
    pub position: Duration,
    pub playing: bool,
    pub volume: u8,
}

/// Audio-derived anchor for the online progress clock. Ticks use this instead
/// of adding a fixed 250ms, so a delayed/stale tick cannot drift the lyrics.
#[derive(Debug, Clone, Copy)]
struct PositionAnchor {
    at: Instant,
    position: Duration,
}

/// Optional paths used when constructing `App`; tests can omit them.
#[derive(Default)]
pub struct AppOptions {
    pub lyrics_cache_file: Option<PathBuf>,
    pub downloads: Option<DownloadStore>,
    /// Whether Discord Rich Presence is configured and can be toggled.
    pub discord_presence_available: bool,
    /// Shared equalizer state, also held by the audio players.
    pub eq: Option<EqHandle>,
    /// Config file updated when equalizer settings change. Tests and demo mode
    /// leave this unset so they never rewrite a real config.
    pub config_file: Option<PathBuf>,
}

#[derive(Debug)]
pub enum Action {
    Tick,
    /// Terminal resize from crossterm; used to re-encode cover art.
    Resize(u16, u16),
    Key(KeyEvent),
    Loading(String),
    SearchResults {
        request_id: u64,
        result: Result<Vec<Track>, String>,
    },
    AlbumSearchResults {
        request_id: u64,
        result: Result<Vec<Album>, String>,
    },
    ArtistSearchResults {
        request_id: u64,
        result: Result<Vec<Artist>, String>,
    },
    /// Full album metadata plus all of its tracks.
    AlbumDetailsLoaded(Result<(Album, Vec<Track>), String>),
    /// Artist metadata plus their albums (the deprecated top-tracks endpoint
    /// is deliberately not used).
    ArtistDetailsLoaded(Result<(Artist, Vec<Album>), String>),
    PlaylistsPageLoaded {
        offset: u32,
        result: Result<(Vec<Playlist>, u32), String>,
    },
    /// Full playlist metadata plus its tracks and per-track attribution.
    PlaylistDetailsLoaded(Result<(Playlist, Vec<Track>), String>),
    PlaylistCreated(Result<Playlist, String>),
    PlaylistRenamed {
        id: String,
        result: Result<String, String>,
    },
    /// Result of an add/remove/reorder command. `reload_playlists` requests a
    /// fresh list; otherwise the currently open playlist is reloaded.
    PlaylistEdited {
        message: String,
        result: Result<(), String>,
        reload_playlists: bool,
        /// Reload the currently viewed playlist when it matches this ID.
        reload_playlist: Option<String>,
    },
    /// Result of saving a locally staged playlist draft.
    PlaylistSaved {
        id: String,
        name: String,
        result: Result<(), String>,
    },
    LikedSongsLoaded(Result<Vec<Track>, String>),
    /// A track finished downloading and was written to the offline store.
    DownloadFinished {
        uri: String,
        result: Result<DownloadEntry, String>,
    },
    /// Optional cover/lyrics for a downloaded track finished in the background.
    /// Audio progress is reported by `DownloadFinished` independently.
    DownloadAssetsFinished {
        uri: String,
        cover_file: Option<String>,
    },
    /// Playlist tracks were fetched and queued for offline download. `members`
    /// is the full playlist so already-saved tracks can join the offline queue.
    PlaylistDownloadStarted {
        id: String,
        name: String,
        total: usize,
        uris: Vec<String>,
        members: Vec<String>,
    },
    /// All tracks for a playlist download finished, or fetching it failed.
    PlaylistDownloadFinished {
        id: String,
        name: String,
        total: usize,
        failed: usize,
        members: Vec<String>,
        error: Option<String>,
    },
    /// Album tracks were fetched and queued for offline download.
    AlbumDownloadStarted {
        id: String,
        name: String,
        total: usize,
        uris: Vec<String>,
        members: Vec<String>,
    },
    /// All tracks for an album download finished, or fetching it failed.
    AlbumDownloadFinished {
        id: String,
        name: String,
        artist: String,
        total: usize,
        failed: usize,
        members: Vec<String>,
        error: Option<String>,
    },
    /// librespot events carry the URI, play request ID and the time the position
    /// was sampled. All three are needed to ignore stale events and avoid
    /// turning event lag into a permanent lyric offset or an extra track skip.
    PlayerLoading {
        play_request_id: u64,
        track_uri: Option<String>,
    },
    PlayerEndOfTrack {
        play_request_id: u64,
        track_uri: Option<String>,
    },
    PlayerPlaying {
        play_request_id: u64,
        position_ms: u32,
        track_uri: Option<String>,
        at: Instant,
    },
    PlayerPaused {
        play_request_id: u64,
        position_ms: u32,
        track_uri: Option<String>,
    },
    /// Authoritative position from a librespot correction, periodic update, or
    /// completed seek. Re-anchors the UI clock instead of extrapolating ticks.
    PlayerPosition {
        play_request_id: u64,
        position_ms: u32,
        track_uri: Option<String>,
        at: Instant,
    },
    /// A load failed inside librespot. Unlike a generic Error this carries the
    /// track, so the optimistic "playing" state can be repaired and retried.
    PlayerUnavailable {
        play_request_id: u64,
        track_uri: Option<String>,
    },
    /// librespot requested the next track to be preloaded.
    PreloadNextTrack,
    /// Background audio-key preflight finished. The generation is checked so a
    /// slow response for an old selection cannot start the wrong track.
    StartOnlinePlayback {
        generation: u64,
        uri: String,
        position_ms: u32,
    },
    OnlinePlaybackFailed {
        generation: u64,
        uri: String,
        message: String,
    },
    /// Periodic playback snapshot from the active Spotify device in
    /// `--controller` mode. `Ok(None)` means no active session.
    ControllerState {
        result: Result<Option<crate::api::ControllerPlayback>, String>,
    },
    /// Result of a Web API playback command sent by `--controller` mode.
    ControllerCommandFinished {
        result: Result<(), String>,
    },
    /// Upcoming tracks from the active Spotify device's queue.
    ControllerQueue {
        result: Result<Vec<Track>, String>,
    },
    /// Quietly cached lyrics for an upcoming queue track (never alters status).
    QueueLyricsLoaded {
        uri: String,
        result: Result<Option<crate::lyrics::Lyrics>, String>,
    },
    /// Quietly cached translation for an upcoming queue track (never alters status).
    QueueTranslationLoaded {
        uri: String,
        result: Result<Vec<String>, String>,
    },
    LyricsLoaded {
        uri: String,
        result: Result<Option<crate::lyrics::Lyrics>, String>,
    },
    TranslationsLoaded {
        uri: String,
        result: Result<Vec<String>, String>,
    },
    /// Cover art downloaded and decoded off the UI thread. `target` and `url`
    /// keep stale responses from replacing the image for a different item.
    CoverArtLoaded {
        target: CoverArtTarget,
        url: String,
        result: Result<image::DynamicImage, String>,
    },
    // Controls coming from MPRIS (desktop media player / global media keys).
    MprisPlayPause,
    MprisPlay,
    MprisPause,
    MprisNext,
    MprisPrev,
    /// Relative seek, in milliseconds (negative seeks backwards).
    MprisSeek(i64),
    /// Absolute seek; ignored unless `track` matches the current track id.
    MprisSetPosition {
        track: String,
        position_ms: u64,
    },
    /// Volume in the MPRIS range 0.0..=1.0.
    MprisSetVolume(f64),
    MprisSetShuffle(bool),
    MprisSetRepeat(RepeatMode),
    MprisOpenUri(String),
    MprisQuit,
    Error(String),
}

pub struct App {
    pub running: bool,
    pub tab: Tab,
    pub show_help: bool,
    /// Equalizer settings overlay.
    pub show_eq: bool,
    /// Selected band in the equalizer overlay.
    pub eq_cursor: usize,
    /// Shared with the streaming sink and offline source wrappers.
    pub eq: EqHandle,
    config_file: Option<PathBuf>,
    pub search_query: String,
    pub search_active: bool,
    search_request_id: u64,
    pub list_state: ListState,
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
    /// Playlist whose tracks are currently loaded (for track edits).
    pub current_playlist_id: Option<String>,
    /// Album/artist currently opened from their tabs.
    pub current_album_id: Option<String>,
    pub current_artist_id: Option<String>,
    /// Active playlist name input overlay.
    pub prompt: Option<PromptKind>,
    pub prompt_input: String,
    /// Active "add track to playlist" overlay.
    pub playlist_picker: Option<PlaylistPicker>,
    /// Unsaved edits keyed by playlist ID; applied locally until `S`/`D`.
    pub playlist_drafts: HashMap<String, PlaylistDraft>,
    pub now_playing: Option<NowPlaying>,
    pub status: String,
    pub loading: bool,
    pub error: Option<String>,
    pub api_client: Option<std::sync::Arc<rspotify::AuthCodePkceSpotify>>,
    pub player: Option<std::sync::Arc<crate::player::LocalPlayer>>,
    /// Downloaded tracks and their location on disk.
    pub downloads: DownloadStore,
    /// URIs with a download in progress, to avoid duplicate background work.
    pub downloading: HashSet<String>,
    /// Whole-playlist downloads currently in progress, keyed by playlist ID.
    pub playlist_downloads: HashMap<String, PlaylistDownload>,
    /// Whole-album downloads currently in progress, keyed by album ID.
    pub album_downloads: HashMap<String, PlaylistDownload>,
    /// Most recent download failures, newest first. The full error chain is
    /// also appended to `downloads/download-errors.log`.
    pub download_failures: Vec<DownloadFailure>,
    /// Rows rendered on the Offline tab (playlists, all tracks, then tracks).
    pub offline_items: Vec<OfflineItem>,
    /// Queue selected on the Offline tab, used by next/prev and repeat-all.
    pub offline_queue: Option<OfflineQueue>,
    /// Selected track inside `tracks` while viewing the Offline tab.
    pub offline_track_index: usize,
    /// Lazily created when an offline track is first played.
    offline_player: Option<OfflinePlayer>,
    pub playback_mode: PlaybackMode,
    /// Online playback position is extrapolated from the last audio event,
    /// never from a count of 250ms ticks.
    position_anchor: Option<PositionAnchor>,
    offline_end_handled: bool,
    /// Incremented for every online load so a late key preflight can be ignored.
    play_generation: u64,
    /// When the current online load started, for the stuck-load watchdog.
    load_started: Option<Instant>,
    /// Bounded retries before reporting a load as permanently unavailable.
    load_attempts: u8,
    /// Most recent librespot play request, used to discard stale events.
    active_play_request: Option<u64>,
    /// True when the UI is playing but librespot needs a fresh `load` before it
    /// can make sound again (failed load, watchdog, or end of the queue).
    needs_reload: bool,
    pub lyrics: std::collections::HashMap<String, crate::lyrics::Lyrics>,
    pub lyrics_loading: bool,
    /// Selected lyric line on the Lyrics tab; Enter seeks to its timestamp.
    pub lyric_cursor: usize,
    pub lyrics_auto_scroll: bool,
    pub translations: std::collections::HashMap<String, Vec<String>>,
    pub translate_lyrics: bool,
    pub translation_loading: bool,
    /// URIs currently being fetched by the queue preloader, so repeated queue
    /// refreshes never start duplicate lyrics/translation requests.
    preload_in_flight: Arc<StdMutex<HashSet<String>>>,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    /// Playback order as indices into `tracks`; identity when shuffle is off.
    pub play_order: Vec<usize>,
    /// Spotify's active session queue in `--controller` mode (current + upcoming).
    pub controller_queue: Vec<Track>,
    /// Selected row on the Queue tab, as a position in `play_order` (or in
    /// `controller_queue` when controlling a remote session).
    pub queue_cursor: usize,
    /// Tracks known to have no lyrics, persisted with the cache to avoid
    /// repeating failed LRCLIB lookups after a restart.
    pub no_lyrics: HashSet<String>,
    lyrics_cache_file: Option<PathBuf>,
    /// Current track's cover-art state, shown in the footer on every tab and in
    /// the full-size panes except Playlists (which has its own selection art).
    pub art: CoverArt,
    /// Cover for the playlist highlighted on the Playlists tab. Kept separate so
    /// browsing playlists never replaces the current song's artwork.
    pub playlist_art: CoverArt,
    /// Cover for the album highlighted on the Albums tab.
    pub album_art: CoverArt,
    /// Image for the artist highlighted on the Artists tab.
    pub artist_art: CoverArt,
    /// User-facing art toggle. Forced off when the terminal cannot show images.
    pub art_enabled: bool,
    /// Whether a Discord Rich Presence session could be started this run.
    pub discord_presence_available: bool,
    /// Current in-app Discord Rich Presence toggle state.
    pub discord_presence_enabled: bool,
    /// Terminal size used to choose the cover dimensions and rebuild its protocol.
    terminal_area: Rect,
    art_blocked_reason: Option<String>,
    picker: Picker,
    http_client: reqwest::Client,
    tx: Sender<Action>,
}

impl App {
    #[cfg(test)]
    pub fn new(tx: Sender<Action>, picker: Picker, art_blocked_reason: Option<String>) -> Self {
        Self::new_with_paths(tx, picker, art_blocked_reason, None)
    }

    /// Build the app without offline storage (used by tests).
    #[cfg(test)]
    pub fn new_with_paths(
        tx: Sender<Action>,
        picker: Picker,
        art_blocked_reason: Option<String>,
        lyrics_cache_file: Option<PathBuf>,
    ) -> Self {
        Self::new_with_options(
            tx,
            picker,
            art_blocked_reason,
            AppOptions {
                lyrics_cache_file,
                downloads: None,
                discord_presence_available: false,
                eq: None,
                config_file: None,
            },
        )
    }

    /// Build the app, restoring lyrics and the download index from disk.
    pub fn new_with_options(
        tx: Sender<Action>,
        picker: Picker,
        art_blocked_reason: Option<String>,
        options: AppOptions,
    ) -> Self {
        let mut list_state = ListState::default();
        list_state.select(Some(0));
        let art = match &art_blocked_reason {
            Some(reason) => CoverArt::disabled(reason.clone()),
            None => CoverArt::no_art(),
        };
        let playlist_art = match &art_blocked_reason {
            Some(reason) => CoverArt::disabled(reason.clone()),
            None => CoverArt::no_art(),
        };
        let album_art = match &art_blocked_reason {
            Some(reason) => CoverArt::disabled(reason.clone()),
            None => CoverArt::no_art(),
        };
        let artist_art = match &art_blocked_reason {
            Some(reason) => CoverArt::disabled(reason.clone()),
            None => CoverArt::no_art(),
        };
        let art_enabled = art_blocked_reason.is_none();
        let discord_presence_available = options.discord_presence_available;
        let eq = options.eq.unwrap_or_default();
        let config_file = options.config_file;
        let mut app = Self {
            running: true,
            tab: Tab::Search,
            show_help: false,
            show_eq: false,
            eq_cursor: 0,
            eq,
            config_file,
            search_query: String::new(),
            search_active: false,
            search_request_id: 0,
            list_state,
            tracks: Vec::new(),
            albums: Vec::new(),
            artists: Vec::new(),
            playlists: Vec::new(),
            current_playlist_id: None,
            current_album_id: None,
            current_artist_id: None,
            prompt: None,
            prompt_input: String::new(),
            playlist_picker: None,
            playlist_drafts: HashMap::new(),
            now_playing: None,
            status: "Ready — press / to search, ? for help".to_string(),
            loading: false,
            error: None,
            api_client: None,
            player: None,
            downloads: options.downloads.unwrap_or_else(DownloadStore::disabled),
            downloading: HashSet::new(),
            playlist_downloads: HashMap::new(),
            album_downloads: HashMap::new(),
            download_failures: Vec::new(),
            offline_items: Vec::new(),
            offline_queue: None,
            offline_track_index: 0,
            offline_player: None,
            playback_mode: PlaybackMode::Online,
            position_anchor: None,
            offline_end_handled: false,
            play_generation: 0,
            load_started: None,
            load_attempts: 0,
            active_play_request: None,
            needs_reload: false,
            lyrics: std::collections::HashMap::new(),
            no_lyrics: HashSet::new(),
            lyrics_cache_file: options.lyrics_cache_file,
            lyrics_loading: false,
            lyric_cursor: 0,
            lyrics_auto_scroll: true,
            translations: std::collections::HashMap::new(),
            translate_lyrics: false,
            translation_loading: false,
            preload_in_flight: Arc::new(StdMutex::new(HashSet::new())),
            shuffle: false,
            repeat: RepeatMode::Off,
            play_order: Vec::new(),
            controller_queue: Vec::new(),
            queue_cursor: 0,
            art,
            playlist_art,
            album_art,
            artist_art,
            art_enabled,
            discord_presence_available,
            discord_presence_enabled: discord_presence_available,
            terminal_area: Rect::new(0, 0, 100, 30),
            art_blocked_reason,
            picker,
            http_client: reqwest::Client::new(),
            tx,
        };
        app.load_lyrics_cache();
        app
    }

    /// Terminal size affects the cover protocol; update it and re-encode any
    /// ready image without refetching it.
    pub fn set_terminal_size(&mut self, width: u16, height: u16) {
        self.terminal_area = Rect::new(0, 0, width.max(1), height.max(1));
        self.refresh_cover_protocol();
    }

    fn art_size(&self) -> Size {
        art::cover_size(self.terminal_area)
    }

    fn refresh_cover_protocol(&mut self) {
        let size = self.art_size();
        let picker = &self.picker;
        self.art = Self::refresh_one_cover(
            std::mem::replace(&mut self.art, CoverArt::NoArt),
            size,
            picker,
        );
        self.playlist_art = Self::refresh_one_cover(
            std::mem::replace(&mut self.playlist_art, CoverArt::NoArt),
            size,
            picker,
        );
    }

    fn refresh_one_cover(previous: CoverArt, size: Size, picker: &Picker) -> CoverArt {
        if size.width == 0 || size.height == 0 {
            // Keep the decoded image so it can be encoded once the terminal is
            // large enough again, without refetching from Spotify. The footer
            // thumbnail is small enough to survive even a tiny terminal.
            return match previous {
                CoverArt::Ready {
                    url,
                    image,
                    thumbnail,
                    ..
                }
                | CoverArt::Deferred {
                    url,
                    image,
                    thumbnail,
                } => CoverArt::deferred(url, image, thumbnail),
                CoverArt::Failed { url, message } => CoverArt::failed(url, message),
                CoverArt::Disabled { reason } => CoverArt::disabled(reason),
                CoverArt::Loading { url } => CoverArt::loading(url),
                CoverArt::NoArt => CoverArt::NoArt,
            };
        }
        match previous {
            CoverArt::Ready {
                url,
                image,
                protocol,
                thumbnail,
            } if protocol.size() == size => CoverArt::ready(url, image, protocol, thumbnail),
            CoverArt::Ready { url, image, .. } | CoverArt::Deferred { url, image, .. } => {
                match art::build_protocols(picker, image.clone(), size) {
                    Ok((protocol, thumbnail)) => CoverArt::ready(url, image, protocol, thumbnail),
                    Err(err) => CoverArt::failed(url, format!("{err:#}")),
                }
            }
            CoverArt::Loading { url } => CoverArt::loading(url),
            CoverArt::Failed { url, message } => CoverArt::failed(url, message),
            CoverArt::Disabled { reason } => CoverArt::disabled(reason),
            CoverArt::NoArt => CoverArt::NoArt,
        }
    }

    fn load_lyrics_cache(&mut self) {
        let Some(path) = self.lyrics_cache_file.clone() else {
            return;
        };
        match crate::lyrics::load_cache(&path) {
            Ok(data) => {
                for (uri, cached) in data.lyrics {
                    match cached {
                        Some(lyrics) => {
                            self.lyrics.insert(uri, lyrics);
                        }
                        None => {
                            self.no_lyrics.insert(uri);
                        }
                    }
                }
                for (uri, lines) in data.translations {
                    self.translations.insert(uri, lines);
                }
            }
            Err(err) => tracing::warn!("Ignoring lyrics cache: {err:#}"),
        }
    }

    /// Update one track in the persistent cache. Updating in place avoids
    /// overwriting lyrics that the download pipeline saved concurrently.
    fn persist_lyrics_cache(&self, uri: &str, result: &Option<crate::lyrics::Lyrics>) {
        let Some(path) = &self.lyrics_cache_file else {
            return;
        };
        let translation = self.translations.get(uri).map(|lines| lines.as_slice());
        if let Err(err) = crate::lyrics::save_downloaded(path, uri, result.as_ref(), translation) {
            tracing::warn!("Could not save lyrics cache: {err:#}");
        }
    }

    /// Configuration for headless asset downloads (cover art, lyrics, and
    /// translations) used by both single-track and playlist downloads.
    fn download_assets(&self) -> offline::DownloadAssets {
        // A dedicated client with short timeouts keeps a stalled CDN or
        // translation endpoint from freezing playlist download progress.
        offline::DownloadAssets::new(self.lyrics_cache_file.clone())
    }

    /// Remove audio and cover when indexing a completed download fails.
    fn discard_download(store: &DownloadStore, cover: Option<&str>, audio: &Path) {
        let _ = std::fs::remove_file(audio);
        if let Some(cover) = cover {
            if let Some(name) = Path::new(cover).file_name() {
                let _ = std::fs::remove_file(store.dir().join(name));
            }
        }
    }

    /// Show the offline library. This also becomes the current track list, so
    /// Enter/j/k/n/p work exactly as they do for search results or playlists.
    pub fn load_downloaded_tracks(&mut self) {
        let tracks = self.downloads.tracks();
        let mut items: Vec<OfflineItem> = self
            .downloads
            .albums()
            .into_iter()
            .filter_map(|album| {
                let count = self.downloads.album_tracks(&album.id).len();
                (count > 0).then_some(OfflineItem::Album {
                    id: album.id,
                    name: album.name,
                    count,
                })
            })
            .collect();
        items.extend(
            self.downloads
                .playlists()
                .into_iter()
                .filter_map(|playlist| {
                    let count = self.downloads.playlist_tracks(&playlist.id).len();
                    (count > 0).then_some(OfflineItem::Playlist {
                        id: playlist.id,
                        name: playlist.name,
                        count,
                    })
                })
                .collect::<Vec<_>>(),
        );
        if !tracks.is_empty() {
            items.push(OfflineItem::AllTracks);
            items.extend(tracks.iter().map(|track| OfflineItem::Track {
                uri: track.uri.clone(),
            }));
        }
        self.offline_items = items;
        let albums = self
            .offline_items
            .iter()
            .filter(|item| matches!(item, OfflineItem::Album { .. }))
            .count();
        let playlists = self
            .offline_items
            .iter()
            .filter(|item| matches!(item, OfflineItem::Playlist { .. }))
            .count();
        self.tab = Tab::Downloads;
        self.current_playlist_id = None;
        self.offline_track_index = 0;
        if self
            .offline_queue
            .as_ref()
            .is_some_and(|queue| !matches!(queue, OfflineQueue::All) && tracks.is_empty())
        {
            self.offline_queue = None;
        }
        self.set_tracks(tracks.clone());
        self.sync_current_art();
        self.status = if tracks.is_empty() {
            "No downloads yet — select a track and press d".to_string()
        } else {
            format!(
                "Offline library — {} tracks, {} albums, {} playlists",
                tracks.len(),
                albums,
                playlists
            )
        };
    }

    fn show_downloads(&mut self) {
        self.load_downloaded_tracks();
    }

    /// Load the selected album's tracks into the Search view. Keeping the
    /// album ID lets `d` download it without a second lookup.
    fn open_selected_album(&mut self) {
        let Some(album) = self
            .list_state
            .selected()
            .and_then(|index| self.albums.get(index))
            .cloned()
        else {
            self.status = "Select an album to open".to_string();
            return;
        };
        self.current_album_id = Some(album.id.clone());
        self.loading = true;
        self.status = format!("Loading album '{}'...", album.name);
        self.load_album_details(album.id);
    }

    /// Replace the album list with the selected artist's discography.
    fn open_selected_artist(&mut self) {
        let Some(artist) = self
            .list_state
            .selected()
            .and_then(|index| self.artists.get(index))
            .cloned()
        else {
            self.status = "Select an artist to view".to_string();
            return;
        };
        self.current_artist_id = Some(artist.id.clone());
        self.loading = true;
        self.status = format!("Loading albums by {}...", artist.name);
        self.load_artist_details(artist.id);
    }

    /// Launch in offline mode: only downloaded tracks are available.
    pub fn set_offline_mode(&mut self) {
        self.playback_mode = PlaybackMode::Offline;
        self.offline_queue = None;
        self.load_downloaded_tracks();
        self.status = if self.downloads.is_empty() {
            "Offline mode — no downloads found".to_string()
        } else {
            format!("Offline mode — {} tracks available", self.downloads.len())
        };
    }

    /// Launch in controller mode: no local audio backend, all playback commands
    /// go to the active Spotify device through the Web API. Playlists are still
    /// loaded so the user can browse and start any track on that device.
    pub fn set_controller_mode(&mut self) {
        self.playback_mode = PlaybackMode::Controller;
        self.offline_queue = None;
        self.position_anchor = None;
        self.load_started = None;
        self.needs_reload = false;
        self.status = "Controller mode — waiting for active Spotify device...".to_string();
        self.refresh_controller_queue();
        self.load_playlists();
    }

    /// Fetch the active Spotify device's queue so the Queue tab reflects what
    /// the official client is actually playing, not just local search results.
    pub fn refresh_controller_queue(&self) {
        if self.playback_mode != PlaybackMode::Controller {
            return;
        }
        let Some(client) = self.api_client.clone() else {
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = crate::api::controller_queue(&client)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::ControllerQueue { result }).await;
        });
    }

    /// Dispatch a playback command to the active Spotify device in controller
    /// mode. Failures arrive asynchronously as `Action::ControllerCommandFinished`.
    fn send_controller_command(&self, command: crate::api::ControllerCommand) {
        if self.playback_mode != PlaybackMode::Controller {
            return;
        }
        let Some(client) = self.api_client.clone() else {
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = crate::api::controller_command(&client, &command)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::ControllerCommandFinished { result }).await;
        });
    }

    /// Mirror a playback-state poll from the active Spotify device into the UI.
    fn apply_controller_state(&mut self, state: crate::api::ControllerPlayback) {
        let previous_uri = self.now_playing.as_ref().map(|np| np.track.uri.clone());
        let volume = state
            .volume
            .unwrap_or_else(|| self.now_playing.as_ref().map_or(60, |np| np.volume));
        let track = match state.track {
            Some(track) => track,
            None => {
                self.now_playing = None;
                self.position_anchor = None;
                self.status = if state.is_playing {
                    "Controller — active device is playing an unsupported item".to_string()
                } else {
                    "Controller — no active Spotify session".to_string()
                };
                return;
            }
        };
        self.now_playing = Some(NowPlaying {
            track: track.clone(),
            position: state.progress,
            playing: state.is_playing,
            volume,
        });
        self.position_anchor = None;
        self.shuffle = state.shuffle;
        self.repeat = state.repeat;
        self.status = format!(
            "{} on {}",
            if state.is_playing {
                "Playing"
            } else {
                "Paused"
            },
            state.device_name
        );
        if previous_uri.as_deref() != Some(track.uri.as_str()) {
            self.lyrics_auto_scroll = true;
            self.lyric_cursor = 0;
            self.queue_cursor = self.play_position();
            self.load_cover_art(&track);
            self.fetch_lyrics(&track);
            self.preload_queue_translations();
            self.refresh_controller_queue();
        }
        self.sync_lyric_cursor();
    }

    fn play_downloaded_track(&mut self) {
        let Some(index) = self.list_state.selected() else {
            self.status = "Select an offline playlist, all tracks, or a track".to_string();
            return;
        };
        let Some(item) = self.offline_items.get(index).cloned() else {
            self.status = "Select an offline playlist, all tracks, or a track".to_string();
            return;
        };
        match item {
            OfflineItem::Album { id, name, .. } => {
                let tracks = self.downloads.album_tracks(&id);
                if tracks.is_empty() {
                    self.status = format!("Offline album '{name}' has no saved tracks");
                    return;
                }
                let count = tracks.len();
                self.set_tracks(tracks);
                self.offline_queue = Some(OfflineQueue::Album {
                    id,
                    name: name.clone(),
                });
                self.offline_track_index = 0;
                self.list_state.select(Some(index));
                self.status = format!("Playing offline album '{name}' — {count} tracks");
                self.select_current();
                self.status = format!("Playing offline album '{name}' — {count} tracks");
            }
            OfflineItem::Playlist { id, name, .. } => {
                let tracks = self.downloads.playlist_tracks(&id);
                if tracks.is_empty() {
                    self.status = format!("Offline playlist '{name}' has no saved tracks");
                    return;
                }
                let count = tracks.len();
                self.set_tracks(tracks);
                self.offline_queue = Some(OfflineQueue::Playlist {
                    id,
                    name: name.clone(),
                });
                self.offline_track_index = 0;
                self.list_state.select(Some(index));
                self.status = format!("Playing offline playlist '{name}' — {count} tracks");
                self.select_current();
                self.status = format!("Playing offline playlist '{name}' — {count} tracks");
            }
            OfflineItem::AllTracks => {
                let tracks = self.downloads.tracks();
                if tracks.is_empty() {
                    self.status = "No downloaded tracks to play".to_string();
                    return;
                }
                let count = tracks.len();
                self.set_tracks(tracks);
                self.offline_queue = Some(OfflineQueue::All);
                self.offline_track_index = 0;
                self.list_state.select(Some(index));
                self.status = format!("Playing all {count} downloaded tracks");
                self.select_current();
                self.status = format!("Playing all {count} downloaded tracks");
            }
            OfflineItem::Track { uri } => {
                if self.offline_queue.is_none() {
                    self.offline_queue = Some(OfflineQueue::All);
                }
                let Some(track_index) = self.tracks.iter().position(|track| track.uri == uri)
                else {
                    self.status = "That track is no longer in the offline library".to_string();
                    return;
                };
                self.offline_track_index = track_index;
                self.select_current();
            }
        }
    }

    /// Keep the Downloads list selection on the row representing `uri` while
    /// still tracking the track inside the playback queue separately.
    fn select_downloads_row_for_uri(&mut self, uri: &str) {
        if let Some(row) = self.offline_items.iter().position(
            |item| matches!(item, OfflineItem::Track { uri: item_uri } if item_uri == uri),
        ) {
            self.list_state.select(Some(row));
        }
    }

    fn download_selected(&mut self) {
        // On collection tabs the selected row is an album/playlist, so `d`
        // saves all of its tracks instead of the last track list shown in Search.
        if self.tab == Tab::Albums {
            self.download_selected_album();
            return;
        }
        if self.tab == Tab::Playlists {
            self.download_selected_playlist();
            return;
        }
        let Some(track) = self
            .list_state
            .selected()
            .and_then(|index| self.tracks.get(index))
            .cloned()
        else {
            self.status = "Select a track to download".to_string();
            return;
        };
        if self.downloads.contains(&track.uri) {
            self.status = format!("'{}' is already downloaded", track.title);
            return;
        }
        if !self.downloading.insert(track.uri.clone()) {
            self.status = format!("Already downloading '{}'", track.title);
            return;
        }
        let Some(player) = self.player.clone() else {
            self.downloading.remove(&track.uri);
            self.status = "Sign in with local playback enabled to download tracks".to_string();
            return;
        };
        let tx = self.tx.clone();
        let dir = self.downloads.dir().to_path_buf();
        let assets = self.download_assets();
        let download_uri = track.uri.clone();
        let title = track.title.clone();
        self.status = format!("Downloading '{title}'...");
        tokio::spawn(async move {
            // Report audio progress first; optional assets run in their own task.
            let session = player.session().await;
            let result = offline::download_track(&session, &track, &dir)
                .await
                .map_err(|err| format!("{err:#}"));
            let saved = result.is_ok();
            let asset_uri = download_uri.clone();
            let _ = tx
                .send(Action::DownloadFinished {
                    uri: download_uri,
                    result,
                })
                .await;
            if saved {
                let asset_tx = tx.clone();
                let asset_dir = dir.clone();
                let asset_track = track.clone();
                tokio::spawn(async move {
                    let cover_file =
                        offline::download_assets_for(&asset_track, &asset_dir, &assets).await;
                    let _ = asset_tx
                        .send(Action::DownloadAssetsFinished {
                            uri: asset_uri,
                            cover_file,
                        })
                        .await;
                });
            }
        });
    }

    /// Download every track of the selected playlist. Tracks that are already
    /// stored or in flight are skipped; results reuse `DownloadFinished` so the
    /// normal index and error handling still applies.
    fn download_selected_playlist(&mut self) {
        let Some(playlist) = self
            .list_state
            .selected()
            .and_then(|index| self.playlists.get(index))
            .cloned()
        else {
            self.status = "Select a playlist to download".to_string();
            return;
        };
        if self.playlist_downloads.contains_key(&playlist.id) {
            self.status = format!("Already downloading '{}'", playlist.name);
            return;
        }
        let Some(client) = self.api_client.clone() else {
            self.status = "Sign in to download playlists".to_string();
            return;
        };
        let Some(player) = self.player.clone() else {
            self.status = "Sign in with local playback enabled to download tracks".to_string();
            return;
        };

        let id = playlist.id.clone();
        let name = playlist.name.clone();
        let mut skip: HashSet<String> = self.downloading.clone();
        skip.extend(self.downloads.tracks().into_iter().map(|track| track.uri));
        self.playlist_downloads.insert(
            id.clone(),
            PlaylistDownload {
                name: name.clone(),
                ..PlaylistDownload::default()
            },
        );
        self.status = format!("Fetching '{}' for offline download...", name);

        let tx = self.tx.clone();
        let dir = self.downloads.dir().to_path_buf();
        let assets = self.download_assets();
        tokio::spawn(async move {
            let tracks = match crate::api::playlist_details(&client, &id).await {
                Ok((_, tracks)) => tracks,
                Err(err) => {
                    let message = format!("Could not download playlist '{name}': {err:#}");
                    let _ = tx
                        .send(Action::PlaylistDownloadFinished {
                            id,
                            name,
                            total: 0,
                            failed: 0,
                            members: Vec::new(),
                            error: Some(message),
                        })
                        .await;
                    return;
                }
            };

            let mut seen = HashSet::new();
            let mut members = Vec::new();
            let mut pending = Vec::new();
            for track in tracks {
                if !seen.insert(track.uri.clone()) {
                    continue;
                }
                members.push(track.uri.clone());
                if !skip.contains(&track.uri) {
                    pending.push(track);
                }
            }
            let total = pending.len();
            let uris: Vec<String> = pending.iter().map(|track| track.uri.clone()).collect();
            let _ = tx
                .send(Action::PlaylistDownloadStarted {
                    id: id.clone(),
                    name: name.clone(),
                    total,
                    uris,
                    members: members.clone(),
                })
                .await;

            let mut failed = 0;
            for (index, track) in pending.into_iter().enumerate() {
                // Give Spotify's audio-key service room between tracks. The
                // download itself also retries key requests with backoff.
                if index > 0 {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                let session = player.session().await;
                let result = offline::download_track(&session, &track, &dir)
                    .await
                    .map_err(|err| format!("{err:#}"));
                if result.is_err() {
                    failed += 1;
                }
                let saved = result.is_ok();
                let asset_uri = track.uri.clone();
                let _ = tx
                    .send(Action::DownloadFinished {
                        uri: asset_uri.clone(),
                        result,
                    })
                    .await;
                if saved {
                    let asset_tx = tx.clone();
                    let asset_dir = dir.clone();
                    let asset_track = track.clone();
                    let asset_assets = assets.clone();
                    tokio::spawn(async move {
                        let cover_file =
                            offline::download_assets_for(&asset_track, &asset_dir, &asset_assets)
                                .await;
                        let _ = asset_tx
                            .send(Action::DownloadAssetsFinished {
                                uri: asset_uri,
                                cover_file,
                            })
                            .await;
                    });
                }
            }
            let _ = tx
                .send(Action::PlaylistDownloadFinished {
                    id,
                    name,
                    total,
                    failed,
                    members,
                    error: None,
                })
                .await;
        });
    }

    /// Download every track of the selected album. The flow mirrors playlist
    /// downloads: per-track `DownloadFinished` actions update the shared index,
    /// while a final action persists the album as an offline queue.
    fn download_selected_album(&mut self) {
        let Some(album) = self
            .list_state
            .selected()
            .and_then(|index| self.albums.get(index))
            .cloned()
        else {
            self.status = "Select an album to download".to_string();
            return;
        };
        if self.album_downloads.contains_key(&album.id) {
            self.status = format!("Already downloading '{}'", album.name);
            return;
        }
        let Some(client) = self.api_client.clone() else {
            self.status = "Sign in to download albums".to_string();
            return;
        };
        let Some(player) = self.player.clone() else {
            self.status = "Sign in with local playback enabled to download tracks".to_string();
            return;
        };

        let id = album.id.clone();
        let name = album.name.clone();
        let artist = album.artist.clone();
        let mut skip: HashSet<String> = self.downloading.clone();
        skip.extend(self.downloads.tracks().into_iter().map(|track| track.uri));
        self.album_downloads.insert(
            id.clone(),
            PlaylistDownload {
                name: name.clone(),
                ..PlaylistDownload::default()
            },
        );
        self.status = format!("Fetching album '{name}' for offline download...");
        let cached_tracks =
            if self.current_album_id.as_deref() == Some(id.as_str()) && !self.tracks.is_empty() {
                Some(self.tracks.clone())
            } else {
                None
            };

        let tx = self.tx.clone();
        let dir = self.downloads.dir().to_path_buf();
        let assets = self.download_assets();
        tokio::spawn(async move {
            let tracks = match cached_tracks {
                Some(tracks) => Ok(tracks),
                None => crate::api::album_details(&client, &id)
                    .await
                    .map(|(_, tracks)| tracks),
            };
            let tracks = match tracks {
                Ok(tracks) => tracks,
                Err(err) => {
                    let message = format!("Could not download album '{name}': {err:#}");
                    let _ = tx
                        .send(Action::AlbumDownloadFinished {
                            id,
                            name,
                            artist,
                            total: 0,
                            failed: 0,
                            members: Vec::new(),
                            error: Some(message),
                        })
                        .await;
                    return;
                }
            };

            let mut seen = HashSet::new();
            let mut members = Vec::new();
            let mut pending = Vec::new();
            for track in tracks {
                if !seen.insert(track.uri.clone()) {
                    continue;
                }
                members.push(track.uri.clone());
                if !skip.contains(&track.uri) {
                    pending.push(track);
                }
            }
            let total = pending.len();
            let uris: Vec<String> = pending.iter().map(|track| track.uri.clone()).collect();
            let _ = tx
                .send(Action::AlbumDownloadStarted {
                    id: id.clone(),
                    name: name.clone(),
                    total,
                    uris,
                    members: members.clone(),
                })
                .await;

            let mut failed = 0;
            for (index, track) in pending.into_iter().enumerate() {
                if index > 0 {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                let session = player.session().await;
                let result = offline::download_track(&session, &track, &dir)
                    .await
                    .map_err(|err| format!("{err:#}"));
                if result.is_err() {
                    failed += 1;
                }
                let saved = result.is_ok();
                let asset_uri = track.uri.clone();
                let _ = tx
                    .send(Action::DownloadFinished {
                        uri: asset_uri.clone(),
                        result,
                    })
                    .await;
                if saved {
                    let asset_tx = tx.clone();
                    let asset_dir = dir.clone();
                    let asset_track = track.clone();
                    let asset_assets = assets.clone();
                    tokio::spawn(async move {
                        let cover_file =
                            offline::download_assets_for(&asset_track, &asset_dir, &asset_assets)
                                .await;
                        let _ = asset_tx
                            .send(Action::DownloadAssetsFinished {
                                uri: asset_uri,
                                cover_file,
                            })
                            .await;
                    });
                }
            }
            let _ = tx
                .send(Action::AlbumDownloadFinished {
                    id,
                    name,
                    artist,
                    total,
                    failed,
                    members,
                    error: None,
                })
                .await;
        });
    }

    fn delete_selected_download(&mut self) {
        let selected = self
            .list_state
            .selected()
            .and_then(|index| self.offline_items.get(index))
            .cloned();
        match selected {
            Some(OfflineItem::Album { id, name, .. }) => {
                if let Err(err) = self.downloads.remove_album(&id) {
                    self.set_error(format!("Could not remove offline album: {err:#}"));
                    return;
                }
                if self.offline_queue.as_ref().is_some_and(|queue| {
                    matches!(queue, OfflineQueue::Album { id: queue_id, .. } if queue_id == &id)
                }) {
                    self.offline_queue = None;
                }
                self.load_downloaded_tracks();
                self.status = format!("Forgot offline album '{name}' — audio files kept");
                return;
            }
            Some(OfflineItem::Playlist { id, name, .. }) => {
                if let Err(err) = self.downloads.remove_playlist(&id) {
                    self.set_error(format!("Could not remove offline playlist: {err:#}"));
                    return;
                }
                if self.offline_queue.as_ref().is_some_and(|queue| {
                    matches!(queue, OfflineQueue::Playlist { id: queue_id, .. } if queue_id == &id)
                }) {
                    self.offline_queue = None;
                }
                self.load_downloaded_tracks();
                self.status = format!("Forgot offline playlist '{name}' — audio files kept");
                return;
            }
            Some(OfflineItem::AllTracks) => {
                self.status = "Select a track row to delete its offline copy".to_string();
                return;
            }
            Some(OfflineItem::Track { uri }) => {
                let Some(track) = self
                    .downloads
                    .get(&uri)
                    .map(|entry| entry.track.clone())
                    .or_else(|| self.tracks.iter().find(|track| track.uri == uri).cloned())
                else {
                    return;
                };
                self.delete_downloaded_track(track);
            }
            None => {
                self.status = "Select a track row to delete its offline copy".to_string();
            }
        }
    }

    fn delete_downloaded_track(&mut self, track: crate::ui::Track) {
        let current_is_offline = self.playback_mode == PlaybackMode::Offline
            && self
                .now_playing
                .as_ref()
                .is_some_and(|np| np.track.uri == track.uri);
        if let Err(err) = self.downloads.remove(&track.uri) {
            self.set_error(format!("Could not delete download: {err:#}"));
            return;
        }

        let mut status = format!("Removed offline copy of '{}'", track.title);
        // Deleting the file behind a playing rodio source is safe on Unix but
        // repeat/seek would then fail. Stop it and resume the stream when the
        // user is still signed in; otherwise leave the track paused.
        if current_is_offline {
            if let Some(player) = &self.offline_player {
                player.stop();
            }
            if self.player.is_some() {
                if let Err(err) = self.play_track(&track, Duration::ZERO) {
                    status.push_str(" (could not resume streaming)");
                    tracing::warn!("Could not resume streaming after delete: {err:#}");
                    if let Some(np) = &mut self.now_playing {
                        np.playing = false;
                        np.position = Duration::ZERO;
                    }
                }
            } else {
                self.offline_player = None;
                if let Some(np) = &mut self.now_playing {
                    np.playing = false;
                    np.position = Duration::ZERO;
                }
            }
        }
        self.load_downloaded_tracks();
        self.status = status;
    }

    /// Populate demo data so the UI shell can be developed/tested without
    /// Spotify credentials. Real data replaces this in M2.
    pub fn load_demo(&mut self) {
        self.tracks = vec![
            Track {
                title: "Bohemian Rhapsody".into(),
                artist: "Queen".into(),
                album: "A Night at the Opera".into(),
                duration: Duration::from_secs(354),
                uri: "spotify:track:demo1".into(),
                art_url: None,
                added_by: Some("Demo User".into()),
            },
            Track {
                title: "Stairway to Heaven".into(),
                artist: "Led Zeppelin".into(),
                album: "Led Zeppelin IV".into(),
                duration: Duration::from_secs(482),
                uri: "spotify:track:demo2".into(),
                art_url: None,
                added_by: Some("Demo User".into()),
            },
            Track {
                title: "Imagine".into(),
                artist: "John Lennon".into(),
                album: "Imagine".into(),
                duration: Duration::from_secs(183),
                uri: "spotify:track:demo3".into(),
                art_url: None,
                added_by: Some("Alice".into()),
            },
            Track {
                title: "Hotel California".into(),
                artist: "Eagles".into(),
                album: "Hotel California".into(),
                duration: Duration::from_secs(391),
                uri: "spotify:track:demo4".into(),
                art_url: None,
                added_by: Some("Bob".into()),
            },
            Track {
                title: "Sweet Child O' Mine".into(),
                artist: "Guns N' Roses".into(),
                album: "Appetite for Destruction".into(),
                duration: Duration::from_secs(356),
                uri: "spotify:track:demo5".into(),
                art_url: None,
                added_by: None,
            },
        ];
        self.build_play_order();
        self.now_playing = Some(NowPlaying {
            track: self.tracks[0].clone(),
            position: Duration::from_secs(42),
            playing: false,
            volume: 60,
        });
        self.sync_current_art();
        self.status = "Demo mode — press ? for help".to_string();
    }

    /// Snapshot of everything the desktop needs to show in its media player.
    /// Start (or restart) extrapolating from an audio-reported position.
    fn anchor_position(&mut self, position: Duration, at: Instant) {
        self.position_anchor = Some(PositionAnchor { at, position });
    }

    /// Find the in-flight collection containing `uri`. The bool is true for
    /// albums, so progress messages can use the right noun. Only the ID is
    /// returned so callers can freely access the download store afterwards.
    fn collection_progress_id(&self, uri: &str) -> Option<(String, bool)> {
        if let Some((id, _)) = self
            .playlist_downloads
            .iter()
            .find(|(_, progress)| progress.uris.contains(uri))
        {
            return Some((id.clone(), false));
        }
        self.album_downloads
            .iter()
            .find(|(_, progress)| progress.uris.contains(uri))
            .map(|(id, _)| (id.clone(), true))
    }

    fn collection_progress_mut(
        &mut self,
        id: &str,
        is_album: bool,
    ) -> Option<&mut PlaylistDownload> {
        if is_album {
            self.album_downloads.get_mut(id)
        } else {
            self.playlist_downloads.get_mut(id)
        }
    }

    /// Position at `at` derived from the last authoritative player event.
    fn anchored_position(&self, at: Instant) -> Option<Duration> {
        self.position_anchor.map(|anchor| {
            anchor
                .position
                .saturating_add(at.saturating_duration_since(anchor.at))
        })
    }

    /// librespot events can arrive after the user already skipped tracks. The
    /// play request ID distinguishes two loads of the same URI (repeat-one).
    ///
    /// IDs are generated monotonically, and librespot assigns a fresh one to
    /// every load — including the worker's own transparent retries and
    /// reconnects. A newer ID therefore supersedes the tracked one; rejecting
    /// it would ignore the very `Playing` event that ends the load watchdog and
    /// leaves playback stuck in a retry loop. Only events from an older request
    /// are stale.
    fn player_event_matches(&self, track_uri: &Option<String>, play_request_id: u64) -> bool {
        if self
            .active_play_request
            .is_some_and(|active| play_request_id < active)
        {
            return false;
        }
        match track_uri {
            None => true,
            Some(uri) => self
                .now_playing
                .as_ref()
                .is_some_and(|np| np.track.uri == *uri),
        }
    }

    /// Start an online load. The fast path loads immediately for low latency.
    /// Retries/fallbacks use key preflight to avoid librespot's encrypted-bytes
    /// decode stall on transient key failures.
    fn start_online_load(&mut self, uri: &str, position: Duration) {
        self.start_online_load_inner(uri, position, false);
    }

    fn start_online_load_with_preflight(&mut self, uri: &str, position: Duration) {
        self.start_online_load_inner(uri, position, true);
    }

    fn start_online_load_inner(&mut self, uri: &str, position: Duration, preflight: bool) {
        let Some(player) = self.player.clone() else {
            return;
        };
        self.play_generation = self.play_generation.wrapping_add(1);
        let generation = self.play_generation;
        self.needs_reload = false;
        // The fast path issues its load below, so the watchdog starts now. The
        // preflight path only arms it once the load command is actually sent in
        // `StartOnlinePlayback`, otherwise a slow key check trips the watchdog
        // while no load is even in flight.
        self.load_started = if preflight {
            None
        } else {
            Some(Instant::now())
        };
        let uri = uri.to_string();
        let position_ms = position.as_millis().min(u128::from(u32::MAX)) as u32;

        if !preflight {
            // Fast path: issue load immediately. Worker reconnect/retry handles
            // transient session issues; watchdog/failure path falls back to preflight.
            let start_playing = self.now_playing.as_ref().is_some_and(|np| np.playing);
            let result = if start_playing {
                player.play_uri_at(&uri, position_ms)
            } else {
                player.play_uri_at_paused(&uri, position_ms)
            };
            match result {
                Ok(()) => {
                    self.status = "Loading audio…".to_string();
                }
                Err(err) => {
                    self.playback_failed(format!("Could not start playback: {err:#}"), false);
                }
            }
            return;
        }

        self.status = "Preparing audio…".to_string();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let session = player.session().await;
            let action = match crate::player::preflight_audio_key(&session, &uri).await {
                Ok(()) => Action::StartOnlinePlayback {
                    generation,
                    uri,
                    position_ms,
                },
                Err(err) => Action::OnlinePlaybackFailed {
                    generation,
                    uri,
                    message: format!("{err:#}"),
                },
            };
            let _ = tx.send(action).await;
        });
    }

    /// Repair the optimistic "playing" state after a failed or stuck load and
    /// retry once. Without this, librespot sits in `Loading` with a terminated
    /// loader while the UI keeps showing a playing track forever.
    fn playback_failed(&mut self, message: String, retry: bool) {
        let now = Instant::now();
        // Retry from where playback actually was, not from the start. If the
        // load never produced audio the anchor is absent and the track's own
        // position (the requested start point) is used instead.
        let resume_position = self.now_playing.as_ref().map_or(Duration::ZERO, |np| {
            self.anchored_position(now).unwrap_or(np.position)
        });
        // Remember whether the user wanted sound. A watchdog failure happens
        // mid-playback, so a retry must keep playing; a failure after the user
        // paused must stay paused.
        let intended_playing = self.now_playing.as_ref().is_some_and(|np| np.playing);
        self.load_started = None;
        self.position_anchor = None;
        if let Some(np) = &mut self.now_playing {
            np.playing = false;
            np.position = resume_position;
        }
        if let Some(player) = &self.player {
            player.stop();
        }
        if retry && self.load_attempts < MAX_LOAD_ATTEMPTS {
            self.load_attempts += 1;
            if let Some(np) = &mut self.now_playing {
                let uri = np.track.uri.clone();
                np.playing = intended_playing;
                // Use preflight on retries to avoid the known encrypted-audio stall.
                self.start_online_load_with_preflight(&uri, resume_position);
            }
            self.status = format!(
                "{message} — retrying ({}/{MAX_LOAD_ATTEMPTS})",
                self.load_attempts
            );
        } else {
            self.needs_reload = true;
            self.set_error(message);
        }
    }

    pub fn mpris_state(&self) -> crate::mpris::MprisState {
        let now_playing = self.now_playing.as_ref();
        crate::mpris::MprisState {
            track: now_playing.map(|np| crate::mpris::MprisTrack {
                uri: np.track.uri.clone(),
                title: np.track.title.clone(),
                artist: np.track.artist.clone(),
                album: np.track.album.clone(),
                art_url: np.track.art_url.clone(),
                duration: np.track.duration,
            }),
            position: now_playing.map_or(Duration::ZERO, |np| np.position),
            playing: now_playing.is_some_and(|np| np.playing),
            volume: now_playing.map_or(1.0, |np| f64::from(np.volume) / 100.0),
            shuffle: self.shuffle,
            repeat: self.repeat,
        }
    }

    pub fn handle_action(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Tick => {
                let now = Instant::now();
                let online_position = if self.playback_mode == PlaybackMode::Online
                    && self.now_playing.as_ref().is_some_and(|np| np.playing)
                {
                    self.anchored_position(now)
                } else {
                    None
                };
                let mut ended = false;
                if let Some(np) = &mut self.now_playing {
                    if np.playing {
                        if self.playback_mode == PlaybackMode::Online {
                            // With no audio anchor yet (librespot still loading),
                            // hold the position instead of inventing progress.
                            if let Some(position) = online_position {
                                np.position = position;
                            }
                            if let Some(track) = self.tracks.iter().find(|t| t.uri == np.track.uri)
                            {
                                ended = np.position >= track.duration;
                            }
                        } else if self.playback_mode == PlaybackMode::Offline {
                            if let Some(player) = &self.offline_player {
                                np.position = player.position();
                                ended = player.is_finished();
                            }
                        }
                    }
                }
                if ended && !self.offline_end_handled {
                    self.handle_track_end();
                }
                // A librespot load that never yields audio leaves the player in
                // `Loading` with no further events. Don't leave the UI stuck in
                // a fake playing state until the user finds the right key.
                if self.playback_mode == PlaybackMode::Online
                    && !self.needs_reload
                    && self.now_playing.as_ref().is_some_and(|np| np.playing)
                    && self
                        .load_started
                        .is_some_and(|start| now.saturating_duration_since(start) > LOAD_WATCHDOG)
                {
                    self.playback_failed(
                        "Audio did not start — network may be too slow".to_string(),
                        true,
                    );
                }
                self.sync_lyric_cursor();
            }
            Action::Resize(width, height) => self.set_terminal_size(width, height),
            Action::Key(key) => self.handle_key(key)?,
            Action::Loading(message) => {
                self.loading = true;
                self.status = message;
            }
            Action::SearchResults { request_id, result } => {
                if request_id != self.search_request_id {
                    return Ok(());
                }
                self.loading = false;
                match result {
                    Ok(tracks) => {
                        self.current_playlist_id = None;
                        self.set_tracks(tracks);
                        self.status = format!("Found {} tracks", self.tracks.len());
                    }
                    Err(err) => self.set_error(err),
                }
            }
            Action::AlbumSearchResults { request_id, result } => {
                if request_id != self.search_request_id {
                    return Ok(());
                }
                self.loading = false;
                match result {
                    Ok(albums) => {
                        self.albums = albums;
                        self.list_state.select(if self.albums.is_empty() {
                            None
                        } else {
                            Some(0)
                        });
                        self.status = format!("Found {} albums", self.albums.len());
                        self.load_selected_album_cover();
                    }
                    Err(err) => self.set_error(err),
                }
            }
            Action::ArtistSearchResults { request_id, result } => {
                if request_id != self.search_request_id {
                    return Ok(());
                }
                self.loading = false;
                match result {
                    Ok(artists) => {
                        self.artists = artists;
                        self.list_state.select(if self.artists.is_empty() {
                            None
                        } else {
                            Some(0)
                        });
                        self.status = format!("Found {} artists", self.artists.len());
                        self.load_selected_artist_image();
                    }
                    Err(err) => self.set_error(err),
                }
            }
            Action::AlbumDetailsLoaded(result) => {
                self.loading = false;
                match result {
                    Ok((album, tracks)) => {
                        self.current_album_id = Some(album.id);
                        self.current_playlist_id = None;
                        self.tab = Tab::Search;
                        self.set_tracks(tracks);
                        self.status =
                            format!("Loaded {} tracks from '{}'", self.tracks.len(), album.name);
                        self.sync_current_art();
                    }
                    Err(err) => self.set_error(err),
                }
            }
            Action::ArtistDetailsLoaded(result) => {
                self.loading = false;
                match result {
                    Ok((artist, albums)) => {
                        self.current_artist_id = Some(artist.id);
                        self.albums = albums;
                        self.tab = Tab::Albums;
                        self.list_state.select(if self.albums.is_empty() {
                            None
                        } else {
                            Some(0)
                        });
                        self.status = format!("{} albums by {}", self.albums.len(), artist.name);
                        self.load_selected_album_cover();
                    }
                    Err(err) => self.set_error(err),
                }
            }
            Action::PlaylistsPageLoaded { offset, result } => {
                match result {
                    Ok((mut playlists, total)) => {
                        for playlist in &mut playlists {
                            if let Some(draft) = self.playlist_drafts.get(&playlist.id) {
                                playlist.name = draft.name.clone();
                                playlist.track_count = Some(draft.tracks.len() as u32);
                            }
                        }
                        if offset == 0 {
                            self.playlists = playlists;
                        } else {
                            // Avoid duplicates if a reload races.
                            let existing: std::collections::HashSet<String> =
                                self.playlists.iter().map(|p| p.id.clone()).collect();
                            self.playlists.extend(
                                playlists.into_iter().filter(|p| !existing.contains(&p.id)),
                            );
                        }
                        let loaded = self.playlists.len() as u32;
                        if loaded < total {
                            self.loading = true;
                            self.status = format!("Loading playlists... {loaded}/{total}");
                            self.load_playlists_page(loaded);
                        } else {
                            self.loading = false;
                            self.status = format!("Loaded {} playlists", self.playlists.len());
                        }
                        self.load_selected_playlist_cover();
                    }
                    Err(err) => {
                        // Keep partial playlists if first page already loaded.
                        if self.playlists.is_empty() {
                            self.loading = false;
                            self.set_error(err);
                        } else {
                            self.loading = false;
                            self.status = format!(
                                "Loaded {} playlists (some pages failed: {err})",
                                self.playlists.len()
                            );
                        }
                    }
                }
            }
            Action::PlaylistDetailsLoaded(result) => {
                self.loading = false;
                match result {
                    Ok((mut playlist, server_tracks)) => {
                        let id = playlist.id.clone();
                        // Reopening a playlist with staged edits restores the
                        // local draft instead of silently losing the changes.
                        let tracks = if let Some(draft) = self.playlist_drafts.get(&id) {
                            playlist.name = draft.name.clone();
                            playlist.track_count = Some(draft.tracks.len() as u32);
                            draft.tracks.clone()
                        } else {
                            server_tracks
                        };
                        self.current_playlist_id = Some(id.clone());
                        if let Some(existing) = self.playlists.iter_mut().find(|item| item.id == id)
                        {
                            *existing = playlist;
                        } else {
                            self.playlists.push(playlist);
                        }
                        self.set_tracks(tracks);
                        self.tab = Tab::Search;
                        let dirty = self
                            .playlist_drafts
                            .get(&id)
                            .is_some_and(PlaylistDraft::is_dirty);
                        self.status = if dirty {
                            format!(
                                "Restored {} unsaved playlist edits — S save / D discard",
                                self.tracks.len()
                            )
                        } else {
                            format!("Loaded {} playlist tracks", self.tracks.len())
                        };
                    }
                    Err(err) => self.set_error(err),
                }
            }
            Action::PlaylistCreated(result) => {
                self.loading = false;
                match result {
                    Ok(playlist) => {
                        let name = playlist.name.clone();
                        self.playlists.push(playlist);
                        self.status = format!("Created playlist '{name}'");
                    }
                    Err(err) => self.set_error(err),
                }
            }
            Action::PlaylistRenamed { id, result } => {
                self.loading = false;
                match result {
                    Ok(name) => {
                        if let Some(playlist) = self.playlists.iter_mut().find(|p| p.id == id) {
                            playlist.name = name.clone();
                        }
                        self.status = format!("Renamed playlist to '{name}'");
                    }
                    Err(err) => self.set_error(err),
                }
            }
            Action::PlaylistEdited {
                message,
                result,
                reload_playlists,
                reload_playlist,
            } => {
                self.loading = false;
                match result {
                    Ok(()) => {
                        self.status = message;
                        if reload_playlists {
                            self.load_playlists();
                        } else if reload_playlist.as_deref() == self.current_playlist_id.as_deref()
                            && self.current_playlist_id.is_some()
                        {
                            self.load_playlist_tracks(reload_playlist.unwrap());
                        }
                    }
                    Err(err) => self.set_error(err),
                }
            }
            Action::PlaylistSaved { id, name, result } => {
                self.loading = false;
                match result {
                    Ok(()) => {
                        self.playlist_drafts.remove(&id);
                        if let Some(playlist) = self.playlists.iter_mut().find(|p| p.id == id) {
                            playlist.name = name.clone();
                        }
                        self.status = format!("Saved playlist '{name}'");
                        if self.current_playlist_id.as_deref() == Some(id.as_str()) {
                            self.load_playlist_tracks(id);
                        } else {
                            self.load_playlists();
                        }
                    }
                    Err(err) => self.set_error(err),
                }
            }
            Action::LikedSongsLoaded(result) => {
                self.loading = false;
                match result {
                    Ok(tracks) => {
                        self.current_playlist_id = None;
                        self.set_tracks(tracks);
                        self.tab = Tab::Search;
                        self.status = format!("Loaded {} liked songs", self.tracks.len());
                    }
                    Err(err) => self.set_error(err),
                }
            }
            Action::DownloadFinished { uri, result } => {
                self.downloading.remove(&uri);
                let label = self.track_label_for_uri(&uri);
                let mut saved_assets = false;
                let collection = self.collection_progress_id(&uri);
                if let Some((collection_id, is_album)) = collection {
                    let (name, total, completed, mut failed) = {
                        let progress = self
                            .collection_progress_mut(&collection_id, is_album)
                            .expect("collection progress");
                        progress.completed += 1;
                        (
                            progress.name.clone(),
                            progress.total,
                            progress.completed,
                            progress.failed,
                        )
                    };
                    let mut failure = None;
                    match result {
                        Ok(entry) => {
                            let audio_path = self.downloads.audio_path(&entry);
                            let cover = entry.cover_file.clone();
                            if let Err(err) = self.downloads.insert(entry) {
                                Self::discard_download(
                                    &self.downloads,
                                    cover.as_deref(),
                                    &audio_path,
                                );
                                failed += 1;
                                failure = Some(format!("Could not index download: {err:#}"));
                            } else {
                                saved_assets = true;
                            }
                        }
                        Err(err) => {
                            failed += 1;
                            failure = Some(err);
                        }
                    }
                    if failure.is_some() {
                        if let Some(progress) =
                            self.collection_progress_mut(&collection_id, is_album)
                        {
                            progress.failed = failed;
                        }
                    }
                    if let Some(message) = failure {
                        self.record_download_failure(label, message);
                    }
                    let noun = if is_album { "album" } else { "playlist" };
                    self.status = if completed >= total {
                        format!(
                            "Finished {noun} '{name}': {} saved, {failed} failed",
                            total.saturating_sub(failed)
                        )
                    } else {
                        format!(
                            "Downloading {noun} '{name}': {completed}/{total} ({failed} failed)"
                        )
                    };
                } else {
                    match result {
                        Ok(entry) => {
                            let title = entry.track.title.clone();
                            let audio_path = self.downloads.audio_path(&entry);
                            let cover = entry.cover_file.clone();
                            if let Err(err) = self.downloads.insert(entry) {
                                Self::discard_download(
                                    &self.downloads,
                                    cover.as_deref(),
                                    &audio_path,
                                );
                                self.record_download_failure(
                                    label,
                                    format!("Could not index download: {err:#}"),
                                );
                                self.set_error(format!("Could not index download: {err:#}"));
                            } else {
                                saved_assets = true;
                                self.status = format!("Downloaded '{title}' for offline listening");
                            }
                        }
                        Err(err) => {
                            self.record_download_failure(label, err.clone());
                            self.set_error(format!("Download failed: {err}"));
                        }
                    }
                }
                if saved_assets {
                    // Lyrics and translations were written by the background
                    // task; make them visible in this session too.
                    self.load_lyrics_cache();
                }
            }
            Action::DownloadAssetsFinished { uri, cover_file } => {
                if let Some(cover) = cover_file {
                    if let Err(err) = self.downloads.set_cover(&uri, cover) {
                        tracing::warn!("Could not attach saved cover for {uri}: {err:#}");
                    }
                }
                // The asset task also wrote lyrics/translations to disk.
                self.load_lyrics_cache();
            }
            Action::PlaylistDownloadStarted {
                id,
                name,
                total,
                uris,
                members,
            } => {
                let progress = self
                    .playlist_downloads
                    .entry(id.clone())
                    .or_insert_with(|| PlaylistDownload {
                        name: name.clone(),
                        ..PlaylistDownload::default()
                    });
                progress.name = name.clone();
                progress.total = total;
                progress.uris = uris.into_iter().collect();
                progress.members = members;
                for uri in &progress.uris {
                    self.downloading.insert(uri.clone());
                }
                self.status = if total == 0 {
                    format!("All tracks in '{name}' are already offline")
                } else {
                    format!("Downloading playlist '{name}': 0/{total}")
                };
            }
            Action::PlaylistDownloadFinished {
                id,
                name,
                total,
                failed,
                members,
                error,
            } => {
                self.playlist_downloads.remove(&id);
                if let Some(message) = error {
                    self.record_download_failure(name, message.clone());
                    self.set_error(message);
                    return Ok(());
                }
                if let Err(err) = self.downloads.insert_playlist(&id, &name, &members) {
                    let message = format!("Could not save offline playlist: {err:#}");
                    self.record_download_failure(name, message.clone());
                    self.set_error(message);
                    return Ok(());
                }
                if self.tab == Tab::Downloads {
                    self.load_downloaded_tracks();
                }
                self.status = if total == 0 {
                    format!("All tracks in '{name}' are offline — press Enter to play")
                } else if failed > 0 {
                    format!(
                        "Downloaded {}/{} tracks from '{name}' ({} failed)",
                        total - failed,
                        total,
                        failed
                    )
                } else {
                    format!("Downloaded {total} tracks from '{name}' for offline listening")
                };
            }
            Action::AlbumDownloadStarted {
                id,
                name,
                total,
                uris,
                members,
            } => {
                let progress =
                    self.album_downloads
                        .entry(id.clone())
                        .or_insert_with(|| PlaylistDownload {
                            name: name.clone(),
                            ..PlaylistDownload::default()
                        });
                progress.name = name.clone();
                progress.total = total;
                progress.uris = uris.into_iter().collect();
                progress.members = members;
                for uri in &progress.uris {
                    self.downloading.insert(uri.clone());
                }
                self.status = if total == 0 {
                    format!("All tracks in album '{name}' are already offline")
                } else {
                    format!("Downloading album '{name}': 0/{total}")
                };
            }
            Action::AlbumDownloadFinished {
                id,
                name,
                artist,
                total,
                failed,
                members,
                error,
            } => {
                self.album_downloads.remove(&id);
                if let Some(message) = error {
                    self.record_download_failure(name, message.clone());
                    self.set_error(message);
                    return Ok(());
                }
                if let Err(err) = self.downloads.insert_album(&id, &name, &artist, members) {
                    let message = format!("Could not save offline album: {err:#}");
                    self.record_download_failure(name, message.clone());
                    self.set_error(message);
                    return Ok(());
                }
                if self.tab == Tab::Downloads {
                    self.load_downloaded_tracks();
                }
                self.status = if total == 0 {
                    format!("All tracks in album '{name}' are offline — press Enter to play")
                } else if failed > 0 {
                    format!(
                        "Downloaded {}/{} tracks from '{name}' ({} failed)",
                        total.saturating_sub(failed),
                        total,
                        failed
                    )
                } else {
                    format!("Downloaded {total} tracks from '{name}' for offline listening")
                };
            }
            Action::PlayerLoading {
                play_request_id,
                track_uri,
            } if self.playback_mode == PlaybackMode::Online
                && self.player_event_matches(&track_uri, play_request_id) =>
            {
                self.active_play_request = Some(play_request_id);
                if self.load_started.is_none() {
                    self.load_started = Some(Instant::now());
                }
                self.status = "Loading audio…".to_string();
            }
            Action::PlayerLoading { .. } => {}
            Action::PlayerEndOfTrack {
                play_request_id,
                track_uri,
            } if self.playback_mode == PlaybackMode::Online
                && self.player_event_matches(&track_uri, play_request_id) =>
            {
                self.position_anchor = None;
                self.handle_track_end();
            }
            Action::PlayerEndOfTrack { .. } => {}
            Action::PlayerPlaying {
                play_request_id,
                position_ms,
                track_uri,
                at,
            } if self.playback_mode == PlaybackMode::Online
                && self.player_event_matches(&track_uri, play_request_id) =>
            {
                // Audio is really flowing: stop the watchdog and clear any
                // pending retry from an earlier failed load.
                self.load_started = None;
                self.load_attempts = 0;
                self.needs_reload = false;
                let position = Duration::from_millis(u64::from(position_ms));
                if let Some(np) = &mut self.now_playing {
                    np.playing = true;
                    np.position = position;
                }
                self.anchor_position(position, at);
                self.sync_lyric_cursor();
                self.preload_next_track();
            }
            Action::PlayerPaused {
                play_request_id,
                position_ms,
                track_uri,
            } if self.playback_mode == PlaybackMode::Online
                && self.player_event_matches(&track_uri, play_request_id) =>
            {
                let position = Duration::from_millis(u64::from(position_ms));
                if let Some(np) = &mut self.now_playing {
                    np.playing = false;
                    np.position = position;
                }
                self.position_anchor = None;
                self.sync_lyric_cursor();
            }
            Action::PlayerPosition {
                play_request_id,
                position_ms,
                track_uri,
                at,
            } if self.playback_mode == PlaybackMode::Online
                && self.player_event_matches(&track_uri, play_request_id) =>
            {
                let position = Duration::from_millis(u64::from(position_ms));
                if let Some(np) = &mut self.now_playing {
                    np.position = position;
                    if np.playing {
                        self.anchor_position(position, at);
                    } else {
                        self.position_anchor = None;
                    }
                }
                self.sync_lyric_cursor();
            }
            Action::PlayerUnavailable {
                play_request_id,
                track_uri,
            } if self.playback_mode == PlaybackMode::Online
                && self.player_event_matches(&track_uri, play_request_id) =>
            {
                self.playback_failed("Track unavailable for playback".to_string(), true);
            }
            Action::PlayerUnavailable { .. } => {}
            Action::PreloadNextTrack => {
                self.preload_next_track();
            }
            Action::StartOnlinePlayback {
                generation,
                uri,
                position_ms,
            } if generation == self.play_generation => {
                // The user may have paused while the key was being checked;
                // don't start audio against their wishes.
                let start_playing = self.now_playing.as_ref().is_some_and(|np| np.playing);
                match self.player.clone() {
                    Some(player) => {
                        let result = if start_playing {
                            player.play_uri_at(&uri, position_ms)
                        } else {
                            player.play_uri_at_paused(&uri, position_ms)
                        };
                        match result {
                            Ok(()) => {
                                // The load is now in flight; arm the watchdog.
                                self.load_started = Some(Instant::now());
                                self.status = format!("Starting audio: {uri}");
                            }
                            Err(err) => {
                                self.playback_failed(
                                    format!("Could not start playback: {err:#}"),
                                    false,
                                );
                            }
                        }
                    }
                    None => {
                        self.playback_failed("Playback is not connected".to_string(), false);
                    }
                }
            }
            Action::StartOnlinePlayback { .. } => {}
            Action::OnlinePlaybackFailed {
                generation,
                uri,
                message,
            } if generation == self.play_generation => {
                self.playback_failed(format!("Could not play {uri}: {message}"), false);
            }
            Action::OnlinePlaybackFailed { .. } => {}
            Action::ControllerState { result } => match result {
                Ok(Some(state)) => self.apply_controller_state(state),
                Ok(None) => {
                    self.now_playing = None;
                    self.position_anchor = None;
                    self.status = "Controller — no active Spotify session".to_string();
                }
                Err(err) => {
                    self.status = format!("Controller unavailable: {err}");
                }
            },
            Action::ControllerCommandFinished { result } => {
                if let Err(err) = result {
                    self.set_error(format!("Controller: {err}"));
                }
            }
            Action::ControllerQueue { result } => match result {
                Ok(tracks) => {
                    self.controller_queue = tracks;
                    self.queue_cursor = self
                        .queue_cursor
                        .min(self.controller_queue.len().saturating_sub(1));
                    self.preload_queue_translations();
                }
                Err(err) => {
                    self.status = format!("Controller queue unavailable: {err}");
                }
            },
            Action::QueueLyricsLoaded { uri, result } => {
                if let Ok(lyrics) = result {
                    match &lyrics {
                        Some(lyrics) => {
                            self.no_lyrics.remove(&uri);
                            self.persist_lyrics_cache(&uri, &Some(lyrics.clone()));
                            self.lyrics.insert(uri.clone(), lyrics.clone());
                        }
                        None => {
                            self.no_lyrics.insert(uri.clone());
                            self.persist_lyrics_cache(&uri, &None);
                        }
                    }
                    if self
                        .now_playing
                        .as_ref()
                        .is_some_and(|np| np.track.uri == uri)
                    {
                        self.lyrics_loading = false;
                        self.status = if lyrics.is_some() {
                            "Lyrics loaded"
                        } else {
                            "No lyrics found for this track"
                        }
                        .to_string();
                        self.sync_lyric_cursor();
                        if self.translate_lyrics && !self.translations.contains_key(&uri) {
                            self.fetch_translation(&uri);
                        }
                    }
                    self.preload_queue_translations();
                }
            }
            Action::QueueTranslationLoaded { uri, result } => {
                if let Ok(lines) = result {
                    self.translations.insert(uri.clone(), lines);
                    if let Some(lyrics) = self.lyrics.get(&uri).cloned() {
                        self.persist_lyrics_cache(&uri, &Some(lyrics));
                    }
                    if self
                        .now_playing
                        .as_ref()
                        .is_some_and(|np| np.track.uri == uri)
                    {
                        self.translation_loading = false;
                        self.status = "Translation on".to_string();
                    }
                    self.preload_queue_translations();
                }
            }
            Action::PlayerPlaying { .. }
            | Action::PlayerPaused { .. }
            | Action::PlayerPosition { .. } => {}
            Action::LyricsLoaded { uri, result } => {
                self.lyrics_loading = false;
                match result {
                    Ok(Some(lyrics)) => {
                        self.no_lyrics.remove(&uri);
                        self.persist_lyrics_cache(&uri, &Some(lyrics.clone()));
                        self.lyrics.insert(uri.clone(), lyrics);
                        self.status = "Lyrics loaded".to_string();
                        self.sync_lyric_cursor();
                        if self.translate_lyrics {
                            self.fetch_translation(&uri);
                        }
                    }
                    Ok(None) => {
                        self.no_lyrics.insert(uri.clone());
                        self.persist_lyrics_cache(&uri, &None);
                        self.status = "No lyrics found for this track".to_string();
                    }
                    Err(err) => self.status = format!("Lyrics unavailable: {err}"),
                }
            }
            Action::TranslationsLoaded { uri, result } => {
                self.translation_loading = false;
                match result {
                    Ok(lines) => {
                        self.translations.insert(uri.clone(), lines);
                        if let Some(lyrics) = self.lyrics.get(&uri).cloned() {
                            self.persist_lyrics_cache(&uri, &Some(lyrics));
                        }
                        self.status = "Translation on".to_string();
                    }
                    Err(err) => {
                        self.translate_lyrics = false;
                        self.set_error(format!("Translation failed: {err}"));
                    }
                }
            }
            Action::CoverArtLoaded {
                target,
                url,
                result,
            } => {
                if !self.art_enabled {
                    return Ok(());
                }
                let current = match &target {
                    CoverArtTarget::Track { uri } => self
                        .now_playing
                        .as_ref()
                        .filter(|np| &np.track.uri == uri)
                        .and_then(|np| np.track.art_url.as_deref()),
                    CoverArtTarget::Playlist { id } => self
                        .playlists
                        .iter()
                        .find(|playlist| &playlist.id == id)
                        .and_then(|playlist| playlist.art_url.as_deref()),
                    CoverArtTarget::Album { id } => self
                        .albums
                        .iter()
                        .find(|album| &album.id == id)
                        .and_then(|album| album.art_url.as_deref()),
                    CoverArtTarget::Artist { id } => self
                        .artists
                        .iter()
                        .find(|artist| &artist.id == id)
                        .and_then(|artist| artist.art_url.as_deref()),
                };
                if current != Some(url.as_str()) {
                    return Ok(()); // stale response for a previous item
                }
                let size = self.art_size();
                let state = {
                    let picker = &self.picker;
                    match result {
                        Ok(image) if size.width == 0 || size.height == 0 => {
                            let thumbnail = art::build_thumbnail(picker, &image);
                            CoverArt::deferred(url, image, thumbnail)
                        }
                        Ok(image) => match art::build_protocols(picker, image.clone(), size) {
                            Ok((protocol, thumbnail)) => {
                                CoverArt::ready(url, image, protocol, thumbnail)
                            }
                            Err(err) => CoverArt::failed(url, format!("{err:#}")),
                        },
                        Err(err) => CoverArt::failed(url, err),
                    }
                };
                match target {
                    CoverArtTarget::Track { .. } => self.art = state,
                    CoverArtTarget::Playlist { .. } => self.playlist_art = state,
                    CoverArtTarget::Album { .. } => self.album_art = state,
                    CoverArtTarget::Artist { .. } => self.artist_art = state,
                }
            }
            Action::MprisPlayPause => self.toggle_play(),
            Action::MprisPlay => self.set_playing(true),
            Action::MprisPause => self.set_playing(false),
            Action::MprisNext => self.next_track(),
            Action::MprisPrev => self.prev_track(),
            Action::MprisSeek(millis) => self.seek_millis(millis),
            Action::MprisSetPosition { track, position_ms } => {
                let current = self
                    .now_playing
                    .as_ref()
                    .map(|np| crate::mpris::track_id(&np.track.uri));
                if current.as_deref() == Some(track.as_str()) {
                    self.seek_to(position_ms);
                }
            }
            Action::MprisSetVolume(volume) => {
                if volume.is_finite() {
                    self.set_volume_percent((volume.clamp(0.0, 1.0) * 100.0).round() as u8);
                }
            }
            Action::MprisSetShuffle(shuffle) => {
                if shuffle != self.shuffle {
                    self.toggle_shuffle();
                }
            }
            Action::MprisSetRepeat(repeat) => self.set_repeat(repeat),
            Action::MprisOpenUri(uri) => self.play_uri(&uri),
            Action::MprisQuit => self.running = false,
            Action::Error(message) => self.set_error(message),
        }
        Ok(())
    }

    fn set_error(&mut self, message: String) {
        self.loading = false;
        self.error = Some(message.clone());
        self.status = format!("Error: {message}");
    }

    /// Human-readable title for an in-flight download URI.
    fn track_label_for_uri(&self, uri: &str) -> String {
        self.tracks
            .iter()
            .find(|track| track.uri == uri)
            .or_else(|| self.downloads.get(uri).map(|entry| &entry.track))
            .map(|track| format!("{} — {}", track.title, track.artist))
            .unwrap_or_else(|| uri.to_string())
    }

    /// Keep a short failure history in the UI while the full chain is logged
    /// to disk by `offline::download_track`.
    fn record_download_failure(&mut self, track: String, message: String) {
        tracing::error!("Download failed for {track}: {message}");
        let short = message
            .lines()
            .next()
            .unwrap_or("unknown error")
            .chars()
            .take(160)
            .collect();
        self.download_failures.insert(
            0,
            DownloadFailure {
                track,
                message: short,
            },
        );
        self.download_failures.truncate(5);
    }

    pub fn active_playlist_draft(&self) -> Option<&PlaylistDraft> {
        self.current_playlist_id
            .as_deref()
            .and_then(|id| self.playlist_drafts.get(id))
    }

    pub fn playlist_is_dirty(&self) -> bool {
        self.active_playlist_draft()
            .is_some_and(PlaylistDraft::is_dirty)
    }

    /// Prefer the open playlist, but allow saving a dirty draft left behind on
    /// another playlist after the user searched for something else.
    fn draft_id_for_action(&self) -> Option<String> {
        if let Some(id) = &self.current_playlist_id
            && self
                .playlist_drafts
                .get(id)
                .is_some_and(PlaylistDraft::is_dirty)
        {
            return Some(id.clone());
        }
        self.playlist_drafts
            .iter()
            .find(|(_, draft)| draft.is_dirty())
            .map(|(id, _)| id.clone())
    }

    fn ensure_playlist_draft(&mut self) {
        let Some(id) = self.current_playlist_id.clone() else {
            return;
        };
        if self.playlist_drafts.contains_key(&id) {
            return;
        }
        let Some(playlist) = self.playlists.iter().find(|p| p.id == id).cloned() else {
            return;
        };
        let draft = PlaylistDraft::new(&playlist, &self.tracks);
        self.playlist_drafts.insert(id, draft);
    }

    fn replace_tracks_keep_selection(&mut self, tracks: Vec<Track>) {
        let selected = self.list_state.selected();
        self.tracks = tracks;
        self.build_play_order();
        self.queue_cursor = 0;
        self.list_state.select(if self.tracks.is_empty() {
            None
        } else {
            Some(selected.unwrap_or(0).min(self.tracks.len() - 1))
        });
    }

    /// Mirror staged draft changes into the visible list and details panes.
    fn apply_draft_to_view(&mut self) {
        let Some(id) = self.current_playlist_id.clone() else {
            return;
        };
        let Some(draft) = self.playlist_drafts.get(&id).cloned() else {
            return;
        };
        if let Some(playlist) = self.playlists.iter_mut().find(|p| p.id == id) {
            playlist.name = draft.name.clone();
            playlist.track_count = Some(draft.tracks.len() as u32);
            let mut contributors = playlist.contributors.clone();
            for track in &draft.tracks {
                if let Some(name) = &track.added_by
                    && !contributors.contains(name)
                {
                    contributors.push(name.clone());
                }
            }
            playlist.contributors = contributors;
        }
        self.replace_tracks_keep_selection(draft.tracks.clone());
    }

    fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        // Ignore key release/repeat events; only act on presses.
        if key.kind == crossterm::event::KeyEventKind::Release {
            return Ok(());
        }

        // Ctrl+C always quits, even while an overlay owns the keyboard.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.running = false;
            return Ok(());
        }

        if self.playlist_picker.is_some() {
            self.handle_playlist_picker_key(key);
            return Ok(());
        }

        if self.prompt.is_some() {
            self.handle_prompt_key(key);
            return Ok(());
        }

        if self.search_active {
            match key.code {
                KeyCode::Esc => {
                    self.search_active = false;
                    self.status = "Search cancelled".to_string();
                }
                KeyCode::Enter => {
                    self.search_active = false;
                    let query = self.search_query.trim().to_string();
                    if query.is_empty() {
                        self.status = "Search cleared".to_string();
                    } else {
                        self.search_request_id = self.search_request_id.wrapping_add(1);
                        self.status = format!("Searching for '{query}'...");
                        self.loading = true;
                        match self.tab {
                            Tab::Albums => self.search_albums(query),
                            Tab::Artists => self.search_artists(query),
                            _ => self.search_tracks(query),
                        }
                    }
                }
                KeyCode::Backspace => {
                    self.search_query.pop();
                }
                KeyCode::Char(c) => self.search_query.push(c),
                _ => {}
            }
            return Ok(());
        }

        if self.show_help {
            if matches!(key.code, KeyCode::Char('?') | KeyCode::Esc | KeyCode::Enter) {
                self.show_help = false;
            }
            return Ok(());
        }

        if self.show_eq {
            self.handle_eq_key(key);
            return Ok(());
        }

        match key.code {
            KeyCode::Char('q') => self.running = false,
            KeyCode::Char('j') | KeyCode::Down => match self.tab {
                Tab::Lyrics => self.move_lyric_cursor(1),
                Tab::Queue => self.move_queue_cursor(1),
                _ => self.move_selection(1),
            },
            KeyCode::Char('k') | KeyCode::Up => match self.tab {
                Tab::Lyrics => self.move_lyric_cursor(-1),
                Tab::Queue => self.move_queue_cursor(-1),
                _ => self.move_selection(-1),
            },
            KeyCode::Char('g') | KeyCode::Home => match self.tab {
                Tab::Lyrics => self.set_lyric_cursor(0),
                Tab::Queue => self.queue_cursor = 0,
                _ => self.move_to(0),
            },
            KeyCode::Char('G') | KeyCode::End => match self.tab {
                Tab::Lyrics => {
                    let last = self
                        .current_lyrics()
                        .map_or(0, |l| l.lines.len().saturating_sub(1));
                    self.set_lyric_cursor(last);
                }
                Tab::Queue => self.queue_cursor = self.queue_len().saturating_sub(1),
                _ if self.list_len() > 0 => self.move_to(self.list_len() - 1),
                _ => {}
            },
            KeyCode::PageDown => match self.tab {
                Tab::Lyrics => self.move_lyric_cursor(10),
                Tab::Queue => self.move_queue_cursor(10),
                _ => self.move_selection(10),
            },
            KeyCode::PageUp => match self.tab {
                Tab::Lyrics => self.move_lyric_cursor(-10),
                Tab::Queue => self.move_queue_cursor(-10),
                _ => self.move_selection(-10),
            },
            KeyCode::Char('J') if self.tab == Tab::Queue => self.reorder_queue(1),
            KeyCode::Char('K') if self.tab == Tab::Queue => self.reorder_queue(-1),
            // With a playlist open, J/K are a faster alternative to [ ].
            KeyCode::Char('J') if self.tab == Tab::Search && self.current_playlist_id.is_some() => {
                self.move_playlist_track(1)
            }
            KeyCode::Char('K') if self.tab == Tab::Search && self.current_playlist_id.is_some() => {
                self.move_playlist_track(-1)
            }
            KeyCode::Tab | KeyCode::BackTab => {
                // crossterm reports Shift+Tab as BackTab; some terminals instead
                // send Tab with the SHIFT modifier, so handle both.
                let backward =
                    key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
                self.tab = if backward {
                    self.tab.prev()
                } else {
                    self.tab.next()
                };
                if self.tab == Tab::Queue {
                    if self.playback_mode == PlaybackMode::Controller {
                        self.refresh_controller_queue();
                    }
                    self.status = format!("Tab: {}", self.tab.title());
                } else if self.tab == Tab::Downloads {
                    self.load_downloaded_tracks();
                } else if self.tab == Tab::Playlists {
                    self.load_selected_playlist_cover();
                    self.status = format!("Tab: {}", self.tab.title());
                } else if self.tab == Tab::Albums {
                    self.load_selected_album_cover();
                    self.status = format!("Tab: {}", self.tab.title());
                } else if self.tab == Tab::Artists {
                    self.load_selected_artist_image();
                    self.status = format!("Tab: {}", self.tab.title());
                } else {
                    self.status = format!("Tab: {}", self.tab.title());
                }
                self.sync_current_art();
            }
            KeyCode::Char('/') => {
                self.search_active = true;
                self.search_query.clear();
                self.status = "Search: type query, Enter to submit, Esc to cancel".to_string();
            }
            KeyCode::Enter => match self.tab {
                Tab::Albums => self.open_selected_album(),
                Tab::Artists => self.open_selected_artist(),
                Tab::Queue => self.play_queue_item(),
                Tab::Lyrics => self.jump_to_lyric(),
                Tab::Downloads => self.play_downloaded_track(),
                _ => self.select_current(),
            },
            KeyCode::Char(' ') => self.toggle_play(),
            KeyCode::Char('n') => self.next_track(),
            KeyCode::Char('p') => self.prev_track(),
            KeyCode::Left => self.seek(-5),
            KeyCode::Right => self.seek(5),
            KeyCode::Char('+') | KeyCode::Char('=') => self.adjust_volume(5),
            KeyCode::Char('-') => self.adjust_volume(-5),
            KeyCode::Char('l') => {
                self.tab = Tab::Lyrics;
                self.sync_current_art();
                self.status = "Lyrics".to_string();
            }
            KeyCode::Char('Q') => {
                self.tab = Tab::Queue;
                self.sync_current_art();
                if self.playback_mode == PlaybackMode::Controller {
                    self.refresh_controller_queue();
                    self.status = "Spotify queue — Enter plays the selected track".to_string();
                } else {
                    self.status = "Queue — J/K to move tracks".to_string();
                }
            }
            KeyCode::Char('o') => self.show_downloads(),
            KeyCode::Char('d') => self.download_selected(),
            KeyCode::Char('D') if self.tab == Tab::Downloads => self.delete_selected_download(),
            KeyCode::Char('s') => self.toggle_shuffle(),
            KeyCode::Char('r') => self.toggle_repeat(),
            KeyCode::Char('c') => self.toggle_art(),
            KeyCode::Char('e') => self.show_equalizer(),
            KeyCode::Char('P') => self.toggle_discord_presence(),
            KeyCode::Char('a') => self.toggle_auto_scroll(),
            KeyCode::Char('t') => self.toggle_translation(),
            KeyCode::Char('L') => {
                self.status = "Loading liked songs...".to_string();
                self.loading = true;
                self.load_liked_songs();
            }
            // Playlist editing keys are upper-case so they don't collide with
            // the single-letter navigation/playback commands.
            KeyCode::Char('N') => self.begin_new_playlist(),
            KeyCode::Char('R') => self.begin_rename_playlist(),
            KeyCode::Char('A') => self.begin_add_to_playlist(),
            KeyCode::Char('X') => self.remove_selected_playlist_track(),
            KeyCode::Char('[') => self.move_playlist_track(-1),
            KeyCode::Char(']') => self.move_playlist_track(1),
            KeyCode::Char('S') => self.save_playlist_draft(),
            KeyCode::Char('D') => self.discard_playlist_draft(),
            KeyCode::Char('?') => self.show_help = true,
            _ => {}
        }
        Ok(())
    }

    /// Key handling while the "add track to playlist" overlay is open.
    fn handle_playlist_picker_key(&mut self, key: KeyEvent) {
        enum PickerStep {
            Move(i32),
            First,
            Last,
            Confirm,
            Cancel,
            Ignore,
        }
        let step = match key.code {
            KeyCode::Esc => PickerStep::Cancel,
            KeyCode::Enter => PickerStep::Confirm,
            KeyCode::Up | KeyCode::Char('k') => PickerStep::Move(-1),
            KeyCode::Down | KeyCode::Char('j') => PickerStep::Move(1),
            KeyCode::Char('g') => PickerStep::First,
            KeyCode::Char('G') => PickerStep::Last,
            _ => PickerStep::Ignore,
        };
        match step {
            PickerStep::Cancel => {
                self.playlist_picker = None;
                self.status = "Add to playlist cancelled".to_string();
            }
            PickerStep::Confirm => {
                let Some(picker) = self.playlist_picker.take() else {
                    return;
                };
                let Some(playlist) = self.playlists.get(picker.cursor).cloned() else {
                    self.status = "No playlist selected".to_string();
                    return;
                };
                self.add_track_to_playlist(playlist, picker.track);
            }
            PickerStep::Move(delta) => {
                if let Some(picker) = &mut self.playlist_picker {
                    let max = self.playlists.len().saturating_sub(1) as i32;
                    picker.cursor = (picker.cursor as i32 + delta).clamp(0, max) as usize;
                }
            }
            PickerStep::First => {
                if let Some(picker) = &mut self.playlist_picker {
                    picker.cursor = 0;
                }
            }
            PickerStep::Last => {
                if let Some(picker) = &mut self.playlist_picker {
                    picker.cursor = self.playlists.len().saturating_sub(1);
                }
            }
            PickerStep::Ignore => {}
        }
    }

    /// Key handling while a playlist name prompt is open.
    fn handle_prompt_key(&mut self, key: KeyEvent) {
        enum PromptStep {
            Cancel,
            Confirm,
            Backspace,
            Insert(char),
            Ignore,
        }
        let step = match key.code {
            KeyCode::Esc => PromptStep::Cancel,
            KeyCode::Enter => PromptStep::Confirm,
            KeyCode::Backspace => PromptStep::Backspace,
            KeyCode::Char(c) => PromptStep::Insert(c),
            _ => PromptStep::Ignore,
        };
        match step {
            PromptStep::Cancel => {
                self.prompt = None;
                self.prompt_input.clear();
                self.status = "Cancelled".to_string();
            }
            PromptStep::Backspace => {
                self.prompt_input.pop();
            }
            PromptStep::Insert(c) => {
                // Playlist names are capped well below Spotify's own limit.
                if self.prompt_input.chars().count() < 100 {
                    self.prompt_input.push(c);
                }
            }
            PromptStep::Confirm => {
                let name = self.prompt_input.trim().to_string();
                let Some(prompt) = self.prompt.take() else {
                    return;
                };
                self.prompt_input.clear();
                if name.is_empty() {
                    self.status = "Playlist name cannot be empty".to_string();
                    return;
                }
                match prompt {
                    PromptKind::NewPlaylist => self.create_playlist(name),
                    PromptKind::RenamePlaylist { id } => self.rename_playlist(id, name),
                }
            }
            PromptStep::Ignore => {}
        }
    }

    fn begin_new_playlist(&mut self) {
        self.prompt = Some(PromptKind::NewPlaylist);
        self.prompt_input.clear();
        self.status = "New playlist (private): type a name, Enter to create".to_string();
    }

    fn begin_rename_playlist(&mut self) {
        let selected = if self.tab == Tab::Playlists {
            self.list_state
                .selected()
                .and_then(|i| self.playlists.get(i))
                .cloned()
                .or_else(|| {
                    self.current_playlist_id
                        .as_deref()
                        .and_then(|id| self.playlists.iter().find(|p| p.id == id).cloned())
                })
        } else {
            None
        };
        let Some(playlist) = selected else {
            self.status = "Select a playlist on the Playlists tab first".to_string();
            return;
        };
        let staged = self.current_playlist_id.as_deref() == Some(playlist.id.as_str());
        self.prompt = Some(PromptKind::RenamePlaylist {
            id: playlist.id.clone(),
        });
        self.prompt_input = playlist.name.clone();
        self.status = if staged {
            "Rename playlist: Enter stages it, S saves, Esc cancels".to_string()
        } else {
            "Rename playlist: Enter to save, Esc to cancel".to_string()
        };
    }

    fn begin_add_to_playlist(&mut self) {
        if self.tab == Tab::Playlists {
            self.status = "Select a track, then press A to add it to a playlist".to_string();
            return;
        }
        let Some(track) = self
            .list_state
            .selected()
            .and_then(|i| self.tracks.get(i))
            .cloned()
        else {
            self.status = "No track selected".to_string();
            return;
        };
        if self.playlists.is_empty() {
            self.status = "No playlists loaded — open the Playlists tab first".to_string();
            return;
        }
        self.playlist_picker = Some(PlaylistPicker { cursor: 0, track });
        self.status = "Add to playlist: Enter to add, Esc to cancel".to_string();
    }

    fn create_playlist(&mut self, name: String) {
        let Some(client) = self.api_client.clone() else {
            self.status = "Sign in to edit playlists".to_string();
            return;
        };
        self.loading = true;
        self.status = "Creating playlist...".to_string();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = crate::api::create_playlist(&client, &name)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::PlaylistCreated(result)).await;
        });
    }

    fn rename_playlist(&mut self, id: String, name: String) {
        // Renaming the open playlist joins its staged batch; other playlists
        // still use the immediate single-field API call.
        if self.current_playlist_id.as_deref() == Some(id.as_str()) {
            self.ensure_playlist_draft();
            if let Some(draft) = self.playlist_drafts.get_mut(&id) {
                draft.name = name.clone();
            }
            self.apply_draft_to_view();
            self.status = format!("Staged rename to '{name}' — press S to save");
            return;
        }
        let Some(client) = self.api_client.clone() else {
            self.status = "Sign in to edit playlists".to_string();
            return;
        };
        self.loading = true;
        self.status = "Renaming playlist...".to_string();
        let tx = self.tx.clone();
        let result_name = name.clone();
        tokio::spawn(async move {
            let result = crate::api::rename_playlist(&client, &id, &name)
                .await
                .map(|()| result_name)
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::PlaylistRenamed { id, result }).await;
        });
    }

    fn add_track_to_playlist(&mut self, playlist: Playlist, track: Track) {
        if self.current_playlist_id.as_deref() == Some(playlist.id.as_str()) {
            self.ensure_playlist_draft();
            if let Some(draft) = self.playlist_drafts.get_mut(&playlist.id) {
                let mut staged = track.clone();
                staged.added_by = Some("You".to_string());
                draft.tracks.push(staged);
            }
            self.apply_draft_to_view();
            if let Some(draft) = self.playlist_drafts.get(&playlist.id) {
                self.list_state
                    .select(Some(draft.tracks.len().saturating_sub(1)));
            }
            self.status = format!(
                "Staged '{}' in '{}' — press S to save",
                track.title, playlist.name
            );
            return;
        }
        let Some(client) = self.api_client.clone() else {
            self.status = "Sign in to edit playlists".to_string();
            return;
        };
        self.loading = true;
        self.status = format!("Adding '{}' to '{}'...", track.title, playlist.name);
        let tx = self.tx.clone();
        let playlist_name = playlist.name.clone();
        let playlist_id = playlist.id.clone();
        let track_title = track.title.clone();
        let track_uri = track.uri.clone();
        tokio::spawn(async move {
            let result = crate::api::add_playlist_track(&client, &playlist_id, &track_uri)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx
                .send(Action::PlaylistEdited {
                    message: format!("Added '{track_title}' to '{playlist_name}'"),
                    result,
                    reload_playlists: false,
                    reload_playlist: Some(playlist_id),
                })
                .await;
        });
    }

    fn remove_selected_playlist_track(&mut self) {
        if self.loading {
            return;
        }
        let Some(id) = self.current_playlist_id.clone() else {
            self.status = "Open a playlist first, then press X to remove a track".to_string();
            return;
        };
        let Some(index) = self.list_state.selected() else {
            self.status = "No track selected".to_string();
            return;
        };
        self.ensure_playlist_draft();
        let removed = {
            let Some(draft) = self.playlist_drafts.get_mut(&id) else {
                return;
            };
            if index >= draft.tracks.len() {
                return;
            }
            draft.tracks.remove(index)
        };
        self.apply_draft_to_view();
        self.status = format!("Staged removal of '{}' — press S to save", removed.title);
    }

    fn move_playlist_track(&mut self, delta: i32) {
        if self.loading {
            return;
        }
        let Some(id) = self.current_playlist_id.clone() else {
            self.status = "Open a playlist first, then press J/K or [ ] to reorder".to_string();
            return;
        };
        let Some(from) = self.list_state.selected() else {
            self.status = "No track selected".to_string();
            return;
        };
        let to =
            (from as i32 + delta).clamp(0, self.tracks.len().saturating_sub(1) as i32) as usize;
        if from == to {
            return;
        }
        self.ensure_playlist_draft();
        let adjusted_to;
        {
            let Some(draft) = self.playlist_drafts.get_mut(&id) else {
                return;
            };
            if from >= draft.tracks.len() {
                return;
            }
            adjusted_to = to.min(draft.tracks.len() - 1);
            let track = draft.tracks.remove(from);
            draft.tracks.insert(adjusted_to, track);
        }
        self.apply_draft_to_view();
        self.list_state.select(Some(adjusted_to));
        self.status = format!(
            "Moved track to position {} (staged) — press S to save",
            adjusted_to + 1
        );
    }

    fn save_playlist_draft(&mut self) {
        if self.loading {
            return;
        }
        let Some(id) = self.draft_id_for_action() else {
            self.status = "No staged playlist changes to save".to_string();
            return;
        };
        let Some(draft) = self.playlist_drafts.get(&id).cloned() else {
            return;
        };
        let Some(client) = self.api_client.clone() else {
            self.status = "Sign in to save playlist changes".to_string();
            return;
        };
        self.loading = true;
        self.status = format!("Saving playlist '{}'...", draft.name);
        let tx = self.tx.clone();
        let original_name = draft.original_name.clone();
        let name = draft.name.clone();
        let original = draft.original_uris.clone();
        let current = draft.uris();
        tokio::spawn(async move {
            let result =
                crate::api::save_playlist(&client, &id, &original_name, &name, &original, &current)
                    .await
                    .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::PlaylistSaved { id, name, result }).await;
        });
    }

    fn discard_playlist_draft(&mut self) {
        if self.loading {
            return;
        }
        let Some(id) = self.draft_id_for_action() else {
            self.status = "No staged playlist changes to discard".to_string();
            return;
        };
        let Some(draft) = self.playlist_drafts.remove(&id) else {
            return;
        };
        if let Some(playlist) = self.playlists.iter_mut().find(|p| p.id == id) {
            playlist.name = draft.original_name.clone();
            playlist.track_count = Some(draft.original_tracks.len() as u32);
            let mut contributors = Vec::new();
            for track in &draft.original_tracks {
                if let Some(name) = &track.added_by
                    && !contributors.contains(name)
                {
                    contributors.push(name.clone());
                }
            }
            playlist.contributors = contributors;
        }
        if self.current_playlist_id.as_deref() == Some(id.as_str()) {
            self.replace_tracks_keep_selection(draft.original_tracks.clone());
        }
        self.status = format!("Discarded unsaved changes to '{}'", draft.original_name);
    }

    /// Length of the list currently rendered on the left side.
    fn list_len(&self) -> usize {
        match self.tab {
            Tab::Albums => self.albums.len(),
            Tab::Artists => self.artists.len(),
            Tab::Playlists => self.playlists.len(),
            Tab::Downloads => self.offline_items.len(),
            _ => self.tracks.len(),
        }
    }

    fn move_selection(&mut self, delta: i32) {
        let len = self.list_len();
        if len == 0 {
            return;
        }
        let current = self.list_state.selected().unwrap_or(0) as i32;
        let next = (current + delta).clamp(0, len as i32 - 1) as usize;
        self.list_state.select(Some(next));
        match self.tab {
            Tab::Playlists => self.load_selected_playlist_cover(),
            Tab::Albums => self.load_selected_album_cover(),
            Tab::Artists => self.load_selected_artist_image(),
            _ => {}
        }
    }

    fn move_to(&mut self, index: usize) {
        let len = self.list_len();
        if len > 0 {
            self.list_state.select(Some(index.min(len - 1)));
            match self.tab {
                Tab::Playlists => self.load_selected_playlist_cover(),
                Tab::Albums => self.load_selected_album_cover(),
                Tab::Artists => self.load_selected_artist_image(),
                _ => {}
            }
        }
    }

    fn current_lyrics(&self) -> Option<&crate::lyrics::Lyrics> {
        self.lyrics
            .get(self.now_playing.as_ref()?.track.uri.as_str())
    }

    fn move_lyric_cursor(&mut self, delta: i32) {
        let line_count = self.current_lyrics().map_or(0, |lyrics| lyrics.lines.len());
        if line_count == 0 {
            return;
        }
        self.lyrics_auto_scroll = false;
        self.lyric_cursor =
            (self.lyric_cursor as i32 + delta).clamp(0, line_count as i32 - 1) as usize;
    }

    fn set_lyric_cursor(&mut self, index: usize) {
        let line_count = self.current_lyrics().map_or(0, |lyrics| lyrics.lines.len());
        if line_count == 0 {
            return;
        }
        self.lyrics_auto_scroll = false;
        self.lyric_cursor = index.min(line_count - 1);
    }

    /// In follow mode the cursor tracks the line currently being played.
    fn sync_lyric_cursor(&mut self) {
        if !self.lyrics_auto_scroll {
            return;
        }
        let Some(lyrics) = self.current_lyrics() else {
            return;
        };
        let position = self
            .now_playing
            .as_ref()
            .map_or(Duration::ZERO, |np| np.position);
        self.lyric_cursor = crate::lyrics::active_line(lyrics, position).unwrap_or(0);
    }

    /// Seek playback to the timestamp of the selected lyric line.
    fn jump_to_lyric(&mut self) {
        let Some((time, text)) = self.current_lyrics().and_then(|lyrics| {
            lyrics
                .lines
                .get(self.lyric_cursor)
                .map(|line| (line.time, line.text.clone()))
        }) else {
            self.status = "No lyrics for this track".to_string();
            return;
        };
        let Some(np) = &self.now_playing else {
            return;
        };
        let target = time.min(np.track.duration);
        self.lyrics_auto_scroll = true;
        self.seek_to(target.as_millis() as u64);
        self.status = format!("Jumped to {} — {}", format_duration(target), text);
    }

    /// Length of the list rendered by the Queue tab for the active backend.
    fn queue_len(&self) -> usize {
        if self.playback_mode == PlaybackMode::Controller {
            self.controller_queue.len()
        } else {
            self.play_order.len()
        }
    }

    fn move_queue_cursor(&mut self, delta: i32) {
        let len = self.queue_len();
        if len == 0 {
            return;
        }
        self.queue_cursor = (self.queue_cursor as i32 + delta).clamp(0, len as i32 - 1) as usize;
    }

    /// Swap the selected queue entry with its neighbour so it plays earlier or
    /// later. The cursor follows the moved track. Spotify's remote queue is
    /// not locally reorderable.
    fn reorder_queue(&mut self, delta: i32) {
        if self.playback_mode == PlaybackMode::Controller {
            self.move_queue_cursor(delta);
            self.status = "Queue order is managed by the active Spotify device".to_string();
            return;
        }
        if self.play_order.len() < 2 {
            return;
        }
        let from = self.queue_cursor.min(self.play_order.len() - 1);
        let to = (from as i32 + delta).clamp(0, self.play_order.len() as i32 - 1) as usize;
        if from == to {
            return;
        }
        self.play_order.swap(from, to);
        self.queue_cursor = to;
        self.status = format!("Queue: moved track to position {}", to + 1);
    }

    /// Play the track at the queue cursor by pointing the list selection at it.
    fn play_queue_item(&mut self) {
        if self.playback_mode == PlaybackMode::Controller {
            let Some(track) = self.controller_queue.get(self.queue_cursor).cloned() else {
                return;
            };
            self.send_controller_command(crate::api::ControllerCommand::StartUris(vec![
                track.uri.clone(),
            ]));
            self.status = format!("Controlling playback: {}", track.title);
            return;
        }
        let Some(&track_index) = self.play_order.get(self.queue_cursor) else {
            return;
        };
        self.list_state.select(Some(track_index));
        self.select_current();
    }

    /// Replace the track list and rebuild the playback order.
    fn set_tracks(&mut self, tracks: Vec<Track>) {
        self.tracks = tracks;
        self.build_play_order();
        self.queue_cursor = 0;
        self.list_state.select(if self.tracks.is_empty() {
            None
        } else {
            Some(0)
        });
        self.preload_queue_translations();
    }

    /// Build the order used by next/prev. With shuffle on, the current track is
    /// kept first so playback continues from where it was.
    fn build_play_order(&mut self) {
        let mut order: Vec<usize> = (0..self.tracks.len()).collect();
        if self.shuffle {
            use rand::seq::SliceRandom;
            order.shuffle(&mut rand::thread_rng());
            let current_uri = self.now_playing.as_ref().map(|np| np.track.uri.clone());
            if let Some(uri) = current_uri {
                if let Some(index) = self.tracks.iter().position(|track| track.uri == uri) {
                    if let Some(position) = order.iter().position(|&i| i == index) {
                        let first = order.remove(position);
                        order.insert(0, first);
                    }
                }
            }
        }
        self.play_order = order;
    }

    fn toggle_shuffle(&mut self) {
        self.shuffle = !self.shuffle;
        self.build_play_order();
        self.status = if self.shuffle {
            format!("Shuffle on ({} tracks)", self.tracks.len())
        } else {
            "Shuffle off".to_string()
        };
        if self.playback_mode == PlaybackMode::Controller {
            self.send_controller_command(crate::api::ControllerCommand::Shuffle(self.shuffle));
        }
        self.preload_queue_translations();
    }

    fn toggle_repeat(&mut self) {
        self.set_repeat(self.repeat.next());
    }

    fn set_repeat(&mut self, repeat: RepeatMode) {
        self.repeat = repeat;
        self.status = if repeat == RepeatMode::All && self.current_playlist_id.is_some() {
            "Repeat playlist".to_string()
        } else {
            format!("Repeat {}", repeat.label())
        };
        if self.playback_mode == PlaybackMode::Controller {
            self.send_controller_command(crate::api::ControllerCommand::Repeat(repeat));
        }
    }

    /// End-of-track behaviour, distinct from manual `n`: repeat-one restarts the
    /// track, repeat-all restarts the playlist (in the current/shuffled order),
    /// and repeat-off stops at the end of the queue.
    fn handle_track_end(&mut self) {
        self.offline_end_handled = true;
        if self.repeat == RepeatMode::One {
            self.restart_track();
            return;
        }
        let at_last = self.play_position() + 1 >= self.play_order.len().max(1);
        if at_last && self.repeat == RepeatMode::Off {
            if self.playback_mode == PlaybackMode::Online {
                // `pause()` is invalid in librespot's EndOfTrack state; stop it
                // so a later play() can be replaced by a fresh load.
                if let Some(player) = &self.player {
                    player.stop();
                }
                self.needs_reload = true;
            }
            self.set_playing(false);
            self.status = "End of queue — press Space or n to play again".to_string();
            return;
        }
        let was_playing = self.now_playing.as_ref().is_some_and(|np| np.playing);
        let repeating_playlist = at_last
            && self.repeat == RepeatMode::All
            && (self.current_playlist_id.is_some() || self.offline_queue.is_some());
        if repeating_playlist {
            self.restart_playlist();
        } else {
            self.next_track();
        }
        if was_playing {
            self.set_playing(true);
        }
        if repeating_playlist {
            self.status = format!("Repeating playlist '{}'", self.current_playlist_label());
        }
    }

    /// Return to the first track of the current playback order. With shuffle
    /// enabled that is the first entry of the shuffled `play_order`, so a whole
    /// shuffle cycle repeats instead of only wrapping one track at a time.
    fn restart_playlist(&mut self) {
        if self.tracks.is_empty() {
            return;
        }
        if self.play_order.len() != self.tracks.len() {
            self.build_play_order();
        }
        let Some(&first) = self.play_order.first() else {
            return;
        };
        self.set_queue_track_index(first);
        self.queue_cursor = 0;
        self.select_current();
    }

    fn current_playlist_label(&self) -> String {
        if let Some(queue) = &self.offline_queue {
            return queue.name();
        }
        let Some(id) = &self.current_playlist_id else {
            return "playlist".to_string();
        };
        self.playlists
            .iter()
            .find(|playlist| &playlist.id == id)
            .map_or_else(|| "playlist".to_string(), |playlist| playlist.name.clone())
    }

    /// Reload the current URI from the start so librespot really restarts it.
    fn restart_track(&mut self) {
        let track = {
            let Some(np) = &mut self.now_playing else {
                return;
            };
            np.position = Duration::ZERO;
            np.playing = true;
            np.track.clone()
        };
        self.position_anchor = None;
        self.lyrics_auto_scroll = true;
        self.lyric_cursor = 0;
        self.sync_lyric_cursor();
        if let Err(err) = self.play_track(&track, Duration::ZERO) {
            self.set_error(format!("Could not repeat track: {err}"));
            return;
        }
        if self.playback_mode == PlaybackMode::Online && self.player.is_none() {
            self.anchor_position(Duration::ZERO, Instant::now());
        }
        self.status = format!("Repeating {}", track.title);
    }

    fn toggle_auto_scroll(&mut self) {
        self.lyrics_auto_scroll = !self.lyrics_auto_scroll;
        if self.lyrics_auto_scroll {
            self.sync_lyric_cursor();
        }
        self.status = if self.lyrics_auto_scroll {
            "Lyrics follow playback".to_string()
        } else {
            "Lyrics: select a line with j/k, Enter to jump there".to_string()
        };
    }

    fn toggle_translation(&mut self) {
        if self.tab != Tab::Lyrics {
            self.status = "Open the Lyrics tab with l first".to_string();
            return;
        }
        let Some(np) = &self.now_playing else {
            self.status = "No track selected".to_string();
            return;
        };
        let uri = np.track.uri.clone();
        self.translate_lyrics = !self.translate_lyrics;
        if self.translate_lyrics {
            if self.translations.contains_key(&uri) {
                self.status = "Translation on".to_string();
            } else {
                self.fetch_translation(&uri);
            }
            self.preload_queue_translations();
        } else {
            self.status = "Showing original lyrics".to_string();
        }
    }

    fn toggle_art(&mut self) {
        if let Some(reason) = &self.art_blocked_reason {
            self.status = format!("Cover art unavailable ({reason})");
            return;
        }
        self.art_enabled = !self.art_enabled;
        if self.art_enabled {
            self.status = "Cover art on".to_string();
            if let Some(track) = self.now_playing.as_ref().map(|np| np.track.clone()) {
                self.load_cover_art(&track);
            } else {
                self.art = CoverArt::no_art();
            }
            if self.tab == Tab::Playlists {
                self.load_selected_playlist_cover();
            }
        } else {
            self.art = CoverArt::disabled("press c to show");
            self.playlist_art = CoverArt::disabled("press c to show");
            self.status = "Cover art hidden".to_string();
        }
    }

    fn toggle_discord_presence(&mut self) {
        if !self.discord_presence_available {
            self.status = "Discord Rich Presence unavailable (set discord_client_id)".to_string();
            return;
        }
        self.discord_presence_enabled = !self.discord_presence_enabled;
        self.status = if self.discord_presence_enabled {
            "Discord Rich Presence on".to_string()
        } else {
            "Discord Rich Presence off".to_string()
        };
    }

    fn show_equalizer(&mut self) {
        self.show_eq = true;
        self.eq_cursor = self.eq_cursor.min(BAND_COUNT - 1);
        let settings = self.eq.settings();
        self.status = format!(
            "Equalizer {} — x toggle, p preset, j/k band, h/l adjust",
            if settings.enabled { "on" } else { "off" }
        );
    }

    fn close_equalizer(&mut self) {
        self.show_eq = false;
        let settings = self.eq.settings();
        self.status = format!(
            "Equalizer {} — preset {}",
            if settings.enabled { "on" } else { "off" },
            settings.preset.name()
        );
    }

    fn handle_eq_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('e') | KeyCode::Char('q') => self.close_equalizer(),
            KeyCode::Char('x') | KeyCode::Char(' ') => self.toggle_equalizer(),
            KeyCode::Char('p') | KeyCode::Char(']') => self.cycle_eq_preset(true),
            KeyCode::Char('P') | KeyCode::Char('[') => self.cycle_eq_preset(false),
            KeyCode::Char('j') | KeyCode::Down => {
                self.eq_cursor = (self.eq_cursor + 1).min(BAND_COUNT - 1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.eq_cursor = self.eq_cursor.saturating_sub(1);
            }
            KeyCode::Char('g') | KeyCode::Home => self.eq_cursor = 0,
            KeyCode::Char('G') | KeyCode::End => self.eq_cursor = BAND_COUNT - 1,
            KeyCode::Char('h') | KeyCode::Left => self.adjust_eq_band(-1.0),
            KeyCode::Char('l') | KeyCode::Right => self.adjust_eq_band(1.0),
            KeyCode::Char('0') | KeyCode::Char('r') => self.reset_equalizer(),
            _ => {}
        }
    }

    fn toggle_equalizer(&mut self) {
        let enabled = self.eq.toggle_enabled();
        self.persist_eq();
        self.status = if enabled {
            "Equalizer on".to_string()
        } else {
            "Equalizer off".to_string()
        };
    }

    fn cycle_eq_preset(&mut self, forward: bool) {
        let preset = self.eq.settings().preset.next(forward);
        self.eq.set_preset(preset);
        self.persist_eq();
        self.status = format!("EQ preset: {}", preset.name());
    }

    fn adjust_eq_band(&mut self, delta_db: f32) {
        let band = self.eq_cursor.min(BAND_COUNT - 1);
        self.eq.adjust_band(band, delta_db);
        let gain = self.eq.settings().gains[band];
        self.persist_eq();
        self.status = format!(
            "EQ {}: {:+.1} dB{}",
            crate::eq::BANDS[band].1,
            gain.clamp(MIN_GAIN_DB, MAX_GAIN_DB),
            if self.eq.settings().enabled {
                ""
            } else {
                " (EQ is off — press x)"
            }
        );
    }

    fn reset_equalizer(&mut self) {
        self.eq.reset_bands();
        self.persist_eq();
        self.status = "EQ reset to Flat".to_string();
    }

    fn persist_eq(&self) {
        let Some(path) = &self.config_file else {
            return;
        };
        if let Err(err) = crate::config::save_eq(path, &self.eq.settings()) {
            tracing::warn!("Could not save equalizer settings: {err:#}");
        }
    }

    /// Start a background fetch for the selected track's cover art. Repeated
    /// selections of the same track do not restart a load or replace a ready
    /// image.
    fn load_cover_art(&mut self, track: &Track) {
        let target = CoverArtTarget::Track {
            uri: track.uri.clone(),
        };
        if self.art_enabled {
            let saved = self
                .downloads
                .get(&track.uri)
                .and_then(|entry| self.downloads.cover_path(entry));
            if let Some(path) = saved {
                let identity = track
                    .art_url
                    .clone()
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                let already_loaded = {
                    let slot = self.cover_slot(&target);
                    slot.url() == Some(identity.as_str())
                        && (matches!(slot.status(), ArtStatus::Ready | ArtStatus::Loading)
                            || matches!(slot, CoverArt::Deferred { .. }))
                };
                if already_loaded {
                    return;
                }
                match art::load_cover(&path) {
                    Ok(image) => {
                        let size = self.art_size();
                        *self.cover_slot_mut(&target) = if size.width == 0 || size.height == 0 {
                            let thumbnail = art::build_thumbnail(&self.picker, &image);
                            CoverArt::deferred(identity, image, thumbnail)
                        } else {
                            match art::build_protocols(&self.picker, image.clone(), size) {
                                Ok((protocol, thumbnail)) => {
                                    CoverArt::ready(identity, image, protocol, thumbnail)
                                }
                                Err(err) => CoverArt::failed(identity, format!("{err:#}")),
                            }
                        };
                        return;
                    }
                    Err(err) => {
                        tracing::warn!("Could not read saved cover for {}: {err:#}", track.uri);
                    }
                }
            }
        }
        self.load_cover_art_url(target, track.art_url.clone());
    }

    /// Show the selected playlist's own cover image in the Details pane.
    fn load_selected_playlist_cover(&mut self) {
        if self.tab != Tab::Playlists {
            return;
        }
        let selected = self
            .list_state
            .selected()
            .and_then(|index| self.playlists.get(index))
            .cloned();
        let Some(playlist) = selected else {
            self.playlist_art = CoverArt::no_art();
            return;
        };
        self.load_cover_art_url(
            CoverArtTarget::Playlist {
                id: playlist.id.clone(),
            },
            playlist.art_url.clone(),
        );
    }

    /// Show the selected album's cover image in the Details pane.
    fn load_selected_album_cover(&mut self) {
        if self.tab != Tab::Albums {
            return;
        }
        let selected = self
            .list_state
            .selected()
            .and_then(|index| self.albums.get(index))
            .cloned();
        let Some(album) = selected else {
            self.album_art = CoverArt::no_art();
            return;
        };
        self.load_cover_art_url(
            CoverArtTarget::Album {
                id: album.id.clone(),
            },
            album.art_url.clone(),
        );
    }

    /// Show the selected artist's image in the Details pane.
    fn load_selected_artist_image(&mut self) {
        if self.tab != Tab::Artists {
            return;
        }
        let selected = self
            .list_state
            .selected()
            .and_then(|index| self.artists.get(index))
            .cloned();
        let Some(artist) = selected else {
            self.artist_art = CoverArt::no_art();
            return;
        };
        self.load_cover_art_url(
            CoverArtTarget::Artist {
                id: artist.id.clone(),
            },
            artist.art_url.clone(),
        );
    }

    fn cover_slot(&self, target: &CoverArtTarget) -> &CoverArt {
        match target {
            CoverArtTarget::Track { .. } => &self.art,
            CoverArtTarget::Playlist { .. } => &self.playlist_art,
            CoverArtTarget::Album { .. } => &self.album_art,
            CoverArtTarget::Artist { .. } => &self.artist_art,
        }
    }

    fn cover_slot_mut(&mut self, target: &CoverArtTarget) -> &mut CoverArt {
        match target {
            CoverArtTarget::Track { .. } => &mut self.art,
            CoverArtTarget::Playlist { .. } => &mut self.playlist_art,
            CoverArtTarget::Album { .. } => &mut self.album_art,
            CoverArtTarget::Artist { .. } => &mut self.artist_art,
        }
    }

    fn load_cover_art_url(&mut self, target: CoverArtTarget, url: Option<String>) {
        if !self.art_enabled {
            return;
        }
        let Some(url) = url else {
            *self.cover_slot_mut(&target) = CoverArt::no_art();
            return;
        };
        let already_loaded = {
            let slot = self.cover_slot(&target);
            slot.url() == Some(url.as_str())
                && (matches!(slot.status(), ArtStatus::Ready | ArtStatus::Loading)
                    || matches!(slot, CoverArt::Deferred { .. }))
        };
        if already_loaded {
            return;
        }

        *self.cover_slot_mut(&target) = CoverArt::loading(url.clone());
        let tx = self.tx.clone();
        let client = self.http_client.clone();
        let fetch_url = url.clone();
        tokio::spawn(async move {
            let result = art::fetch_image(&client, &fetch_url)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx
                .send(Action::CoverArtLoaded {
                    target,
                    url,
                    result,
                })
                .await;
        });
    }

    /// Make sure the persistent now-playing art matches the current track.
    /// Tab switches call this so a playlist cover can never leak into the
    /// Lyrics or Queue panes.
    fn sync_current_art(&mut self) {
        if !self.art_enabled {
            return;
        }
        let Some(np) = self.now_playing.as_ref() else {
            return;
        };
        let expected = np.track.art_url.as_deref();
        let matches = match (expected, self.art.url()) {
            (Some(want), Some(have)) => want == have,
            (None, None) => matches!(self.art.status(), ArtStatus::NoArt),
            _ => false,
        };
        if !matches {
            let track = np.track.clone();
            self.load_cover_art(&track);
        }
    }

    fn select_current(&mut self) {
        let index = self.list_state.selected();

        if self.tab == Tab::Playlists {
            if let Some(playlist) = index.and_then(|i| self.playlists.get(i)) {
                self.load_playlist_tracks(playlist.id.clone());
            }
            return;
        }

        let track = if self.tab == Tab::Downloads {
            // The left list contains offline playlists and group rows before the
            // individual tracks, so map the selected row back to a queue index.
            match index.and_then(|i| self.offline_items.get(i)).cloned() {
                Some(OfflineItem::Track { uri }) => {
                    let track_index = self.tracks.iter().position(|track| track.uri == uri);
                    self.offline_track_index = track_index.unwrap_or(self.offline_track_index);
                    self.tracks.get(self.offline_track_index).cloned()
                }
                Some(
                    OfflineItem::Album { .. }
                    | OfflineItem::Playlist { .. }
                    | OfflineItem::AllTracks,
                ) => {
                    self.offline_track_index = 0;
                    self.tracks.first().cloned()
                }
                None => None,
            }
        } else {
            index.and_then(|i| self.tracks.get(i)).cloned()
        };
        let Some(track) = track else { return };

        let volume = self.now_playing.as_ref().map_or(60, |np| np.volume);
        // Downloaded tracks play from disk, even while signed in. Demo mode has
        // neither backend and stays paused until Space is pressed.
        let playing = self.playback_mode == PlaybackMode::Controller
            || self.player.is_some()
            || self.downloads.contains(&track.uri);
        self.now_playing = Some(NowPlaying {
            track: track.clone(),
            position: Duration::ZERO,
            playing,
            volume,
        });
        // Wait for librespot's Playing event before advancing the online
        // clock; demo mode has no player event and starts its own clock here.
        self.position_anchor = None;
        // A new track starts with lyrics following playback again.
        self.lyrics_auto_scroll = true;
        self.lyric_cursor = 0;
        // Keep the queue cursor on whatever is now playing.
        self.queue_cursor = self.play_position();

        let was_online = self.playback_mode == PlaybackMode::Online;
        // A deliberate track change starts a fresh retry budget.
        self.load_attempts = 0;
        match self.play_track(&track, Duration::ZERO) {
            Ok(()) => {
                self.status = if self.playback_mode == PlaybackMode::Controller {
                    format!("Controlling playback: {}", track.title)
                } else if self.playback_mode == PlaybackMode::Offline {
                    format!("Playing offline copy: {}", track.title)
                } else if self.player.is_some() {
                    format!("Preparing: {}", track.title)
                } else {
                    if playing {
                        self.anchor_position(Duration::ZERO, Instant::now());
                    }
                    format!("Selected: {} (demo mode)", track.title)
                };
            }
            Err(err) => {
                if was_online {
                    self.playback_mode = PlaybackMode::Online;
                }
                if let Some(np) = &mut self.now_playing {
                    np.playing = false;
                }
                self.set_error(format!("Could not play track: {err}"));
            }
        }

        // Load UI metadata after the playback command is issued.
        self.load_cover_art(&track);
        self.fetch_lyrics(&track);
        self.preload_queue_translations();
    }

    fn toggle_play(&mut self) {
        let playing = self.now_playing.as_ref().is_some_and(|np| !np.playing);
        self.set_playing(playing);
    }

    /// Idempotent play/pause used by both keybindings and MPRIS controls.
    fn set_playing(&mut self, playing: bool) {
        if self.playback_mode == PlaybackMode::Controller {
            if self
                .now_playing
                .as_ref()
                .is_some_and(|np| np.playing == playing)
            {
                return;
            }
            if let Some(np) = &mut self.now_playing {
                np.playing = playing;
            }
            self.status = if playing {
                "Playing (controller)".to_string()
            } else {
                "Paused (controller)".to_string()
            };
            self.send_controller_command(crate::api::ControllerCommand::SetPlaying(playing));
            return;
        }
        let now = Instant::now();
        let anchored = if self.playback_mode == PlaybackMode::Online
            && self.now_playing.as_ref().is_some_and(|np| np.playing)
        {
            self.anchored_position(now)
        } else {
            None
        };
        let Some(np) = &mut self.now_playing else {
            return;
        };
        let current_position = anchored.unwrap_or(np.position);
        // An offline sink is empty after the file ends, so pressing play again
        // has to reload the file rather than just unpause an empty queue.
        let restart = playing
            && self.playback_mode == PlaybackMode::Offline
            && self
                .offline_player
                .as_ref()
                .is_some_and(OfflinePlayer::is_finished);
        // After a failed load, after the watchdog, or at the end of the queue,
        // librespot cannot be unpaused into `Loading`/`EndOfTrack`; it needs a
        // fresh `load` command with a verified audio key.
        let reload = playing && self.playback_mode == PlaybackMode::Online && self.needs_reload;
        if np.playing == playing && !restart && !reload {
            return;
        }
        np.playing = playing;
        np.position = current_position;
        let track = np.track.clone();
        if self.playback_mode == PlaybackMode::Online && !reload {
            if playing {
                self.anchor_position(current_position, now);
            } else {
                self.position_anchor = None;
            }
        }
        if restart {
            if let Err(err) = self.play_track(&track, Duration::ZERO) {
                if let Some(np) = &mut self.now_playing {
                    np.playing = false;
                }
                self.set_error(format!("Could not restart offline track: {err:#}"));
                return;
            }
        } else if reload {
            self.load_attempts = 0;
            self.start_online_load(&track.uri, current_position);
        } else if self.playback_mode == PlaybackMode::Offline {
            if let Some(player) = &self.offline_player {
                if playing {
                    player.play();
                } else {
                    player.pause();
                }
            }
        } else if let Some(player) = &self.player {
            if playing {
                player.play();
            } else {
                player.pause();
            }
        }
        self.status = if reload {
            format!("Preparing: {}", track.title)
        } else if playing {
            "Playing".to_string()
        } else {
            "Paused".to_string()
        };
    }

    /// Position of the selected track in the current playback order.
    fn play_position(&self) -> usize {
        let selected = if self.tab == Tab::Downloads {
            Some(self.offline_track_index)
        } else {
            self.list_state.selected()
        };
        self.play_order
            .iter()
            .position(|&index| Some(index) == selected)
            .unwrap_or(0)
    }

    /// Point playback at a track index without confusing the Offline tab's
    /// group rows with tracks.
    fn set_queue_track_index(&mut self, track_index: usize) {
        if self.tab == Tab::Downloads {
            self.offline_track_index = track_index;
            if let Some(track) = self.tracks.get(track_index) {
                let uri = track.uri.clone();
                self.select_downloads_row_for_uri(&uri);
            }
        } else {
            self.list_state.select(Some(track_index));
        }
    }

    fn next_track(&mut self) {
        if self.playback_mode == PlaybackMode::Controller {
            self.send_controller_command(crate::api::ControllerCommand::Next);
            return;
        }
        if self.tracks.is_empty() {
            return;
        }
        if self.play_order.len() != self.tracks.len() {
            self.build_play_order();
        }
        let next = (self.play_position() + 1) % self.play_order.len();
        let track_index = self.play_order[next];
        self.set_queue_track_index(track_index);
        self.select_current();
    }

    fn next_track_in_queue(&self) -> Option<Track> {
        if self.tracks.is_empty() {
            return None;
        }
        let mut order = self.play_order.clone();
        if order.len() != self.tracks.len() {
            order = (0..self.tracks.len()).collect();
        }
        let pos = order
            .iter()
            .position(|&index| {
                Some(index) == {
                    if self.tab == Tab::Downloads {
                        Some(self.offline_track_index)
                    } else {
                        self.list_state.selected()
                    }
                }
            })
            .unwrap_or(0);
        let next = (pos + 1) % order.len();
        let at_last = pos + 1 >= order.len();
        if at_last && self.repeat == RepeatMode::Off {
            return None;
        }
        if at_last && self.repeat == RepeatMode::One {
            return self.now_playing.as_ref().map(|np| np.track.clone());
        }
        order
            .get(next)
            .and_then(|&idx| self.tracks.get(idx).cloned())
    }

    fn preload_next_track(&self) {
        if self.playback_mode != PlaybackMode::Online {
            return;
        }
        let Some(player) = &self.player else { return };
        let Some(next) = self.next_track_in_queue() else {
            return;
        };
        if self
            .now_playing
            .as_ref()
            .is_some_and(|np| np.track.uri == next.uri)
        {
            return;
        }
        if let Err(err) = player.preload_uri(&next.uri) {
            tracing::debug!("preload skipped for {}: {err:#}", next.uri);
        }
    }

    fn prev_track(&mut self) {
        if self.playback_mode == PlaybackMode::Controller {
            self.send_controller_command(crate::api::ControllerCommand::Previous);
            return;
        }
        if self.tracks.is_empty() {
            return;
        }
        if self.play_order.len() != self.tracks.len() {
            self.build_play_order();
        }
        let position = self.play_position();
        let prev = if position == 0 {
            self.play_order.len() - 1
        } else {
            position - 1
        };
        let track_index = self.play_order[prev];
        self.set_queue_track_index(track_index);
        self.select_current();
    }

    /// Relative seek, in seconds (used by the left/right keybindings).
    fn seek(&mut self, seconds: i64) {
        self.seek_millis(seconds.saturating_mul(1000));
    }

    /// Relative seek, in milliseconds (used by MPRIS `Seek`).
    fn seek_millis(&mut self, delta_ms: i64) {
        let Some(np) = &self.now_playing else { return };
        let current = np.position.as_millis() as i64;
        let target =
            (current.saturating_add(delta_ms)).clamp(0, np.track.duration.as_millis() as i64);
        self.seek_to(target as u64);
    }

    /// Absolute seek to a position within the current track.
    fn seek_to(&mut self, position_ms: u64) {
        if self.playback_mode == PlaybackMode::Controller {
            let target = {
                let Some(np) = &mut self.now_playing else {
                    return;
                };
                np.position = Duration::from_millis(position_ms).min(np.track.duration);
                np.position
            };
            self.status = format!("Seek to {:.0}s (controller)", target.as_secs_f64());
            self.sync_lyric_cursor();
            self.send_controller_command(crate::api::ControllerCommand::Seek(target));
            return;
        }
        let now = Instant::now();
        let (target, playing) = {
            let Some(np) = &self.now_playing else {
                return;
            };
            (
                Duration::from_millis(position_ms).min(np.track.duration),
                np.playing,
            )
        };
        let mut actual_position = None;
        if self.playback_mode == PlaybackMode::Offline {
            if let Some(player) = &self.offline_player {
                if let Err(err) = player.seek(target) {
                    self.set_error(format!("Seek failed: {err:#}"));
                    return;
                }
                // rodio reports where the decoder actually landed.
                actual_position = Some(player.position());
            }
        } else if let Some(player) = &self.player {
            player.seek(target.as_millis().min(u128::from(u32::MAX)) as u32);
        }
        if self.playback_mode == PlaybackMode::Online && playing {
            self.position_anchor = Some(PositionAnchor {
                at: now,
                position: target,
            });
        } else {
            self.position_anchor = None;
        }
        if let Some(np) = &mut self.now_playing {
            np.position = actual_position.unwrap_or(target);
        }
        self.status = format!("Seek to {:.0}s", target.as_secs_f64());
        self.sync_lyric_cursor();
    }

    fn adjust_volume(&mut self, delta: i16) {
        let Some(np) = &self.now_playing else { return };
        let next = (np.volume as i16 + delta).clamp(0, 100) as u8;
        self.set_volume_percent(next);
    }

    /// Set volume in percent, shared by keybindings and MPRIS.
    fn set_volume_percent(&mut self, percent: u8) {
        let Some(np) = &mut self.now_playing else {
            return;
        };
        let percent = percent.min(100);
        if np.volume == percent {
            return;
        }
        np.volume = percent;
        if self.playback_mode == PlaybackMode::Controller {
            self.status = format!("Volume: {}% (controller)", percent);
            self.send_controller_command(crate::api::ControllerCommand::Volume(percent));
            return;
        }
        if self.playback_mode == PlaybackMode::Offline {
            if let Some(player) = &self.offline_player {
                player.set_volume(percent);
            }
        } else if let Some(player) = &self.player {
            player.set_volume(u16::from(percent));
        }
        self.status = format!("Volume: {}%", percent);
    }

    /// Start playing a track by URI (used by MPRIS `OpenUri`).
    fn play_uri(&mut self, uri: &str) {
        if self.playback_mode == PlaybackMode::Controller
            && let Some(track) = self.controller_queue.iter().find(|track| track.uri == uri)
        {
            self.send_controller_command(crate::api::ControllerCommand::StartUris(vec![
                uri.to_string(),
            ]));
            self.status = format!("Controlling playback: {}", track.title);
            return;
        }
        let Some(index) = self.tracks.iter().position(|track| track.uri == uri) else {
            self.status = format!("Unknown track: {uri}");
            return;
        };
        self.list_state.select(Some(index));
        self.select_current();
    }

    /// Route playback to the offline file when one exists, otherwise stream.
    fn play_track(&mut self, track: &Track, position: Duration) -> Result<()> {
        if self.playback_mode == PlaybackMode::Controller {
            // Never create a local player or rodio sink in controller mode: the
            // active Spotify device remains the only thing producing audio.
            self.send_controller_command(crate::api::ControllerCommand::StartUris(vec![
                track.uri.clone(),
            ]));
            self.status = format!("Controlling playback: {}", track.title);
            return Ok(());
        }
        let volume = self.now_playing.as_ref().map_or(60, |np| np.volume);
        if let Some(entry) = self.downloads.get(&track.uri).cloned() {
            let path = self.downloads.audio_path(&entry);
            if self.offline_player.is_none() {
                match OfflinePlayer::new(self.eq.clone()) {
                    Ok(player) => self.offline_player = Some(player),
                    Err(err) if self.player.is_some() => {
                        tracing::warn!("No local audio device; streaming instead: {err:#}");
                    }
                    Err(err) => return Err(err),
                }
            }
            if let Some(player) = self.offline_player.as_ref() {
                match player.play_file(&path, position) {
                    Ok(()) => {
                        player.set_volume(volume);
                        self.playback_mode = PlaybackMode::Offline;
                        self.offline_end_handled = false;
                        return Ok(());
                    }
                    // The index can still hold a file deleted after startup or
                    // one that fails to decode. A signed-in session can play
                    // the track online instead of leaving it permanently stuck.
                    Err(err) if self.player.is_some() => {
                        tracing::warn!(
                            "Could not play downloaded copy {}; streaming instead: {err:#}",
                            path.display()
                        );
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        if self.player.is_some() {
            self.start_online_load(&track.uri, position);
            self.playback_mode = PlaybackMode::Online;
            self.offline_end_handled = false;
        }
        Ok(())
    }

    pub fn search_tracks(&self, query: String) {
        let Some(client) = self.api_client.clone() else {
            self.send(Action::Error("Not signed in".to_string()));
            return;
        };
        let tx = self.tx.clone();
        let request_id = self.search_request_id;
        tokio::spawn(async move {
            let result = crate::api::search_tracks(&client, &query)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::SearchResults { request_id, result }).await;
        });
    }

    pub fn search_albums(&self, query: String) {
        let Some(client) = self.api_client.clone() else {
            self.send(Action::Error("Not signed in".to_string()));
            return;
        };
        let tx = self.tx.clone();
        let request_id = self.search_request_id;
        tokio::spawn(async move {
            let result = crate::api::search_albums(&client, &query)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx
                .send(Action::AlbumSearchResults { request_id, result })
                .await;
        });
    }

    pub fn search_artists(&self, query: String) {
        let Some(client) = self.api_client.clone() else {
            self.send(Action::Error("Not signed in".to_string()));
            return;
        };
        let tx = self.tx.clone();
        let request_id = self.search_request_id;
        tokio::spawn(async move {
            let result = crate::api::search_artists(&client, &query)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx
                .send(Action::ArtistSearchResults { request_id, result })
                .await;
        });
    }

    pub fn load_album_details(&self, album_id: String) {
        let Some(client) = self.api_client.clone() else {
            self.send(Action::Error("Not signed in".to_string()));
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = crate::api::album_details(&client, &album_id)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::AlbumDetailsLoaded(result)).await;
        });
    }

    pub fn load_artist_details(&self, artist_id: String) {
        let Some(client) = self.api_client.clone() else {
            self.send(Action::Error("Not signed in".to_string()));
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = crate::api::artist_details(&client, &artist_id)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::ArtistDetailsLoaded(result)).await;
        });
    }

    pub fn load_playlists(&self) {
        let Some(client) = self.api_client.clone() else {
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = crate::api::current_user_playlists_page(&client, 0, 50)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx
                .send(Action::PlaylistsPageLoaded { offset: 0, result })
                .await;
        });
    }

    fn load_playlists_page(&self, offset: u32) {
        let Some(client) = self.api_client.clone() else {
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = crate::api::current_user_playlists_page(&client, offset, 50)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx
                .send(Action::PlaylistsPageLoaded { offset, result })
                .await;
        });
    }

    pub fn load_playlist_tracks(&self, playlist_id: String) {
        let Some(client) = self.api_client.clone() else {
            return;
        };
        let tx = self.tx.clone();
        self.send(Action::Loading("Loading playlist tracks...".to_string()));
        tokio::spawn(async move {
            let result = crate::api::playlist_details(&client, &playlist_id)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::PlaylistDetailsLoaded(result)).await;
        });
    }

    pub fn load_liked_songs(&self) {
        let Some(client) = self.api_client.clone() else {
            self.send(Action::Error("Not signed in".to_string()));
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = crate::api::liked_songs(&client)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::LikedSongsLoaded(result)).await;
        });
    }

    /// Preload lyrics and their English translations for upcoming queue tracks
    /// so skipping to the next song shows translated lyrics immediately.
    /// Only runs while signed in with translation enabled: no background
    /// network work in offline/demo mode or when translations are off.
    pub fn preload_queue_translations(&self) {
        if !self.translate_lyrics || self.api_client.is_none() {
            return;
        }
        enum Job {
            Fetch {
                track: Track,
            },
            Translate {
                uri: String,
                lyrics: crate::lyrics::Lyrics,
            },
        }
        let mut jobs = Vec::new();
        {
            let mut in_flight = self
                .preload_in_flight
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            for track in self.upcoming_queue_tracks() {
                if in_flight.contains(&track.uri) {
                    continue;
                }
                let job = match self.lyrics.get(&track.uri) {
                    Some(lyrics) if !self.translations.contains_key(&track.uri) => Job::Translate {
                        uri: track.uri.clone(),
                        lyrics: lyrics.clone(),
                    },
                    None if !self.no_lyrics.contains(&track.uri) => Job::Fetch { track },
                    _ => continue,
                };
                let uri = match &job {
                    Job::Fetch { track } => &track.uri,
                    Job::Translate { uri, .. } => uri,
                };
                in_flight.insert(uri.clone());
                jobs.push(job);
            }
        }
        if jobs.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        let http = self.http_client.clone();
        let in_flight = self.preload_in_flight.clone();
        tokio::spawn(async move {
            futures::stream::iter(jobs)
                .for_each_concurrent(3, |job| {
                    let tx = tx.clone();
                    let http = http.clone();
                    let in_flight = in_flight.clone();
                    async move {
                        let (uri, lyrics) = match job {
                            Job::Fetch { track } => {
                                let uri = track.uri.clone();
                                let result = crate::lyrics::fetch(&http, &track)
                                    .await
                                    .map_err(|err| format!("{err:#}"));
                                let lyrics = result.as_ref().ok().and_then(|l| l.clone());
                                let _ = tx
                                    .send(Action::QueueLyricsLoaded {
                                        uri: uri.clone(),
                                        result,
                                    })
                                    .await;
                                (uri, lyrics)
                            }
                            Job::Translate { uri, lyrics } => (uri, Some(lyrics)),
                        };
                        if let Some(lyrics) = lyrics {
                            let result = crate::lyrics::translate_lines(&http, &lyrics.lines, "en")
                                .await
                                .map_err(|err| format!("{err:#}"));
                            let _ = tx
                                .send(Action::QueueTranslationLoaded {
                                    uri: uri.clone(),
                                    result,
                                })
                                .await;
                        }
                        in_flight
                            .lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .remove(&uri);
                    }
                })
                .await;
        });
    }

    /// Upcoming tracks in the active queue, starting just after the current
    /// song. In controller mode this is Spotify's queue; otherwise the local
    /// play order is used.
    fn upcoming_queue_tracks(&self) -> Vec<Track> {
        let current_uri = self.now_playing.as_ref().map(|np| np.track.uri.as_str());
        if self.playback_mode == PlaybackMode::Controller {
            let start = current_uri
                .and_then(|uri| self.controller_queue.iter().position(|t| t.uri == uri))
                .map(|pos| pos + 1)
                .unwrap_or(0);
            return self
                .controller_queue
                .iter()
                .skip(start)
                .filter(|track| Some(track.uri.as_str()) != current_uri)
                .take(QUEUE_PRELOAD_LIMIT)
                .cloned()
                .collect();
        }
        let order = if self.play_order.len() == self.tracks.len() {
            self.play_order.clone()
        } else {
            (0..self.tracks.len()).collect()
        };
        let start = current_uri
            .and_then(|uri| {
                order
                    .iter()
                    .position(|&idx| self.tracks.get(idx).is_some_and(|t| t.uri == uri))
            })
            .map(|pos| pos + 1)
            .unwrap_or_else(|| self.play_position().min(order.len()));
        order
            .into_iter()
            .skip(start)
            .filter_map(|idx| self.tracks.get(idx).cloned())
            .filter(|track| Some(track.uri.as_str()) != current_uri)
            .take(QUEUE_PRELOAD_LIMIT)
            .collect()
    }

    pub fn fetch_lyrics(&mut self, track: &Track) {
        if self
            .preload_in_flight
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .contains(&track.uri)
        {
            return;
        }
        if self.lyrics.contains_key(&track.uri) {
            if self.translate_lyrics && !self.translations.contains_key(&track.uri) {
                self.fetch_translation(&track.uri);
            }
            return;
        }
        if self.no_lyrics.contains(&track.uri) {
            self.status = "No lyrics found for this track (cached)".to_string();
            return;
        }
        self.lyrics_loading = true;
        self.lyric_cursor = 0;
        let tx = self.tx.clone();
        let uri = track.uri.clone();
        let track = track.clone();
        tokio::spawn(async move {
            let client = reqwest::Client::new();
            let result = crate::lyrics::fetch(&client, &track)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::LyricsLoaded { uri, result }).await;
        });
    }

    /// Translate the current track's lyrics to English in the background.
    pub fn fetch_translation(&mut self, uri: &str) {
        let Some(lyrics) = self.lyrics.get(uri).cloned() else {
            self.translate_lyrics = false;
            self.status = "Lyrics are not loaded yet".to_string();
            return;
        };
        if self.translations.contains_key(uri) {
            // Downloaded tracks already carry a saved translation.
            self.status = "Translation on".to_string();
            return;
        }
        if self
            .preload_in_flight
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .contains(uri)
        {
            // The queue preloader is already translating this track; its result
            // arrives as `Action::QueueTranslationLoaded`.
            self.translation_loading = true;
            self.status = "Translating lyrics...".to_string();
            return;
        }
        self.translation_loading = true;
        self.status = "Translating lyrics...".to_string();
        let tx = self.tx.clone();
        let uri = uri.to_string();
        tokio::spawn(async move {
            let client = reqwest::Client::new();
            let result = crate::lyrics::translate_lines(&client, &lyrics.lines, "en")
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Action::TranslationsLoaded { uri, result }).await;
        });
    }

    pub fn send(&self, action: Action) {
        let _ = self.tx.try_send(action);
    }
}

pub fn format_duration(duration: Duration) -> String {
    let total = duration.as_secs();
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// Line where the lyrics view starts. In follow mode the active line is kept
/// near the middle; in manual mode the stored scroll offset is used.
pub fn lyric_scroll_offset(
    active: Option<usize>,
    cursor: Option<usize>,
    line_count: usize,
    auto_scroll: bool,
    height: usize,
) -> usize {
    let max_offset = line_count.saturating_sub(height);
    let focus = if auto_scroll {
        active
    } else {
        cursor.or(active)
    };
    focus
        .unwrap_or(0)
        .saturating_sub(height / 2)
        .min(max_offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_app() -> App {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        App::new(tx, Picker::halfblocks(), None)
    }

    fn demo_tracks() -> Vec<Track> {
        (0..5)
            .map(|i| Track {
                title: format!("Track {i}"),
                artist: "Artist".into(),
                album: "Album".into(),
                duration: Duration::from_secs(120),
                uri: format!("spotify:track:test{i}"),
                art_url: None,
                added_by: Some("Test User".into()),
            })
            .collect()
    }

    fn demo_playlist(id: &str, name: &str) -> Playlist {
        Playlist {
            id: id.to_string(),
            name: name.to_string(),
            description: String::new(),
            track_count: Some(2),
            owner: Some("Alice".to_string()),
            collaborative: true,
            is_public: Some(false),
            contributors: vec!["Alice".into(), "Bob".into()],
            art_url: None,
            snapshot_id: "snapshot-1".to_string(),
        }
    }

    #[tokio::test]
    async fn shuffle_visits_every_track_and_starts_from_current() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        for track in &app.tracks {
            app.lyrics.insert(
                track.uri.clone(),
                crate::lyrics::Lyrics {
                    lines: Vec::new(),
                    synced: true,
                    source: "test".into(),
                },
            );
        }
        app.list_state.select(Some(2));
        app.now_playing = Some(NowPlaying {
            track: app.tracks[2].clone(),
            position: Duration::ZERO,
            playing: false,
            volume: 60,
        });

        app.toggle_shuffle();
        assert!(app.shuffle);
        assert_eq!(app.play_order.len(), app.tracks.len());
        assert_eq!(app.play_order[0], 2);

        let mut seen = std::collections::HashSet::new();
        for _ in 0..app.tracks.len() {
            seen.insert(app.list_state.selected().unwrap());
            app.next_track();
        }
        assert_eq!(seen.len(), app.tracks.len());
        assert_eq!(app.list_state.selected().unwrap(), 2);
    }

    #[tokio::test]
    async fn normal_order_wraps_in_both_directions() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        app.next_track();
        assert_eq!(app.list_state.selected(), Some(1));
        app.prev_track();
        assert_eq!(app.list_state.selected(), Some(0));
        app.prev_track();
        assert_eq!(app.list_state.selected(), Some(4));
    }

    #[test]
    fn queue_reorder_swaps_tracks_and_follows_cursor() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        assert_eq!(app.play_order, vec![0, 1, 2, 3, 4]);

        app.queue_cursor = 3;
        app.reorder_queue(-1);
        assert_eq!(app.play_order, vec![0, 1, 3, 2, 4]);
        assert_eq!(app.queue_cursor, 2);

        app.reorder_queue(1);
        assert_eq!(app.play_order, vec![0, 1, 2, 3, 4]);
        assert_eq!(app.queue_cursor, 3);

        app.queue_cursor = 0;
        app.reorder_queue(-1);
        assert_eq!(app.play_order, vec![0, 1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn playing_a_queue_item_keeps_cursor_on_current_track() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        for track in &app.tracks {
            app.lyrics.insert(
                track.uri.clone(),
                crate::lyrics::Lyrics {
                    lines: Vec::new(),
                    synced: true,
                    source: "test".into(),
                },
            );
        }
        app.play_order.swap(0, 3);

        app.queue_cursor = 2;
        app.play_queue_item();
        assert_eq!(
            app.now_playing.as_ref().unwrap().track.uri,
            "spotify:track:test2"
        );
        assert_eq!(app.queue_cursor, 2);

        app.next_track();
        assert_eq!(
            app.now_playing.as_ref().unwrap().track.uri,
            "spotify:track:test0"
        );
        assert_eq!(app.queue_cursor, 3);
    }

    #[test]
    fn lyric_scroll_follows_active_line_or_selected_cursor() {
        assert_eq!(lyric_scroll_offset(Some(15), Some(15), 20, true, 10), 10);
        assert_eq!(lyric_scroll_offset(Some(3), Some(3), 20, true, 10), 0);
        assert_eq!(lyric_scroll_offset(Some(15), Some(18), 20, false, 10), 10);
    }

    #[tokio::test]
    async fn lyric_keys_select_and_jump() {
        let mut app = test_app();
        app.tab = Tab::Lyrics;
        app.now_playing = Some(NowPlaying {
            track: demo_tracks()[0].clone(),
            position: Duration::from_secs(1),
            playing: false,
            volume: 60,
        });
        app.lyrics.insert(
            "spotify:track:test0".to_string(),
            crate::lyrics::Lyrics {
                lines: vec![
                    crate::lyrics::LyricLine {
                        time: Duration::from_secs(0),
                        text: "intro".into(),
                    },
                    crate::lyrics::LyricLine {
                        time: Duration::from_secs(30),
                        text: "verse".into(),
                    },
                    crate::lyrics::LyricLine {
                        time: Duration::from_secs(60),
                        text: "chorus".into(),
                    },
                ],
                synced: true,
                source: "test".into(),
            },
        );
        app.sync_lyric_cursor();
        assert_eq!(app.lyric_cursor, 0);

        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.lyric_cursor, 1);
        assert!(!app.lyrics_auto_scroll);

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().position,
            Duration::from_secs(30)
        );
        assert!(app.lyrics_auto_scroll);
    }

    #[tokio::test]
    async fn jump_to_lyric_seeks_to_selected_line() {
        let mut app = test_app();
        app.now_playing = Some(NowPlaying {
            track: demo_tracks()[0].clone(),
            position: Duration::from_secs(5),
            playing: true,
            volume: 60,
        });
        app.lyrics.insert(
            "spotify:track:test0".to_string(),
            crate::lyrics::Lyrics {
                lines: vec![
                    crate::lyrics::LyricLine {
                        time: Duration::from_secs(2),
                        text: "first".into(),
                    },
                    crate::lyrics::LyricLine {
                        time: Duration::from_secs(37),
                        text: "chorus".into(),
                    },
                ],
                synced: true,
                source: "test".into(),
            },
        );

        app.lyric_cursor = 1;
        app.lyrics_auto_scroll = false;
        app.jump_to_lyric();
        assert_eq!(
            app.now_playing.as_ref().unwrap().position,
            Duration::from_secs(37)
        );
        assert!(app.lyrics_auto_scroll);
        assert!(app.status.contains("Jumped to 00:37"));
    }

    #[test]
    fn mpris_state_snapshot_matches_now_playing() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        app.now_playing = Some(NowPlaying {
            track: app.tracks[1].clone(),
            position: Duration::from_secs(12),
            playing: true,
            volume: 40,
        });
        app.shuffle = true;

        let state = app.mpris_state();
        let track = state.track.unwrap();
        assert_eq!(track.uri, "spotify:track:test1");
        assert_eq!(track.title, "Track 1");
        assert_eq!(track.artist, "Artist");
        assert_eq!(track.album, "Album");
        assert_eq!(track.duration, Duration::from_secs(120));
        assert_eq!(state.position, Duration::from_secs(12));
        assert!(state.playing);
        assert_eq!(state.volume, 0.4);
        assert!(state.shuffle);
    }

    #[test]
    fn discord_presence_toggle_reports_availability() {
        let mut app = test_app();
        app.handle_key(KeyEvent::from(KeyCode::Char('P'))).unwrap();
        assert!(!app.discord_presence_enabled);
        assert!(app.status.contains("unavailable"));

        app.discord_presence_available = true;
        app.discord_presence_enabled = true;
        app.handle_key(KeyEvent::from(KeyCode::Char('P'))).unwrap();
        assert!(!app.discord_presence_enabled);
        assert_eq!(app.status, "Discord Rich Presence off");
        app.handle_key(KeyEvent::from(KeyCode::Char('P'))).unwrap();
        assert!(app.discord_presence_enabled);
        assert_eq!(app.status, "Discord Rich Presence on");
    }

    #[tokio::test]
    async fn mpris_controls_drive_playback() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        for track in &app.tracks {
            app.lyrics.insert(
                track.uri.clone(),
                crate::lyrics::Lyrics {
                    lines: Vec::new(),
                    synced: true,
                    source: "test".into(),
                },
            );
        }
        app.now_playing = Some(NowPlaying {
            track: app.tracks[0].clone(),
            position: Duration::from_secs(10),
            playing: false,
            volume: 50,
        });

        app.handle_action(Action::MprisPlay).unwrap();
        assert!(app.now_playing.as_ref().unwrap().playing);
        app.handle_action(Action::MprisPlay).unwrap(); // idempotent
        assert!(app.now_playing.as_ref().unwrap().playing);
        app.handle_action(Action::MprisPlayPause).unwrap();
        assert!(!app.now_playing.as_ref().unwrap().playing);
        app.handle_action(Action::MprisPlayPause).unwrap();
        assert!(app.now_playing.as_ref().unwrap().playing);

        app.handle_action(Action::MprisSeek(-4_000)).unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().position,
            Duration::from_secs(6)
        );
        app.handle_action(Action::MprisSeek(2_000)).unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().position,
            Duration::from_secs(8)
        );

        // A stale SetPosition from another track must be ignored.
        app.handle_action(Action::MprisSetPosition {
            track: crate::mpris::track_id("spotify:track:other"),
            position_ms: 99_000,
        })
        .unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().position,
            Duration::from_secs(8)
        );
        app.handle_action(Action::MprisSetPosition {
            track: crate::mpris::track_id("spotify:track:test0"),
            position_ms: 30_000,
        })
        .unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().position,
            Duration::from_secs(30)
        );

        app.handle_action(Action::MprisSetVolume(0.25)).unwrap();
        assert_eq!(app.now_playing.as_ref().unwrap().volume, 25);
        app.handle_action(Action::MprisSetVolume(2.0)).unwrap();
        assert_eq!(app.now_playing.as_ref().unwrap().volume, 100);

        app.handle_action(Action::MprisSetShuffle(true)).unwrap();
        assert!(app.shuffle);
        app.handle_action(Action::MprisSetShuffle(false)).unwrap();
        assert!(!app.shuffle);

        app.handle_action(Action::MprisNext).unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().track.uri,
            "spotify:track:test1"
        );
        app.handle_action(Action::MprisPrev).unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().track.uri,
            "spotify:track:test0"
        );

        app.handle_action(Action::MprisOpenUri("spotify:track:test3".into()))
            .unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().track.uri,
            "spotify:track:test3"
        );
        app.handle_action(Action::MprisOpenUri("spotify:track:missing".into()))
            .unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().track.uri,
            "spotify:track:test3"
        );
        assert!(app.status.contains("Unknown track"));

        app.handle_action(Action::MprisQuit).unwrap();
        assert!(!app.running);
    }

    #[test]
    fn mpris_state_includes_cover_art_url() {
        let mut app = test_app();
        let mut track = demo_tracks()[0].clone();
        track.art_url = Some("https://example.com/cover.jpg".to_string());
        app.now_playing = Some(NowPlaying {
            track,
            position: Duration::ZERO,
            playing: false,
            volume: 60,
        });

        let state = app.mpris_state();
        assert_eq!(
            state.track.unwrap().art_url.as_deref(),
            Some("https://example.com/cover.jpg")
        );
    }

    #[test]
    fn cover_art_toggle_disables_and_restores() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        app.now_playing = Some(NowPlaying {
            track: app.tracks[0].clone(),
            position: Duration::ZERO,
            playing: false,
            volume: 60,
        });

        let c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE);
        app.handle_key(c.clone()).unwrap();
        assert!(!app.art_enabled);
        assert_eq!(app.art.status(), ArtStatus::Disabled);
        assert!(app.status.contains("hidden"));

        app.handle_key(c).unwrap();
        assert!(app.art_enabled);
        assert_eq!(app.art.status(), ArtStatus::NoArt);
    }

    #[test]
    fn cover_art_failure_shows_placeholder_without_erroring() {
        let mut app = test_app();
        let mut track = demo_tracks()[0].clone();
        track.art_url = Some("https://example.com/cover.jpg".to_string());
        app.now_playing = Some(NowPlaying {
            track,
            position: Duration::ZERO,
            playing: false,
            volume: 60,
        });

        app.handle_action(Action::CoverArtLoaded {
            target: CoverArtTarget::Track {
                uri: demo_tracks()[0].uri.clone(),
            },
            url: "https://example.com/cover.jpg".to_string(),
            result: Result::<image::DynamicImage, String>::Err("offline".to_string()),
        })
        .unwrap();

        assert_eq!(app.art.status(), ArtStatus::Failed);
        assert!(app.art.placeholder_lines()[1].contains("offline"));
        assert!(app.error.is_none());
    }

    #[tokio::test]
    async fn playlist_cover_never_replaces_current_track_art() {
        let mut app = test_app();
        let mut track = demo_tracks()[0].clone();
        track.art_url = Some("https://example.com/track.jpg".to_string());
        app.now_playing = Some(NowPlaying {
            track,
            position: Duration::ZERO,
            playing: false,
            volume: 60,
        });
        app.art = CoverArt::loading("https://example.com/track.jpg");

        let mut playlist = demo_playlist("id-1", "Road Trip");
        playlist.art_url = Some("https://example.com/playlist.jpg".to_string());
        app.tab = Tab::Playlists;
        app.playlists = vec![playlist];
        app.list_state.select(Some(0));
        app.load_selected_playlist_cover();
        assert_eq!(
            app.playlist_art.url(),
            Some("https://example.com/playlist.jpg")
        );

        // Switching to Lyrics keeps the current song's image even though the
        // Playlists pane was showing a different cover a moment earlier.
        let lyrics = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE);
        app.handle_key(lyrics).unwrap();
        assert_eq!(app.tab, Tab::Lyrics);
        assert_eq!(app.art.url(), Some("https://example.com/track.jpg"));

        app.handle_action(Action::CoverArtLoaded {
            target: CoverArtTarget::Playlist {
                id: "id-1".to_string(),
            },
            url: "https://example.com/playlist.jpg".to_string(),
            result: Result::<image::DynamicImage, String>::Err("boom".to_string()),
        })
        .unwrap();
        assert_eq!(app.playlist_art.status(), ArtStatus::Failed);
        assert_eq!(app.art.url(), Some("https://example.com/track.jpg"));
        assert_eq!(app.art.status(), ArtStatus::Loading);
    }

    #[test]
    fn playlist_name_prompt_edits_and_cancels() {
        let mut app = test_app();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        app.handle_key(key(KeyCode::Char('N'))).unwrap();
        assert!(matches!(app.prompt, Some(PromptKind::NewPlaylist)));
        for c in "Mixtape".chars() {
            app.handle_key(key(KeyCode::Char(c))).unwrap();
        }
        app.handle_key(key(KeyCode::Backspace)).unwrap();
        assert_eq!(app.prompt_input, "Mixtap");

        // No API client in tests: submitting reports that sign-in is required
        // instead of issuing a request.
        app.handle_key(key(KeyCode::Enter)).unwrap();
        assert!(app.prompt.is_none());
        assert!(app.prompt_input.is_empty());
        assert!(app.status.contains("Sign in"));

        app.tab = Tab::Playlists;
        app.playlists = vec![demo_playlist("id-1", "Road Trip")];
        app.list_state.select(Some(0));
        app.handle_key(key(KeyCode::Char('R'))).unwrap();
        assert!(matches!(
            app.prompt,
            Some(PromptKind::RenamePlaylist { ref id }) if id == "id-1"
        ));
        assert_eq!(app.prompt_input, "Road Trip");

        app.handle_key(key(KeyCode::Esc)).unwrap();
        assert!(app.prompt.is_none());
        assert!(app.prompt_input.is_empty());
    }

    #[test]
    fn playlist_edits_stage_locally_and_discard_restores() {
        let mut app = test_app();
        let original = demo_tracks();
        app.playlists = vec![demo_playlist("id-1", "Road Trip")];
        app.current_playlist_id = Some("id-1".into());
        app.set_tracks(original.clone());
        app.ensure_playlist_draft();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        app.handle_key(key(KeyCode::Char('J'))).unwrap();
        assert_eq!(app.tracks[0].uri, "spotify:track:test1");
        assert_eq!(app.list_state.selected(), Some(1));
        assert!(app.playlist_is_dirty());

        app.handle_key(key(KeyCode::Char('X'))).unwrap();
        assert_eq!(app.tracks.len(), original.len() - 1);

        app.tab = Tab::Playlists;
        app.handle_key(key(KeyCode::Char('R'))).unwrap();
        app.prompt_input.clear();
        for c in "Mix".chars() {
            app.handle_key(key(KeyCode::Char(c))).unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(app.active_playlist_draft().unwrap().name, "Mix");
        assert_eq!(app.playlists[0].name, "Mix");

        // No client in tests, so save is refused without losing the draft.
        app.handle_key(key(KeyCode::Char('S'))).unwrap();
        assert!(app.status.contains("Sign in"));
        assert!(app.playlist_is_dirty());

        app.handle_key(key(KeyCode::Char('D'))).unwrap();
        assert!(!app.playlist_is_dirty());
        assert!(app.playlist_drafts.is_empty());
        assert_eq!(app.playlists[0].name, "Road Trip");
        assert_eq!(
            app.tracks
                .iter()
                .map(|t| t.uri.as_str())
                .collect::<Vec<_>>(),
            original.iter().map(|t| t.uri.as_str()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn add_to_playlist_picker_navigates_and_cancels() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        app.playlists = vec![
            demo_playlist("id-1", "Road Trip"),
            demo_playlist("id-2", "Workout"),
        ];
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        app.handle_key(key(KeyCode::Char('A'))).unwrap();
        let picker = app.playlist_picker.as_ref().unwrap();
        assert_eq!(picker.cursor, 0);
        assert_eq!(picker.track.uri, "spotify:track:test0");

        app.handle_key(key(KeyCode::Down)).unwrap();
        assert_eq!(app.playlist_picker.as_ref().unwrap().cursor, 1);
        app.handle_key(key(KeyCode::Up)).unwrap();
        assert_eq!(app.playlist_picker.as_ref().unwrap().cursor, 0);
        app.handle_key(key(KeyCode::Char('G'))).unwrap();
        assert_eq!(app.playlist_picker.as_ref().unwrap().cursor, 1);
        app.handle_key(key(KeyCode::Esc)).unwrap();
        assert!(app.playlist_picker.is_none());
        assert!(app.status.contains("cancelled"));
    }

    #[test]
    fn blocked_terminal_cannot_enable_art() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let mut app = App::new(tx, Picker::halfblocks(), Some("TERM=dumb".to_string()));
        assert!(!app.art_enabled);

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE))
            .unwrap();
        assert!(!app.art_enabled);
        assert!(app.status.contains("TERM=dumb"));
    }

    #[test]
    fn repeat_key_cycles_off_all_one() {
        let mut app = test_app();
        let r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
        assert_eq!(app.repeat, RepeatMode::Off);

        app.handle_key(r.clone()).unwrap();
        assert_eq!(app.repeat, RepeatMode::All);
        assert_eq!(app.status, "Repeat all");
        app.handle_key(r.clone()).unwrap();
        assert_eq!(app.repeat, RepeatMode::One);
        app.handle_key(r).unwrap();
        assert_eq!(app.repeat, RepeatMode::Off);

        app.handle_action(Action::MprisSetRepeat(RepeatMode::One))
            .unwrap();
        assert_eq!(app.repeat, RepeatMode::One);
        assert_eq!(app.mpris_state().repeat, RepeatMode::One);
    }

    fn playing_app_at(index: usize) -> App {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        app.list_state.select(Some(index));
        app.now_playing = Some(NowPlaying {
            track: app.tracks[index].clone(),
            position: Duration::from_secs(10),
            playing: true,
            volume: 60,
        });
        app
    }

    #[tokio::test]
    async fn track_end_honours_repeat_mode() {
        let mut app = playing_app_at(4);
        app.handle_action(Action::PlayerEndOfTrack {
            play_request_id: 1,
            track_uri: None,
        })
        .unwrap();
        assert!(!app.now_playing.as_ref().unwrap().playing);
        assert_eq!(
            app.now_playing.as_ref().unwrap().track.uri,
            "spotify:track:test4"
        );
        assert!(app.status.contains("End of queue"));

        let mut app = playing_app_at(4);
        app.set_repeat(RepeatMode::All);
        app.handle_action(Action::PlayerEndOfTrack {
            play_request_id: 1,
            track_uri: None,
        })
        .unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().track.uri,
            "spotify:track:test0"
        );
        assert!(app.now_playing.as_ref().unwrap().playing);

        let mut app = playing_app_at(2);
        app.set_repeat(RepeatMode::One);
        app.handle_action(Action::PlayerEndOfTrack {
            play_request_id: 1,
            track_uri: None,
        })
        .unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().track.uri,
            "spotify:track:test2"
        );
        assert_eq!(app.now_playing.as_ref().unwrap().position, Duration::ZERO);
        assert!(app.now_playing.as_ref().unwrap().playing);
        assert!(app.status.contains("Repeating"));
    }

    #[tokio::test]
    async fn unavailable_load_clears_fake_playing_state_and_retries_bounded() {
        let mut app = playing_app_at(0);
        app.active_play_request = Some(7);
        app.load_started = Some(Instant::now());
        let uri = app.now_playing.as_ref().unwrap().track.uri.clone();
        for attempt in 1..=2 {
            app.handle_action(Action::PlayerUnavailable {
                play_request_id: 7,
                track_uri: Some(uri.clone()),
            })
            .unwrap();
            // The retry keeps the playback intent so audio resumes by itself.
            assert!(app.now_playing.as_ref().unwrap().playing);
            assert_eq!(app.load_attempts, attempt);
            assert!(app.status.contains("retrying"));
        }
        // Exhausted retries stop pretending and require a fresh load.
        app.handle_action(Action::PlayerUnavailable {
            play_request_id: 7,
            track_uri: Some(uri),
        })
        .unwrap();
        assert!(!app.now_playing.as_ref().unwrap().playing);
        assert!(app.needs_reload);
        assert!(app.error.is_some());
        assert_eq!(app.load_attempts, MAX_LOAD_ATTEMPTS);
    }

    #[tokio::test]
    async fn stale_play_request_events_cannot_change_current_playback() {
        let mut app = playing_app_at(0);
        app.active_play_request = Some(2);
        let uri = app.now_playing.as_ref().unwrap().track.uri.clone();
        app.handle_action(Action::PlayerPaused {
            play_request_id: 1,
            position_ms: 42_000,
            track_uri: Some(uri.clone()),
        })
        .unwrap();
        assert!(app.now_playing.as_ref().unwrap().playing);
        app.handle_action(Action::PlayerPaused {
            play_request_id: 2,
            position_ms: 42_000,
            track_uri: Some(uri),
        })
        .unwrap();
        assert!(!app.now_playing.as_ref().unwrap().playing);
    }

    #[tokio::test]
    async fn newer_play_request_supersedes_worker_retry_id() {
        let mut app = playing_app_at(0);
        app.active_play_request = Some(1);
        app.load_started = Some(Instant::now());
        let uri = app.now_playing.as_ref().unwrap().track.uri.clone();
        // The worker retries a transient failure with a fresh request id. That
        // newer id must be accepted, otherwise the Playing event is dropped and
        // the load watchdog fires forever.
        app.handle_action(Action::PlayerLoading {
            play_request_id: 2,
            track_uri: None,
        })
        .unwrap();
        assert_eq!(app.active_play_request, Some(2));
        app.handle_action(Action::PlayerPlaying {
            play_request_id: 2,
            position_ms: 1_000,
            track_uri: Some(uri),
            at: Instant::now(),
        })
        .unwrap();
        assert!(app.load_started.is_none());
        assert!(app.now_playing.as_ref().unwrap().playing);
        assert_eq!(
            app.now_playing.as_ref().unwrap().position,
            Duration::from_secs(1)
        );
        // A later reconnect/retry id keeps moving forward too.
        app.handle_action(Action::PlayerLoading {
            play_request_id: 3,
            track_uri: None,
        })
        .unwrap();
        assert_eq!(app.active_play_request, Some(3));
    }

    #[tokio::test]
    async fn watchdog_recovers_from_a_load_that_never_starts() {
        let mut app = playing_app_at(0);
        app.load_started = Some(Instant::now() - LOAD_WATCHDOG - Duration::from_secs(1));
        app.handle_action(Action::Tick).unwrap();
        assert_eq!(app.load_attempts, 1);
        assert!(app.status.contains("retrying"));
        // The retry keeps the playback intent and resumes from the last known
        // position, so a stuck load recovers without pausing or rewinding.
        assert!(app.now_playing.as_ref().unwrap().playing);
        assert_eq!(
            app.now_playing.as_ref().unwrap().position,
            Duration::from_secs(10)
        );
    }

    #[tokio::test]
    async fn key_preflight_failure_reports_a_real_error() {
        let mut app = playing_app_at(0);
        let generation = app.play_generation;
        app.handle_action(Action::OnlinePlaybackFailed {
            generation,
            uri: "spotify:track:test0".to_string(),
            message: "no audio key".to_string(),
        })
        .unwrap();
        assert!(!app.now_playing.as_ref().unwrap().playing);
        assert!(app.needs_reload);
        assert!(
            app.error
                .as_ref()
                .is_some_and(|message| message.contains("no audio key"))
        );
    }

    #[test]
    fn cover_art_rebuilds_after_terminal_resize() {
        let mut app = test_app();
        app.set_terminal_size(100, 30);
        let mut track = demo_tracks()[0].clone();
        track.art_url = Some("https://example.com/cover.jpg".to_string());
        app.now_playing = Some(NowPlaying {
            track,
            position: Duration::ZERO,
            playing: false,
            volume: 60,
        });
        let image: image::DynamicImage = image::RgbImage::new(256, 256).into();
        app.handle_action(Action::CoverArtLoaded {
            target: CoverArtTarget::Track {
                uri: demo_tracks()[0].uri.clone(),
            },
            url: "https://example.com/cover.jpg".to_string(),
            result: Ok(image),
        })
        .unwrap();
        assert_eq!(
            app.art.protocol().unwrap().size(),
            art::cover_size(Rect::new(0, 0, 100, 30))
        );

        app.handle_action(Action::Resize(120, 40)).unwrap();
        assert_eq!(app.art.protocol().unwrap().size(), Size::new(44, 22));
    }

    #[tokio::test]
    async fn cover_art_defers_when_terminal_is_too_small() {
        let mut app = test_app();
        app.set_terminal_size(40, 10);
        let mut track = demo_tracks()[0].clone();
        track.art_url = Some("https://example.com/cover.jpg".to_string());
        app.now_playing = Some(NowPlaying {
            track,
            position: Duration::ZERO,
            playing: false,
            volume: 60,
        });
        let image: image::DynamicImage = image::RgbImage::new(256, 256).into();
        app.handle_action(Action::CoverArtLoaded {
            target: CoverArtTarget::Track {
                uri: demo_tracks()[0].uri.clone(),
            },
            url: "https://example.com/cover.jpg".to_string(),
            result: Ok(image),
        })
        .unwrap();
        assert!(matches!(app.art, CoverArt::Deferred { .. }));

        app.handle_action(Action::Resize(120, 40)).unwrap();
        assert_eq!(app.art.protocol().unwrap().size(), Size::new(44, 22));
    }

    #[test]
    fn lyrics_cache_restores_hits_and_known_misses() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "termify-app-lyrics-{}-{nanos}.json",
            std::process::id()
        ));
        let mut entries = HashMap::new();
        entries.insert(
            "spotify:track:test0".to_string(),
            Some(crate::lyrics::Lyrics {
                lines: vec![crate::lyrics::LyricLine {
                    time: Duration::from_secs(3),
                    text: "cached".to_string(),
                }],
                synced: true,
                source: "LRCLIB".to_string(),
            }),
        );
        entries.insert("spotify:track:test1".to_string(), None);
        crate::lyrics::save_cache(&path, &entries, &HashMap::new()).expect("seed cache");

        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let mut app = App::new_with_paths(tx, Picker::halfblocks(), None, Some(path.clone()));
        assert!(app.lyrics.contains_key("spotify:track:test0"));
        assert!(app.no_lyrics.contains("spotify:track:test1"));

        let track = demo_tracks()[1].clone();
        app.fetch_lyrics(&track);
        assert!(app.status.contains("cached"));
        assert!(app.lyrics_loading == false);
        let _ = std::fs::remove_file(&path);
    }

    fn offline_test_app(name: &str) -> (App, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "termify-app-offline-{name}-{}-{nanos}",
            std::process::id()
        ));
        let store = DownloadStore::open(&dir).expect("open download store");
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let app = App::new_with_options(
            tx,
            Picker::halfblocks(),
            None,
            AppOptions {
                lyrics_cache_file: None,
                downloads: Some(store),
                discord_presence_available: false,
                eq: None,
                config_file: None,
            },
        );
        (app, dir)
    }

    fn stored_entry(track: &Track, file: &str) -> DownloadEntry {
        DownloadEntry {
            track: track.clone(),
            file: file.into(),
            cover_file: None,
            size: 12,
            downloaded_at: 1,
        }
    }

    #[test]
    fn download_finished_indexes_track_and_offline_tab_lists_it() {
        let (mut app, dir) = offline_test_app("finished");
        let track = demo_tracks()[0].clone();
        let entry = stored_entry(&track, "0123456789abcdef.ogg");
        std::fs::write(dir.join(&entry.file), b"audio").expect("write audio");

        app.handle_action(Action::DownloadFinished {
            uri: track.uri.clone(),
            result: Ok(entry),
        })
        .unwrap();
        assert!(app.downloads.contains(&track.uri));
        assert!(app.status.contains("Downloaded"));

        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.tab, Tab::Downloads);
        assert_eq!(app.tracks.len(), 1);
        assert_eq!(app.tracks[0].uri, track.uri);
        assert!(app.status.contains("Offline library"));

        app.set_offline_mode();
        assert_eq!(app.playback_mode, PlaybackMode::Offline);
        assert!(app.status.contains("Offline mode"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_selected_without_player_reports_sign_in() {
        let (mut app, dir) = offline_test_app("no-player");
        app.set_tracks(demo_tracks());
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.status.contains("Sign in"));
        assert!(app.downloading.is_empty());
        assert!(app.downloads.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_error_clears_in_progress_and_reports_it() {
        let (mut app, dir) = offline_test_app("error");
        let uri = "spotify:track:test0".to_string();
        app.downloading.insert(uri.clone());
        app.handle_action(Action::DownloadFinished {
            uri: uri.clone(),
            result: Err("network down".to_string()),
        })
        .unwrap();
        assert!(!app.downloading.contains(&uri));
        assert!(
            app.error
                .as_deref()
                .is_some_and(|e| e.contains("network down"))
        );
        assert_eq!(app.download_failures.len(), 1);
        assert!(app.download_failures[0].message.contains("network down"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_delete_key_removes_only_selected_copy() {
        let (mut app, dir) = offline_test_app("delete");
        let first = demo_tracks()[0].clone();
        let second = demo_tracks()[1].clone();
        let first_file = "0123456789abcdef.ogg";
        let second_file = "fedcba9876543210.mp3";
        for (track, file) in [(&first, first_file), (&second, second_file)] {
            let entry = stored_entry(track, file);
            std::fs::write(dir.join(file), b"audio").expect("write audio");
            app.handle_action(Action::DownloadFinished {
                uri: track.uri.clone(),
                result: Ok(entry),
            })
            .unwrap();
        }
        app.load_downloaded_tracks();
        let row = app
            .offline_items
            .iter()
            .position(|item| matches!(item, OfflineItem::Track { uri } if uri == &first.uri))
            .expect("first track row");
        app.list_state.select(Some(row));

        app.handle_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE))
            .unwrap();
        assert!(!app.downloads.contains(&first.uri));
        assert!(app.downloads.contains(&second.uri));
        assert!(!dir.join(first_file).exists());
        assert!(dir.join(second_file).exists());
        assert!(app.status.contains("Removed"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playlist_tab_navigation_uses_playlists_even_with_no_tracks_loaded() {
        let mut app = test_app();
        app.tab = Tab::Playlists;
        app.playlists = vec![
            demo_playlist("id-1", "Road Trip"),
            demo_playlist("id-2", "Workout"),
            demo_playlist("id-3", "Chill"),
        ];
        app.list_state.select(Some(0));
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        app.handle_key(key(KeyCode::Down)).unwrap();
        assert_eq!(app.list_state.selected(), Some(1));
        app.handle_key(key(KeyCode::Char('j'))).unwrap();
        assert_eq!(app.list_state.selected(), Some(2));
        app.handle_key(key(KeyCode::Down)).unwrap();
        assert_eq!(app.list_state.selected(), Some(2));
        app.handle_key(key(KeyCode::Up)).unwrap();
        assert_eq!(app.list_state.selected(), Some(1));
        app.handle_key(key(KeyCode::Char('g'))).unwrap();
        assert_eq!(app.list_state.selected(), Some(0));
        app.handle_key(key(KeyCode::Char('G'))).unwrap();
        assert_eq!(app.list_state.selected(), Some(2));
    }

    #[tokio::test]
    async fn playlist_navigation_loads_the_selected_playlist_cover() {
        let mut app = test_app();
        app.art_enabled = true;
        app.tab = Tab::Playlists;
        let first = demo_playlist("id-1", "Road Trip");
        let mut second = demo_playlist("id-2", "Workout");
        second.art_url = Some("https://example.com/workout.jpg".to_string());
        app.playlists = vec![first, second];
        app.list_state.select(Some(0));

        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(
            app.playlist_art.url(),
            Some("https://example.com/workout.jpg")
        );
    }

    #[test]
    fn download_key_on_playlist_tab_requires_sign_in() {
        let (mut app, dir) = offline_test_app("playlist-no-player");
        app.tab = Tab::Playlists;
        app.playlists = vec![demo_playlist("id-1", "Road Trip")];
        app.list_state.select(Some(0));

        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.status.contains("Sign in"));
        assert!(app.playlist_downloads.is_empty());
        assert!(app.downloading.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playlist_download_actions_track_progress_and_summarise_failures() {
        let (mut app, dir) = offline_test_app("playlist-progress");
        let tracks = demo_tracks();
        let id = "playlist-1".to_string();
        let uris: Vec<String> = tracks.iter().take(3).map(|t| t.uri.clone()).collect();
        app.handle_action(Action::PlaylistDownloadStarted {
            id: id.clone(),
            name: "Road Trip".to_string(),
            total: 3,
            uris: uris.clone(),
            members: uris.clone(),
        })
        .unwrap();
        assert!(uris.iter().all(|uri| app.downloading.contains(uri)));

        for (track, file) in tracks
            .iter()
            .take(2)
            .zip(["0000000000000001.ogg", "0000000000000002.ogg"])
        {
            let entry = stored_entry(track, file);
            std::fs::write(dir.join(file), b"audio").expect("write audio");
            app.handle_action(Action::DownloadFinished {
                uri: track.uri.clone(),
                result: Ok(entry),
            })
            .unwrap();
        }
        app.handle_action(Action::DownloadFinished {
            uri: uris[2].clone(),
            result: Err("key denied".to_string()),
        })
        .unwrap();
        assert!(app.downloads.contains(&uris[0]));
        assert!(app.downloads.contains(&uris[1]));
        assert!(!app.downloads.contains(&uris[2]));
        assert!(app.downloading.is_empty());
        assert!(app.status.contains("Finished playlist 'Road Trip'"));
        assert!(app.status.contains("2 saved, 1 failed"));

        app.handle_action(Action::PlaylistDownloadFinished {
            id,
            name: "Road Trip".to_string(),
            total: 3,
            failed: 1,
            members: uris.clone(),
            error: None,
        })
        .unwrap();
        assert!(app.playlist_downloads.is_empty());
        assert!(app.status.contains("Downloaded 2/3 tracks"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn offline_playlist_row_loads_saved_tracks_as_a_playable_queue() {
        let (mut app, dir) = offline_test_app("playlist-playback");
        let tracks = demo_tracks();
        let uris: Vec<String> = tracks
            .iter()
            .take(3)
            .map(|track| track.uri.clone())
            .collect();
        for (index, track) in tracks.iter().take(3).enumerate() {
            let file = format!("000000000000000{index}.ogg");
            std::fs::write(dir.join(&file), b"OggS").expect("write audio");
            app.handle_action(Action::DownloadFinished {
                uri: track.uri.clone(),
                result: Ok(stored_entry(track, &file)),
            })
            .unwrap();
        }
        app.downloads
            .insert_playlist("offline-1", "Road Trip", &uris)
            .unwrap();
        app.load_downloaded_tracks();
        let row = app
            .offline_items
            .iter()
            .position(|item| matches!(item, OfflineItem::Playlist { id, .. } if id == "offline-1"))
            .expect("playlist row");
        app.list_state.select(Some(row));

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.tracks.len(), 3);
        assert_eq!(app.tracks[0].uri, uris[0]);
        assert_eq!(
            app.offline_queue,
            Some(OfflineQueue::Playlist {
                id: "offline-1".to_string(),
                name: "Road Trip".to_string(),
            })
        );
        assert_eq!(
            app.now_playing.as_ref().map(|np| np.track.uri.clone()),
            Some(uris[0].clone())
        );
        assert!(app.status.contains("Playing offline playlist 'Road Trip'"));

        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(
            app.now_playing.as_ref().map(|np| np.track.uri.clone()),
            Some(uris[1].clone())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn repeat_all_restarts_shuffled_playlist_from_first_track() {
        let mut app = test_app();
        app.playlists = vec![demo_playlist("id-1", "Road Trip")];
        app.current_playlist_id = Some("id-1".into());
        app.set_tracks(demo_tracks());
        app.shuffle = true;
        app.build_play_order();
        app.set_repeat(RepeatMode::All);

        let first = app.play_order[0];
        let first_uri = app.tracks[first].uri.clone();
        let last = *app.play_order.last().expect("play order");
        app.list_state.select(Some(last));
        app.now_playing = Some(NowPlaying {
            track: app.tracks[last].clone(),
            position: Duration::from_secs(10),
            playing: true,
            volume: 60,
        });

        app.handle_action(Action::PlayerEndOfTrack {
            play_request_id: 1,
            track_uri: None,
        })
        .unwrap();
        assert_eq!(app.list_state.selected(), Some(first));
        assert_eq!(app.now_playing.as_ref().unwrap().track.uri, first_uri);
        assert!(app.now_playing.as_ref().unwrap().playing);
        assert!(app.status.contains("Repeating playlist 'Road Trip'"));
    }

    fn demo_album(id: &str, name: &str) -> Album {
        Album {
            id: id.to_string(),
            name: name.to_string(),
            artist: "Artist".to_string(),
            artists: vec!["Artist".to_string()],
            album_type: Some("album".to_string()),
            release_date: Some("2026-01-01".to_string()),
            track_count: Some(3),
            art_url: None,
        }
    }

    fn demo_artist(id: &str, name: &str) -> Artist {
        Artist {
            id: id.to_string(),
            name: name.to_string(),
            genres: vec!["rock".to_string(), "indie".to_string()],
            art_url: None,
        }
    }

    #[test]
    fn album_and_artist_tabs_keep_separate_lists() {
        let mut app = test_app();
        app.tab = Tab::Albums;
        app.handle_action(Action::AlbumSearchResults {
            request_id: app.search_request_id,
            result: Ok(vec![demo_album("album-1", "Album One")]),
        })
        .unwrap();
        assert_eq!(app.albums.len(), 1);
        assert_eq!(app.list_len(), 1);
        assert!(app.status.contains("1 albums"));

        app.tab = Tab::Artists;
        app.handle_action(Action::ArtistSearchResults {
            request_id: app.search_request_id,
            result: Ok(vec![demo_artist("artist-1", "Artist One")]),
        })
        .unwrap();
        assert_eq!(app.artists.len(), 1);
        assert_eq!(app.list_len(), 1);
        assert!(app.status.contains("1 artists"));

        app.tab = Tab::Albums;
        assert_eq!(app.list_len(), 1);
    }

    #[test]
    fn album_and_artist_details_load_into_the_right_views() {
        let mut app = test_app();
        let album = demo_album("album-1", "Album One");
        let artist = demo_artist("artist-1", "Artist One");

        app.handle_action(Action::AlbumDetailsLoaded(Ok((
            album.clone(),
            demo_tracks(),
        ))))
        .unwrap();
        assert_eq!(app.tab, Tab::Search);
        assert_eq!(app.current_album_id.as_deref(), Some("album-1"));
        assert_eq!(app.tracks.len(), 5);
        assert!(app.status.contains("Album One"));

        app.handle_action(Action::ArtistDetailsLoaded(Ok((artist, vec![album]))))
            .unwrap();
        assert_eq!(app.tab, Tab::Albums);
        assert_eq!(app.current_artist_id.as_deref(), Some("artist-1"));
        assert_eq!(app.albums.len(), 1);
        assert!(app.status.contains("Artist One"));
    }

    #[test]
    fn download_key_on_albums_tab_requires_sign_in() {
        let mut app = test_app();
        app.tab = Tab::Albums;
        app.albums = vec![demo_album("album-1", "Album One")];
        app.list_state.select(Some(0));
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.status.contains("Sign in to download albums"));
        assert!(app.album_downloads.is_empty());
    }

    #[test]
    fn album_download_actions_track_progress_and_persist_the_group() {
        let (mut app, dir) = offline_test_app("album-download");
        let tracks = demo_tracks();
        let mut uris = Vec::new();
        for (index, track) in tracks.iter().enumerate() {
            let file = format!("000000000000000{index}.ogg");
            std::fs::write(dir.join(&file), b"audio").expect("write audio");
            app.handle_action(Action::DownloadFinished {
                uri: track.uri.clone(),
                result: Ok(stored_entry(track, &file)),
            })
            .unwrap();
            uris.push(track.uri.clone());
        }

        app.handle_action(Action::AlbumDownloadStarted {
            id: "album-1".to_string(),
            name: "Album One".to_string(),
            total: 2,
            uris: uris[..2].to_vec(),
            members: uris.clone(),
        })
        .unwrap();
        assert_eq!(app.album_downloads["album-1"].total, 2);
        assert!(app.status.contains("Downloading album 'Album One'"));

        for (index, uri) in uris[..2].iter().enumerate() {
            app.handle_action(Action::DownloadFinished {
                uri: uri.clone(),
                result: Ok(stored_entry(
                    &tracks[index],
                    &format!("000000000000000{index}.ogg"),
                )),
            })
            .unwrap();
        }
        assert_eq!(app.album_downloads["album-1"].completed, 2);

        app.handle_action(Action::AlbumDownloadFinished {
            id: "album-1".to_string(),
            name: "Album One".to_string(),
            artist: "Artist".to_string(),
            total: 2,
            failed: 0,
            members: uris.clone(),
            error: None,
        })
        .unwrap();
        assert!(app.album_downloads.is_empty());
        assert_eq!(app.downloads.album_tracks("album-1").len(), 5);
        assert!(app.status.contains("Downloaded 2 tracks from 'Album One'"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn offline_album_row_loads_saved_tracks_as_a_playable_queue() {
        let (mut app, dir) = offline_test_app("offline-album");
        let tracks = demo_tracks();
        let mut uris = Vec::new();
        for (index, track) in tracks.iter().take(3).enumerate() {
            let file = format!("000000000000000{index}.ogg");
            std::fs::write(dir.join(&file), b"audio").expect("write audio");
            app.handle_action(Action::DownloadFinished {
                uri: track.uri.clone(),
                result: Ok(stored_entry(track, &file)),
            })
            .unwrap();
            uris.push(track.uri.clone());
        }
        app.downloads
            .insert_album("album-1", "Album One", "Artist", uris.clone())
            .unwrap();
        app.load_downloaded_tracks();
        let row = app
            .offline_items
            .iter()
            .position(|item| matches!(item, OfflineItem::Album { id, .. } if id == "album-1"))
            .expect("album row");
        app.list_state.select(Some(row));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.tracks.len(), 3);
        assert_eq!(
            app.offline_queue,
            Some(OfflineQueue::Album {
                id: "album-1".to_string(),
                name: "Album One".to_string(),
            })
        );
        assert_eq!(
            app.now_playing.as_ref().map(|np| np.track.uri.clone()),
            Some(uris[0].clone())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn online_progress_uses_audio_anchor_and_ignores_stale_events() {
        let mut app = test_app();
        let tracks = demo_tracks();
        let uri = tracks[0].uri.clone();
        app.set_tracks(tracks);
        app.now_playing = Some(NowPlaying {
            track: app.tracks[0].clone(),
            position: Duration::ZERO,
            playing: true,
            volume: 60,
        });

        let at = Instant::now() - Duration::from_secs(2);
        app.handle_action(Action::PlayerPosition {
            play_request_id: 1,
            position_ms: 10_000,
            track_uri: Some(uri.clone()),
            at,
        })
        .unwrap();
        app.handle_action(Action::Tick).unwrap();
        let position = app.now_playing.as_ref().unwrap().position;
        assert!(position >= Duration::from_secs(12));
        assert!(position < Duration::from_secs(13));

        // Five queued ticks must not add 5 * 250ms to the audio clock.
        for _ in 0..5 {
            app.handle_action(Action::Tick).unwrap();
        }
        let after_burst = app.now_playing.as_ref().unwrap().position;
        assert!(after_burst.saturating_sub(position) < Duration::from_millis(100));

        app.handle_action(Action::PlayerPlaying {
            play_request_id: 1,
            position_ms: 99_000,
            track_uri: Some("spotify:track:some-other-track".to_string()),
            at: Instant::now(),
        })
        .unwrap();
        assert_eq!(app.now_playing.as_ref().unwrap().position, after_burst);

        // An authoritative correction re-anchors instead of leaving the old
        // extrapolation in place.
        app.handle_action(Action::PlayerPosition {
            play_request_id: 1,
            position_ms: 20_000,
            track_uri: Some(uri),
            at: Instant::now(),
        })
        .unwrap();
        app.handle_action(Action::Tick).unwrap();
        let corrected = app.now_playing.as_ref().unwrap().position;
        assert!(corrected >= Duration::from_secs(20));
        assert!(corrected < Duration::from_secs(21));
    }

    #[test]
    fn player_without_audio_anchor_does_not_invent_progress() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        app.now_playing = Some(NowPlaying {
            track: app.tracks[0].clone(),
            position: Duration::from_secs(3),
            playing: true,
            volume: 60,
        });
        for _ in 0..10 {
            app.handle_action(Action::Tick).unwrap();
        }
        assert_eq!(
            app.now_playing.as_ref().unwrap().position,
            Duration::from_secs(3)
        );
    }

    #[test]
    fn eq_overlay_changes_presets_bands_and_persists_without_touching_other_keys() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "termify-app-eq-{}-{nanos}.toml",
            std::process::id()
        ));
        std::fs::write(&path, "client_id = \"client\"\nvolume = 42\n").expect("write config");
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let mut app = App::new_with_options(
            tx,
            Picker::halfblocks(),
            None,
            AppOptions {
                lyrics_cache_file: None,
                downloads: None,
                discord_presence_available: false,
                eq: None,
                config_file: Some(path.clone()),
            },
        );

        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.show_eq);

        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.eq.settings().preset, crate::eq::EqPreset::BassBoost);

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.eq.settings().enabled);

        // Move to the 62 Hz band and raise it by 1 dB.
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE))
            .unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE))
            .unwrap();
        let settings = app.eq.settings();
        assert_eq!(settings.preset, crate::eq::EqPreset::Custom);
        assert!((settings.gains[1] - 6.0).abs() < f32::EPSILON);

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert!(!app.show_eq);

        let contents = std::fs::read_to_string(&path).expect("read config");
        let config: crate::config::Config = toml::from_str(&contents).expect("parse config");
        assert_eq!(config.client_id, "client");
        assert_eq!(config.volume, 42);
        assert!(config.eq.enabled);
        assert_eq!(config.eq.preset, crate::eq::EqPreset::Custom);
        assert!((config.eq.gains[1] - 6.0).abs() < f32::EPSILON);
        let _ = std::fs::remove_file(&path);
    }

    fn stub_lyrics(app: &mut App) {
        for track in app.tracks.clone() {
            stub_lyrics_for(app, &[track]);
        }
    }

    fn stub_lyrics_for(app: &mut App, tracks: &[Track]) {
        for track in tracks {
            app.lyrics.insert(
                track.uri.clone(),
                crate::lyrics::Lyrics {
                    lines: Vec::new(),
                    synced: true,
                    source: "test".into(),
                },
            );
        }
    }

    fn controller_state(track: Track) -> crate::api::ControllerPlayback {
        crate::api::ControllerPlayback {
            device_name: "Living Room".to_string(),
            is_playing: true,
            progress: Duration::from_secs(18),
            track: Some(track),
            volume: Some(42),
            shuffle: true,
            repeat: RepeatMode::All,
        }
    }

    #[tokio::test]
    async fn controller_state_mirrors_remote_device_without_local_audio() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        stub_lyrics(&mut app);
        app.set_controller_mode();
        assert_eq!(app.playback_mode, PlaybackMode::Controller);
        assert!(app.player.is_none());
        assert!(app.offline_player.is_none());

        app.handle_action(Action::ControllerState {
            result: Ok(Some(controller_state(app.tracks[2].clone()))),
        })
        .unwrap();

        let np = app.now_playing.as_ref().unwrap();
        assert_eq!(np.track.uri, "spotify:track:test2");
        assert!(np.playing);
        assert_eq!(np.position, Duration::from_secs(18));
        assert_eq!(np.volume, 42);
        assert!(app.shuffle);
        assert_eq!(app.repeat, RepeatMode::All);
        assert_eq!(app.status, "Playing on Living Room");
        assert!(app.player.is_none());
        assert!(app.offline_player.is_none());
        assert!(app.position_anchor.is_none());

        // Ticks must not extrapolate a local clock in controller mode.
        app.handle_action(Action::Tick).unwrap();
        assert_eq!(
            app.now_playing.as_ref().unwrap().position,
            Duration::from_secs(18)
        );

        app.handle_action(Action::ControllerState { result: Ok(None) })
            .unwrap();
        assert!(app.now_playing.is_none());
        assert!(app.status.contains("no active Spotify session"));
    }

    #[tokio::test]
    async fn controller_skip_controls_remote_session_without_changing_local_queue() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        app.set_controller_mode();
        app.handle_action(Action::ControllerState {
            result: Ok(Some(controller_state(app.tracks[0].clone()))),
        })
        .unwrap();

        app.handle_action(Action::MprisNext).unwrap();
        assert_eq!(app.list_state.selected(), Some(0));
        assert_eq!(
            app.now_playing.as_ref().unwrap().track.uri,
            "spotify:track:test0"
        );
        assert!(app.player.is_none());
    }

    #[tokio::test]
    async fn controller_selecting_a_track_keeps_playback_remote() {
        let mut app = test_app();
        app.set_tracks(demo_tracks());
        stub_lyrics(&mut app);
        app.set_controller_mode();
        app.list_state.select(Some(3));

        app.select_current();
        assert_eq!(app.playback_mode, PlaybackMode::Controller);
        assert!(app.player.is_none());
        assert!(app.offline_player.is_none());
        assert!(app.status.contains("Controlling playback"));
        assert_eq!(
            app.now_playing.as_ref().unwrap().track.uri,
            "spotify:track:test3"
        );
    }

    #[tokio::test]
    async fn controller_queue_populates_from_spotify_without_local_tracks() {
        let mut app = test_app();
        app.set_controller_mode();
        assert!(app.tracks.is_empty());

        let remote = demo_tracks()[..3].to_vec();
        app.handle_action(Action::ControllerQueue {
            result: Ok(remote.clone()),
        })
        .unwrap();
        assert_eq!(app.controller_queue.len(), 3);
        assert_eq!(app.queue_len(), 3);

        app.handle_action(Action::ControllerState {
            result: Ok(Some(controller_state(remote[1].clone()))),
        })
        .unwrap();
        assert_eq!(app.now_playing.as_ref().unwrap().track.uri, remote[1].uri);

        // Cursor navigation and Enter operate on the remote queue, leaving the
        // local track list and play order alone.
        app.tab = Tab::Queue;
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.queue_cursor, 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('J'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.queue_cursor, 2);
        assert!(app.play_order.is_empty());
        let selection_before = app.list_state.selected();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.list_state.selected(), selection_before);
        assert!(app.status.contains("Controlling playback"));
    }

    fn signed_in_test_app() -> App {
        let mut app = test_app();
        app.api_client = Some(std::sync::Arc::new(rspotify::AuthCodePkceSpotify::default()));
        app
    }

    #[tokio::test]
    async fn queue_preload_candidates_skip_current_and_are_bounded() {
        let mut app = signed_in_test_app();
        app.set_controller_mode();
        app.translate_lyrics = true;
        let remote: Vec<Track> = (0..14)
            .map(|i| Track {
                title: format!("Remote {i}"),
                artist: "Artist".into(),
                album: "Album".into(),
                duration: Duration::from_secs(120),
                uri: format!("spotify:track:remote{i}"),
                art_url: None,
                added_by: None,
            })
            .collect();
        app.controller_queue = remote.clone();
        app.now_playing = Some(NowPlaying {
            track: remote[2].clone(),
            position: Duration::ZERO,
            playing: true,
            volume: 60,
        });

        let upcoming = app.upcoming_queue_tracks();
        assert_eq!(upcoming.len(), QUEUE_PRELOAD_LIMIT);
        assert_eq!(upcoming[0].uri, remote[3].uri);
        assert_eq!(upcoming.last().unwrap().uri, remote[12].uri);

        app.now_playing = None;
        assert_eq!(app.upcoming_queue_tracks()[0].uri, remote[0].uri);
    }

    #[tokio::test]
    async fn queue_preload_schedules_upcoming_translations_without_spamming() {
        let mut app = signed_in_test_app();
        app.set_controller_mode();
        app.translate_lyrics = true;
        let remote = demo_tracks()[..3].to_vec();
        app.controller_queue = remote.clone();
        app.now_playing = Some(NowPlaying {
            track: remote[0].clone(),
            position: Duration::ZERO,
            playing: true,
            volume: 60,
        });
        stub_lyrics_for(&mut app, &remote);
        // Translate-only jobs for the two upcoming tracks; no LRCLIB fetch.
        app.preload_queue_translations();
        let in_flight = app
            .preload_in_flight
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        assert_eq!(in_flight.len(), 2);
        assert!(in_flight.contains(&remote[1].uri));
        assert!(in_flight.contains(&remote[2].uri));
        assert!(!in_flight.contains(&remote[0].uri));

        // A repeated queue refresh must not schedule duplicates.
        app.preload_queue_translations();
        assert_eq!(
            *app.preload_in_flight
                .lock()
                .unwrap_or_else(|err| err.into_inner()),
            in_flight
        );
    }

    #[tokio::test]
    async fn queue_preload_results_are_quiet_until_the_track_becomes_current() {
        let mut app = test_app();
        app.set_controller_mode();
        app.translate_lyrics = true;
        let remote = demo_tracks()[..2].to_vec();
        stub_lyrics_for(&mut app, &remote);
        app.translations
            .insert(remote[0].uri.clone(), vec!["Original".into()]);
        app.handle_action(Action::ControllerState {
            result: Ok(Some(controller_state(remote[0].clone()))),
        })
        .unwrap();
        let status_before = app.status.clone();

        app.handle_action(Action::QueueLyricsLoaded {
            uri: remote[1].uri.clone(),
            result: Ok(Some(crate::lyrics::Lyrics {
                lines: Vec::new(),
                synced: true,
                source: "test".into(),
            })),
        })
        .unwrap();
        app.handle_action(Action::QueueTranslationLoaded {
            uri: remote[1].uri.clone(),
            result: Ok(vec!["Hallo".into()]),
        })
        .unwrap();

        assert_eq!(app.status, status_before);
        assert!(!app.lyrics_loading);
        assert!(!app.translation_loading);
        assert_eq!(
            app.translations.get(&remote[1].uri),
            Some(&vec!["Hallo".into()])
        );

        // Switching to the preloaded track needs no further network work.
        app.handle_action(Action::ControllerState {
            result: Ok(Some(controller_state(remote[1].clone()))),
        })
        .unwrap();
        assert!(!app.lyrics_loading);
        assert_eq!(app.status, "Playing on Living Room");
        assert_eq!(
            app.translations.get(&remote[1].uri),
            Some(&vec!["Hallo".into()])
        );

        // If the current track's preload finishes after a skip, clear loading.
        app.translation_loading = true;
        app.handle_action(Action::QueueTranslationLoaded {
            uri: remote[1].uri.clone(),
            result: Ok(vec!["Hallo".into()]),
        })
        .unwrap();
        assert!(!app.translation_loading);
        assert_eq!(app.status, "Translation on");
    }

    #[tokio::test]
    async fn toggling_translation_starts_queue_preload() {
        let mut app = signed_in_test_app();
        app.set_controller_mode();
        app.tab = Tab::Lyrics;
        let remote = demo_tracks()[..3].to_vec();
        app.controller_queue = remote.clone();
        app.now_playing = Some(NowPlaying {
            track: remote[0].clone(),
            position: Duration::ZERO,
            playing: true,
            volume: 60,
        });
        stub_lyrics_for(&mut app, &remote);
        app.translations
            .insert(remote[0].uri.clone(), vec!["Current translation".into()]);

        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.translate_lyrics);
        let in_flight = app
            .preload_in_flight
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        assert!(in_flight.contains(&remote[1].uri));
        assert!(in_flight.contains(&remote[2].uri));
    }
}
