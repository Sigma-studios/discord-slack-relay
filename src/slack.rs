//! Slack side: Socket Mode listener (Slack→Discord, membership, channel and pin
//! events) and the bot poster/editor (Discord→Slack).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use slack_morphism::errors::SlackClientError;
use slack_morphism::prelude::*;
use tokio::sync::mpsc;

use crate::db::DiscordMsgRef;
use crate::media::{self, DownloadedFile};
use crate::relay::AppState;

type SlackHyperConnector = slack_morphism::prelude::SlackClientHyperHttpsConnector;

/// Which Discord message an upload mirrors. Slack's upload API doesn't return
/// the share message's ts, but the share arrives as our own message event;
/// the link is registered under the file ids before sharing, so that event can
/// complete the mapping (making the message editable and deletable later).
#[derive(Clone)]
pub struct UploadLink {
    pub discord_msg_id: String,
    pub slack_thread_ts: Option<String>,
    pub discord_thread_id: Option<String>,
}

struct PendingUpload {
    link: UploadLink,
    file_ids: Vec<String>,
    registered: std::time::Instant,
}

/// Uploads awaiting their share event, keyed by Slack file id.
static PENDING_UPLOADS: Lazy<Mutex<HashMap<String, Arc<PendingUpload>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn register_upload(link: UploadLink, file_ids: Vec<String>) {
    let pending = Arc::new(PendingUpload { link, file_ids: file_ids.clone(), registered: std::time::Instant::now() });
    let mut map = PENDING_UPLOADS.lock().expect("pending uploads lock poisoned");
    // Drop entries whose share event never came.
    map.retain(|_, p| p.registered.elapsed() < std::time::Duration::from_secs(600));
    for id in file_ids {
        map.insert(id, pending.clone());
    }
}

fn claim_upload(file_ids: &[String]) -> Option<Arc<PendingUpload>> {
    let mut map = PENDING_UPLOADS.lock().expect("pending uploads lock poisoned");
    let pending = file_ids.iter().find_map(|id| map.get(id).cloned())?;
    for id in &pending.file_ids {
        map.remove(id);
    }
    Some(pending)
}

/// Caption of a relayed Discord upload. Slack shows uploads under the bot's
/// own name (files.completeUploadExternal ignores `username`), so the
/// sender's name leads the text in bold.
pub fn upload_caption(username: &str, text: &str) -> String {
    let name = username
        .replace('*', "")
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    if text.trim().is_empty() {
        format!("*{name}*")
    } else {
        format!("*{name}*\n{text}")
    }
}

/// Post a relayed Discord message into Slack as the bot, shown under the
/// Discord sender's name and avatar (`chat:write.customize`). `thread_ts` set →
/// threaded reply. `files` non-empty → external upload flow with the text as
/// the initial comment. Returns the Slack ts (empty for uploads, which are
/// mapped later through `link`).
#[allow(clippy::too_many_arguments)]
pub async fn post_to_slack(
    state: &AppState,
    slack_channel_id: &str,
    text: &str,
    username: &str,
    icon_url: Option<String>,
    thread_ts: Option<String>,
    files: Vec<DownloadedFile>,
    link: Option<UploadLink>,
) -> Result<String> {
    let session = state.slack.open_session(&state.slack_bot_token);

    if files.is_empty() {
        let content = SlackMessageContent::new().with_text(text.to_string());
        let mut req = SlackApiChatPostMessageRequest::new(slack_channel_id.into(), content)
            .with_username(username.to_string());
        if let Some(url) = icon_url {
            req = req.with_icon_url(url);
        }
        if let Some(tts) = thread_ts {
            req = req.with_thread_ts(tts.into());
        }
        let resp = session
            .chat_post_message(&req)
            .await
            .context("chat.postMessage")?;
        let ts = resp.ts.to_string();
        state.db.mark_self_posted(&ts).await?;
        return Ok(ts);
    }

    // External upload flow: get url → PUT bytes → complete (shares to channel).
    let mut completed = Vec::new();
    let mut file_ids = Vec::new();
    for f in files {
        let get = SlackApiFilesGetUploadUrlExternalRequest::new(f.filename.clone(), f.bytes.len());
        let got = session
            .get_upload_url_external(&get)
            .await
            .context("files.getUploadURLExternal")?;
        let via = SlackApiFilesUploadViaUrlRequest::new(
            got.upload_url,
            f.bytes,
            f.mimetype.unwrap_or_else(|| "application/octet-stream".to_string()),
        );
        session
            .files_upload_via_url(&via)
            .await
            .context("files upload via url")?;
        file_ids.push(got.file_id.to_string());
        completed.push(SlackApiFilesComplete::new(got.file_id));
    }
    // Register before completing: the share event can arrive before the
    // completion call returns.
    if let Some(link) = link {
        register_upload(link, file_ids);
    }

    let mut complete = SlackApiFilesCompleteUploadExternalRequest::new(completed)
        .with_channel_id(slack_channel_id.into())
        .with_initial_comment(upload_caption(username, text))
        .with_username(username.to_string());
    if let Some(tts) = thread_ts {
        complete = complete.with_thread_ts(tts.into());
    }
    session
        .files_complete_upload_external(&complete)
        .await
        .context("files.completeUploadExternal")?;

    // The share message's ts isn't returned; our share event maps it.
    Ok(String::new())
}

/// Our own upload's message event: link it to the Discord message it mirrors.
async fn link_own_upload(state: &AppState, channel_id: &str, ts: &str, ev: &SlackMessageEvent) -> Result<()> {
    let ids: Vec<String> = ev
        .content
        .as_ref()
        .and_then(|c| c.files.as_ref())
        .map(|fs| fs.iter().map(|f| f.id.to_string()).collect())
        .unwrap_or_default();
    if ids.is_empty() {
        return Ok(());
    }
    let Some(pending) = claim_upload(&ids) else {
        tracing::debug!(%channel_id, %ts, ?ids, "own upload with no pending discord link");
        return Ok(());
    };
    state
        .db
        .map_message(
            channel_id,
            ts,
            &pending.link.discord_msg_id,
            "discord",
            pending.link.slack_thread_ts.as_deref(),
            pending.link.discord_thread_id.as_deref(),
        )
        .await?;
    state.db.set_slack_file_ids(channel_id, ts, &pending.file_ids).await?;
    tracing::debug!(%channel_id, %ts, "linked uploaded files to their discord message");
    Ok(())
}

/// Delete files our bot uploaded (mirror of deleting the Discord message).
/// Best effort: a file already gone is fine.
pub async fn delete_files_on_slack(state: &AppState, file_ids: &[String]) {
    let session = state.slack.open_session(&state.slack_bot_token);
    for id in file_ids {
        let req = SlackApiFilesDeleteRequest::new(id.clone().into());
        if let Err(e) = session.files_delete(&req).await {
            tracing::debug!(file = %id, error = ?e, "slack file delete failed");
        }
    }
}

/// Edit a message our bot posted (mirror of a Discord edit).
pub async fn update_on_slack(state: &AppState, channel_id: &str, ts: &str, text: &str) -> Result<()> {
    let session = state.slack.open_session(&state.slack_bot_token);
    let content = SlackMessageContent::new().with_text(text.to_string());
    let req = SlackApiChatUpdateRequest::new(channel_id.into(), content, ts.into());
    session.chat_update(&req).await.context("chat.update")?;
    Ok(())
}

/// Delete a message our bot posted (mirror of a Discord delete).
pub async fn delete_on_slack(state: &AppState, channel_id: &str, ts: &str) -> Result<()> {
    let session = state.slack.open_session(&state.slack_bot_token);
    let req = SlackApiChatDeleteRequest::new(channel_id.into(), ts.into());
    session.chat_delete(&req).await.context("chat.delete")?;
    Ok(())
}

/// Add or remove our bot's reaction on a Slack message (mirror of Discord
/// reactions). `names` are candidate spellings of one emoji, tried in order
/// until Slack knows the name. Already reacted / already gone is fine.
pub async fn set_reaction_on_slack(
    state: &AppState,
    channel_id: &str,
    ts: &str,
    names: &[String],
    present: bool,
) -> Result<()> {
    let session = state.slack.open_session(&state.slack_bot_token);
    for name in names {
        let result = if present {
            let req = SlackApiReactionsAddRequest::new(channel_id.into(), name.clone().into(), ts.into());
            session.reactions_add(&req).await.map(|_| ())
        } else {
            let req = SlackApiReactionsRemoveRequest::new(name.clone().into())
                .with_channel(channel_id.into())
                .with_timestamp(ts.into());
            session.reactions_remove(&req).await.map(|_| ())
        };
        match result {
            Err(SlackClientError::ApiError(e)) if e.code == "invalid_name" => continue,
            Err(SlackClientError::ApiError(e)) if matches!(e.code.as_str(), "already_reacted" | "no_reaction") => {
                return Ok(())
            }
            other => return other.context(if present { "reactions.add" } else { "reactions.remove" }),
        }
    }
    tracing::debug!(?names, "no Slack emoji matches this reaction; skipped");
    Ok(())
}

/// Mirror an inbound Slack message into Discord.
pub async fn handle_slack_message(state: &AppState, ev: &SlackMessageEvent) -> Result<()> {
    let Some(channel) = ev.origin.channel.as_ref() else {
        return Ok(());
    };
    let channel_id = channel.to_string();
    let ts = ev.origin.ts.to_string();

    // Mirror plain messages, file shares and thread broadcasts; route edits and
    // deletes; skip joins and other system subtypes.
    match &ev.subtype {
        None
        | Some(SlackMessageEventType::FileShare)
        | Some(SlackMessageEventType::ThreadBroadcast) => {}
        Some(SlackMessageEventType::MessageChanged) => {
            return handle_slack_edit(state, &channel_id, ev).await;
        }
        Some(SlackMessageEventType::MessageDeleted) => {
            return handle_slack_delete(state, &channel_id, ev).await;
        }
        Some(SlackMessageEventType::ChannelTopic) | Some(SlackMessageEventType::ChannelPurpose) => {
            return refresh_topic(state, &channel_id).await;
        }
        Some(_) => return Ok(()),
    }

    // Loop prevention: anything our own bot posted (relayed Discord messages).
    // Our own uploads are only used to learn their ts. Slack delivers a bot's
    // upload as a plain message carrying files, not as a `file_share`.
    if is_our_bot(state, &ev.sender) {
        return link_own_upload(state, &channel_id, &ts, ev).await;
    }
    if state.db.is_self_posted(&ts).await? {
        return Ok(());
    }
    // Already mirrored (a redelivered event, e.g. after a restart).
    if state.db.message_by_slack_ts(&channel_id, &ts).await?.is_some() {
        tracing::debug!(%channel_id, %ts, "slack message already mirrored; skipping");
        return Ok(());
    }

    let content = ev.content.as_ref();
    let text = content.and_then(|c| c.text.clone()).unwrap_or_default();

    // We only receive messages for channels the bot is in, so an unpaired
    // channel means a missed join event: provision it now.
    let pair = match state.db.pair_by_slack(&channel_id).await? {
        Some(p) => p,
        None => {
            handle_bot_membership(state, &channel_id, true).await?;
            match state.db.pair_by_slack(&channel_id).await? {
                Some(p) => p,
                None => return Ok(()),
            }
        }
    };
    if pair.archived != 0 {
        return Ok(());
    }

    let user_id = ev.sender.user.as_ref().map(|u| u.to_string()).unwrap_or_default();
    let profile = ev.sender.user_profile.as_ref();
    let sender_name = state.slack_display_name(&user_id, profile).await;
    let sender_avatar = state.slack_avatar(&user_id, profile).await;
    // A pasted permalink or a forward: show the quoted message, not the link.
    let embeds = crate::quote::embeds_in(state, &channel_id, &ts, content).await;
    let text = crate::quote::strip_quoted_links(&text, &embeds.quotes);
    let (mut discord_text, ping_everyone) = state.slack_text_for_discord(&text).await;
    push_line(&mut discord_text, &crate::quote::render(state, &embeds.quotes).await);
    for url in &embeds.images {
        push_line(&mut discord_text, url);
    }

    // Files, the message's own then those of the messages it quotes: download
    // with the bot token and re-upload; ones too large (or unavailable) become
    // a line linking back to Slack instead of vanishing.
    let mut refs: Vec<FileRef> = content
        .and_then(|c| c.files.as_ref())
        .into_iter()
        .flatten()
        .map(|sf| FileRef {
            id: Some(sf.id.to_string()),
            name: sf.name.clone().unwrap_or_else(|| "file".to_string()),
            url_private: sf.url_private.as_ref().map(|u| u.to_string()),
            permalink: sf.permalink.as_ref().map(|u| u.to_string()),
        })
        .collect();
    let quoted_files = crate::quote::files(state, &embeds.quotes).await;
    let quoted_ids: Vec<String> = quoted_files.iter().filter_map(|r| r.id.clone()).collect();
    refs.extend(quoted_files);
    let (files, notices) = download_files(state, &refs).await;
    for notice in notices {
        push_line(&mut discord_text, &notice);
    }

    // Thread handling: a reply (thread_ts present and != ts) goes into a Discord
    // thread hanging off the mirrored parent message.
    let slack_thread_ts = ev
        .origin
        .thread_ts
        .as_ref()
        .map(|t| t.to_string())
        .filter(|t| *t != ts);
    let discord_thread_id = match &slack_thread_ts {
        Some(thread_ts) => Some(resolve_discord_thread(state, &pair, &channel_id, thread_ts).await?),
        None => None,
    };

    let posted = post_with_recovery(
        state,
        pair,
        &sender_name,
        sender_avatar.as_deref(),
        &discord_text,
        discord_thread_id,
        &files,
        ping_everyone,
    )
    .await?;

    // "Also send to channel": Discord has no equivalent, so post a second copy
    // in the main channel too; it's recorded so edits and deletes follow it.
    let mut broadcast_ids = Vec::new();
    if matches!(ev.subtype, Some(SlackMessageEventType::ThreadBroadcast)) && posted.thread_id.is_some() {
        broadcast_ids = crate::discord::post_to_discord(
            state,
            &posted.pair,
            &sender_name,
            sender_avatar.as_deref(),
            &broadcast_text(&discord_text),
            None,
            &files,
            ping_everyone,
        )
        .await?;
    }

    tracing::debug!(%channel_id, %ts, files = files.len(), parts = posted.message_ids.len(), "relayed slack message to discord");

    let discord_thread = posted.thread_id.map(|t| t.to_string());
    state
        .db
        .map_message(
            &channel_id,
            &ts,
            &posted.message_ids[0].to_string(),
            "slack",
            slack_thread_ts.as_deref(),
            discord_thread.as_deref(),
        )
        .await?;
    let in_thread = |id: &u64| DiscordMsgRef { message_id: *id, thread_id: posted.thread_id };
    let parts: Vec<DiscordMsgRef> = posted.message_ids[1..].iter().map(in_thread).collect();
    state.db.set_extras(&channel_id, &ts, ROLE_PART, &parts).await?;
    let broadcast: Vec<DiscordMsgRef> = broadcast_ids
        .iter()
        .map(|id| DiscordMsgRef { message_id: *id, thread_id: None })
        .collect();
    state.db.set_extras(&channel_id, &ts, ROLE_BROADCAST, &broadcast).await?;
    state.db.add_quote_files(&channel_id, &ts, &quoted_ids).await?;
    Ok(())
}

/// Append `line` on its own line (nothing if it's empty).
/// A Slack file to mirror.
pub(crate) struct FileRef {
    pub id: Option<String>,
    pub name: String,
    pub url_private: Option<String>,
    pub permalink: Option<String>,
}

/// Discord takes at most this many attachments on one message.
const DISCORD_MAX_FILES: usize = 10;

/// Download Slack files for re-upload to Discord. Those that can't be (too
/// large, inaccessible, past Discord's attachment cap) come back as notice
/// lines linking to Slack.
async fn download_files(state: &AppState, refs: &[FileRef]) -> (Vec<DownloadedFile>, Vec<String>) {
    let mut files = Vec::new();
    let mut notices = Vec::new();
    let token = token_value(&state.slack_bot_token);
    for r in refs {
        let name = &r.name;
        let link = r
            .permalink
            .as_ref()
            .map(|u| format!("[{name}](<{u}>)"))
            .unwrap_or_else(|| name.clone());
        let Some(url) = r.url_private.as_ref() else {
            notices.push(format!("📎 {link} (not available to the relay)"));
            continue;
        };
        if files.len() == DISCORD_MAX_FILES {
            notices.push(format!("📎 {link} (past Discord's {DISCORD_MAX_FILES} attachments; open in Slack)"));
            continue;
        }
        match media::download_slack_file(url, name, &token).await {
            Ok(media::Download::File(f)) => files.push(f),
            Ok(media::Download::TooLarge(size)) => notices.push(format!(
                "📎 {link} (too large to mirror, {}; open in Slack)",
                media::human_size(size)
            )),
            Err(e) => {
                tracing::warn!(error = ?e, "slack file download failed");
                notices.push(format!("📎 {link} (couldn't be mirrored)"));
            }
        }
    }
    (files, notices)
}

fn push_line(text: &mut String, line: &str) {
    if line.is_empty() {
        return;
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
}

/// Extra-message roles (see migration 0004).
pub(crate) const ROLE_PART: &str = "part";
pub(crate) const ROLE_BROADCAST: &str = "broadcast";

/// Text of the main-channel copy of an "also send to channel" reply.
fn broadcast_text(discord_text: &str) -> String {
    format!("↪ *replied to a thread:*\n{discord_text}")
}

struct Posted {
    pair: crate::db::ChannelPair,
    /// One id per part (several when the text was split for Discord).
    message_ids: Vec<u64>,
    thread_id: Option<u64>,
}

/// Post to Discord; if the mirrored channel (or its webhook) was deleted on
/// Discord, recreate the mirror and post there instead (top-level: the old
/// thread went away with the channel).
#[allow(clippy::too_many_arguments)]
async fn post_with_recovery(
    state: &AppState,
    pair: crate::db::ChannelPair,
    sender_name: &str,
    sender_avatar: Option<&str>,
    text: &str,
    thread_id: Option<u64>,
    files: &[DownloadedFile],
    ping_everyone: bool,
) -> Result<Posted> {
    let first = crate::discord::post_to_discord(
        state, &pair, sender_name, sender_avatar, text, thread_id, files, ping_everyone,
    )
    .await;
    match first {
        Ok(message_ids) => Ok(Posted { pair, message_ids, thread_id }),
        Err(e) if crate::discord::is_gone(&e) => {
            tracing::warn!(slack_channel = %pair.slack_channel_id, "mirror channel was deleted on Discord; recreating it");
            state.db.reset_channel(&pair.slack_channel_id).await?;
            handle_bot_membership(state, &pair.slack_channel_id, true).await?;
            let pair = state
                .db
                .pair_by_slack(&pair.slack_channel_id)
                .await?
                .context("mirror not recreated")?;
            let message_ids = crate::discord::post_to_discord(
                state, &pair, sender_name, sender_avatar, text, None, files, ping_everyone,
            )
            .await?;
            Ok(Posted { pair, message_ids, thread_id: None })
        }
        Err(e) => Err(e),
    }
}

fn is_our_bot(state: &AppState, sender: &SlackMessageSender) -> bool {
    sender.bot_id.as_ref().map(|b| b.to_string()) == Some(state.bot_id.clone())
        || sender.user.as_ref().map(|u| u.to_string()) == Some(state.bot_user_id.clone())
}

/// A Slack message was edited → edit its Discord mirror. Only messages that
/// originated in Slack (our webhook posts) are editable on Discord.
async fn handle_slack_edit(state: &AppState, channel_id: &str, ev: &SlackMessageEvent) -> Result<()> {
    let Some(edited) = ev.message.as_ref() else { return Ok(()) };
    if is_our_bot(state, &edited.sender) {
        return Ok(());
    }
    let text = edited.content.as_ref().and_then(|c| c.text.clone()).unwrap_or_default();
    // message_changed also fires for link unfurls etc.: skip unless the text or
    // the attachments changed (a quoted message's unfurl can arrive late).
    let prev = ev.previous_message.as_ref().and_then(|p| p.content.as_ref());
    let text_changed = prev.and_then(|c| c.text.as_deref()) != Some(text.as_str());
    let prev_attachments = prev.and_then(|c| c.attachments.as_ref());
    let attachments = edited.content.as_ref().and_then(|c| c.attachments.as_ref());
    if !text_changed && prev_attachments == attachments {
        return Ok(());
    }

    let ts = edited.ts.to_string();
    let embeds = crate::quote::embeds_in(state, channel_id, &ts, edited.content.as_ref()).await;
    // Only a website preview was added: nothing changes on Discord.
    if !text_changed && embeds.quotes.is_empty() && embeds.images.is_empty() {
        return Ok(());
    }
    let Some(row) = state.db.message_by_slack_ts(channel_id, &ts).await? else {
        return Ok(());
    };
    if row.origin != "slack" {
        return Ok(());
    }
    let Some(pair) = state.db.pair_by_slack(channel_id).await? else { return Ok(()) };

    let text = crate::quote::strip_quoted_links(&text, &embeds.quotes);
    let (mut content, _) = state.slack_text_for_discord(&text).await;
    push_line(&mut content, &crate::quote::render(state, &embeds.quotes).await);
    for url in &embeds.images {
        push_line(&mut content, url);
    }

    // Every part of the mirrored message (it may have been split), in order;
    // Slack reactions stay as the last line.
    let reaction_line = state.db.reaction_line(channel_id, &ts).await?.unwrap_or_default();
    let mut parts = vec![primary_ref(&row)?];
    parts.extend(state.db.extras(channel_id, &ts, ROLE_PART).await?);
    let kept = crate::discord::sync_edit(state, &pair, &parts, &content, &reaction_line).await?;
    state.db.set_extras(channel_id, &ts, ROLE_PART, &kept[1..]).await?;

    // Slack usually adds a quote in an edit right after the post: attach the
    // files of quoted messages not handled yet, where the message's own files
    // are (its last part).
    let done = state.db.quote_file_ids(channel_id, &ts).await?;
    let new_refs: Vec<FileRef> = crate::quote::files(state, &embeds.quotes)
        .await
        .into_iter()
        .filter(|r| r.id.as_ref().is_some_and(|id| !done.contains(id)))
        .collect();
    let (new_files, notices) = download_files(state, &new_refs).await;
    for notice in &notices {
        tracing::warn!(%channel_id, %ts, %notice, "quoted file not mirrored");
    }
    let mut attach_to: Vec<DiscordMsgRef> = kept.last().copied().into_iter().collect();

    // The main-channel copy of an "also send to channel" reply follows too.
    let broadcast = state.db.extras(channel_id, &ts, ROLE_BROADCAST).await?;
    if !broadcast.is_empty() {
        let kept = crate::discord::sync_edit(state, &pair, &broadcast, &broadcast_text(&content), &reaction_line).await?;
        state.db.set_extras(channel_id, &ts, ROLE_BROADCAST, &kept).await?;
        attach_to.extend(kept.last().copied());
    }
    if !new_files.is_empty() {
        for msg in attach_to {
            crate::discord::add_files(state, &pair, msg, &new_files).await?;
        }
        tracing::debug!(%channel_id, %ts, files = new_files.len(), "attached quoted files to the discord copy");
    }
    let new_ids: Vec<String> = new_refs.into_iter().filter_map(|r| r.id).collect();
    state.db.add_quote_files(channel_id, &ts, &new_ids).await?;
    tracing::debug!(%channel_id, %ts, "mirrored slack edit to discord");
    Ok(())
}

pub(crate) fn primary_ref(row: &crate::db::MessageRow) -> Result<DiscordMsgRef> {
    Ok(DiscordMsgRef {
        message_id: row.discord_msg_id.parse()?,
        thread_id: row.discord_thread_id.as_deref().map(str::parse).transpose()?,
    })
}

/// A Slack message was deleted → delete its Discord mirror.
async fn handle_slack_delete(state: &AppState, channel_id: &str, ev: &SlackMessageEvent) -> Result<()> {
    let Some(ts) = ev
        .deleted_ts
        .as_ref()
        .or(ev.previous_message.as_ref().map(|p| &p.ts))
        .map(|t| t.to_string())
    else {
        return Ok(());
    };
    let Some(row) = state.db.message_by_slack_ts(channel_id, &ts).await? else {
        return Ok(());
    };
    if row.origin != "slack" {
        return Ok(());
    }
    let Some(pair) = state.db.pair_by_slack(channel_id).await? else { return Ok(()) };

    // The message, its extra parts and its main-channel copy all go.
    let mut all = vec![primary_ref(&row)?];
    all.extend(state.db.extras(channel_id, &ts, ROLE_PART).await?);
    all.extend(state.db.extras(channel_id, &ts, ROLE_BROADCAST).await?);
    for part in all {
        crate::discord::delete_on_discord(state, &pair, part.message_id, part.thread_id).await?;
    }
    state.db.delete_message_mapping(channel_id, &ts).await?;
    tracing::debug!(%channel_id, %ts, "mirrored slack delete to discord");
    Ok(())
}

/// Find or create the Discord thread for a Slack thread_ts.
async fn resolve_discord_thread(
    state: &AppState,
    pair: &crate::db::ChannelPair,
    channel_id: &str,
    thread_ts: &str,
) -> Result<u64> {
    if let Some(tid) = state.db.discord_thread_for(channel_id, thread_ts).await? {
        return Ok(tid.parse()?);
    }
    // Need the Discord message mirroring the Slack thread parent to hang off.
    let parent_discord_id = state
        .db
        .discord_id_for_slack_ts(channel_id, thread_ts)
        .await?
        .context("thread parent not yet mirrored")?;
    let tid = crate::discord::create_thread_on(
        state,
        pair,
        parent_discord_id.parse()?,
        "thread",
    )
    .await?;
    state.db.map_thread(channel_id, thread_ts, &tid.to_string()).await?;
    Ok(tid)
}

/// The bot was added to / removed from a Slack channel → provision / archive.
pub async fn handle_bot_membership(state: &AppState, channel_id: &str, joined: bool) -> Result<()> {
    if joined {
        let session = state.slack.open_session(&state.slack_bot_token);
        let req = SlackApiConversationsInfoRequest::new(channel_id.into());
        let info = session.conversations_info(&req).await.context("conversations.info")?;
        let name = info.channel.name.clone().unwrap_or_else(|| channel_id.to_string());
        let is_private = info.channel.flags.is_private.unwrap_or(false);
        crate::discord::provision_channel(state, channel_id, &name, is_private).await?;
        sync_topic(state, channel_id, &info.channel).await?;
    } else if let Some(pair) = state.db.pair_by_slack(channel_id).await? {
        crate::discord::archive_channel(state, &pair).await?;
    }
    Ok(())
}

/// Provision Discord mirrors for every Slack channel the bot is already in.
/// Covers invites that happened while the relay wasn't running (no
/// member_joined_channel event reached us), and resumes archived pairs.
pub async fn reconcile_memberships(state: &AppState) -> Result<()> {
    let session = state.slack.open_session(&state.slack_bot_token);
    let mut cursor: Option<SlackCursorId> = None;
    let mut provisioned = 0usize;
    loop {
        let mut req = SlackApiUsersConversationsRequest::new()
            .with_types(vec![SlackConversationType::Public, SlackConversationType::Private])
            .with_exclude_archived(true)
            .with_limit(200);
        if let Some(c) = cursor.take() {
            req = req.with_cursor(c);
        }
        let resp = session
            .users_conversations(&req)
            .await
            .context("users.conversations")?;
        for ch in resp.channels {
            let id = ch.id.to_string();
            match state.db.pair_by_slack(&id).await? {
                Some(pair) if pair.archived != 0 => state.db.set_archived(&id, false).await?,
                Some(_) => {}
                None => {
                    let name = ch.name.clone().unwrap_or_else(|| id.clone());
                    let is_private = ch.flags.is_private.unwrap_or(false);
                    match crate::discord::provision_channel(state, &id, &name, is_private).await {
                        Ok(_) => provisioned += 1,
                        Err(e) => tracing::warn!(channel = %id, error = ?e, "startup provisioning failed"),
                    }
                }
            }
            if let Err(e) = sync_topic(state, &id, &ch).await {
                tracing::warn!(channel = %id, error = ?e, "topic sync failed");
            }
        }
        match resp.response_metadata.and_then(|m| m.next_cursor) {
            Some(c) if !c.to_string().is_empty() => cursor = Some(c),
            _ => break,
        }
    }
    tracing::info!(provisioned, "reconciled slack channel memberships");
    Ok(())
}

/// Mirror a Slack channel's topic (or its purpose when the topic is empty) as
/// the Discord channel topic. Skips the edit when nothing changed: Discord
/// rate-limits channel edits to a couple per 10 minutes.
async fn sync_topic(state: &AppState, channel_id: &str, info: &SlackChannelInfo) -> Result<()> {
    let non_empty = |d: &Option<SlackChannelDetails>| {
        d.as_ref().map(|d| d.value.trim().to_string()).filter(|v| !v.is_empty())
    };
    let topic = non_empty(&info.topic)
        .or_else(|| non_empty(&info.purpose))
        .map(|t| crate::format::decode_entities(&t))
        .unwrap_or_default();
    let stored = state.db.stored_topic(channel_id).await?;
    if stored.as_deref() == Some(topic.as_str()) || (stored.is_none() && topic.is_empty()) {
        return Ok(());
    }
    let Some(pair) = state.db.pair_by_slack(channel_id).await? else { return Ok(()) };
    crate::discord::set_topic(state, &pair, &topic).await?;
    state.db.store_topic(channel_id, &topic).await?;
    Ok(())
}

async fn refresh_topic(state: &AppState, channel_id: &str) -> Result<()> {
    let session = state.slack.open_session(&state.slack_bot_token);
    let req = SlackApiConversationsInfoRequest::new(channel_id.into());
    let info = session.conversations_info(&req).await.context("conversations.info")?;
    sync_topic(state, channel_id, &info.channel).await
}

/// Events slack-morphism doesn't model (they arrive as raw JSON): private
/// channel lifecycle (`group_*`) and pins.
async fn handle_raw_event(state: &AppState, v: &serde_json::Value) -> Result<()> {
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or_default();
    let channel_id = raw_channel_id(v);
    match kind {
        "group_rename" => {
            let name = v.pointer("/channel/name").and_then(|n| n.as_str());
            if let (Some(pair), Some(name)) = (state.db.pair_by_slack(&channel_id).await?, name) {
                crate::discord::rename_channel(state, &pair, name).await?;
            }
        }
        "group_archive" => set_archived(state, &channel_id, true).await?,
        "group_unarchive" => set_archived(state, &channel_id, false).await?,
        "group_deleted" => archive_deleted(state, &channel_id).await?,
        "pin_added" | "pin_removed" => {
            let Some(ts) = v.pointer("/item/message/ts").and_then(|t| t.as_str()) else {
                return Ok(()); // pinned file or other non-message item
            };
            let Some(row) = state.db.message_by_slack_ts(&channel_id, ts).await? else {
                return Ok(());
            };
            let Some(pair) = state.db.pair_by_slack(&channel_id).await? else { return Ok(()) };
            let thread_id = row.discord_thread_id.as_deref().map(str::parse).transpose()?;
            crate::discord::set_pinned(state, &pair, row.discord_msg_id.parse()?, thread_id, kind == "pin_added")
                .await?;
        }
        _ => tracing::trace!(%kind, "unhandled raw slack event"),
    }
    Ok(())
}

/// Channel id of a raw event: `channel` is an id string for most events, an
/// object for renames; pins use `channel_id`.
fn raw_channel_id(v: &serde_json::Value) -> String {
    v.get("channel")
        .and_then(|c| c.as_str().or_else(|| c.get("id").and_then(|i| i.as_str())))
        .or_else(|| v.get("channel_id").and_then(|c| c.as_str()))
        .unwrap_or_default()
        .to_string()
}

/// A Slack channel was deleted: stop mirroring and mark the Discord channel.
async fn archive_deleted(state: &AppState, channel_id: &str) -> Result<()> {
    if let Some(pair) = state.db.pair_by_slack(channel_id).await? {
        crate::discord::archive_channel(state, &pair).await?;
    }
    Ok(())
}

fn token_value(token: &SlackApiToken) -> String {
    token.token_value.value().clone()
}

/// Connect the Socket Mode listener and run until the process is stopped.
pub async fn run_socket_mode(state: AppState) -> Result<()> {
    let app_token = SlackApiToken::new(state.config.slack_app_token.clone().into());

    let listener_environment = Arc::new(
        SlackClientEventsListenerEnvironment::new(state.slack.clone())
            .with_user_state(state.clone()),
    );

    let callbacks = SlackSocketModeListenerCallbacks::new().with_push_events(on_push_event);

    let listener = SlackClientSocketModeListener::new(
        &SlackClientSocketModeConfig::new(),
        listener_environment,
        callbacks,
    );

    listener.listen_for(&app_token).await?;
    listener.serve().await;
    Ok(())
}

/// Socket Mode callback. Slack only counts an event as delivered once this
/// returns (the ack is sent afterwards) and redelivers it after ~3 s, so the
/// work is queued and this returns immediately. Mirroring a picture used to
/// take longer than that, and every redelivery posted it again.
async fn on_push_event(
    event: SlackPushEventCallback,
    _client: Arc<SlackClient<SlackHyperConnector>>,
    states: SlackClientEventsUserState,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = {
        let guard = states.read().await;
        guard
            .get_user_state::<AppState>()
            .cloned()
            .ok_or("AppState missing from listener user state")?
    };
    let event_id = event.event_id.to_string();
    if !first_sighting(&event_id) {
        tracing::debug!(%event_id, "slack redelivered an event already handled; ignoring");
        return Ok(());
    }
    let key = queue_key(&event.event);
    enqueue(&state, key, event.event);
    Ok(())
}

/// Recently handled event ids (bounded), for dropping Slack redeliveries.
struct Seen {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

const SEEN_CAPACITY: usize = 2000;

static SEEN: Lazy<Mutex<Seen>> = Lazy::new(|| {
    Mutex::new(Seen { ids: HashSet::new(), order: VecDeque::new() })
});

fn first_sighting(event_id: &str) -> bool {
    let mut seen = SEEN.lock().expect("seen-set lock poisoned");
    if !seen.ids.insert(event_id.to_string()) {
        return false;
    }
    seen.order.push_back(event_id.to_string());
    if seen.order.len() > SEEN_CAPACITY {
        if let Some(oldest) = seen.order.pop_front() {
            seen.ids.remove(&oldest);
        }
    }
    true
}

/// One ordered worker per Slack channel: events for a channel are handled in
/// arrival order (a slow picture can't be overtaken by the next message), while
/// channels proceed independently.
static QUEUES: Lazy<Mutex<HashMap<String, mpsc::UnboundedSender<SlackEventCallbackBody>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn enqueue(state: &AppState, key: String, body: SlackEventCallbackBody) {
    let mut queues = QUEUES.lock().expect("queue map lock poisoned");
    let tx = queues.entry(key).or_insert_with(|| {
        let (tx, mut rx) = mpsc::unbounded_channel::<SlackEventCallbackBody>();
        let state = state.clone();
        tokio::spawn(async move {
            while let Some(body) = rx.recv().await {
                if let Err(e) = dispatch(&state, body).await {
                    tracing::error!(error = ?e, "slack event handler failed");
                }
            }
        });
        tx
    });
    if tx.send(body).is_err() {
        tracing::error!("slack event worker stopped; event dropped");
    }
}

/// The Slack channel an event belongs to, used as its queue key.
fn queue_key(body: &SlackEventCallbackBody) -> String {
    let channel = match body {
        SlackEventCallbackBody::Message(ev) => ev.origin.channel.as_ref().map(|c| c.to_string()),
        SlackEventCallbackBody::MemberJoinedChannel(ev) => Some(ev.channel.to_string()),
        SlackEventCallbackBody::MemberLeftChannel(ev) => Some(ev.channel.to_string()),
        SlackEventCallbackBody::ChannelArchive(ev) => Some(ev.channel.to_string()),
        SlackEventCallbackBody::ChannelUnarchive(ev) => Some(ev.channel.to_string()),
        SlackEventCallbackBody::ChannelRename(ev) => Some(ev.channel.id.to_string()),
        SlackEventCallbackBody::ChannelDeleted(ev) => Some(ev.channel.to_string()),
        SlackEventCallbackBody::ReactionAdded(ev) => reacted_message(&ev.item).map(|(c, _)| c),
        SlackEventCallbackBody::ReactionRemoved(ev) => reacted_message(&ev.item).map(|(c, _)| c),
        SlackEventCallbackBody::Unknown(v) => Some(raw_channel_id(v)).filter(|c| !c.is_empty()),
        _ => None,
    };
    channel.unwrap_or_else(|| "_other".to_string())
}

/// Route one Slack event to its handler.
async fn dispatch(state: &AppState, body: SlackEventCallbackBody) -> Result<()> {
    match body {
        SlackEventCallbackBody::Message(ev) => handle_slack_message(state, &ev).await,
        SlackEventCallbackBody::MemberJoinedChannel(ev) => {
            if ev.user.to_string() == state.bot_user_id {
                handle_bot_membership(state, ev.channel.as_ref(), true).await
            } else {
                Ok(())
            }
        }
        SlackEventCallbackBody::MemberLeftChannel(ev) => {
            if ev.user.to_string() == state.bot_user_id {
                handle_bot_membership(state, ev.channel.as_ref(), false).await
            } else {
                Ok(())
            }
        }
        SlackEventCallbackBody::ChannelArchive(ev) => set_archived(state, ev.channel.as_ref(), true).await,
        SlackEventCallbackBody::ChannelUnarchive(ev) => {
            set_archived(state, ev.channel.as_ref(), false).await
        }
        SlackEventCallbackBody::ChannelRename(ev) => {
            if let (Some(pair), Some(name)) = (
                state.db.pair_by_slack(ev.channel.id.as_ref()).await?,
                ev.channel.name.clone(),
            ) {
                crate::discord::rename_channel(state, &pair, &name).await
            } else {
                Ok(())
            }
        }
        SlackEventCallbackBody::ChannelDeleted(ev) => archive_deleted(state, ev.channel.as_ref()).await,
        SlackEventCallbackBody::ReactionAdded(ev) => on_reaction(state, &ev.user, &ev.item).await,
        SlackEventCallbackBody::ReactionRemoved(ev) => on_reaction(state, &ev.user, &ev.item).await,
        SlackEventCallbackBody::Unknown(v) => handle_raw_event(state, &v).await,
        other => {
            tracing::trace!(?other, "unhandled slack event");
            Ok(())
        }
    }
}

/// (channel, ts) of a reacted message; None for reactions on files.
fn reacted_message(item: &SlackReactionsItem) -> Option<(String, String)> {
    match item {
        SlackReactionsItem::Message(m) => Some((m.origin.channel.as_ref()?.to_string(), m.origin.ts.to_string())),
        SlackReactionsItem::File(_) => None,
    }
}

/// A Slack reaction changed. The relay bot's own reactions mirror Discord's
/// and are left out of the line, so they can't change it.
async fn on_reaction(state: &AppState, user: &SlackUserId, item: &SlackReactionsItem) -> Result<()> {
    if user.to_string() == state.bot_user_id {
        return Ok(());
    }
    let Some((channel_id, ts)) = reacted_message(item) else { return Ok(()) };
    crate::reactions::sync_from_slack(state, &channel_id, &ts).await
}

async fn set_archived(state: &AppState, channel_id: &str, archived: bool) -> Result<()> {
    state.db.set_archived(channel_id, archived).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_caption_leads_with_the_sender() {
        assert_eq!(upload_caption("Arluc (Discord)", ""), "*Arluc (Discord)*");
        assert_eq!(upload_caption("Arluc (Discord)", "look"), "*Arluc (Discord)*\nlook");
        assert_eq!(upload_caption("*a<b* (Discord)", " "), "*a&lt;b (Discord)*");
    }

    #[test]
    fn redelivered_events_are_dropped() {
        assert!(first_sighting("Ev-test-1"));
        assert!(!first_sighting("Ev-test-1"));
        assert!(first_sighting("Ev-test-2"));
    }

    #[test]
    fn upload_share_claims_its_discord_message_once() {
        let link = UploadLink {
            discord_msg_id: "111".into(),
            slack_thread_ts: None,
            discord_thread_id: None,
        };
        register_upload(link, vec!["F-a".into(), "F-b".into()]);
        // The share event lists any of the files; all of them are released.
        let claimed = claim_upload(&["F-b".into()]).expect("pending upload");
        assert_eq!(claimed.link.discord_msg_id, "111");
        assert!(claim_upload(&["F-a".into()]).is_none());
        assert!(claim_upload(&["F-unknown".into()]).is_none());
    }

    #[test]
    fn seen_set_stays_bounded() {
        for i in 0..(SEEN_CAPACITY + 10) {
            first_sighting(&format!("Ev-bound-{i}"));
        }
        let seen = SEEN.lock().unwrap();
        assert!(seen.ids.len() <= SEEN_CAPACITY);
        assert_eq!(seen.ids.len(), seen.order.len());
    }
}
