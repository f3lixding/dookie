//! Movie and show search, tracking, and deletion commands. Search buttons carry the exact
//! TMDB or TVDB ID selected by the user.

use serenity::all::{ButtonStyle, CommandInteraction, Http};
use serenity::builder::{
    CreateActionRow, CreateButton, CreateCommand, CreateCommandOption, CreateEmbed,
    CreateInteractionResponseFollowup, EditInteractionResponse,
};
use serenity::model::application::{CommandOptionType, ResolvedOption, ResolvedValue};
use serenity::model::permissions::Permissions;

use crate::discord_bot::CommandError;
use crate::{AddOutcome, IBundleClient, MediaBundle, MediaLookup, Quality, RemoveOutcome};

const MAX_RESULTS: usize = 5;
const MAX_OVERVIEW_CHARS: usize = 300;
const ADD_QUALITIES: [(Quality, &str); 2] = [
    (Quality::Hd1080p, "Add 1080p"),
    (Quality::UltraHd, "Add 4K"),
];

#[derive(Debug, Clone, Copy)]
pub enum MediaKind {
    Movie,
    Show,
}

impl MediaKind {
    fn noun(self) -> &'static str {
        match self {
            MediaKind::Movie => "movie",
            MediaKind::Show => "show",
        }
    }

    fn app(self) -> &'static str {
        match self {
            MediaKind::Movie => "Radarr",
            MediaKind::Show => "Sonarr",
        }
    }

    fn id_option(self) -> &'static str {
        match self {
            MediaKind::Movie => "tmdb_id",
            MediaKind::Show => "tvdb_id",
        }
    }

    fn read_id(self, options: &[ResolvedOption<'_>]) -> Result<u64, MediaCommandError> {
        options
            .iter()
            .find_map(|option| match option.value {
                ResolvedValue::Integer(id) if option.name == self.id_option() && id > 0 => {
                    Some(id as u64)
                }
                _ => None,
            })
            .ok_or(MediaCommandError::MissingOption(self.id_option()))
    }

    fn page_url(self, id: u64) -> String {
        match self {
            MediaKind::Movie => format!("https://www.themoviedb.org/movie/{id}"),
            MediaKind::Show => format!("https://www.thetvdb.com/?tab=series&id={id}"),
        }
    }
}

#[derive(Debug)]
pub enum MediaCommandError {
    MissingOption(&'static str),
    RequestFailed(String),
}

impl std::fmt::Display for MediaCommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaCommandError::MissingOption(name) => write!(f, "Missing option `{name}`"),
            MediaCommandError::RequestFailed(why) => write!(f, "Request failed: {why}"),
        }
    }
}

impl From<MediaCommandError> for CommandError {
    fn from(value: MediaCommandError) -> Self {
        CommandError::MediaCommandError(value)
    }
}

pub async fn search<C: IBundleClient>(
    kind: MediaKind,
    options: &[ResolvedOption<'_>],
    media_bundle: &MediaBundle<C>,
    command: &CommandInteraction,
    http: &Http,
    deleting: bool,
) -> Result<(), MediaCommandError> {
    let query = options
        .iter()
        .find_map(|option| match option {
            ResolvedOption {
                name: "query",
                value: ResolvedValue::String(query),
                ..
            } => Some(*query),
            _ => None,
        })
        .ok_or(MediaCommandError::MissingOption("query"))?;

    let mut results = match kind {
        MediaKind::Movie => media_bundle.search_movies(query).await,
        MediaKind::Show => media_bundle.search_shows(query).await,
    }
    .map_err(|why| MediaCommandError::RequestFailed(why.to_string()))?;
    if deleting {
        results.retain(|lookup| lookup.tracked && lookup.id != 0);
    }

    let mut cards = results.iter().take(MAX_RESULTS).map(|lookup| {
        if deleting {
            delete_card(kind, lookup)
        } else {
            search_card(kind, lookup)
        }
    });
    let response = if let Some((embed, buttons)) = cards.next() {
        let instruction = if deleting {
            "Delete permanently removes the selected title and its files. For a show, this includes every season."
        } else {
            "Choose a quality below the title you want."
        };
        EditInteractionResponse::new()
            .content(format!(
                "Top {} {} results for \"{query}\". {instruction}",
                results.len().min(MAX_RESULTS),
                kind.noun(),
            ))
            .embed(embed)
            .components(buttons)
    } else {
        let tracked = if deleting { "tracked " } else { "" };
        EditInteractionResponse::new().content(format!(
            "No {tracked}{}s found for \"{query}\"",
            kind.noun()
        ))
    };
    if let Err(why) = command.edit_response(http, response).await {
        tracing::error!("Cannot send media search response: {why}");
        return Ok(());
    }

    // Discord attaches buttons to messages, so send each remaining card as a follow-up.
    for (embed, buttons) in cards {
        let response = CreateInteractionResponseFollowup::new()
            .embed(embed)
            .ephemeral(deleting)
            .components(buttons);
        if let Err(why) = command.create_followup(http, response).await {
            tracing::error!("Cannot send media search result: {why}");
            break;
        }
    }
    Ok(())
}

fn search_card(kind: MediaKind, lookup: &MediaLookup) -> (CreateEmbed, Vec<CreateActionRow>) {
    let embed = embed(kind, lookup)
        .field(kind.id_option(), lookup.id.to_string(), true)
        .field(
            "Status",
            if lookup.tracked {
                "Already tracked"
            } else {
                "Not tracked"
            },
            true,
        );
    (embed, vec![add_buttons(kind, lookup.id, lookup.tracked)])
}

pub(super) fn add_buttons(kind: MediaKind, id: u64, tracked: bool) -> CreateActionRow {
    let buttons = ADD_QUALITIES
        .into_iter()
        .map(|(quality, label)| {
            CreateButton::new(format!(
                "media-add:{}:{}:{}",
                kind.noun(),
                id,
                quality.profile_name()
            ))
            .label(label)
            .disabled(tracked)
        })
        .collect();
    CreateActionRow::Buttons(buttons)
}

fn delete_card(kind: MediaKind, lookup: &MediaLookup) -> (CreateEmbed, Vec<CreateActionRow>) {
    let label = match kind {
        MediaKind::Movie => "Delete movie",
        MediaKind::Show => "Delete entire series",
    };
    let button = CreateButton::new(format!("media-delete:{}:{}", kind.noun(), lookup.id))
        .label(label)
        .style(ButtonStyle::Danger);
    (
        embed(kind, lookup),
        vec![CreateActionRow::Buttons(vec![button])],
    )
}

pub fn parse_delete_button(custom_id: &str) -> Option<(MediaKind, u64)> {
    let (kind, id) = custom_id.strip_prefix("media-delete:")?.split_once(':')?;
    Some((
        parse_kind(kind)?,
        id.parse::<std::num::NonZeroU64>().ok()?.get(),
    ))
}

pub fn parse_add_button(custom_id: &str) -> Option<(MediaKind, u64, Quality)> {
    let (kind, rest) = custom_id.strip_prefix("media-add:")?.split_once(':')?;
    let (id, quality) = rest.split_once(':')?;
    let id = id.parse::<std::num::NonZeroU64>().ok()?.get();
    Some((parse_kind(kind)?, id, parse_quality(quality)?))
}

fn parse_kind(kind: &str) -> Option<MediaKind> {
    match kind {
        "movie" => Some(MediaKind::Movie),
        "show" => Some(MediaKind::Show),
        _ => None,
    }
}

fn parse_quality(profile: &str) -> Option<Quality> {
    ADD_QUALITIES
        .into_iter()
        .find_map(|(quality, _)| (quality.profile_name() == profile).then_some(quality))
}

pub async fn add<C: IBundleClient>(
    kind: MediaKind,
    options: &[ResolvedOption<'_>],
    media_bundle: &MediaBundle<C>,
) -> Result<EditInteractionResponse, MediaCommandError> {
    let id = kind.read_id(options)?;
    let quality = options
        .iter()
        .find_map(|option| match option.value {
            ResolvedValue::String(value) if option.name == "quality" => Some(value),
            _ => None,
        })
        .ok_or(MediaCommandError::MissingOption("quality"))?;
    let quality = parse_quality(quality).ok_or_else(|| {
        MediaCommandError::RequestFailed("quality must be HD-1080p or Ultra-HD".to_string())
    })?;
    add_by_id(kind, id, quality, media_bundle).await
}

pub async fn add_by_id<C: IBundleClient>(
    kind: MediaKind,
    id: u64,
    quality: Quality,
    media_bundle: &MediaBundle<C>,
) -> Result<EditInteractionResponse, MediaCommandError> {
    let outcome = match kind {
        MediaKind::Movie => media_bundle.add_movie(id, quality).await,
        MediaKind::Show => media_bundle.add_show(id, quality).await,
    }
    .map_err(|why| MediaCommandError::RequestFailed(why.to_string()))?;

    let (content, lookup) = match &outcome {
        AddOutcome::Added(lookup) => (
            format!(
                "Added **{}** to {} and started searching for it.",
                display_title(lookup),
                kind.app()
            ),
            lookup,
        ),
        AddOutcome::AlreadyTracked(lookup) => (
            format!(
                "**{}** is already tracked by {}.",
                display_title(lookup),
                kind.app()
            ),
            lookup,
        ),
    };

    Ok(EditInteractionResponse::new()
        .content(content)
        .embed(embed(kind, lookup)))
}

pub async fn search_existing<C: IBundleClient>(
    kind: MediaKind,
    options: &[ResolvedOption<'_>],
    media_bundle: &MediaBundle<C>,
) -> Result<EditInteractionResponse, MediaCommandError> {
    let id = kind.read_id(options)?;
    let lookup = match kind {
        MediaKind::Movie => media_bundle.search_existing_movie(id).await,
        MediaKind::Show => media_bundle.search_existing_show(id).await,
    }
    .map_err(|why| MediaCommandError::RequestFailed(why.to_string()))?;

    Ok(EditInteractionResponse::new().content(format!(
        "Queued a release search for **{}** in {}.",
        display_title(&lookup),
        kind.app()
    )))
}

pub async fn delete_by_id<C: IBundleClient>(
    kind: MediaKind,
    id: u64,
    media_bundle: &MediaBundle<C>,
) -> Result<EditInteractionResponse, MediaCommandError> {
    let outcome = match kind {
        MediaKind::Movie => media_bundle.remove_movie(id).await,
        MediaKind::Show => media_bundle.remove_show(id).await,
    }
    .map_err(|why| MediaCommandError::RequestFailed(why.to_string()))?;
    let content = match outcome {
        RemoveOutcome::Removed(lookup) => format!(
            "Deleted **{}** and removed its {} entry.",
            display_title(&lookup),
            kind.app()
        ),
        RemoveOutcome::NotTracked(lookup) => format!(
            "**{}** is no longer tracked by {}; nothing was deleted.",
            display_title(&lookup),
            kind.app()
        ),
    };
    Ok(EditInteractionResponse::new().content(content))
}

fn display_title(lookup: &MediaLookup) -> String {
    if lookup.year == 0 {
        lookup.title.clone()
    } else {
        format!("{} ({})", lookup.title, lookup.year)
    }
}

fn embed(kind: MediaKind, lookup: &MediaLookup) -> CreateEmbed {
    let mut embed = CreateEmbed::new()
        .title(display_title(lookup))
        .url(kind.page_url(lookup.id));

    if let Some(overview) = &lookup.overview {
        let mut description = overview
            .chars()
            .take(MAX_OVERVIEW_CHARS)
            .collect::<String>();
        if overview.chars().count() > MAX_OVERVIEW_CHARS {
            description.push('…');
        }
        embed = embed.description(description);
    }
    if let Some(poster_url) = &lookup.poster_url {
        embed = embed.thumbnail(poster_url);
    }

    embed
}

pub fn register() -> Vec<CreateCommand> {
    [MediaKind::Movie, MediaKind::Show]
        .into_iter()
        .flat_map(|kind| {
            let noun = kind.noun();
            let id_option = CreateCommandOption::new(
                CommandOptionType::Integer,
                kind.id_option(),
                format!(
                    "The {} of the {noun}, as shown by /search_{noun}",
                    kind.id_option()
                ),
            )
            .min_int_value(1)
            .required(true);
            let query_option = CreateCommandOption::new(
                CommandOptionType::String,
                "query",
                format!("The {noun} title to search for"),
            )
            .required(true);
            [
                CreateCommand::new(format!("search_{noun}"))
                    .description(format!(
                        "Search for a {noun} and show the top {MAX_RESULTS} results"
                    ))
                    .add_option(query_option.clone()),
                CreateCommand::new(format!("remove_{noun}"))
                    .default_member_permissions(Permissions::ADMINISTRATOR)
                    .dm_permission(false)
                    .description(format!("Find and permanently delete a {noun} by title"))
                    .add_option(query_option.max_length(150)),
                CreateCommand::new(format!("add_{noun}"))
                    .description(format!(
                        "Track and download a {noun} using the id from /search_{noun}"
                    ))
                    .add_option(id_option.clone())
                    .add_option(
                        CreateCommandOption::new(
                            CommandOptionType::String,
                            "quality",
                            "The quality profile to use",
                        )
                        .add_string_choice("HD-1080p", "HD-1080p")
                        .add_string_choice("Ultra-HD", "Ultra-HD")
                        .required(true),
                    ),
                CreateCommand::new(format!("search_existing_{noun}"))
                    .description(format!(
                        "Search {} for releases of a tracked {noun}",
                        kind.app()
                    ))
                    .add_option(id_option),
            ]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_cards_bind_both_quality_buttons_to_the_result() {
        for (kind, id, id_field, tracked) in [
            (MediaKind::Movie, 604, "tmdb_id", false),
            (MediaKind::Show, 81189, "tvdb_id", true),
        ] {
            let (embed, buttons) = search_card(
                kind,
                &MediaLookup {
                    id,
                    title: "Example title".into(),
                    year: 2008,
                    overview: None,
                    poster_url: None,
                    tracked,
                },
            );
            let card = serde_json::to_value(
                EditInteractionResponse::new()
                    .embed(embed)
                    .components(buttons),
            )
            .unwrap();
            assert_eq!(card["embeds"][0]["fields"][0]["name"], id_field);
            assert_eq!(card["embeds"][0]["fields"][0]["value"], id.to_string());
            let buttons = card["components"][0]["components"].as_array().unwrap();
            assert_eq!(buttons.len(), 2);
            for (button, (label, quality)) in buttons.iter().zip([
                ("Add 1080p", Quality::Hd1080p),
                ("Add 4K", Quality::UltraHd),
            ]) {
                assert_eq!(button["label"], label);
                assert_eq!(button["disabled"], tracked);
                let (clicked_kind, clicked_id, clicked_quality) =
                    parse_add_button(button["custom_id"].as_str().unwrap()).unwrap();
                assert_eq!(clicked_kind.id_option(), id_field);
                assert_eq!((clicked_id, clicked_quality), (id, quality));
            }
        }
        assert!(parse_add_button("media-add:show:0:Ultra-HD").is_none());
        assert!(parse_add_button("media-add:movie:604:unknown").is_none());
    }

    #[test]
    fn delete_cards_bind_one_danger_button_to_the_selected_title() {
        for (kind, id, label) in [
            (MediaKind::Movie, 604, "Delete movie"),
            (MediaKind::Show, 81189, "Delete entire series"),
        ] {
            let (_, buttons) = delete_card(
                kind,
                &MediaLookup {
                    id,
                    title: "Selected title".into(),
                    year: 2008,
                    overview: None,
                    poster_url: None,
                    tracked: true,
                },
            );
            let card =
                serde_json::to_value(EditInteractionResponse::new().components(buttons)).unwrap();
            let buttons = card["components"][0]["components"].as_array().unwrap();
            assert_eq!(buttons.len(), 1);
            let button = &buttons[0];
            assert_eq!(button["label"], label);
            assert_eq!(button["style"], 4); // Discord's Danger style
            let (clicked_kind, clicked_id) =
                parse_delete_button(button["custom_id"].as_str().unwrap()).unwrap();
            assert_eq!((clicked_kind.noun(), clicked_id), (kind.noun(), id));
        }
        assert!(parse_delete_button("media-delete:show:0").is_none());
        assert!(parse_delete_button("media-add:movie:604:Ultra-HD").is_none());
    }
}
