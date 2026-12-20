use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use starness_channels::bridge::ChannelBridge;
use starness_channels::config::ChannelsFile;
use starness_channels::registry::build_channels;
use starness_channels::secrets::{SystemSecretResolver, resolve_secret_string};
use starness_channels::starness_client::StarnessClient;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "starness-channels",
    version,
    about = "Multi-channel messaging bridge for starness serve"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start listening on all enabled channels and bridge messages to `starness serve`.
    Run {
        /// Path to `channels.toml`.
        #[arg(short, long, default_value = "channels.toml")]
        config: PathBuf,
        /// Override `server.url` from `channels.toml`.
        #[arg(long, env = "STARNESS_SERVER_URL")]
        server: Option<String>,
        /// Override `server.machine` from `channels.toml`.
        #[arg(long, env = "STARNESS_MACHINE")]
        machine: Option<String>,
        /// Optional bearer token for authenticating against `starness serve --auth-token`.
        #[arg(long, env = "STARNESS_SERVE_TOKEN")]
        auth_token: Option<String>,
        /// Skip the startup `/health` check against `starness serve`.
        #[arg(long)]
        skip_health_check: bool,
    },
    /// Validate `channels.toml` and verify that all enabled channel secrets resolve.
    Check {
        /// Path to `channels.toml`.
        #[arg(short, long, default_value = "channels.toml")]
        config: PathBuf,
    },
    /// List configured and enabled channels in `channels.toml`.
    List {
        /// Path to `channels.toml`.
        #[arg(short, long, default_value = "channels.toml")]
        config: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Command::List { config } => {
            let cfg = ChannelsFile::load(&config)?;
            let enabled = cfg.enabled_channel_names();
            println!("Server:  {} (machine: {})", cfg.server.url, cfg.server.machine);
            if enabled.is_empty() {
                println!("Enabled: (none)");
            } else {
                println!("Enabled: {}", enabled.join(", "));
            }
            Ok(())
        }
        Command::Check { config } => {
            let cfg = ChannelsFile::load(&config)?;
            let resolver = SystemSecretResolver::for_machine(&cfg.server.machine);
            if let Some(ref raw_tok) = cfg.server.auth_token {
                let _ = resolve_secret_string(raw_tok, &resolver)?;
            }
            let channels = build_channels(&cfg, &resolver)?;
            if channels.is_empty() {
                bail!(
                    "no enabled channels found in `{}`; set `enabled = true` on at least one channel",
                    config.display()
                );
            }
            println!(
                "OK {} ({} enabled channel(s): {})",
                config.display(),
                channels.len(),
                channels
                    .iter()
                    .map(|c| c.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            Ok(())
        }
        Command::Run {
            config,
            server,
            machine,
            auth_token,
            skip_health_check,
        } => {
            let mut cfg = ChannelsFile::load(&config)?;
            if let Some(url) = server {
                cfg.server.url = url;
            }
            if let Some(m) = machine {
                cfg.server.machine = m;
            }

            let resolver = SystemSecretResolver::for_machine(&cfg.server.machine);
            if let Some(tok) = auth_token.filter(|s| !s.trim().is_empty()) {
                cfg.server.auth_token = Some(tok);
            } else if let Some(ref raw_tok) = cfg.server.auth_token {
                cfg.server.auth_token = Some(resolve_secret_string(raw_tok, &resolver)?);
            }
            let channels = build_channels(&cfg, &resolver)?;
            if channels.is_empty() {
                bail!(
                    "no enabled channels found in `{}`; set `enabled = true` on at least one channel",
                    config.display()
                );
            }

            if !skip_health_check {
                let client = StarnessClient::with_auth_token(
                    cfg.server.url.clone(),
                    cfg.server.auth_token.clone(),
                );
                client.health().await?;
            }

            let cancel = CancellationToken::new();
            let ctrlc_cancel = cancel.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    ctrlc_cancel.cancel();
                }
            });

            let bridge = ChannelBridge::new(cfg, channels);
            bridge.run(cancel).await
        }
    }
}
