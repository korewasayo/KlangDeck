//! Track metadata and cover art enrichment via MusicBrainz, Cover Art Archive,
//! and optional Last.fm (`LASTFM_API_KEY`).

use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use sqlx::SqlitePool;
use std::time::Duration;
use tokio::sync::broadcast;
use tracing::debug;

use crate::security::file_validator::sanitize_metadata_value;
use crate::web::app::AppEvent;

pub const MUSICBRAINZ_USER_AGENT: &str = concat!(
    "KlangDeck/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/AEVRSA/KlangDeck)"
);
const ENRICH_TIMEOUT: Duration = Duration::from_secs(8);
const LASTFM_PLACEHOLDER_HASH: &str = "2a96cbd8b46e442fc41c2b86b821562f";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnrichedMetadata {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub thumbnail_url: Option<String>,
    pub source: &'static str,
}

/// Returns true when an artist field is blank or a generic downloader placeholder.
pub fn is_generic_artist(artist: &str) -> bool {
    let trimmed = artist.trim();
    if trimmed.is_empty() {
        return true;
    }
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "unknown" | "unknown artist" | "spotify download" | "various artists" | "na" | "n/a"
    )
}

/// Returns true when a track is missing cover art or has a generic/missing artist.
pub fn needs_enrichment(artist: &str, thumbnail_url: &str) -> bool {
    thumbnail_url.trim().is_empty() || is_generic_artist(artist)
}

/// Strip common video/upload tags like `(Official Video)` or `[Lyrics]` and split
/// `"Artist - Title"` patterns when the artist field is generic.
pub fn normalize_query_terms(raw_title: &str, raw_artist: &str) -> (String, String) {
    let mut cleaned = raw_title.trim().to_string();
    let noisy_markers = [
        "(official music video)",
        "(official video)",
        "(official audio)",
        "(official lyric video)",
        "(lyric video)",
        "(lyrics)",
        "(audio)",
        "(hd)",
        "(4k)",
        "[official music video]",
        "[official video]",
        "[official audio]",
        "[lyrics]",
        "[hd]",
    ];
    let lower = cleaned.to_ascii_lowercase();
    for marker in noisy_markers {
        if let Some(pos) = lower.find(marker) {
            if pos < cleaned.len() {
                let end = (pos + marker.len()).min(cleaned.len());
                if cleaned.is_char_boundary(pos) && cleaned.is_char_boundary(end) {
                    cleaned = format!("{}{}", &cleaned[..pos], &cleaned[end..]);
                    break;
                }
            }
        }
    }
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");

    if is_generic_artist(raw_artist) {
        if let Some((left, right)) = cleaned.split_once(" - ") {
            let l = left.trim();
            let r = right.trim();
            if !l.is_empty() && !r.is_empty() {
                return (r.to_string(), l.to_string());
            }
        }
        return (cleaned, String::new());
    }

    (cleaned, raw_artist.trim().to_string())
}

fn is_valid_mbid(mbid: &str) -> bool {
    if mbid.len() != 36 {
        return false;
    }
    for (i, b) in mbid.bytes().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub fn cover_art_archive_url(base_url: &str, release_mbid: &str) -> Option<String> {
    if !is_valid_mbid(release_mbid) {
        return None;
    }
    let trimmed_base = base_url.trim_end_matches('/');
    Some(format!("{trimmed_base}/release/{release_mbid}/front-250"))
}

/// Parse MusicBrainz `/ws/2/recording` JSON, returning `(title, artist, release_mbid)`.
pub fn parse_musicbrainz_response(json: &Value) -> Option<(String, String, Option<String>)> {
    let recordings = json.get("recordings")?.as_array()?;
    for rec in recordings {
        let score = rec
            .get("score")
            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(0);
        if score < 70 {
            continue;
        }
        let title = sanitize_metadata_value(rec.get("title").and_then(|v| v.as_str()), 200);
        if title.is_empty() {
            continue;
        }
        let artist = rec
            .get("artist-credit")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|entry| {
                entry
                    .get("name")
                    .and_then(|v| v.as_str())
                    .or_else(|| entry.get("artist").and_then(|a| a.get("name")).and_then(|v| v.as_str()))
            })
            .map(|a| sanitize_metadata_value(Some(a), 200))
            .unwrap_or_default();

        let release_mbid = rec
            .get("releases")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter()
                    .filter_map(|r| r.get("id").and_then(|id| id.as_str()))
                    .find(|id| is_valid_mbid(id))
                    .map(ToString::to_string)
            });

        return Some((title, artist, release_mbid));
    }
    None
}

/// Parse Last.fm `track.getInfo` JSON, returning `(title, artist, cover_url)`.
pub fn parse_lastfm_response(
    json: &Value,
) -> Option<(Option<String>, Option<String>, Option<String>)> {
    let track = json.get("track")?;
    let title = track
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| sanitize_metadata_value(Some(s), 200))
        .filter(|s| !s.is_empty());
    let artist = track
        .get("artist")
        .and_then(|a| a.get("name"))
        .and_then(|v| v.as_str())
        .map(|s| sanitize_metadata_value(Some(s), 200))
        .filter(|s| !s.is_empty());

    let image_url = track
        .get("album")
        .and_then(|a| a.get("image"))
        .and_then(|v| v.as_array())
        .and_then(|imgs| {
            imgs.iter().rev().find_map(|img| {
                let raw = img.get("#text").and_then(|u| u.as_str())?.trim();
                if raw.is_empty()
                    || raw.contains(LASTFM_PLACEHOLDER_HASH)
                    || (!raw.starts_with("https://") && !raw.starts_with("http://"))
                    || raw.len() > 1024
                    || raw.chars().any(|c| c.is_control() || c.is_whitespace())
                {
                    return None;
                }
                Some(raw.to_string())
            })
        });

    if title.is_none() && artist.is_none() && image_url.is_none() {
        return None;
    }
    Some((title, artist, image_url))
}

fn escape_lucene_term(term: &str) -> String {
    term.replace(['\\', '"'], " ").trim().to_string()
}

/// Query MusicBrainz, Cover Art Archive, and (optionally) Last.fm for track metadata & cover art.
pub async fn enrich_track_metadata(
    title: &str,
    artist: &str,
    lastfm_api_key: &str,
) -> Option<EnrichedMetadata> {
    enrich_track_metadata_with_endpoints(
        title,
        artist,
        lastfm_api_key,
        "https://musicbrainz.org",
        "https://coverartarchive.org",
        "https://ws.audioscrobbler.com",
    )
    .await
}

pub async fn enrich_track_metadata_with_endpoints(
    title: &str,
    artist: &str,
    lastfm_api_key: &str,
    mb_base: &str,
    caa_base: &str,
    lastfm_base: &str,
) -> Option<EnrichedMetadata> {
    let (clean_title, clean_artist) = normalize_query_terms(title, artist);
    if clean_title.len() < 2 {
        return None;
    }

    let client = Client::builder()
        .timeout(ENRICH_TIMEOUT)
        .user_agent(MUSICBRAINZ_USER_AGENT)
        .build()
        .ok()?;

    let mut found_title: Option<String> = None;
    let mut found_artist: Option<String> = None;
    let mut found_thumb: Option<String> = None;
    let mut used_mb = false;
    let mut used_lastfm = false;

    // 1. MusicBrainz recording search
    let lucene_query = if clean_artist.is_empty() {
        format!("recording:\"{}\"", escape_lucene_term(&clean_title))
    } else {
        format!(
            "recording:\"{}\" AND artist:\"{}\"",
            escape_lucene_term(&clean_title),
            escape_lucene_term(&clean_artist)
        )
    };
    let mb_url = format!("{}/ws/2/recording/", mb_base.trim_end_matches('/'));
    if let Ok(resp) = client
        .get(&mb_url)
        .query(&[("query", lucene_query.as_str()), ("fmt", "json"), ("limit", "3")])
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(body) = resp.json::<Value>().await {
                if let Some((mb_title, mb_artist, mb_release)) = parse_musicbrainz_response(&body) {
                    used_mb = true;
                    found_title = Some(mb_title);
                    if !mb_artist.is_empty() {
                        found_artist = Some(mb_artist);
                    }
                    if let Some(mbid) = mb_release {
                        if let Some(caa_url) = cover_art_archive_url(caa_base, &mbid) {
                            // Probe Cover Art Archive via HEAD to verify artwork exists
                            if let Ok(head_resp) = client.head(&caa_url).send().await {
                                if head_resp.status().is_success() {
                                    found_thumb = Some(caa_url);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Optional Last.fm fallback (when API key is configured and cover/artist still missing)
    let trimmed_lfm_key = lastfm_api_key.trim();
    if !trimmed_lfm_key.is_empty() && (found_thumb.is_none() || found_artist.is_none()) {
        let lookup_artist = found_artist
            .as_deref()
            .filter(|a| !a.is_empty())
            .unwrap_or(&clean_artist);
        if !lookup_artist.is_empty() {
            let lfm_url = format!("{}/2.0/", lastfm_base.trim_end_matches('/'));
            if let Ok(resp) = client
                .get(&lfm_url)
                .query(&[
                    ("method", "track.getInfo"),
                    ("api_key", trimmed_lfm_key),
                    ("artist", lookup_artist),
                    ("track", found_title.as_deref().unwrap_or(&clean_title)),
                    ("autocorrect", "1"),
                    ("format", "json"),
                ])
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(body) = resp.json::<Value>().await {
                        if let Some((l_title, l_artist, l_thumb)) = parse_lastfm_response(&body) {
                            used_lastfm = true;
                            if found_title.is_none() {
                                found_title = l_title;
                            }
                            if found_artist.is_none() {
                                found_artist = l_artist;
                            }
                            if found_thumb.is_none() {
                                found_thumb = l_thumb;
                            }
                        }
                    }
                }
            }
        }
    }

    if !used_mb && !used_lastfm {
        return None;
    }

    let source = match (used_mb, used_lastfm) {
        (true, true) => "musicbrainz+lastfm",
        (true, false) => "musicbrainz",
        _ => "lastfm",
    };

    Some(EnrichedMetadata {
        title: found_title,
        artist: found_artist,
        thumbnail_url: found_thumb,
        source,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct TrackMetaSnapshot<'a> {
    pub request_id: i64,
    pub library_id: Option<i64>,
    pub title: &'a str,
    pub artist: &'a str,
    pub thumbnail_url: &'a str,
}

/// Apply enriched metadata to `music_requests` (and linked `media_library` row if present),
/// only overwriting missing cover art or generic/missing artist values unless `force_overwrite` is true.
pub async fn apply_enriched_metadata(
    pool: &SqlitePool,
    current: &TrackMetaSnapshot<'_>,
    enriched: &EnrichedMetadata,
    force_overwrite: bool,
) -> Result<bool, sqlx::Error> {
    let next_title = if force_overwrite {
        enriched
            .title
            .as_deref()
            .filter(|t| !t.is_empty())
            .unwrap_or(current.title)
    } else {
        current.title
    };

    let next_artist = if force_overwrite || is_generic_artist(current.artist) {
        enriched
            .artist
            .as_deref()
            .filter(|a| !a.is_empty())
            .unwrap_or(current.artist)
    } else {
        current.artist
    };

    let next_thumb = if force_overwrite || current.thumbnail_url.trim().is_empty() {
        enriched
            .thumbnail_url
            .as_deref()
            .filter(|u| !u.is_empty())
            .unwrap_or(current.thumbnail_url)
    } else {
        current.thumbnail_url
    };

    let changed = next_title != current.title
        || next_artist != current.artist
        || next_thumb != current.thumbnail_url;
    if !changed {
        return Ok(false);
    }

    let res = if force_overwrite {
        sqlx::query(
            "UPDATE music_requests SET title = ?, artist = ?, thumbnail_url = ? WHERE id = ? AND status != 'rejected'",
        )
        .bind(next_title)
        .bind(next_artist)
        .bind(next_thumb)
        .bind(current.request_id)
        .execute(pool)
        .await?
    } else {
        // Optimistic concurrency guard: do not clobber manual edits made while enrichment ran.
        sqlx::query(
            "UPDATE music_requests \
             SET title = ?, artist = ?, thumbnail_url = ? \
             WHERE id = ? AND status != 'rejected' \
               AND title = ? AND COALESCE(artist, '') = ? AND COALESCE(thumbnail_url, '') = ?",
        )
        .bind(next_title)
        .bind(next_artist)
        .bind(next_thumb)
        .bind(current.request_id)
        .bind(current.title)
        .bind(current.artist)
        .bind(current.thumbnail_url)
        .execute(pool)
        .await?
    };

    if res.rows_affected() == 0 {
        return Ok(false);
    }

    if let Some(lib_id) = current.library_id {
        if force_overwrite {
            let _ = sqlx::query(
                "UPDATE media_library SET title = ?, artist = ?, thumbnail_url = ? WHERE id = ?",
            )
            .bind(next_title)
            .bind(next_artist)
            .bind(next_thumb)
            .bind(lib_id)
            .execute(pool)
            .await;
        } else {
            // Only fill blank/generic fields on shared media_library rows; never overwrite existing metadata.
            let _ = sqlx::query(
                "UPDATE media_library \
                 SET artist = CASE WHEN TRIM(COALESCE(artist, '')) IN ('', 'Unknown Artist', 'Unknown', 'Spotify Download') THEN ? ELSE artist END, \
                     thumbnail_url = CASE WHEN TRIM(COALESCE(thumbnail_url, '')) = '' THEN ? ELSE thumbnail_url END \
                 WHERE id = ?",
            )
            .bind(next_artist)
            .bind(next_thumb)
            .bind(lib_id)
            .execute(pool)
            .await;
        }
    }

    Ok(true)
}

/// Fire-and-forget background enrichment task spawned for newly downloaded or uploaded tracks
/// with missing cover art or generic artist tags.
#[allow(clippy::too_many_arguments)]
pub fn spawn_background_enrichment(
    pool: SqlitePool,
    request_id: i64,
    library_id: Option<i64>,
    title: String,
    artist: String,
    current_thumb: String,
    lastfm_api_key: String,
    events: broadcast::Sender<AppEvent>,
) {
    if !needs_enrichment(&artist, &current_thumb) {
        return;
    }
    tokio::spawn(async move {
        if let Some(enriched) = enrich_track_metadata(&title, &artist, &lastfm_api_key).await {
            let snapshot = TrackMetaSnapshot {
                request_id,
                library_id,
                title: &title,
                artist: &artist,
                thumbnail_url: &current_thumb,
            };
            match apply_enriched_metadata(&pool, &snapshot, &enriched, false).await {
                Ok(true) => {
                    debug!(
                        "Enriched metadata for request {request_id} via {}",
                        enriched.source
                    );
                    let _ = events.send(AppEvent::QueueUpdated);
                }
                Ok(false) => {}
                Err(err) => {
                    debug!("Failed applying enriched metadata for request {request_id}: {err}");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Json, Router};
    use serde_json::json;

    #[test]
    fn normalizes_video_noise_and_splits_artist_title() {
        assert_eq!(
            normalize_query_terms("Darude - Sandstorm (Official Video)", "Unknown Artist"),
            ("Sandstorm".to_string(), "Darude".to_string())
        );
        assert_eq!(
            normalize_query_terms("Around the World [Lyrics]", "Daft Punk"),
            ("Around the World".to_string(), "Daft Punk".to_string())
        );
        assert!(needs_enrichment("Unknown Artist", "https://example.com/a.jpg"));
        assert!(needs_enrichment("Daft Punk", ""));
        assert!(!needs_enrichment("Daft Punk", "https://example.com/a.jpg"));
    }

    #[test]
    fn parses_musicbrainz_and_lastfm_payloads_and_filters_placeholders() {
        let mb = json!({
            "recordings": [
                {
                    "score": 50,
                    "title": "Low Score Match",
                    "artist-credit": [{ "name": "Wrong" }]
                },
                {
                    "score": 98,
                    "title": "Sandstorm",
                    "artist-credit": [{ "name": "Darude" }],
                    "releases": [{ "id": "12345678-1234-1234-1234-1234567890ab" }]
                }
            ]
        });
        let (title, artist, rel) = parse_musicbrainz_response(&mb).unwrap();
        assert_eq!(title, "Sandstorm");
        assert_eq!(artist, "Darude");
        assert_eq!(
            rel.as_deref(),
            Some("12345678-1234-1234-1234-1234567890ab")
        );

        let lfm = json!({
            "track": {
                "name": "Sandstorm",
                "artist": { "name": "Darude" },
                "album": {
                    "image": [
                        { "#text": "https://lastfm.freetls.fastly.net/i/u/34s/2a96cbd8b46e442fc41c2b86b821562f.png" },
                        { "#text": "https://lastfm.freetls.fastly.net/i/u/300x300/realcover123.jpg" }
                    ]
                }
            }
        });
        let (lt, la, img) = parse_lastfm_response(&lfm).unwrap();
        assert_eq!(lt.as_deref(), Some("Sandstorm"));
        assert_eq!(la.as_deref(), Some("Darude"));
        assert_eq!(
            img.as_deref(),
            Some("https://lastfm.freetls.fastly.net/i/u/300x300/realcover123.jpg")
        );
    }

    #[tokio::test]
    async fn enriches_against_mock_musicbrainz_caa_and_lastfm_servers() {
        let app = Router::new()
            .route(
                "/ws/2/recording/",
                get(|| async {
                    Json(json!({
                        "recordings": [{
                            "score": 96,
                            "title": "One More Time",
                            "artist-credit": [{ "name": "Daft Punk" }],
                            "releases": [{ "id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee" }]
                        }]
                    }))
                }),
            )
            .route(
                "/release/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/front-250",
                get(|| async { "jpeg-bytes" }),
            )
            .route(
                "/2.0/",
                get(|| async {
                    Json(json!({
                        "track": {
                            "name": "One More Time",
                            "artist": { "name": "Daft Punk" },
                            "album": {
                                "image": [{ "#text": "https://img.example/fallback.jpg" }]
                            }
                        }
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let res = enrich_track_metadata_with_endpoints(
            "Daft Punk - One More Time (Official Video)",
            "Unknown Artist",
            "dummy-key",
            &base,
            &base,
            &base,
        )
        .await
        .unwrap();

        assert_eq!(res.title.as_deref(), Some("One More Time"));
        assert_eq!(res.artist.as_deref(), Some("Daft Punk"));
        assert_eq!(
            res.thumbnail_url.as_deref(),
            Some(format!("{base}/release/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/front-250").as_str())
        );
        assert_eq!(res.source, "musicbrainz");

        handle.abort();
    }
}
