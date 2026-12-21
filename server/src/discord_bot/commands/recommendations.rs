//! Weekly trend picks, preserving TMDB's ranking rather than re-sorting by popularity.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use chrono::{DateTime, Datelike, Days, NaiveTime, TimeZone, Utc, Weekday};
use chrono_tz::America::Los_Angeles;
use serde::Deserialize;
use serenity::all::{
    ChannelId, ChannelType, CommandInteraction, CreateActionRow, CreateAllowedMentions,
    CreateCommand, CreateEmbed, CreateEmbedFooter, CreateInteractionResponseFollowup,
    CreateMessage, EditInteractionResponse, GuildId, Http,
};
use tokio::{sync::Mutex, time::Instant};

use super::media::{add_buttons, MediaKind};
use crate::{IBundleClient, MediaBundle};

const TMDB_URL: &str = "https://api.themoviedb.org/3";
const CACHE_TTL: Duration = Duration::from_secs(3600);
const MAX_RESULTS: usize = 5;

#[derive(Clone, Debug, serde::Serialize, Deserialize)]
pub struct WeeklySchedule {
    day: Weekday,
    time: NaiveTime,
}

impl Default for WeeklySchedule {
    fn default() -> Self {
        Self {
            day: Weekday::Sun,
            time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        }
    }
}

impl WeeklySchedule {
    fn next_after(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        let today = now.with_timezone(&Los_Angeles).date_naive();
        // A nonexistent spring-forward time skips that week's slot. A repeated fall-back
        // time uses its first occurrence only. Always choose a strictly future slot.
        for offset in 0..=14 {
            let date = today.checked_add_days(Days::new(offset)).unwrap();
            if date.weekday() == self.day {
                if let Some(next) = Los_Angeles
                    .from_local_datetime(&date.and_time(self.time))
                    .earliest()
                {
                    if next > now {
                        return next.with_timezone(&Utc);
                    }
                }
            }
        }
        unreachable!("a weekly Pacific slot exists within two weeks")
    }
}

#[derive(Deserialize)]
struct TrendingPage {
    results: Vec<TrendingItem>,
}

#[derive(Deserialize)]
struct TrendingItem {
    id: u64,
    adult: bool,
    title: Option<String>,
    name: Option<String>,
    overview: Option<String>,
    release_date: Option<String>,
    first_air_date: Option<String>,
    poster_path: Option<String>,
}

#[derive(Deserialize)]
struct ExternalIds {
    tvdb_id: Option<u64>,
}

struct Rankings {
    movies: Vec<TrendingItem>,
    shows: Vec<TrendingItem>,
    tvdb_ids: HashMap<u64, Option<u64>>,
}

pub struct Recommendations {
    client: reqwest::Client,
    api_key: String,
    cache: Mutex<Option<(Instant, Rankings)>>,
}

impl Recommendations {
    pub fn new(api_key: String) -> Self {
        Self {
            client: reqwest::Client::new(),
            api_key,
            cache: Mutex::new(None),
        }
    }

    pub async fn run<C: IBundleClient>(
        &self,
        media_bundle: &MediaBundle<C>,
        command: &CommandInteraction,
        http: &Http,
    ) -> Result<(), String> {
        let (content, cards) = self.content_at(TMDB_URL, media_bundle).await?;
        let mut cards = cards.into_iter();
        let mut response = EditInteractionResponse::new()
            .content(content)
            .allowed_mentions(CreateAllowedMentions::new());
        if let Some((embed, buttons)) = cards.next() {
            response = response.embed(embed).components(vec![buttons]);
        }
        if let Err(why) = command.edit_response(http, response).await {
            tracing::error!("Cannot send recommendations response: {why}");
            return Ok(());
        }
        // Discord attaches buttons to messages, so each remaining title gets its own follow-up.
        for (embed, buttons) in cards {
            let response = CreateInteractionResponseFollowup::new()
                .embed(embed)
                .components(vec![buttons])
                .allowed_mentions(CreateAllowedMentions::new());
            if let Err(why) = command.create_followup(http, response).await {
                tracing::error!("Cannot send recommendation card: {why}");
                break;
            }
        }
        Ok(())
    }

    async fn content_at<C: IBundleClient>(
        &self,
        base_url: &str,
        media_bundle: &MediaBundle<C>,
    ) -> Result<(&'static str, Vec<(CreateEmbed, CreateActionRow)>), String> {
        if self.api_key.trim().is_empty() {
            return Err("Recommendations need a configured TMDB API key (tmdb_api_key).".into());
        }
        // Tracking can change at any time, even when the TMDB rankings are still fresh.
        let (tracked_movies, tracked_shows) =
            media_bundle.tracked_media_ids().await.map_err(|_| {
                "Could not check tracked titles in Radarr or Sonarr. Please try again later."
            })?;
        // Cache the rankings, including candidates below the display limit, so new adds can
        // be replaced on the next request without waiting for a TMDB refresh.
        let mut cache = self.cache.lock().await;
        if cache
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= CACHE_TTL)
        {
            let (movies, shows) = tokio::try_join!(
                self.get::<TrendingPage>(base_url, "/trending/movie/week", "movie trending"),
                self.get::<TrendingPage>(base_url, "/trending/tv/week", "tv trending")
            )?;
            *cache = Some((
                Instant::now(),
                Rankings {
                    movies: picks(movies, "movie"),
                    shows: picks(shows, "tv"),
                    tvdb_ids: HashMap::new(),
                },
            ));
        }
        let (_, rankings) = cache.as_mut().unwrap();
        let mut cards: Vec<_> = rankings
            .movies
            .iter()
            .filter(|item| !tracked_movies.contains(&item.id))
            .take(MAX_RESULTS)
            .map(|item| {
                (
                    embed(item, "movie", format!("TMDB ID: {}", item.id)),
                    add_buttons(MediaKind::Movie, item.id, false),
                )
            })
            .collect();
        let mut seen_tvdb = tracked_shows;
        let mut show_count = 0;
        for item in &rankings.shows {
            let tvdb_id = match rankings.tvdb_ids.entry(item.id) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let path = format!("/tv/{}/external_ids", item.id);
                    let ids: ExternalIds = self.get(base_url, &path, "tv external ids").await?;
                    *entry.insert(ids.tvdb_id.filter(|id| *id != 0))
                }
            };
            // Sonarr tracks and adds shows by TVDB ID, not the TMDB ID used for ranking.
            let Some(id) = tvdb_id.filter(|id| seen_tvdb.insert(*id)) else {
                continue;
            };
            cards.push((
                embed(item, "tv", format!("TVDB ID: {id}")),
                add_buttons(MediaKind::Show, id, false),
            ));
            show_count += 1;
            if show_count == MAX_RESULTS {
                break;
            }
        }
        let content = if cards.is_empty() {
            "No eligible untracked movies or shows in this week's TMDB trending results."
        } else {
            "Weekly trending picks: up to 5 untracked movies and 5 untracked shows in TMDB trend order. Choose a quality below the title you want. Adult-flagged titles excluded. Plex availability is not checked.\nThis product uses the TMDB API but is not endorsed or certified by TMDB."
        };
        Ok((content, cards))
    }

    pub async fn post_weekly<C: IBundleClient>(
        self: Arc<Self>,
        http: Arc<Http>,
        guild: GuildId,
        channel: Option<ChannelId>,
        schedule: Option<WeeklySchedule>,
        media_bundle: MediaBundle<C>,
    ) {
        let (Some(channel), Some(schedule)) = (channel, schedule) else {
            std::future::pending::<()>().await;
            return;
        };
        loop {
            let next = schedule.next_after(Utc::now());
            // Recheck wall time periodically to tolerate system clock adjustments.
            while Utc::now() < next {
                let wait = (next - Utc::now()).to_std().unwrap_or_default();
                tokio::time::sleep(wait.min(Duration::from_secs(60))).await;
            }
            // Validate the configured destination without creating or modifying channels.
            match channel.to_channel(&http).await {
                Ok(serenity::all::Channel::Guild(destination))
                    if destination.guild_id == guild && destination.kind == ChannelType::Text => {}
                _ => {
                    tracing::error!("Weekly recommendations skipped: destination is not a text channel in the configured guild");
                    continue;
                }
            }
            match self.content_at(TMDB_URL, &media_bundle).await {
                Ok((content, cards)) => {
                    let mut messages = cards.into_iter().map(|(embed, buttons)| {
                        CreateMessage::new().embed(embed).components(vec![buttons])
                    });
                    let first = messages.next().unwrap_or_default().content(content);
                    for message in std::iter::once(first).chain(messages) {
                        if let Err(why) = channel
                            .send_message(
                                &http,
                                message.allowed_mentions(CreateAllowedMentions::new()),
                            )
                            .await
                        {
                            // Do not retry an ambiguous send: it may already have reached Discord.
                            tracing::error!("Weekly recommendations could not be delivered: {why}");
                            break;
                        }
                    }
                }
                Err(error) => tracing::error!("Weekly recommendations skipped: {error}"),
            }
        }
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        base_url: &str,
        path: &str,
        kind: &str,
    ) -> Result<T, String> {
        let response = self
            .client
            .get(format!("{base_url}{path}"))
            .query(&[("language", "en-US"), ("api_key", self.api_key.as_str())])
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|_| format!("TMDB {kind} request failed. Please try again later."))?;
        if !response.status().is_success() {
            // Do not surface provider bodies or request URLs (which contain credentials).
            return Err(format!(
                "TMDB {kind} returned HTTP {}. Check the API key or try again later.",
                response.status().as_u16()
            ));
        }
        let body = response
            .bytes()
            .await
            .map_err(|_| format!("TMDB {kind} response could not be read."))?;
        serde_json::from_slice(&body)
            .map_err(|_| format!("TMDB returned an invalid {kind} response."))
    }
}

fn picks(page: TrendingPage, kind: &str) -> Vec<TrendingItem> {
    let mut seen = HashSet::new();
    page.results
        .into_iter()
        .filter(|item| {
            let title = if kind == "movie" {
                &item.title
            } else {
                &item.name
            };
            !item.adult
                && item.id != 0
                && title.as_ref().is_some_and(|title| !title.trim().is_empty())
                && seen.insert(item.id)
        })
        .collect()
}

/// `id` is the footer's id line: the id the matching add command takes.
fn embed(item: &TrendingItem, kind: &str, id: String) -> CreateEmbed {
    let (label, title, date) = if kind == "movie" {
        (
            "Movie",
            item.title.as_deref().unwrap_or_default(),
            &item.release_date,
        )
    } else {
        (
            "Show",
            item.name.as_deref().unwrap_or_default(),
            &item.first_air_date,
        )
    };
    let year = date
        .as_deref()
        .and_then(|s| s.split('-').next())
        .filter(|s| s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()));
    // Keep cards compact and titles within Discord's limit even for supplementary Unicode.
    let title: String = title.chars().take(80).collect();
    let title = match year {
        Some(year) => format!("{label}: {title} ({year})"),
        None => format!("{label}: {title}"),
    };
    let mut embed = CreateEmbed::new()
        .title(title)
        .url(format!("https://www.themoviedb.org/{kind}/{}", item.id))
        .description(
            item.overview
                .as_deref()
                .unwrap_or_default()
                .chars()
                .take(150)
                .collect::<String>(),
        )
        .footer(CreateEmbedFooter::new(format!("TMDB weekly trends · {id}")));
    if let Some(path) = item
        .poster_path
        .as_deref()
        .filter(|path| !path.trim().is_empty())
    {
        embed = embed.thumbnail(format!("https://image.tmdb.org/t/p/w185{path}"));
    }
    embed
}

pub fn register() -> CreateCommand {
    CreateCommand::new("recommendations")
        .description("Show this week's trending movies and shows in general")
        .dm_permission(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BundleClient, Config};
    use axum::{extract::Request, http::StatusCode, routing::get, Json, Router};
    use serde_json::{json, Value};
    use std::{
        future::IntoFuture,
        sync::atomic::{AtomicBool, Ordering},
    };

    fn bundle_at(port: u16) -> MediaBundle<BundleClient> {
        let config = Config {
            radarr_port: port,
            sonarr_port: port,
            ..Default::default()
        };
        MediaBundle::from_client_with_config(BundleClient::default(), &config)
    }

    #[test]
    fn weekly_schedule_uses_pacific_calendar_without_startup_or_dst_duplicates() {
        let schedule = WeeklySchedule::default();
        for (now, expected) in [
            ("2026-03-01T17:59:59Z", "2026-03-01T18:00:00Z"),
            ("2026-03-01T18:00:00Z", "2026-03-08T17:00:00Z"),
            ("2026-03-01T18:00:01Z", "2026-03-08T17:00:00Z"),
            ("2026-10-25T17:00:00Z", "2026-11-01T18:00:00Z"),
        ] {
            assert_eq!(
                schedule.next_after(now.parse().unwrap()),
                expected.parse::<DateTime<Utc>>().unwrap()
            );
        }
        let sunday: WeeklySchedule = serde_yaml::from_str("day: Sun\ntime: '01:30:00'").unwrap();
        assert_eq!(
            sunday.next_after("2026-11-01T08:30:00Z".parse().unwrap()),
            "2026-11-08T09:30:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        let gap: WeeklySchedule = serde_yaml::from_str("day: Sun\ntime: '02:30:00'").unwrap();
        assert_eq!(
            gap.next_after("2026-03-08T09:00:00Z".parse().unwrap()),
            "2026-03-15T09:30:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert!(serde_yaml::from_str::<WeeklySchedule>("day: Fri\ntime: '25:00:00'").is_err());
    }

    #[tokio::test]
    async fn recommendations_backfill_tracked_titles_and_bind_buttons_to_untracked_ids() {
        async fn feed(request: Request) -> Json<Value> {
            assert!(!request.headers().contains_key("authorization"));
            assert_eq!(
                request.uri().query(),
                Some("language=en-US&api_key=test-api-key")
            );
            if let Some(path) = request.uri().path().strip_prefix("/tv/") {
                let id = path
                    .strip_suffix("/external_ids")
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                return Json(json!({"id": id, "tvdb_id": (id != 9).then_some(81181 + id)}));
            }
            let is_movie = request.uri().path() == "/trending/movie/week";
            let rows = if is_movie {
                json!([
                    {"id": 1, "adult": true, "title": "Adult"},
                    {"id": 8, "adult": false, "title": "Weekly first", "popularity": 1, "release_date": "2025-10-01", "poster_path": "/movie-cover.jpg"},
                    {"id": 8, "adult": false, "title": "Duplicate"},
                    {"id": 2, "adult": false, "title": "Weekly second"},
                    {"id": 0, "adult": false, "title": "Invalid"},
                    {"id": 3, "adult": false, "title": " "},
                    {"id": 4, "adult": false, "title": "Fourth", "popularity": 9999, "poster_path": ""},
                    {"id": 5, "adult": false, "title": "Fifth", "poster_path": null},
                    {"id": 6, "adult": false, "title": "Sixth"},
                    {"id": 7, "adult": false, "title": "Replacement"},
                    {"id": 18, "adult": false, "title": "Over limit"}
                ])
            } else {
                let mut rows = vec![
                    json!({"id": 8, "adult": false, "name": "A show", "first_air_date": "2024-03-02", "overview": "é".repeat(1000), "poster_path": "/show-cover.jpg"}),
                    json!({"id": 9, "adult": false, "name": "Brand new show"}),
                ];
                rows.extend(
                    (10..=15)
                        .map(|id| json!({"id": id, "adult": false, "name": format!("Show {id}")})),
                );
                json!(rows)
            };
            Json(json!({"results": rows}))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}");
        let bundle = bundle_at(address.port());
        let added_movie = Arc::new(AtomicBool::new(false));
        let tracked = added_movie.clone();
        let server = tokio::spawn(
            axum::serve(
                listener,
                Router::new()
                    .route("/trending/movie/week", get(feed))
                    .route("/trending/tv/week", get(feed))
                    .route("/tv/:id/external_ids", get(feed))
                    .route(
                        "/api/v3/movie",
                        get(move || async move {
                            let mut movies =
                                vec![json!({"id": 8, "tmdbId": 2, "monitored": false})];
                            if tracked.load(Ordering::SeqCst) {
                                movies.push(json!({"id": 52, "tmdbId": 8}));
                            }
                            Json(movies)
                        }),
                    )
                    .route(
                        "/api/v3/series",
                        get(|| async { Json(json!([{"id": 8, "tvdbId": 81191}])) }),
                    ),
            )
            .into_future(),
        );
        let recommendations = Recommendations::new("test-api-key".into());
        let (content, cards) = recommendations.content_at(&url, &bundle).await.unwrap();
        assert!(content.contains("Choose a quality"));
        assert_eq!(cards.len(), 10);
        let mut embeds = Vec::new();
        for ((embed, row), (kind, id)) in cards.into_iter().zip([
            ("movie", 8),
            ("movie", 4),
            ("movie", 5),
            ("movie", 6),
            ("movie", 7),
            ("show", 81189),
            ("show", 81192),
            ("show", 81193),
            ("show", 81194),
            ("show", 81195),
        ]) {
            let message =
                serde_json::to_value(CreateMessage::new().embed(embed).components(vec![row]))
                    .unwrap();
            assert_eq!(message["embeds"].as_array().unwrap().len(), 1);
            embeds.push(message["embeds"][0].clone());
            let buttons = message["components"][0]["components"].as_array().unwrap();
            assert_eq!(buttons.len(), 2);
            for (button, (profile, label)) in buttons
                .iter()
                .zip([("HD-1080p", "Add 1080p"), ("Ultra-HD", "Add 4K")])
            {
                assert_eq!(button["label"], label);
                assert_eq!(button["disabled"], false);
                assert_eq!(
                    button["custom_id"],
                    format!("media-add:{kind}:{id}:{profile}")
                );
            }
        }
        assert_eq!(
            embeds[0]["footer"]["text"],
            "TMDB weekly trends · TMDB ID: 8"
        );
        assert_eq!(
            embeds[5]["footer"]["text"],
            "TMDB weekly trends · TVDB ID: 81189"
        );
        assert_eq!(embeds[0]["title"], "Movie: Weekly first (2025)");
        assert_eq!(embeds[4]["url"], "https://www.themoviedb.org/movie/7");
        assert_eq!(embeds[5]["title"], "Show: A show (2024)");
        assert_eq!(embeds[5]["url"], "https://www.themoviedb.org/tv/8");
        assert_eq!(
            embeds[0]["thumbnail"]["url"],
            "https://image.tmdb.org/t/p/w185/movie-cover.jpg"
        );
        assert_eq!(
            embeds[5]["thumbnail"]["url"],
            "https://image.tmdb.org/t/p/w185/show-cover.jpg"
        );
        for index in [1, 2, 3] {
            assert!(
                embeds[index].get("thumbnail").is_none(),
                "missing, null, or empty poster paths should omit the image"
            );
        }
        assert_eq!(
            embeds[5]["description"].as_str().unwrap().chars().count(),
            150
        );
        // A newly tracked movie is replaced even when TMDB is unreachable and ranking is cached.
        added_movie.store(true, Ordering::SeqCst);
        let unavailable = "http://127.0.0.1:0";
        let (_, cached) = recommendations
            .content_at(unavailable, &bundle)
            .await
            .unwrap();
        assert_eq!(cached.len(), 10);
        assert_eq!(
            serde_json::to_value(&cached[0].0).unwrap()["title"],
            "Movie: Fourth"
        );
        assert_eq!(
            serde_json::to_value(&cached[4].0).unwrap()["url"],
            "https://www.themoviedb.org/movie/18"
        );

        // Expired results must fail rather than silently claiming stale data is current.
        recommendations.cache.lock().await.as_mut().unwrap().0 = Instant::now() - CACHE_TTL;
        assert!(recommendations
            .content_at(unavailable, &bundle)
            .await
            .is_err());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let unauthorized_server = tokio::spawn(
            axum::serve(
                listener,
                Router::new().fallback(get(|| async {
                    (StatusCode::UNAUTHORIZED, "secret provider body")
                })),
            )
            .into_future(),
        );
        let error = recommendations.content_at(&url, &bundle).await.unwrap_err();
        assert!(error.contains("401"));
        assert!(!error.contains("secret"));
        assert!(!error.contains("test-api-key"));
        unauthorized_server.abort();
        assert!(Recommendations::new(String::new())
            .content_at(unavailable, &bundle)
            .await
            .unwrap_err()
            .contains("tmdb_api_key"));
        assert!(recommendations
            .content_at(&url, &bundle_at(0))
            .await
            .unwrap_err()
            .contains("check tracked titles"));
        server.abort();
    }

    #[tokio::test]
    async fn recommendations_handle_empty_invalid_and_partial_responses_and_discord_limits() {
        for (movie, tv, expected_error) in [
            ("{\"results\": []}", "{\"results\": []}", None),
            ("not json", "{\"results\": []}", Some("invalid movie")),
            ("{\"results\": []}", "{}", Some("invalid tv")),
            // A show whose TVDB id cannot be looked up fails the refresh too.
            (
                "{\"results\": []}",
                "{\"results\": [{\"id\": 1, \"adult\": false, \"name\": \"Show\"}]}",
                Some("tv external ids returned HTTP 404"),
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let url = format!("http://{address}");
            let bundle = bundle_at(address.port());
            let server = tokio::spawn(
                axum::serve(
                    listener,
                    Router::new()
                        .route("/trending/movie/week", get(move || async move { movie }))
                        .route("/trending/tv/week", get(move || async move { tv }))
                        .route("/api/v3/movie", get(|| async { "[]" }))
                        .route("/api/v3/series", get(|| async { "[]" })),
                )
                .into_future(),
            );
            let recommendations = Recommendations::new("test-api-key".into());
            let result = recommendations.content_at(&url, &bundle).await;
            if let Some(expected) = expected_error {
                assert!(result.unwrap_err().contains(expected));
                // A failed request must not return a partial set of cards from cache.
                assert!(recommendations
                    .content_at("http://127.0.0.1:0", &bundle)
                    .await
                    .is_err());
            } else {
                let (content, cards) = result.unwrap();
                assert!(content.starts_with("No eligible"));
                assert!(cards.is_empty());
            }
            server.abort();
        }
        let rows: Vec<_> = (1..=5)
            .map(|id| {
                json!({
                    "id": id, "adult": false, "title": "😀".repeat(1000),
                    "name": "😀".repeat(1000), "overview": "😀".repeat(1000)
                })
            })
            .collect();
        let longest_id = format!("TVDB ID: {}", u64::MAX);
        let embeds: Vec<_> = ["movie", "tv"]
            .into_iter()
            .flat_map(|kind| {
                picks(
                    serde_json::from_value(json!({"results": rows})).unwrap(),
                    kind,
                )
                .into_iter()
                .map(|item| embed(&item, kind, longest_id.clone()))
            })
            .collect();
        assert_eq!(embeds.len(), 10);
        let embeds = serde_json::to_value(embeds).unwrap();
        let total: usize = embeds
            .as_array()
            .unwrap()
            .iter()
            .map(|embed| {
                let title = embed["title"].as_str().unwrap();
                assert!(title.encode_utf16().count() <= 256);
                title.encode_utf16().count()
                    + embed["description"]
                        .as_str()
                        .unwrap()
                        .encode_utf16()
                        .count()
                    + embed["footer"]["text"]
                        .as_str()
                        .unwrap()
                        .encode_utf16()
                        .count()
            })
            .sum();
        assert!(total <= 6000, "combined embed text: {total}");
    }
}
