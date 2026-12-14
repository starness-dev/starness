//! Instantiates enabled `zeroclaw-channels` adapters from [`ChannelsFile`].

use crate::config::ChannelsFile;
use crate::discord::DiscordChannel;
use crate::secrets::{SecretResolver, resolve_opt_secret, resolve_secret_string};
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::Arc;
use zeroclaw_api::channel::Channel;
use zeroclaw_channels::email_channel::{EmailChannel, EmailConfig};
use zeroclaw_channels::imessage::IMessageChannel;
use zeroclaw_channels::matrix::MatrixChannel;
use zeroclaw_channels::slack::SlackChannel;
use zeroclaw_channels::telegram::TelegramChannel;
use zeroclaw_channels::webhook::WebhookChannel;
use zeroclaw_channels::whatsapp::WhatsAppChannel;
use zeroclaw_config::schema::MatrixConfig;

fn static_peers(peers: Vec<String>) -> Arc<dyn Fn() -> Vec<String> + Send + Sync> {
    Arc::new(move || peers.clone())
}

/// Build all enabled channel adapters from `cfg`, resolving secrets via `resolver`.
pub fn build_channels(
    cfg: &ChannelsFile,
    resolver: &dyn SecretResolver,
) -> Result<Vec<Arc<dyn Channel>>> {
    let mut out: Vec<Arc<dyn Channel>> = Vec::new();

    if let Some(tg) = cfg.channels.telegram.as_ref().filter(|c| c.enabled) {
        let token = resolve_secret_string(&tg.bot_token, resolver)
            .context("channels.telegram.bot_token")?;
        let ch = TelegramChannel::new(
            token,
            tg.alias.clone(),
            static_peers(tg.allowed_users.clone()),
            tg.mention_only,
        )
        .with_ack_reactions(tg.ack_reactions);
        out.push(Arc::new(ch));
    }

    if let Some(sl) = cfg.channels.slack.as_ref().filter(|c| c.enabled) {
        let bot_token = resolve_secret_string(&sl.bot_token, resolver)
            .context("channels.slack.bot_token")?;
        let app_token = resolve_opt_secret(sl.app_token.as_deref(), resolver)
            .context("channels.slack.app_token")?;
        let ch = SlackChannel::new(
            bot_token,
            app_token,
            sl.channel_ids.clone(),
            sl.alias.clone(),
            static_peers(sl.allowed_users.clone()),
        );
        out.push(Arc::new(ch));
    }

    if let Some(dc) = cfg.channels.discord.as_ref().filter(|c| c.enabled) {
        let bot_token = resolve_secret_string(&dc.bot_token, resolver)
            .context("channels.discord.bot_token")?;
        let ch = DiscordChannel::new(
            bot_token,
            dc.guild_ids.clone(),
            dc.alias.clone(),
            dc.allowed_users.clone(),
            dc.listen_to_bots,
            dc.mention_only,
        );
        out.push(Arc::new(ch));
    }

    if let Some(wa) = cfg.channels.whatsapp.as_ref().filter(|c| c.enabled) {
        let access_token = resolve_secret_string(&wa.access_token, resolver)
            .context("channels.whatsapp.access_token")?;
        let verify_token = resolve_secret_string(&wa.verify_token, resolver)
            .context("channels.whatsapp.verify_token")?;
        let ch = WhatsAppChannel::new(
            access_token,
            wa.phone_number_id.clone(),
            verify_token,
            wa.alias.clone(),
            static_peers(wa.allowed_numbers.clone()),
        );
        out.push(Arc::new(ch));
    }

    if let Some(im) = cfg.channels.imessage.as_ref().filter(|c| c.enabled) {
        let ch = IMessageChannel::new(
            im.alias.clone(),
            static_peers(im.allowed_contacts.clone()),
        );
        out.push(Arc::new(ch));
    }

    if let Some(mx) = cfg.channels.matrix.as_ref().filter(|c| c.enabled) {
        let access_token = resolve_opt_secret(mx.access_token.as_deref(), resolver)
            .context("channels.matrix.access_token")?;
        let password = resolve_opt_secret(mx.password.as_deref(), resolver)
            .context("channels.matrix.password")?;
        let matrix_cfg: MatrixConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "homeserver": mx.homeserver,
            "access_token": access_token,
            "user_id": mx.user_id,
            "password": password,
            "allowed_rooms": mx.allowed_rooms,
        }))
        .context("failed building zeroclaw MatrixConfig")?;
        let state_dir = cfg
            .routing
            .state_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(".starness-channels/matrix"));
        let ch = MatrixChannel::new(
            matrix_cfg,
            mx.alias.clone(),
            static_peers(mx.allowed_users.clone()),
            state_dir,
        )
        .context("failed initializing MatrixChannel")?
        .with_ack_reactions(mx.ack_reactions);
        out.push(Arc::new(ch));
    }

    if let Some(em) = cfg.channels.email.as_ref().filter(|c| c.enabled) {
        let password =
            resolve_secret_string(&em.password, resolver).context("channels.email.password")?;
        let email_cfg: EmailConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "imap_host": em.imap_host,
            "imap_port": em.imap_port,
            "imap_folder": em.imap_folder,
            "smtp_host": em.smtp_host,
            "smtp_port": em.smtp_port,
            "smtp_tls": em.smtp_tls,
            "username": em.username,
            "password": password,
            "from_address": em.from_address,
        }))
        .context("failed building zeroclaw EmailConfig")?;
        let ch = EmailChannel::new(
            email_cfg,
            em.alias.clone(),
            static_peers(em.allowed_senders.clone()),
        );
        out.push(Arc::new(ch));
    }

    if let Some(wh) = cfg.channels.webhook.as_ref().filter(|c| c.enabled) {
        let auth_header = resolve_opt_secret(wh.auth_header.as_deref(), resolver)
            .context("channels.webhook.auth_header")?;
        let secret = resolve_opt_secret(wh.secret.as_deref(), resolver)
            .context("channels.webhook.secret")?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "channels.webhook.secret is required when webhook is enabled (use `keychain:WEBHOOK_SECRET`)"
                )
            })?;
        let ch = WebhookChannel::new(
            wh.alias.clone(),
            wh.listen_port,
            wh.listen_path.clone(),
            wh.send_url.clone(),
            wh.send_method.clone(),
            auth_header,
            Some(secret),
            None,
            None,
            None,
        );
        out.push(Arc::new(ch));
    }

    Ok(out)
}
