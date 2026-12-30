mod config;
mod controller;
mod lounge;
mod supervisor;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use config::{Config, resolve_config_path};
use lounge::{LoungeClient, get_screen, normalize_pairing_code};
use std::path::PathBuf;
use tokio::sync::watch;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "yt-auto-cc",
    version,
    about = "Automatically enable closed captions on YouTube TV clients via the YouTube Lounge API"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Pair a YouTube TV device using its 12-digit TV link code and save its screen_id
    Pair {
        /// TV pairing code shown under Settings -> Link with TV code (spaces/dashes allowed)
        pairing_code: String,
        /// Friendly name for this device (defaults to the screen name returned by YouTube)
        #[arg(long)]
        name: Option<String>,
        /// Path to config.toml (default: ~/.config/yt-auto-cc/config.toml)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Watch all configured devices and automatically enable closed captions
    Run {
        /// Path to config.toml (default: ~/.config/yt-auto-cc/config.toml)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// One-shot debugging command to set subtitles on a specific screen and video
    SetCc {
        /// Paired device screen_id
        #[arg(long)]
        screen_id: String,
        /// YouTube video ID
        #[arg(long)]
        video_id: String,
        /// Subtitle language code (e.g. en, en-US, es)
        #[arg(long, default_value = "en")]
        language: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Pair {
            pairing_code,
            name,
            config,
        } => {
            let clean_code = normalize_pairing_code(&pairing_code);
            let screen = get_screen(&clean_code).await?;
            let device_name = name
                .filter(|n| !n.trim().is_empty())
                .or_else(|| (!screen.name.trim().is_empty()).then(|| screen.name.clone()))
                .unwrap_or_else(|| "YouTube TV".to_string());

            let cfg_path = resolve_config_path(config)?;
            let mut cfg = Config::load_or_default(&cfg_path)?;
            let inserted = cfg.upsert_device(device_name.clone(), screen.screen_id.clone());
            cfg.save(&cfg_path)?;

            println!(
                "{} device '{}' (screen_id: {}) in {}",
                if inserted { "Added" } else { "Updated" },
                device_name,
                screen.screen_id,
                cfg_path.display()
            );
        }
        Commands::Run { config } => {
            let cfg_path = resolve_config_path(config)?;
            let cfg = Config::load(&cfg_path)?;
            if cfg.devices.is_empty() {
                bail!(
                    "No devices configured in {}. Run `yt-auto-cc pair <pairing_code>` first.",
                    cfg_path.display()
                );
            }

            info!(
                config = %cfg_path.display(),
                devices = cfg.devices.len(),
                language = %cfg.language,
                re_enable_on_drop = cfg.re_enable_on_drop,
                "Starting yt-auto-cc daemon"
            );

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let mut handles = Vec::with_capacity(cfg.devices.len());
            for device in cfg.devices {
                let lang = cfg.language.clone();
                let re_enable = cfg.re_enable_on_drop;
                let remote_name = cfg.remote_name.clone();
                let rx = shutdown_rx.clone();
                handles.push(tokio::spawn(supervisor::run_device(
                    device,
                    lang,
                    re_enable,
                    remote_name,
                    rx,
                )));
            }

            tokio::signal::ctrl_c().await?;
            warn!("Received Ctrl+C; shutting down device watchers...");
            let _ = shutdown_tx.send(true);

            for handle in handles {
                let _ = handle.await;
            }
            info!("Shutdown complete");
        }
        Commands::SetCc {
            screen_id,
            video_id,
            language,
        } => {
            let mut client = LoungeClient::new(&screen_id, "yt-auto-cc")?;
            client.refresh_lounge_token().await?;
            client.bind().await?;
            client.set_subtitles_track(&video_id, &language).await?;
            println!(
                "Sent setSubtitlesTrack(videoId={video_id}, languageCode={language}) to screen_id={screen_id}"
            );
        }
    }

    Ok(())
}
