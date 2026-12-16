use cached::{Cached, LruTtlCache};
use chrono::TimeDelta;
use serenity::all::{
    ActivityData, Context, CreateMessage, EditMember, EventHandler, Guild, GuildId, Message,
    MessageUpdateEvent, Ready, Timestamp, User, UserId,
};
use serenity::async_trait;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{RwLock, RwLockWriteGuard};
use tracing::{error, info, warn};

type MessageHash = [u8; 32];

#[derive(Clone)]
pub struct MessageBurst {
    /// The author of messages in this message burst
    author: User,
    /// The messages sent. These all have the same hash.
    messages: Vec<Message>,
    /// Whether this message burst is considered spam. If true, messages
    /// with the same hash should be deleted immediately without waiting for
    /// any threshold to be crossed
    is_spam: bool,
}

#[derive(Clone)]
struct GuildInfo {
    name: String,
}

pub struct MessageHandler {
    guild_ids: Arc<RwLock<HashMap<GuildId, GuildInfo>>>,
    bursts: Arc<RwLock<LruTtlCache<MessageHash, Arc<RwLock<MessageBurst>>>>>,
}

/// Minimum message length to consider running through the spam detection heuristic
const AUTOBAN_MIN_MESSAGE_LENGTH: usize = 16;
/// How many consecutive messages need to be sent to consider them spam
const AUTOBAN_SPAM_MESSAGE_THRESHOLD: usize = 3;
/// How long users should be timed out in case of spam
pub const AUTOBAN_DURATION: TimeDelta = TimeDelta::days(2);
/// Time within a burst must happen for spam detection to trigger
pub const AUTOBAN_BURST_DURATION: Duration = Duration::from_mins(3);

impl MessageHandler {
    pub fn new() -> Self {
        MessageHandler {
            guild_ids: Arc::new(RwLock::new(HashMap::new())),
            bursts: Arc::new(RwLock::new(
                LruTtlCache::builder()
                    .max_size(1024)
                    .ttl(AUTOBAN_BURST_DURATION)
                    .refresh_on_hit(true)
                    .build()
                    .unwrap(),
            )),
        }
    }

    /// Runs a message through the spam detection heuristic. Returns a `MessageBurst` in case
    /// this message triggered a spam alert.
    async fn filter_message(
        &self,
        message: &Message,
        force_flag_as_spam: bool,
    ) -> Option<Arc<RwLock<MessageBurst>>> {
        // Compute message hash
        let mut hasher = Sha256::new();
        hasher.update(message.author.id.get().to_le_bytes());
        hasher.update(&message.content);
        hasher.update(message.attachments.len().to_le_bytes());
        for attachment in &message.attachments {
            hasher.update(&attachment.size.to_le_bytes());
        }
        let message_hash: MessageHash = hasher.finalize().as_array::<32>().unwrap().clone();

        let mut cache = self.bursts.write().await;
        let cache_entry_arc = cache.cache_get_or_set_with(message_hash, || {
            Arc::new(RwLock::new(MessageBurst {
                author: message.author.clone(),
                messages: vec![],
                is_spam: false,
            }))
        });
        let mut cache_entry = cache_entry_arc.write().await;

        cache_entry.messages.push(message.clone());

        if force_flag_as_spam {
            cache_entry.is_spam = true;
        }

        if cache_entry.is_spam || cache_entry.messages.len() >= AUTOBAN_SPAM_MESSAGE_THRESHOLD {
            Some(cache_entry_arc.clone())
        } else {
            None
        }
    }

    async fn timeout_member_in_all_guilds(&self, ctx: &Context, user_id: &UserId) {
        for (guild_id, guild_info) in self.guild_ids.read().await.iter() {
            info!(
                "Timing out member {} in guild {} ({})",
                user_id, guild_id, guild_info.name
            );

            if let Ok(channels) = guild_id.channels(ctx).await {
                if let Some((channel_id, _)) = channels
                    .iter()
                    .find(|(_, channel)| channel.name == "opher-automod")
                {
                    if let Err(error) = channel_id
                        .send_message(
                            ctx,
                            CreateMessage::new()
                                .content(format!("Auto-Timeout triggered: <@{user_id}>")),
                        )
                        .await
                    {
                        error!("Error sending notification message: {}", error);
                    }
                } else {
                    warn!("Failed to find opher-automod channel in guild {}", guild_id);
                }
            } else {
                error!("Failed to get channels for guild {}", guild_id);
            }

            if let Err(error) = guild_id
                .edit_member(
                    ctx,
                    user_id,
                    EditMember::new()
                        .disable_communication_until_datetime(Timestamp::from(
                            Timestamp::now()
                                .checked_add_signed(AUTOBAN_DURATION)
                                .expect("Failed to get timestamp in 2 days"),
                        ))
                        .audit_log_reason("Classified as spam by Opher"),
                )
                .await
            {
                error!(
                    "Failed to timeout member in guild {} ({}): {}",
                    guild_info.name, guild_id, error
                );
            }
        }
    }

    async fn delete_all_messages(ctx: &Context, mut burst: RwLockWriteGuard<'_, MessageBurst>) {
        for message in &burst.messages {
            if let Err(error) = message.delete(ctx).await {
                error!("Failed to delete message: {}", error);
            }
        }

        burst.messages.clear();
    }

    async fn report_message(&self, ctx: Context, message: Message, force_flag_as_spam: bool) {
        // Ignore other bots, even ourselves. We only serve humans here!
        // (at least ones that pretend to be humans...)
        if message.author.bot {
            return;
        }

        // Ignore short messages with no attachments, no embeds or poll results
        if message.attachments.is_empty()
            && message.embeds.iter().all(|e| {
                e.kind
                    .as_ref()
                    .is_some_and(|kind| matches!(kind.as_str(), "poll_result"))
            })
            && message.content.len() <= AUTOBAN_MIN_MESSAGE_LENGTH
        {
            return;
        }

        if message.guild_id.is_none() {
            // If the message is not in a server, ignore it
            return;
        };

        let Some(burst_arc) = self.filter_message(&message, force_flag_as_spam).await else {
            // No messages need to be deleted
            return;
        };
        let mut burst = burst_arc.write().await;

        ctx.set_activity(Some(ActivityData::custom("Deleting spam messages…")));

        if !burst.is_spam {
            burst.is_spam = true;

            warn!(
                "Burst detected: {} ({})",
                &burst.author.name, &burst.author.id
            );

            if let Some(message) = burst.messages.first() {
                warn!(
                    "Message content: << {} >> ({} attachment{})",
                    message.content,
                    message.attachments.len(),
                    if message.attachments.len() == 1 {
                        ""
                    } else {
                        "s"
                    }
                );

                let empty_field_string = "-".to_string();
                for (index, embed) in message.embeds.iter().enumerate() {
                    warn!("Embed {index}:");
                    warn!(
                        "  Kind:      {}",
                        embed.kind.as_ref().unwrap_or(&empty_field_string)
                    );
                    warn!(
                        "  URL:       {}",
                        embed.url.as_ref().unwrap_or(&empty_field_string)
                    );
                    warn!(
                        "  Image URL: {}",
                        embed
                            .image
                            .as_ref()
                            .map(|i| &i.url)
                            .unwrap_or(&empty_field_string)
                    );
                }
            }

            self.timeout_member_in_all_guilds(&ctx, &message.author.id)
                .await;
        } else {
            warn!(
                "Incoming message from an already triggered burst, will delete immediately: {} ({})",
                &burst.author.name, &burst.author.id
            );
        }

        Self::delete_all_messages(&ctx, burst).await;

        ctx.set_activity(None);
    }
}

#[async_trait]
impl EventHandler for MessageHandler {
    async fn guild_create(&self, _ctx: Context, guild: Guild, _is_new: Option<bool>) {
        info!("Discovered Guild {} ({})", guild.name, guild.id);
        self.guild_ids.write().await.insert(
            guild.id,
            GuildInfo {
                name: guild.name.clone(),
            },
        );
    }

    async fn message(&self, ctx: Context, message: Message) {
        self.report_message(ctx, message, false).await;
    }

    async fn message_update(
        &self,
        ctx: Context,
        old_if_available: Option<Message>,
        new: Option<Message>,
        event: MessageUpdateEvent,
    ) {
        // Attachment changes (e.g. Discord adding link previews) is also a message update.
        // If we don't have the old message, we can't be sure what caused this update, so we
        // discard the update.
        let Some(old) = old_if_available else {
            return;
        };

        // If we still have the old message and the content didn't change, this
        // message update is ignored.
        if Some(old.content) == event.content {
            return;
        }

        let mut message = match new {
            Some(new) => new,
            None => match ctx.http.get_message(event.channel_id, event.id).await {
                Ok(message) => message,
                Err(err) => {
                    error!("Failed to fetch updated message: {err}");
                    return;
                }
            },
        };

        // Users cannot add attachments to existing messages in the Discord client,
        // but this is not enforced on the API level. So whenever this happens it's likely
        // a bot.
        let force_flag_as_spam = old.attachments.len() < message.attachments.len();

        // Make sure guild_id is set. It is only set if the message was
        // retrieved through the Discord Gateway
        message.guild_id = event.guild_id;

        self.report_message(ctx, message, force_flag_as_spam).await
    }

    async fn ready(&self, _ctx: Context, ready: Ready) {
        info!("{} is connected!", ready.user.name);
    }
}
