mod message_handler;

use crate::message_handler::MessageHandler;
use clap::{Parser, Subcommand};
use serenity::Client;
use serenity::all::{EditMember, GatewayIntents, GuildId, GuildPagination, Timestamp, UserId};
use std::env;
use tracing::error;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
pub struct CliArgs {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Timeout a user manually
    Timeout { user_id: UserId },
    /// Unrestrict ("untimeout") a user manually
    Unrestrict { user_id: UserId },
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let token =
        env::var("DISCORD_TOKEN").expect("Expected environment variable DISCORD_TOKEN to be set");

    let intents =
        GatewayIntents::GUILD_MESSAGES | GatewayIntents::GUILDS | GatewayIntents::MESSAGE_CONTENT;

    let cli = CliArgs::parse();
    if let Some(command) = &cli.command {
        let client = Client::builder(&token, intents)
            .await
            .expect("Error creating client");

        let mut previous: Option<GuildId> = None;

        loop {
            let guilds = client
                .http
                .get_guilds(previous.map(GuildPagination::After), Some(10))
                .await
                .expect("Failed to fetch guilds");

            let user_id = match command {
                Command::Timeout { user_id } => user_id,
                Command::Unrestrict { user_id } => user_id,
            };
            let edit = match command {
                Command::Timeout { .. } => {
                    EditMember::new().disable_communication_until_datetime(Timestamp::from(
                        Timestamp::now()
                            .checked_add_signed(message_handler::AUTOBAN_DURATION)
                            .expect("Failed to get timestamp in 2 days"),
                    ))
                }
                Command::Unrestrict { .. } => EditMember::new().enable_communication(),
            };

            for guild in &guilds {
                client
                    .http
                    .edit_member(
                        guild.id,
                        user_id.clone(),
                        &edit,
                        Some("Manually timed out by Opher on command"),
                    )
                    .await
                    .expect("Failed to timeout member");
            }

            if let Some(last) = guilds.into_iter().rev().next() {
                previous = Some(last.id)
            } else {
                break;
            }
        }
    } else {
        let mut client = Client::builder(&token, intents)
            .event_handler(MessageHandler::new())
            .await
            .expect("Error creating client");

        if let Err(why) = client.start().await {
            error!("Client error: {why:?}");
        }
    }
}
