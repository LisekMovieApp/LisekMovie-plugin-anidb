//! aniDB (<https://anidb.net>) anime metadata provider extension for
//! LisekMovie.
//!
//! aniDB's HTTP API returns one anime by its id (`aid`) as gzip-compressed
//! XML:
//!
//! ```text
//! GET http://api.anidb.net:9001/httpapi?request=anime&client={client}&clientver={ver}&protover=1&aid={aid}
//! ```
//!
//! Requirements set by aniDB:
//!
//! - a **registered client** (<https://anidb.net/software/add>): its name
//!   and version are this provider's "API key" in Admin → Plugins, written
//!   `client` or `client:version` (version 1 when left out);
//! - **at most one request every 2 seconds** per client, or aniDB bans the
//!   address for a while: every request of this process waits its turn
//!   ([`MIN_INTERVAL`]), and a ban answer is reported as an error;
//! - responses have to be cached: asking for the same anime several times a
//!   day can get the client banned
//!   (<https://wiki.anidb.net/HTTP_API_Definition>), so an answer is kept
//!   for a week in memory ([`KEEP`]).
//!
//! The API is only offered over plain `http` on port 9001; the client name
//! is no secret (it travels in the address of every request).
//!
//! aniDB has no seasons: every season is an anime of its own, tied to the
//! one before by a `Sequel` relation. Season N of a matched series is the
//! anime N-1 sequels further, with its own picture and episodes.
//!
//! What works: Fix match by aniDB id (`69`, `anidb:69`,
//! `https://anidb.net/anime/69`) and the full lookup (titles in several
//! languages, synopsis, rating, tags, poster).
//!
//! TODO: implement endpoint — title search. The HTTP API has none; aniDB
//! publishes a daily dump of every title instead
//! (`https://anidb.net/api/anime-titles.xml.gz`, at most one download a
//! day) that a local index would be built from. Until then
//! `find_movie`/`find_series`/`search` return nothing and log a warning
//! once.

#![cfg_attr(
    not(test),
    warn(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::io::Read;
use std::sync::{Arc, LazyLock, Once};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use lisek_plugin_api::cache::Cache;
use lisek_plugin_api::{
    MediaKind, MetadataProvider, MovieQuery, ProviderCandidate, ProviderEpisode, ProviderError,
    ProviderImage, ProviderMatch, ProviderSeason, ProviderSeasonDetails, SeriesQuery, extended,
    net,
};
use quick_xml::Reader;
use quick_xml::events::Event;
use serde_json::json;
use tokio::sync::Mutex;

const DEFAULT_BASE_URL: &str = "http://api.anidb.net:9001/httpapi";
const IMAGE_BASE: &str = "https://cdn-eu.anidb.net/images/main/";
/// aniDB's flood protection: one request every 2 seconds, plus a margin.
pub const MIN_INTERVAL: Duration = Duration::from_millis(2_500);
const MAX_TAGS: usize = 20;
/// How long an anime is kept before aniDB is asked for it again.
pub const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
/// How long to leave aniDB alone after it answered with a ban.
const BAN_PAUSE: Duration = Duration::from_secs(3600);
/// The largest document accepted, packed and unpacked: One Piece with its
/// 1100 episodes is about 1 MB.
const MAX_XML: usize = 16 * 1024 * 1024;
const MAX_DEPTH: usize = 32;
/// Requests one season may cost at most (each waits its 2.5 s).
const MAX_SEQUELS: usize = 8;

/// When this process last asked aniDB (shared by every provider instance:
/// the server builds one per request).
static LAST_REQUEST: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(|| Mutex::new(None));

static SEARCH_TODO: Once = Once::new();

fn warn_search_todo() {
    SEARCH_TODO.call_once(|| {
        tracing::warn!(
            provider = "anidb",
            "TODO: implement endpoint — aniDB has no title search in its HTTP API (needs the \
             anime-titles dump); only lookups by aniDB id work for now (Fix match: type the id)"
        );
    });
}

/// `client` or `client:version`.
fn client_and_version(api_key: &str) -> (String, String) {
    match api_key.trim().split_once(':') {
        Some((client, version)) if !version.trim().is_empty() => {
            (client.trim().to_string(), version.trim().to_string())
        }
        Some((client, _)) => (client.trim().to_string(), "1".into()),
        None => (api_key.trim().to_string(), "1".into()),
    }
}

/// One title of an anime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnidbTitle {
    /// `x-jat` (romanized Japanese), `ja`, `en`, `pl`...
    pub lang: String,
    /// `main`, `official`, `synonym`, `short`.
    pub kind: String,
    pub text: String,
}

/// One anime from the HTTP API.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AnidbAnime {
    pub aid: u64,
    /// `TV Series`, `Movie`, `OVA`, `Web`, `TV Special`...
    pub kind: String,
    pub episode_count: Option<u32>,
    pub start_date: Option<String>,
    pub titles: Vec<AnidbTitle>,
    pub description: String,
    pub rating: Option<f64>,
    pub picture: Option<String>,
    /// `(name, weight)`.
    pub tags: Vec<(String, u32)>,
    pub restricted: bool,
    pub related: Vec<AnidbRelated>,
    pub episodes: Vec<AnidbEpisode>,
    /// `(role, name)`: `Direction`, `Original Work`, `Music`…
    pub creators: Vec<(String, String)>,
    pub characters: Vec<AnidbCharacter>,
    /// MyAnimeList ids (`resource type="2"`).
    pub mal_ids: Vec<u64>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnidbRelated {
    pub aid: u64,
    /// `Sequel`, `Prequel`, `Side Story`…
    pub kind: String,
    pub title: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AnidbEpisode {
    /// As aniDB writes it: `12`, specials `S1`.
    pub number: String,
    /// 1 regular, 2 special; credits, trailers and others are not kept.
    pub kind: u32,
    pub minutes: Option<u32>,
    pub air_date: Option<String>,
    pub rating: Option<f64>,
    /// `(language, title)`.
    pub titles: Vec<(String, String)>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnidbCharacter {
    pub name: String,
    /// `main character in`, `secondary cast in`…
    pub role: String,
    pub voice: Option<String>,
}

/// aniDB's picture field is a bare file name; anything else is refused, as
/// it goes into an address.
fn picture_name(value: &str) -> Option<String> {
    let fine = value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && !value.contains("..")
        && value.contains('.');
    fine.then(|| value.to_owned())
}

/// aniDB descriptions link characters and creators as
/// `http://anidb.net/ch123 [Name]`; the name stays.
pub fn plain_description(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("http") {
        let (before, link) = rest.split_at(at);
        out.push_str(before);
        let address = link
            .strip_prefix("https://")
            .or_else(|| link.strip_prefix("http://"));
        let name = address
            .filter(|a| a.starts_with("anidb.net/"))
            .and_then(|a| {
                let (path, after) = a.split_once(" [")?;
                let (name, after) = after.split_once(']')?;
                (!path.contains(char::is_whitespace) && !name.is_empty()).then_some((name, after))
            });
        match name {
            Some((name, after)) => {
                out.push_str(name);
                rest = after;
            }
            None => {
                out.push_str("http");
                rest = &link[4..];
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

impl AnidbAnime {
    /// An official title in `language`, else English, else the main
    /// (usually romanized) title.
    pub fn title_for(&self, language: &str) -> Option<String> {
        let language = language.split(['-', '_']).next().unwrap_or(language);
        let official = |lang: &str| {
            self.titles
                .iter()
                .find(|t| t.kind == "official" && t.lang == lang)
                .map(|t| t.text.clone())
        };
        official(language)
            .or_else(|| official("en"))
            .or_else(|| self.main_title())
    }

    fn main_title(&self) -> Option<String> {
        self.titles
            .iter()
            .find(|t| t.kind == "main")
            .map(|t| t.text.clone())
    }

    pub fn year(&self) -> Option<i32> {
        self.start_date.as_deref()?.get(..4)?.parse().ok()
    }

    fn poster(&self) -> Option<String> {
        self.picture.as_deref().map(|p| format!("{IMAGE_BASE}{p}"))
    }

    fn is_series(&self) -> bool {
        matches!(self.kind.as_str(), "TV Series" | "Web")
    }

    /// `S2`-like sequel titles aside, aniDB lists the second half of a
    /// season as an anime of its own too, like AniList.
    fn is_second_half(&self) -> bool {
        self.titles
            .iter()
            .filter(|t| matches!(t.kind.as_str(), "main" | "official"))
            .any(|t| {
                let title = t.text.to_lowercase();
                ["part 2", "part 3", "cour 2", "(2nd cour)"]
                    .iter()
                    .any(|end| title.ends_with(end))
            })
    }

    fn related(&self, kind: &str) -> Option<u64> {
        self.related
            .iter()
            .find(|r| r.kind.eq_ignore_ascii_case(kind))
            .map(|r| r.aid)
    }

    fn as_season(&self, number: i32, language: &str) -> ProviderSeason {
        ProviderSeason {
            number,
            name: self.title_for(language),
            overview: Some(plain_description(&self.description)).filter(|d| !d.is_empty()),
            poster_url: self.poster(),
            episode_count: self
                .episode_count
                .and_then(|n| i32::try_from(n).ok())
                .filter(|n| *n > 0),
            air_year: self.year(),
        }
    }

    /// Regular episodes as season `season`; specials as season 0.
    fn season_episodes(&self, season: i32, language: &str) -> Vec<ProviderEpisode> {
        let language = language.split(['-', '_']).next().unwrap_or(language);
        let kind = if season == 0 { 2 } else { 1 };
        let mut found: Vec<ProviderEpisode> = self
            .episodes
            .iter()
            .filter(|e| e.kind == kind)
            .filter_map(|e| {
                let title = [language, "en", "x-jat"]
                    .iter()
                    .find_map(|l| e.titles.iter().find(|(lang, _)| lang == l))
                    .or(e.titles.first());
                Some(ProviderEpisode {
                    season,
                    episode: e.number.trim_start_matches(['S', 's']).parse().ok()?,
                    title: title.map(|(_, t)| t.clone()),
                    overview: e.summary.as_deref().map(plain_description),
                    runtime_minutes: e.minutes.filter(|m| *m > 0),
                    rating: e.rating,
                    still_url: None,
                    air_date: e.air_date.clone().filter(|d| d.len() == 10),
                })
            })
            .collect();
        found.sort_by_key(|e| e.episode);
        found
    }

    /// What LisekMovie does not show yet, from the same document.
    fn attach_extended(&self, fields: &mut serde_json::Value) {
        extended::attach(
            fields,
            "relations",
            json!(
                self.related
                    .iter()
                    .map(|r| json!({ "relation": r.kind, "anidb_id": r.aid, "title": r.title }))
                    .collect::<Vec<_>>()
            ),
        );
        extended::attach(
            fields,
            "titles",
            json!(
                self.titles
                    .iter()
                    .map(|t| json!({ "language": t.lang, "type": t.kind, "title": t.text }))
                    .collect::<Vec<_>>()
            ),
        );
        extended::attach(
            fields,
            "staff",
            json!(
                self.creators
                    .iter()
                    .map(|(role, name)| json!({ "role": role, "name": name }))
                    .collect::<Vec<_>>()
            ),
        );
        extended::attach(
            fields,
            "characters",
            json!(
                self.characters
                    .iter()
                    .take(50)
                    .map(|c| json!({ "name": c.name, "role": c.role, "voice": c.voice }))
                    .collect::<Vec<_>>()
            ),
        );
        extended::attach(
            fields,
            "facts",
            json!({
                "type": self.kind, "episodes": self.episode_count, "start_date": self.start_date,
                "homepage": self.url, "mal_ids": self.mal_ids,
            }),
        );
    }

    fn to_match(&self, language: &str) -> ProviderMatch {
        let title = self.title_for(language).unwrap_or_default();
        let mut tags = self.tags.clone();
        tags.sort_by_key(|(_, weight)| std::cmp::Reverse(*weight));
        let mut fields = serde_json::json!({
            "anidb_id": self.aid,
            "title": title,
            "year": self.year(),
            "overview": plain_description(&self.description),
            "tags": tags.into_iter().take(MAX_TAGS).map(|(name, _)| name).collect::<Vec<_>>(),
        });
        if let Some(main) = self.main_title().filter(|m| *m != title) {
            fields["original_title"] = serde_json::json!(main);
        }
        if let Some(rating) = self.rating {
            fields["rating"] = serde_json::json!(rating);
        }
        if self.restricted {
            fields["age_rating"] = serde_json::json!(18);
        }
        if let [mal] = self.mal_ids[..] {
            fields["mal_id"] = mal.into();
        }
        self.attach_extended(&mut fields);
        ProviderMatch {
            poster_url: self.poster(),
            fields,
            ..ProviderMatch::default()
        }
    }
}

/// Parses the `<anime>` document. `Err` carries aniDB's `<error>` message
/// or a parser error.
pub fn parse_anime(xml: &str) -> Result<AnidbAnime, String> {
    let mut reader = Reader::from_str(xml);
    let mut anime = AnidbAnime::default();
    let mut path: Vec<String> = Vec::new();
    let mut title_attrs: Option<(String, String)> = None;
    let mut tag_weight = 0u32;
    let mut tag_name: Option<String> = None;
    let mut error: Option<String> = None;
    let mut buffer = String::new();
    let mut lang = String::new();
    let mut resource = 0u32;
    let mut episode = AnidbEpisode::default();
    let mut character = AnidbCharacter::default();
    loop {
        match reader.read_event().map_err(|err| err.to_string())? {
            Event::Start(start) => {
                let name = String::from_utf8_lossy(start.name().as_ref()).into_owned();
                let attr = |key: &[u8]| {
                    start
                        .attributes()
                        .flatten()
                        .find(|a| a.key.as_ref() == key)
                        .map(|a| String::from_utf8_lossy(&a.value).into_owned())
                };
                match (path.last().map(String::as_str), name.as_str()) {
                    (None, "anime") => {
                        anime.aid = attr(b"id").and_then(|v| v.parse().ok()).unwrap_or_default();
                        anime.restricted = attr(b"restricted").as_deref() == Some("true");
                    }
                    (None, "error") => error = Some(String::new()),
                    (Some("titles"), "title") => {
                        title_attrs = Some((
                            attr(b"xml:lang").unwrap_or_default(),
                            attr(b"type").unwrap_or_default(),
                        ));
                    }
                    (Some("tags"), "tag") => {
                        tag_weight = attr(b"weight")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or_default();
                        tag_name = None;
                    }
                    _ => {}
                }
                match (path.last().map(String::as_str), name.as_str()) {
                    (Some("relatedanime"), "anime") => anime.related.push(AnidbRelated {
                        aid: attr(b"id").and_then(|v| v.parse().ok()).unwrap_or_default(),
                        kind: attr(b"type").unwrap_or_default(),
                        title: String::new(),
                    }),
                    (Some("episodes"), "episode") => episode = AnidbEpisode::default(),
                    (Some("episode"), "epno") => {
                        episode.kind = attr(b"type")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or_default();
                    }
                    (Some("episode"), "title") => lang = attr(b"xml:lang").unwrap_or_default(),
                    (Some("creators"), "name") => lang = attr(b"type").unwrap_or_default(),
                    (Some("characters"), "character") => {
                        character = AnidbCharacter {
                            role: attr(b"type").unwrap_or_default(),
                            ..AnidbCharacter::default()
                        };
                    }
                    (Some("resources"), "resource") => {
                        resource = attr(b"type")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or_default();
                    }
                    _ => {}
                }
                buffer.clear();
                if path.len() >= MAX_DEPTH {
                    return Err("the document is nested too deeply".into());
                }
                path.push(name);
            }
            Event::Text(text) => buffer.push_str(&text.decode().map_err(|err| err.to_string())?),
            Event::CData(data) => buffer.push_str(&String::from_utf8_lossy(&data)),
            Event::GeneralRef(entity) => {
                let name = entity.decode().map_err(|err| err.to_string())?;
                match entity.resolve_char_ref().map_err(|err| err.to_string())? {
                    Some(ch) => buffer.push(ch),
                    None => buffer
                        .push_str(quick_xml::escape::resolve_xml_entity(&name).unwrap_or_default()),
                }
            }
            Event::End(_) => {
                let value = std::mem::take(&mut buffer).trim().to_string();
                let parent = path.iter().rev().nth(1).map(String::as_str);
                match (parent, path.last().map(String::as_str)) {
                    (None, Some("error")) => error = Some(value),
                    (Some("anime"), Some("type")) => anime.kind = value,
                    (Some("anime"), Some("episodecount")) => {
                        anime.episode_count = value.parse().ok()
                    }
                    (Some("anime"), Some("startdate")) => anime.start_date = Some(value),
                    (Some("anime"), Some("description")) => anime.description = value,
                    (Some("anime"), Some("picture")) => anime.picture = picture_name(&value),
                    (Some("ratings"), Some("permanent")) => anime.rating = value.parse().ok(),
                    (Some("titles"), Some("title")) => {
                        let (lang, kind) = title_attrs.take().unwrap_or_default();
                        anime.titles.push(AnidbTitle {
                            lang,
                            kind,
                            text: value,
                        });
                    }
                    (Some("relatedanime"), Some("anime")) => {
                        if let Some(related) = anime.related.last_mut() {
                            related.title = value;
                        }
                    }
                    (Some("anime"), Some("url")) => {
                        anime.url = Some(value).filter(|u| !u.is_empty())
                    }
                    (Some("episode"), Some("epno")) => episode.number = value,
                    (Some("episode"), Some("length")) => episode.minutes = value.parse().ok(),
                    (Some("episode"), Some("airdate")) => episode.air_date = Some(value),
                    (Some("episode"), Some("rating")) => episode.rating = value.parse().ok(),
                    (Some("episode"), Some("summary")) => {
                        episode.summary = Some(value).filter(|v| !v.is_empty())
                    }
                    (Some("episode"), Some("title")) => {
                        if !value.is_empty() {
                            episode.titles.push((std::mem::take(&mut lang), value));
                        }
                    }
                    (Some("episodes"), Some("episode")) => {
                        let done = std::mem::take(&mut episode);
                        if matches!(done.kind, 1 | 2) {
                            anime.episodes.push(done);
                        }
                    }
                    (Some("creators"), Some("name")) => {
                        anime.creators.push((std::mem::take(&mut lang), value))
                    }
                    (Some("character"), Some("name")) => character.name = value,
                    (Some("character"), Some("seiyuu")) => {
                        character.voice.get_or_insert(value);
                    }
                    (Some("characters"), Some("character")) => {
                        anime.characters.push(std::mem::take(&mut character))
                    }
                    // 2: MyAnimeList (https://wiki.anidb.net/HTTP_API_Definition).
                    (Some("externalentity"), Some("identifier")) if resource == 2 => {
                        anime.mal_ids.extend(value.parse::<u64>().ok());
                    }
                    (Some("tag"), Some("name")) => tag_name = Some(value),
                    (Some("tags"), Some("tag")) => {
                        if let Some(name) = tag_name.take() {
                            anime.tags.push((name, tag_weight));
                        }
                    }
                    _ => {}
                }
                path.pop();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if let Some(message) = error {
        return Err(message);
    }
    if anime.aid == 0 {
        return Err("no <anime> in the response".into());
    }
    Ok(anime)
}

/// aniDB answers gzip whether asked or not. A small answer that unpacks
/// into a huge one is refused.
fn decode_body(bytes: &[u8], max: usize) -> Result<String, ProviderError> {
    let unexpected = |err: String| ProviderError::UnexpectedResponse(err);
    let mut plain = Vec::new();
    if bytes.starts_with(&[0x1f, 0x8b]) {
        flate2::read::GzDecoder::new(bytes)
            .take(max as u64 + 1)
            .read_to_end(&mut plain)
            .map_err(|err| unexpected(err.to_string()))?;
    } else {
        plain.extend_from_slice(bytes);
    }
    if plain.len() > max {
        return Err(unexpected("the aniDB answer is too large".into()));
    }
    String::from_utf8(plain).map_err(|err| unexpected(err.utf8_error().to_string()))
}

/// HTTP API client. `base_url` and the request spacing are injectable for
/// tests.
pub struct AnidbClient {
    http: reqwest::Client,
    client: String,
    client_version: String,
    base_url: String,
    interval: Duration,
    /// Every anime of the last week, an unknown id as `None`.
    kept: Cache<Option<Arc<AnidbAnime>>>,
}

impl AnidbClient {
    pub fn new(api_key: &str, base_url: impl Into<String>, interval: Duration) -> Self {
        let (client, client_version) = client_and_version(api_key);
        Self {
            http: net::client(),
            client,
            client_version,
            base_url: base_url.into(),
            interval,
            kept: Cache::new(KEEP, 500),
        }
    }

    /// Waits until [`MIN_INTERVAL`] has passed since this process's last
    /// request.
    async fn wait_turn(&self) {
        let mut last = LAST_REQUEST.lock().await;
        if let Some(previous) = *last {
            let elapsed = previous.elapsed();
            if elapsed < self.interval {
                tokio::time::sleep(self.interval - elapsed).await;
            }
        }
        *last = Some(Instant::now());
    }

    /// One anime by its aniDB id. `Ok(None)`: no such anime.
    pub async fn anime(&self, aid: u64) -> Result<Option<Arc<AnidbAnime>>, ProviderError> {
        if self.client.is_empty() {
            return Err(ProviderError::Unauthorized);
        }
        let key = aid.to_string();
        if let Some(kept) = self.kept.get(&key) {
            return Ok(kept);
        }
        self.wait_turn().await;
        // Another request may have asked for it while this one waited.
        if let Some(kept) = self.kept.get(&key) {
            return Ok(kept);
        }
        let found = self.fetch(&key).await?.map(Arc::new);
        self.kept.put(&key, found.clone());
        Ok(found)
    }

    async fn fetch(&self, aid: &str) -> Result<Option<AnidbAnime>, ProviderError> {
        let response = self
            .http
            .get(&self.base_url)
            .query(&[
                ("request", "anime"),
                ("client", self.client.as_str()),
                ("clientver", self.client_version.as_str()),
                ("protover", "1"),
                ("aid", aid),
            ])
            .send()
            .await
            .map_err(net::request_error)?;
        let Some(response) = net::check(response)? else {
            return Ok(None);
        };
        let bytes = net::body(response, MAX_XML).await?;
        match parse_anime(&decode_body(&bytes, MAX_XML)?) {
            Ok(anime) => Ok(Some(anime)),
            Err(message) => {
                let lower = message.to_lowercase();
                if lower.contains("not found") {
                    Ok(None)
                } else if lower.contains("banned") {
                    Err(ProviderError::RateLimited {
                        retry_after: Some(BAN_PAUSE),
                    })
                } else if lower.contains("client") {
                    Err(ProviderError::Unauthorized)
                } else {
                    Err(ProviderError::UnexpectedResponse(format!(
                        "aniDB: {message}"
                    )))
                }
            }
        }
    }

    /// The anime that is season `season` of the series matched to `aid`:
    /// itself for season 1, else that many sequels further; films, OVAs and
    /// the second half of a season are passed without counting. `None` when
    /// aniDB has no such season, or `aid` is a later season itself.
    pub async fn season_entry(
        &self,
        aid: u64,
        season: i32,
    ) -> Result<Option<Arc<AnidbAnime>>, ProviderError> {
        if season < 1 {
            return Ok(None);
        }
        let Some(mut anime) = self.anime(aid).await? else {
            return Ok(None);
        };
        if season > 1 && anime.related("Prequel").is_some() {
            return Ok(None);
        }
        let mut seen = vec![aid];
        let mut number = 1;
        while number < season {
            let Some(next) = anime
                .related("Sequel")
                .filter(|n| !seen.contains(n) && seen.len() <= MAX_SEQUELS)
            else {
                return Ok(None);
            };
            seen.push(next);
            anime = match self.anime(next).await? {
                Some(found) => found,
                None => return Ok(None),
            };
            number += i32::from(anime.is_series() && !anime.is_second_half());
        }
        Ok(Some(anime))
    }
}

/// The [`MetadataProvider`] for `"anidb"`.
pub struct AnidbProvider {
    client: AnidbClient,
}

impl AnidbProvider {
    /// `api_key`: the registered client, `client` or `client:version`.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_base_url(api_key, DEFAULT_BASE_URL, MIN_INTERVAL)
    }

    pub fn with_base_url(
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        interval: Duration,
    ) -> Self {
        Self {
            client: AnidbClient::new(&api_key.into(), base_url, interval),
        }
    }
}

#[async_trait]
impl MetadataProvider for AnidbProvider {
    fn provider_key(&self) -> &'static str {
        "anidb"
    }

    async fn find_movie(
        &self,
        _query: &MovieQuery<'_>,
        _lang: &str,
    ) -> Result<Option<ProviderMatch>, ProviderError> {
        warn_search_todo();
        Ok(None)
    }

    async fn find_series(
        &self,
        _query: &SeriesQuery<'_>,
        _lang: &str,
    ) -> Result<Option<ProviderMatch>, ProviderError> {
        warn_search_todo();
        Ok(None)
    }

    async fn search(
        &self,
        _kind: MediaKind,
        _title: &str,
        _year: Option<i32>,
        _lang: &str,
    ) -> Result<Vec<ProviderCandidate>, ProviderError> {
        warn_search_todo();
        Ok(Vec::new())
    }

    async fn lookup(
        &self,
        _kind: MediaKind,
        provider_id: &str,
        lang: &str,
    ) -> Result<Option<ProviderMatch>, ProviderError> {
        let Ok(aid) = provider_id.trim().parse::<u64>() else {
            return Ok(None);
        };
        Ok(self
            .client
            .anime(aid)
            .await?
            .map(|anime| anime.to_match(lang)))
    }

    async fn season_episodes(
        &self,
        series_id: &str,
        season: i32,
        lang: &str,
    ) -> Result<Vec<ProviderEpisode>, ProviderError> {
        Ok(self.season_details(series_id, season, lang).await?.episodes)
    }

    async fn season_details(
        &self,
        series_id: &str,
        season: i32,
        lang: &str,
    ) -> Result<ProviderSeasonDetails, ProviderError> {
        let Ok(aid) = series_id.trim().parse::<u64>() else {
            return Ok(ProviderSeasonDetails::default());
        };
        // Season 0: the specials aniDB lists with the first season.
        let Some(anime) = self.client.season_entry(aid, season.max(1)).await? else {
            return Ok(ProviderSeasonDetails::default());
        };
        Ok(ProviderSeasonDetails {
            season: (season > 0).then(|| anime.as_season(season, lang)),
            episodes: anime.season_episodes(season, lang),
        })
    }

    async fn season_posters(
        &self,
        series_id: &str,
        season: i32,
        lang: &str,
    ) -> Result<Vec<ProviderImage>, ProviderError> {
        let details = self.season_details(series_id, season, lang).await?;
        Ok(details
            .season
            .and_then(|s| s.poster_url)
            .map(|url| ProviderImage {
                url,
                ..ProviderImage::default()
            })
            .into_iter()
            .collect())
    }

    fn capabilities(&self) -> &'static [extended::Capability] {
        const ALL: &[extended::Capability] = &[
            extended::free("relations"),
            extended::free("titles"),
            extended::free("staff"),
            extended::free("characters"),
            extended::free("facts"),
        ];
        ALL
    }

    /// Asks for one anime; the answer is kept, so testing again and again
    /// does not bring a ban.
    async fn check(&self) -> Result<(), ProviderError> {
        self.client.anime(1).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lisek_plugin_api::DirectId;
    use std::io::Write;
    use wiremock::matchers::{method, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ANIME: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<anime id="69" restricted="false">
  <type>TV Series</type>
  <episodecount>1100</episodecount>
  <startdate>1999-10-20</startdate>
  <titles>
    <title xml:lang="x-jat" type="main">One Piece</title>
    <title xml:lang="ja" type="official">ワンピース</title>
    <title xml:lang="pl" type="official">One Piece: Wielka przygoda</title>
    <title xml:lang="en" type="official">One Piece</title>
  </titles>
  <description>The pirate http://anidb.net/ch123 [Monkey D. Luffy] &amp; his crew.</description>
  <ratings><permanent count="10000">8.17</permanent><temporary count="1">8.2</temporary></ratings>
  <picture>270153.jpg</picture>
  <tags>
    <tag id="1" weight="300"><name>pirates</name></tag>
    <tag id="2" weight="600"><name>shounen</name></tag>
  </tags>
</anime>"#;

    fn gzip(text: &str) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn parses_the_anime_document() {
        let anime = parse_anime(ANIME).unwrap();
        assert_eq!(
            (anime.aid, anime.kind.as_str(), anime.episode_count),
            (69, "TV Series", Some(1100))
        );
        assert_eq!(anime.year(), Some(1999));
        assert_eq!(anime.rating, Some(8.17));
        assert_eq!(
            anime.title_for("pl").as_deref(),
            Some("One Piece: Wielka przygoda")
        );
        assert_eq!(anime.title_for("de").as_deref(), Some("One Piece"));
        assert_eq!(
            plain_description(&anime.description),
            "The pirate Monkey D. Luffy & his crew."
        );
        let matched = anime.to_match("pl");
        assert_eq!(
            matched.fields["tags"],
            serde_json::json!(["shounen", "pirates"])
        );
        assert_eq!(matched.fields["original_title"], "One Piece");
        assert_eq!(
            matched.poster_url.as_deref(),
            Some("https://cdn-eu.anidb.net/images/main/270153.jpg")
        );
        assert_eq!(
            parse_anime("<error code=\"302\">Client Values Missing or Invalid</error>")
                .unwrap_err(),
            "Client Values Missing or Invalid"
        );
        assert_eq!(
            client_and_version("lisekmovie:3"),
            ("lisekmovie".into(), "3".into())
        );
        assert_eq!(
            client_and_version("lisekmovie"),
            ("lisekmovie".into(), "1".into())
        );
    }

    #[tokio::test]
    async fn looks_up_an_id_through_the_gzip_xml_api() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("aid", "69"))
            .and(query_param("client", "lisekmovie"))
            .and(query_param("clientver", "2"))
            .and(query_param("protover", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(gzip(ANIME)))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param("aid", "1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(gzip("<error>Anime not found</error>")),
            )
            .mount(&server)
            .await;
        let provider = AnidbProvider::with_base_url("lisekmovie:2", server.uri(), Duration::ZERO);

        let candidate = provider
            .lookup_by_id(MediaKind::Series, &DirectId::Numeric("69".into()), "en")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                candidate.provider_id.as_str(),
                candidate.title.as_str(),
                candidate.year
            ),
            ("69", "One Piece", Some(1999))
        );
        assert!(
            provider
                .lookup(MediaKind::Series, "1", "en")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            provider
                .search(MediaKind::Series, "One Piece", None, "en")
                .await
                .unwrap()
                .is_empty()
        );
        let unregistered = AnidbProvider::with_base_url("", server.uri(), Duration::ZERO);
        assert!(matches!(
            unregistered.lookup(MediaKind::Series, "69", "en").await,
            Err(ProviderError::Unauthorized)
        ));
    }

    #[tokio::test]
    async fn requests_are_spaced() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(ANIME))
            .mount(&server)
            .await;
        let provider =
            AnidbProvider::with_base_url("lisekmovie", server.uri(), Duration::from_millis(300));
        let started = Instant::now();
        provider
            .lookup(MediaKind::Series, "69", "en")
            .await
            .unwrap();
        provider
            .lookup(MediaKind::Series, "69", "en")
            .await
            .unwrap();
        provider
            .lookup(MediaKind::Series, "70", "en")
            .await
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            2,
            "the second answer was a kept one"
        );
    }

    #[test]
    fn provider_key_is_anidb() {
        assert_eq!(AnidbProvider::new("c").provider_key(), "anidb");
    }

    /// Element names after <https://wiki.anidb.net/HTTP_API_Definition>.
    fn anime_xml(aid: u64, kind: &str, title: &str, relations: &str) -> String {
        format!(
            r#"<anime id="{aid}" restricted="false"><type>{kind}</type><episodecount>2</episodecount><startdate>20{aid:02}-01-01</startdate>
            <titles><title xml:lang="x-jat" type="main">{title}</title></titles>
            <relatedanime>{relations}</relatedanime><picture>{aid}.jpg</picture>
            <creators><name id="1" type="Direction">Somebody</name></creators>
            <characters><character id="5" type="main character in"><name>Hero</name><seiyuu id="6">Voice</seiyuu></character></characters>
            <resources><resource type="2"><externalentity><identifier>99</identifier></externalentity></resource>
                       <resource type="4"><externalentity><url>https://x</url></externalentity></resource></resources>
            <episodes>
              <episode id="2"><epno type="1">2</epno><length>25</length><airdate>2013-04-14</airdate><title xml:lang="en">Second</title></episode>
              <episode id="1"><epno type="1">1</epno><length>25</length><airdate>2013-04-07</airdate><rating votes="5">8.5</rating>
                <title xml:lang="ja">一</title><title xml:lang="en">First</title><summary>It &lt;starts&gt;.</summary></episode>
              <episode id="3"><epno type="2">S1</epno><title xml:lang="en">Special</title></episode>
              <episode id="4"><epno type="3">C1</epno><title xml:lang="en">Opening</title></episode>
            </episodes></anime>"#
        )
    }

    #[tokio::test]
    async fn seasons_follow_the_sequels_with_their_own_picture_and_episodes() {
        let server = MockServer::start().await;
        let sequel = |aid: u64| format!(r#"<anime id="{aid}" type="Sequel">next</anime>"#);
        for (aid, xml) in [
            (1, anime_xml(1, "TV Series", "Titan", &sequel(2))),
            (2, anime_xml(2, "Movie", "Titan Film", &sequel(3))),
            (
                3,
                anime_xml(
                    3,
                    "TV Series",
                    "Titan 2",
                    r#"<anime id="2" type="Prequel">before</anime>"#,
                ),
            ),
        ] {
            Mock::given(method("GET"))
                .and(query_param("aid", aid.to_string()))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(gzip(&xml)))
                .expect(1)
                .mount(&server)
                .await;
        }
        let provider = AnidbProvider::with_base_url("lisekmovie", server.uri(), Duration::ZERO);
        let first = provider.season_details("1", 1, "pl").await.unwrap();
        assert_eq!(
            first.season.unwrap().poster_url.as_deref(),
            Some("https://cdn-eu.anidb.net/images/main/1.jpg")
        );
        let episodes: Vec<_> = first
            .episodes
            .iter()
            .map(|e| (e.episode, e.title.as_deref()))
            .collect();
        assert_eq!(episodes, [(1, Some("First")), (2, Some("Second"))]);
        assert_eq!(
            (
                first.episodes[0].rating,
                first.episodes[0].overview.as_deref()
            ),
            (Some(8.5), Some("It <starts>."))
        );
        let second = provider
            .season_details("1", 2, "pl")
            .await
            .unwrap()
            .season
            .unwrap();
        assert_eq!(
            (second.number, second.name.as_deref()),
            (2, Some("Titan 2"))
        );
        assert_eq!(
            second.poster_url.as_deref(),
            Some("https://cdn-eu.anidb.net/images/main/3.jpg")
        );
        assert_eq!(
            provider.season_details("1", 3, "pl").await.unwrap(),
            ProviderSeasonDetails::default()
        );
        let specials = provider.season_details("1", 0, "pl").await.unwrap();
        assert_eq!(
            (specials.season, specials.episodes[0].title.as_deref()),
            (None, Some("Special"))
        );
        // Matched to the second season: nothing to count from.
        assert_eq!(
            provider.season_details("3", 2, "pl").await.unwrap().season,
            None
        );
        let found = provider
            .lookup(MediaKind::Series, "1", "pl")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.fields["mal_id"], 99);
        assert_eq!(found.fields[extended::KEY]["relations"][0]["anidb_id"], 2);
        assert_eq!(
            found.fields[extended::KEY]["characters"][0]["voice"],
            "Voice"
        );
    }

    #[test]
    fn malicious_documents_are_refused() {
        // An entity of the document's own is not resolved, from a file or not.
        let xxe = r#"<!DOCTYPE anime [<!ENTITY x SYSTEM "file:///etc/passwd"><!ENTITY a "aaaa"><!ENTITY b "&a;&a;">]>
            <anime id="1"><titles><title xml:lang="en" type="main">T&x;&b;</title></titles><picture>../../evil.jpg?x</picture></anime>"#;
        let anime = parse_anime(xxe).unwrap();
        assert_eq!((anime.titles[0].text.as_str(), anime.picture), ("T", None));
        assert!(
            parse_anime(&"<a>".repeat(100_000))
                .unwrap_err()
                .contains("nested")
        );
        for broken in [
            "",
            "<anime",
            "<anime id=\"1\">",
            "</anime>",
            "<anime id='x'/>",
            "plain",
            "<anime id=\"1\"></titles>",
        ] {
            let _ = parse_anime(broken);
        }
        // 20 MB of zeros pack into 20 kB.
        let bomb = gzip(&"0".repeat(MAX_XML + 1));
        assert!(bomb.len() < 100_000);
        assert!(matches!(
            decode_body(&bomb, MAX_XML),
            Err(ProviderError::UnexpectedResponse(_))
        ));
    }

    #[tokio::test]
    async fn a_ban_is_a_pause_not_a_wrong_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<error>Banned</error>"))
            .mount(&server)
            .await;
        let provider = AnidbProvider::with_base_url("SECRETNAME", server.uri(), Duration::ZERO);
        assert!(matches!(
            provider.check().await,
            Err(ProviderError::RateLimited {
                retry_after: Some(BAN_PAUSE)
            })
        ));
        let offline =
            AnidbProvider::with_base_url("SECRETNAME", "http://127.0.0.1:9", Duration::ZERO);
        assert!(!format!("{:?}", offline.check().await).contains("SECRETNAME"));
    }
}
