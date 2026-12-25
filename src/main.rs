mod api;
mod art;
mod auth;
mod config;
mod discord;
mod eq;
mod lyrics;
mod mpris;
mod offline;
mod os_media;
mod player;
mod ui;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use tokio::sync::mpsc;

use crate::config::Paths;

#[derive(Debug, Parser)]
#[command(
    name = "termify",
    version,
    about = "A terminal Spotify client with local playback"
)]
struct Cli {
    /// Force a fresh Spotify login even if a cached token exists.
    #[arg(long)]
    relogin: bool,

    /// Launch the TUI with sample data (no Spotify credentials needed).
    #[arg(long)]
    demo: bool,

    /// Play only downloaded tracks, with no network or Spotify login.
    #[arg(long)]
    offline: bool,

    /// Control an existing Spotify session via the Web API instead of playing audio locally.
    #[arg(long)]
    controller: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SearchKind {
    Track,
    Album,
    Artist,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Authenticate with Spotify and cache the token.
    Auth,
    /// Streaming smoke test: play one track locally until Ctrl-C.
    Play { uri: String },
    /// Search the Spotify catalog and print the results.
    Search {
        query: String,
        /// Which catalog type to search.
        #[arg(long, value_enum, default_value = "track")]
        kind: SearchKind,
    },
    /// Download one track and print the full error chain if it fails.
    Download { uri: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                // Symphonia's MP3 demuxer logs one warning per bogus frame sync.
                // Encrypted bytes fed to it by a failed key request can produce
                // thousands of these, drowning out the actual error in the TUI.
                tracing_subscriber::EnvFilter::new("warn,symphonia_bundle_mp3::demuxer=error")
            }),
        )
        .init();

    let cli = Cli::parse();
    // Must run before any librespot player/decoder initialises the process-wide
    // AudioFetchParams with its 8-second default timeout.
    offline::configure_audio_fetch();
    let paths = Paths::discover()?;

    // Demo and offline modes bypass config validation so the TUI shell can be
    // exercised without credentials or a network connection.
    let config = if cli.demo || cli.offline {
        config::load_optional(&paths).unwrap_or_default()
    } else {
        config::load(&paths)?
    };
    // One handle is shared by the UI and both playback backends, so toggling
    // the EQ takes effect immediately on streaming and downloaded audio.
    let eq = eq::EqHandle::new(config.eq.clone());

    match cli.command {
        Some(Command::Auth) => {
            auth::authenticated(&config, &paths, true)
                .await
                .context("authenticating with Spotify Web API")?;
            println!("Web API token cached at {}", paths.token_file.display());
            auth::playback_access_token(&paths, false)
                .await
                .context("authenticating for local playback")?;
            println!(
                "Playback token cached at {}",
                paths.playback_token_file.display()
            );
        }
        Some(Command::Play { uri }) => {
            let access_token = auth::playback_access_token(&paths, cli.relogin)
                .await
                .context("authenticating for local playback")?;

            println!("Connecting to Spotify for local playback...");
            let (local, mut events) =
                player::LocalPlayer::connect(&access_token, &config, &paths, &eq).await?;
            local.play_uri(&uri)?;
            println!("Playing {uri} locally. Press Ctrl-C to stop.");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    while let Some(event) = events.recv().await {
                        tracing::debug!(?event, "player event");
                    }
                } => {}
            }
        }
        Some(Command::Download { uri }) => {
            let access_token = auth::playback_access_token(&paths, cli.relogin)
                .await
                .context("authenticating for local playback")?;
            let (local, _events) =
                player::LocalPlayer::connect(&access_token, &config, &paths, &eq)
                    .await
                    .context("connecting to Spotify for local playback")?;
            let mut downloads = offline::DownloadStore::open(&paths.downloads_dir)?;
            let track = crate::ui::Track {
                title: uri.clone(),
                artist: String::new(),
                album: String::new(),
                duration: std::time::Duration::ZERO,
                uri: uri.clone(),
                art_url: None,
                added_by: None,
            };
            let assets = offline::DownloadAssets::new(Some(paths.lyrics_cache_file.clone()));
            let session = local.session().await;
            match offline::download_track_with_assets(&session, &track, downloads.dir(), &assets)
                .await
            {
                Ok(entry) => {
                    let size = entry.size;
                    downloads.insert(entry)?;
                    println!(
                        "Downloaded {uri} ({size} bytes) to {}",
                        downloads.dir().display()
                    );
                }
                Err(err) => {
                    eprintln!("Download failed for {uri}: {err:#}");
                    eprintln!(
                        "See {}",
                        offline::download_error_log(downloads.dir()).display()
                    );
                    std::process::exit(1);
                }
            }
        }
        Some(Command::Search { query, kind }) => {
            let spotify = auth::authenticated(&config, &paths, cli.relogin)
                .await
                .context("authenticating with Spotify Web API")?;
            match kind {
                SearchKind::Track => {
                    let tracks = api::search_tracks(&spotify, &query).await?;
                    if tracks.is_empty() {
                        println!("No tracks found for '{query}'");
                    } else {
                        for track in tracks {
                            println!("{} - {} - {}", track.uri, track.title, track.artist);
                        }
                    }
                }
                SearchKind::Album => {
                    let albums = api::search_albums(&spotify, &query).await?;
                    if albums.is_empty() {
                        println!("No albums found for '{query}'");
                    } else {
                        for album in albums {
                            println!("{} - {} - {}", album.id, album.name, album.artist);
                        }
                    }
                }
                SearchKind::Artist => {
                    let artists = api::search_artists(&spotify, &query).await?;
                    if artists.is_empty() {
                        println!("No artists found for '{query}'");
                    } else {
                        for artist in artists {
                            println!("{} - {}", artist.id, artist.name);
                        }
                    }
                }
            }
        }
        None => {
            if cli.demo {
                run_tui(None, None, &paths, &config, &eq, TuiMode::Demo).await?;
            } else if cli.offline {
                run_tui(None, None, &paths, &config, &eq, TuiMode::Offline).await?;
            } else {
                let spotify = if cli.controller {
                    auth::authenticated_with_scopes(
                        &config,
                        &paths,
                        cli.relogin,
                        auth::CONTROLLER_SCOPES,
                    )
                    .await
                    .context("authenticating with Spotify Web API for controller mode")?
                } else {
                    auth::authenticated(&config, &paths, cli.relogin)
                        .await
                        .context("authenticating with Spotify Web API")?
                };

                if cli.controller {
                    run_tui(
                        Some(spotify),
                        None,
                        &paths,
                        &config,
                        &eq,
                        TuiMode::Controller,
                    )
                    .await?;
                } else {
                    let access_token = auth::playback_access_token(&paths, cli.relogin)
                        .await
                        .context("authenticating for local playback")?;

                    let player = match player::LocalPlayer::connect(
                        &access_token,
                        &config,
                        &paths,
                        &eq,
                    )
                    .await
                    {
                        Ok((p, events)) => Some((p, events)),
                        Err(err) => {
                            tracing::warn!("Local playback unavailable: {err}");
                            eprintln!(
                                "Warning: local playback unavailable ({err}); browsing still works."
                            );
                            None
                        }
                    };
                    run_tui(Some(spotify), player, &paths, &config, &eq, TuiMode::Normal).await?;
                }
            }
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TuiMode {
    Normal,
    Demo,
    Offline,
    Controller,
}

async fn run_tui(
    spotify: Option<rspotify::AuthCodePkceSpotify>,
    local_player: Option<(
        player::LocalPlayer,
        tokio::sync::mpsc::UnboundedReceiver<librespot_playback::player::PlayerEvent>,
    )>,
    paths: &config::Paths,
    config: &config::Config,
    eq: &eq::EqHandle,
    mode: TuiMode,
) -> Result<()> {
    use crossterm::execute;
    use crossterm::terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
        is_raw_mode_enabled,
    };
    use ratatui::Terminal;
    use ratatui::backend::CrosstermBackend;
    use ratatui_image::picker::Picker;
    use std::io::IsTerminal;
    use std::time::Duration;

    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen)?;

    // Probe the terminal for graphics support after entering the alternate
    // screen but before starting the crossterm event stream, as ratatui-image
    // briefly writes to and reads from stdio while querying capabilities.
    let art_blocked_reason = if std::env::var_os("TERMIFY_NO_ART").is_some() {
        Some("TERMIFY_NO_ART is set".to_string())
    } else if std::env::var("TERM").as_deref() == Ok("dumb") {
        Some("TERM=dumb".to_string())
    } else {
        None
    };
    let can_query = art_blocked_reason.is_none()
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();
    // Image capability probing can block on terminals that don't answer quickly.
    // Do it off the UI path and fall back fast so startup feels instant.
    let picker = if can_query {
        let probe = tokio::task::spawn_blocking(Picker::from_query_stdio);
        match tokio::time::timeout(Duration::from_millis(750), probe).await {
            Ok(Ok(Ok(picker))) => picker,
            Ok(Ok(Err(err))) => {
                tracing::warn!("Terminal image query failed, using halfblocks: {err}");
                Picker::halfblocks()
            }
            Ok(Err(err)) => {
                tracing::warn!("Terminal image query task failed, using halfblocks: {err}");
                Picker::halfblocks()
            }
            Err(_) => {
                tracing::warn!("Terminal image query timed out, using halfblocks");
                Picker::halfblocks()
            }
        }
    } else {
        Picker::halfblocks()
    };

    // `Picker::from_query_stdio` enables raw mode while probing and signals
    // completion from a background thread *before* that thread disables raw
    // mode again. Re-enabling immediately can therefore be undone a moment
    // later, leaving Windows Terminal / Kitty in cooked mode where ↑/↓ are
    // swallowed. Wait for the probe thread to finish restoring the terminal.
    for _ in 0..10 {
        if !is_raw_mode_enabled()? {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    enable_raw_mode()?;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let terminal_size = terminal
        .size()
        .unwrap_or(ratatui::layout::Size::new(100, 30));

    let (tx, mut rx) = mpsc::channel(64);
    let downloads = offline::DownloadStore::open(&paths.downloads_dir)?;
    let mut app = ui::App::new_with_options(
        tx.clone(),
        picker,
        art_blocked_reason,
        ui::AppOptions {
            lyrics_cache_file: Some(paths.lyrics_cache_file.clone()),
            downloads: Some(downloads),
            discord_presence_available: false,
            eq: Some(eq.clone()),
            // Demo mode must not modify a real config with its sample state.
            config_file: (mode != TuiMode::Demo).then(|| paths.config_file.clone()),
        },
    );
    app.set_terminal_size(terminal_size.width, terminal_size.height);

    let mut controller_task = None;
    if let Some(client) = spotify {
        let client = std::sync::Arc::new(client);
        app.api_client = Some(client.clone());
        if mode == TuiMode::Controller {
            app.set_controller_mode();
            // Poll the active device's playback state so the UI (position,
            // lyrics, artwork, volume, shuffle/repeat) mirrors the remote
            // session instead of inventing a local clock.
            let tx_controller = tx.clone();
            controller_task = Some(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
                loop {
                    ticker.tick().await;
                    let result = api::controller_playback(&client)
                        .await
                        .map_err(|err| format!("{err:#}"));
                    if tx_controller
                        .send(ui::Action::ControllerState { result })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        } else {
            app.status = "Signed in — loading your playlists...".to_string();
            app.load_playlists();
        }
    } else if mode == TuiMode::Offline {
        app.set_offline_mode();
    } else if mode == TuiMode::Demo {
        app.load_demo();
    }

    if let Some((player, mut events)) = local_player {
        let player = std::sync::Arc::new(player);
        app.player = Some(player.clone());

        let tx_player = tx.clone();
        tokio::spawn(async move {
            use librespot_playback::player::PlayerEvent;
            let track_uri =
                |track_id: &librespot_core::spotify_uri::SpotifyUri| track_id.to_uri().ok();
            while let Some(event) = events.recv().await {
                let action = match event {
                    PlayerEvent::Loading {
                        play_request_id,
                        track_id,
                        ..
                    } => Some(ui::Action::PlayerLoading {
                        play_request_id,
                        track_uri: track_uri(&track_id),
                    }),
                    PlayerEvent::PlayRequestIdChanged { play_request_id } => {
                        Some(ui::Action::PlayerLoading {
                            play_request_id,
                            track_uri: None,
                        })
                    }
                    PlayerEvent::EndOfTrack {
                        play_request_id,
                        track_id,
                    } => Some(ui::Action::PlayerEndOfTrack {
                        play_request_id,
                        track_uri: track_uri(&track_id),
                    }),
                    PlayerEvent::Playing {
                        play_request_id,
                        position_ms,
                        track_id,
                    } => Some(ui::Action::PlayerPlaying {
                        play_request_id,
                        position_ms,
                        track_uri: track_uri(&track_id),
                        at: std::time::Instant::now(),
                    }),
                    PlayerEvent::Paused {
                        play_request_id,
                        position_ms,
                        track_id,
                    } => Some(ui::Action::PlayerPaused {
                        play_request_id,
                        position_ms,
                        track_uri: track_uri(&track_id),
                    }),
                    // librespot emits these on underruns, seeks and periodic
                    // updates. They are authoritative position corrections.
                    PlayerEvent::PositionCorrection {
                        play_request_id,
                        position_ms,
                        track_id,
                    }
                    | PlayerEvent::PositionChanged {
                        play_request_id,
                        position_ms,
                        track_id,
                    }
                    | PlayerEvent::Seeked {
                        play_request_id,
                        position_ms,
                        track_id,
                    } => Some(ui::Action::PlayerPosition {
                        play_request_id,
                        position_ms,
                        track_uri: track_uri(&track_id),
                        at: std::time::Instant::now(),
                    }),
                    PlayerEvent::Unavailable {
                        play_request_id,
                        track_id,
                    } => Some(ui::Action::PlayerUnavailable {
                        play_request_id,
                        track_uri: track_uri(&track_id),
                    }),
                    PlayerEvent::TimeToPreloadNextTrack { .. } => {
                        Some(ui::Action::PreloadNextTrack)
                    }
                    _ => None,
                };
                if let Some(action) = action {
                    let _ = tx_player.send(action).await;
                }
            }
        });
    }

    let event_task = tokio::spawn(ui::event::run(tx.clone()));

    // Publish state to the desktop media controls and route global media keys
    // back into the same action channel: MPRIS on Linux/BSD, Now Playing on
    // macOS, SMTC on Windows. An unavailable backend simply disables this.
    let media_controls: Option<os_media::MediaControlsHandle> = match os_media::spawn(tx.clone()) {
        Ok(handle) => handle,
        Err(err) => {
            tracing::warn!("Could not start native media controls: {err:#}");
            None
        }
    };
    if let Some(handle) = &media_controls {
        handle.publish(app.mpris_state());
    }

    // Discord Rich Presence mirrors the same snapshot. It is optional: without
    // an application ID or a running Discord client this is a no-op.
    let discord = match discord::spawn(config) {
        Ok(handle) => handle,
        Err(err) => {
            tracing::warn!("Could not start Discord Rich Presence: {err:#}");
            None
        }
    };
    app.discord_presence_available = discord.is_some();
    app.discord_presence_enabled = discord.is_some();
    if let Some(handle) = &discord {
        handle.set_enabled(app.discord_presence_enabled);
        handle.publish(app.mpris_state());
    }

    terminal.draw(|frame| ui::render::render(frame, &app))?;

    let mut last_discord_enabled = app.discord_presence_enabled;
    let mut last_discord_publish = std::time::Instant::now() - std::time::Duration::from_secs(15);
    let result = async {
        while app.running {
            if let Some(action) = rx.recv().await {
                let is_tick = matches!(action, ui::Action::Tick);
                app.handle_action(action)?;
                if let Some(handle) = &media_controls {
                    handle.publish(app.mpris_state());
                }
                if let Some(handle) = &discord {
                    if app.discord_presence_enabled != last_discord_enabled {
                        handle.set_enabled(app.discord_presence_enabled);
                        last_discord_enabled = app.discord_presence_enabled;
                        last_discord_publish =
                            std::time::Instant::now() - std::time::Duration::from_secs(15);
                    }
                    let playing = app.now_playing.as_ref().is_some_and(|np| np.playing);
                    let publish_discord = app.discord_presence_enabled
                        && (!playing
                            || !is_tick
                            || last_discord_publish.elapsed()
                                >= std::time::Duration::from_secs(15));
                    if publish_discord {
                        handle.publish(app.mpris_state());
                        last_discord_publish = std::time::Instant::now();
                    }
                }
                terminal.draw(|frame| ui::render::render(frame, &app))?;
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    event_task.abort();
    if let Some(task) = controller_task {
        task.abort();
    }

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    result
}
