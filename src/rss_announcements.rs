use std::{sync::Arc, time::Duration};

use chrono::{TimeZone, Utc};
use error_stack::{Report, ResultExt};
use feed_rs::model::Feed;
use sqlx::SqlitePool;
use twilight_http::Client;
use twilight_model::{
    channel::message::{embed::EmbedAuthor, Embed},
    id::{
        marker::{ChannelMarker, RoleMarker},
        Id,
    },
    util::Timestamp,
};

use crate::error::RssError;

/// Retrieves the announcements for a specific channel at a `url` specified.
pub async fn get_channel_announcements(
    web_client: &reqwest::Client,
    url: &String,
) -> Result<Feed, Report<RssError>> {
    log::debug!("Fetching announcements at {url}");
    let rss_feed = web_client
        .get(url)
        .send()
        .await
        .change_context(RssError::Fetch)?
        .error_for_status()
        .change_context(RssError::Fetch)?
        .bytes()
        .await
        .change_context(RssError::Fetch)?;
    log::debug!("Received RSS feed response, attempting to parse...");

    let rss_feed = feed_rs::parser::Builder::new()
        .base_uri(Some(url))
        .build()
        .parse(&rss_feed[..])
        .change_context(RssError::Read)?;
    log::debug!("Parsed RSS response to Feed");

    Ok(rss_feed)
}

/// Handles the announcement feed given a list of announcement URLs.
///
/// Checks for new announcements every `check_interval` and posts them to the
/// specified channel ID.
pub async fn handle_announcements(
    announcement_urls: Vec<(String, Id<ChannelMarker>, Option<Id<RoleMarker>>)>,
    pool: SqlitePool,
    client: Arc<Client>,
    check_interval: Duration,
) -> Result<(), Report<RssError>> {
    let web_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(concat!(
            env!("CARGO_PKG_NAME"),
            "/",
            env!("CARGO_PKG_VERSION")
        ))
        .build()
        .expect("Failed to create web client");

    loop {
        log::debug!("Checking for new announcements");

        // check for new announcements
        for (url, channel, role_id) in announcement_urls.iter() {
            let feed = get_channel_announcements(&web_client, url).await;

            // if it was an fetch/read error, output error and move to the next feed
            if let Err(report) = &feed {
                if matches!(report.current_context(), RssError::Fetch)
                    || matches!(report.current_context(), RssError::Read)
                {
                    log::error!("Failed to fetch feed at {url}: {report:?}, ignoring error and continuing to next announcement stream");
                    continue;
                }
            }

            // otherwise, try decode the value and handle logic
            let feed = feed?;

            let mut pool = pool.acquire().await.change_context(RssError::Database)?;

            let database_updated_time = sqlx::query!(
                r#"
				SELECT last_updated_time FROM announcement_feed WHERE id = ?
				"#,
                feed.id
            )
            .fetch_optional(&mut *pool)
            .await
            .change_context(RssError::Database)?
            .map(|timestamp| {
                Utc.timestamp_millis_opt(timestamp.last_updated_time)
                    .single()
                    .ok_or(RssError::Database)
            })
            .transpose()?;

            let Some(database_updated_time) = database_updated_time else {
                // this is our first time running this announcement stream
                // mark the newest post and go to the next announcement stream
                // otherwise we will flood the output with announcements
                let last_updated_time = feed
                    .entries
                    .iter()
                    .filter_map(|entry| entry.updated)
                    .max()
                    .unwrap_or_else(Utc::now)
                    .timestamp_millis();

                sqlx::query!(
                    r#"
				INSERT INTO announcement_feed (id, last_updated_time)
				VALUES (?, ?)
				"#,
                    feed.id,
                    last_updated_time
                )
                .execute(&mut *pool)
                .await
                .change_context(RssError::Database)?;

                log::info!(
                    "First time reading {} stream, not posting it's contents to avoid spam. New posts will be recorded.",
                    feed.title
                        .map(|title| title.content)
                        .unwrap_or_else(|| url.to_owned())
                );

                continue;
            };

            // there are new events, get them all!
            let mut new_entries: Vec<_> = feed
                .entries
                .into_iter()
                .filter_map(|entry| {
                    entry
                        .updated
                        .map(|date| {
                            if date > database_updated_time {
                                Some((entry, date))
                            } else {
                                None
                            }
                        })
                        .unwrap_or_default()
                })
                .collect();

            // if we have already processed the newest post
            if new_entries.is_empty() {
                log::debug!(
                    "No posts newer than the database updated time for {}, moving to next RSS feed",
                    feed.title
                        .map(|title| title.content)
                        .unwrap_or_else(|| url.to_owned())
                );
                continue;
            }

            // post oldest first, so the stored time never passes a post that failed to send
            new_entries.sort_by_key(|(_, date)| *date);

            for (entry, post_date) in new_entries {
                log::info!(
                    "A new post in {} was made at {post_date}",
                    entry
                        .title
                        .clone()
                        .map(|title| title.content)
                        .unwrap_or(entry.id.clone())
                );

                client
                    .create_message(channel.to_owned())
                    .content(&match role_id {
                        Some(id) => format!("<@&{id}>"),
                        None => String::new(),
                    })
                    .change_context(RssError::Post)?
                    .embeds(&[Embed {
                        author: Some(EmbedAuthor {
                            name: format!(
                                "{} ({})",
                                entry
                                    .authors
                                    .into_iter()
                                    .map(|author| author.name)
                                    .collect::<Vec<String>>()
                                    .join(", "),
                                // a feed title will typically be like
                                // CLASS_NAME CLASS_NUMBER: Long Class Description announcements feed
                                feed.title
                                    .clone()
                                    .map(|title| title
                                        .content
                                        .split(':')
                                        .next()
                                        .to_owned()
                                        .unwrap_or("Unknown class")
                                        .to_owned())
                                    .unwrap_or(entry.id)
                            ),
                            icon_url: None,
                            proxy_icon_url: None,
                            url: None,
                        }),
                        color: Some(15844367),
                        description: entry
                            .content
                            .and_then(|content| {
                                content.body.map(|body| {
                                    // `body` may either be text or html
                                    // if it is html, we need to parse it to discord markdown
                                    let mut parsed_body = html2md::parse_html(&body);
                                    parsed_body.truncate(4096);
                                    parsed_body
                                })
                            })
                            // if there was no main `entry.content`, we look to `entry.summary` instead
                            .or(entry.summary.map(|summary| summary.content).map(|body| {
                                // `body` may either be text or html
                                // if it is html, we need to parse it to discord markdown
                                let mut parsed_body = html2md::parse_html(&body);
                                parsed_body.truncate(4096);
                                parsed_body
                            })),
                        title: entry.title.map(|title| title.content),
                        // use this instead of first() so we can take ownership of the link
                        url: entry.links.into_iter().next().map(|link| link.href),
                        fields: vec![],
                        footer: None,
                        timestamp: Some(
                            Timestamp::from_micros(post_date.timestamp_micros())
                                .change_context(RssError::Post)?,
                        ),
                        image: None,
                        kind: "rich".to_string(),
                        provider: None,
                        thumbnail: None,
                        video: None,
                    }])
                    .change_context(RssError::Post)?
                    .await
                    .change_context(RssError::Post)?;

                // update last update time in database
                // we track the newest post rather than when we last checked, as a post
                // made while we are fetching can carry a timestamp before our check time
                let last_updated_time = post_date.timestamp_millis();
                sqlx::query!(
                    r#"
					UPDATE announcement_feed
					SET last_updated_time = ?
					WHERE id = ?
					"#,
                    last_updated_time,
                    feed.id
                )
                .execute(&mut *pool)
                .await
                .change_context(RssError::Database)?;
            }
        }

        log::debug!(
            "Checked all RSS feeds, waiting {} seconds before trying again",
            check_interval.as_secs()
        );
        tokio::time::sleep(check_interval).await;
    }
}
