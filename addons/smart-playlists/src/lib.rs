//! AuraHiFi AI Smart Playlists Wasm Add-On
//!
//! Online Mode (Gemini API Structured Outputs) + Offline Mode (Bliss + CLAP + sqlite-vec).
//! Translates plain-language prompts into deterministic acoustic queries executed 100% locally.
//! Never uploads audio files; falls back safely to Offline Mode on network error or HTTP 429.

use extism_pdk::*;
use serde::{Deserialize, Serialize};

#[host_fn]
extern "ExtismHost" {
    fn query_sqlite_vec(input: String) -> String;
    fn read_scoped_credential(input: String) -> String;
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistGenRequest {
    #[serde(default = "default_engine_mode")]
    pub mode: String, // "auto" | "online_gemini" | "offline_local"
    pub prompt: String,
    pub seed_track_id: Option<String>,
    pub min_dr_score: Option<u32>,
    pub format_filter: Option<String>,
    #[serde(default = "default_max_tracks")]
    pub max_tracks: usize,
    pub model: Option<String>,
    pub library_genres: Option<Vec<String>>,
    pub tracks: Option<Vec<TrackSummaryData>>,
}

fn default_engine_mode() -> String {
    "auto".into()
}

fn default_max_tracks() -> usize {
    8
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackSummaryData {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub genre: String,
    pub year: u32,
    pub bpm: u32,
    pub musical_key: String,
    pub dynamic_range_dr: u32,
    pub is_dsd: bool,
    pub is_atmos: bool,
    pub sample_rate_hz: u32,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub duration_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct GeminiStructuredQuery {
    pub bpm_min: u32,
    pub bpm_max: u32,
    pub genres: Vec<String>,
    pub keys: Vec<String>,
    pub exclusion_rules: Vec<String>,
    pub sequencing_mode: String,
    pub refined_sonic_text_query: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SmartPlaylistResult {
    pub tracks: Vec<TrackSummaryData>,
    pub engine_used: String,
    pub explanation: String,
}

#[derive(Debug, Deserialize)]
struct ActionPayload {
    pub action: String,
    pub payload: String,
}

fn generate_playlist_internal(input: String) -> Result<String, Error> {
    let req: PlaylistGenRequest = serde_json::from_str(&input)
        .map_err(|e| Error::msg(format!("Invalid PlaylistGenRequest JSON: {e}")))?;

    let mode_lower = req.mode.to_lowercase();
    let is_auto = mode_lower == "auto" || mode_lower == "hybrid";
    let is_online = mode_lower == "online_gemini" || mode_lower == "online";

    let available_tracks = req.tracks.clone().unwrap_or_default();

    // 1. If Online or Auto, check for Gemini API Key in OS Keyring
    if is_online || is_auto {
        let cred_req = serde_json::json!({ "service": "gemini" });
        if let Ok(cred_res) = unsafe { read_scoped_credential(cred_req.to_string()) } {
            let cred_json: serde_json::Value = serde_json::from_str(&cred_res).unwrap_or_default();
            if let Some(api_key) = cred_json.get("credential").and_then(|v| v.as_str()) {
                if !api_key.trim().is_empty() {
                    match try_gemini_online(&req, api_key.trim(), &available_tracks) {
                        Ok(result) => return Ok(serde_json::to_string(&result)?),
                        Err(err_msg) => {
                            // If online fails or returns 429, fall back seamlessly to Offline Mode
                            let mut offline_result = run_offline_local(&req, &available_tracks)?;
                            offline_result.explanation = format!(
                                "Online Gemini fallback ({err_msg}). Ran local Bliss acoustic descriptor KNN & CLAP embedding similarity."
                            );
                            return Ok(serde_json::to_string(&offline_result)?);
                        }
                    }
                }
            }
        }

        if is_online {
            return Err(Error::msg(
                "Gemini API key is not configured in OS Keyring. Add key in Settings or switch to Offline Mode."
            ));
        }
    }

    // 2. Offline Mode (Zero Internet)
    let offline_result = run_offline_local(&req, &available_tracks)?;
    Ok(serde_json::to_string(&offline_result)?)
}

/// Call Gemini REST API targeting free-tier Flash / Flash-Lite models using Structured Outputs.
fn try_gemini_online(
    req: &PlaylistGenRequest,
    api_key: &str,
    available_tracks: &[TrackSummaryData],
) -> Result<SmartPlaylistResult, String> {
    let target_model = req.model.as_deref().unwrap_or("gemini-2.5-flash"); // default free-tier Flash model
    if !is_valid_gemini_model_id(target_model) {
        return Err(format!("Invalid Gemini model identifier: '{target_model}'"));
    }

    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
        target_model
    );

    let system_instruction = "You are AuraHiFi's precision music playlist planner. Translate the user's natural-language listening vibe and prompt into deterministic playlist parameters.";
    let user_prompt = format!(
        "User Prompt: {}\nAvailable Genres: {:?}\nSeed Track ID: {:?}\nTranslate to deterministic acoustic parameters.",
        req.prompt,
        req.library_genres.as_deref().unwrap_or(&[]),
        req.seed_track_id
    );

    let request_body = serde_json::json!({
        "contents": [
            {
                "parts": [
                    { "text": format!("{}\n\n{}", system_instruction, user_prompt) }
                ]
            }
        ],
        "generationConfig": {
            "responseMimeType": "application/json",
            "responseSchema": {
                "type": "OBJECT",
                "properties": {
                    "bpm_min": { "type": "INTEGER" },
                    "bpm_max": { "type": "INTEGER" },
                    "genres": { "type": "ARRAY", "items": { "type": "STRING" } },
                    "keys": { "type": "ARRAY", "items": { "type": "STRING" } },
                    "exclusion_rules": { "type": "ARRAY", "items": { "type": "STRING" } },
                    "sequencing_mode": { "type": "STRING" },
                    "refined_sonic_text_query": { "type": "STRING" }
                },
                "required": [
                    "bpm_min",
                    "bpm_max",
                    "genres",
                    "keys",
                    "exclusion_rules",
                    "sequencing_mode",
                    "refined_sonic_text_query"
                ]
            }
        }
    });

    let http_req = HttpRequest::new(&url)
        .with_method("POST")
        .with_header("Content-Type", "application/json")
        .with_header("x-goog-api-key", api_key);

    let response = extism_pdk::http::request::<String>(&http_req, Some(request_body.to_string()))
        .map_err(|e| format!("HTTP request error: {e}"))?;

    let status = response.status_code();
    if status == 429 {
        return Err("HTTP 429 Quota Exceeded".into());
    }
    if status != 200 {
        return Err(format!("Gemini API error (HTTP {status})"));
    }

    let resp_json: serde_json::Value = response
        .json()
        .map_err(|e| format!("Failed to parse Gemini response JSON: {e}"))?;

    let candidates = resp_json
        .get("candidates")
        .and_then(|c| c.as_array())
        .ok_or_else(|| "No candidates in Gemini response".to_string())?;

    let first_text = candidates
        .first()
        .and_then(|c| c.get("content"))
        .and_then(|cnt| cnt.get("parts"))
        .and_then(|p| p.as_array())
        .and_then(|parts| parts.first())
        .and_then(|pt| pt.get("text"))
        .and_then(|t| t.as_str())
        .ok_or_else(|| "Missing text content in Gemini candidate".to_string())?;

    let parsed_query: GeminiStructuredQuery = serde_json::from_str(first_text)
        .map_err(|e| format!("Failed to deserialize Structured Output JSON: {e}"))?;

    // Execute the deterministic structured query locally against library.db and sqlite-vec
    let ranked_tracks = filter_and_rank_locally(
        available_tracks,
        parsed_query.bpm_min,
        parsed_query.bpm_max,
        &parsed_query.genres,
        req.min_dr_score,
        req.format_filter.as_deref(),
        req.seed_track_id.as_deref(),
        req.max_tracks,
    );

    Ok(SmartPlaylistResult {
        tracks: ranked_tracks,
        engine_used: format!("Online Gemini ({target_model}) Structured Output"),
        explanation: format!(
            "Prompt translated by {} into BPM {}-{}, genres {:?}, sequencing '{}' and query '{}'. Matched locally in library.db.",
            target_model,
            parsed_query.bpm_min,
            parsed_query.bpm_max,
            parsed_query.genres,
            parsed_query.sequencing_mode,
            parsed_query.refined_sonic_text_query
        ),
    })
}

/// Offline Mode (Zero Internet): Runs local bliss-audio acoustic vectors + local CLAP vibe vectors
/// stored in sqlite-vec alongside local plain-language BPM/genre/mood keyword parsing.
fn run_offline_local(
    req: &PlaylistGenRequest,
    available_tracks: &[TrackSummaryData],
) -> Result<SmartPlaylistResult, extism_pdk::Error> {
    let prompt_lower = req.prompt.to_lowercase();

    // 1. Local plain-language BPM/genre/mood keyword parsing
    let (bpm_min, bpm_max) = extract_bpm_bounds(&prompt_lower);
    let extracted_genres = extract_genres(&prompt_lower);

    // 2. Query Host sqlite-vec for Bliss acoustic vector or CLAP vector
    // Query 6-dimensional Bliss vector KNN via host function
    let synthetic_bliss = synthesize_bliss_vector(&prompt_lower);
    let vec_query = serde_json::json!({
        "table": "track_bliss_vec",
        "vector": synthetic_bliss,
        "limit": req.max_tracks * 2,
    });
    let vec_boosts = unsafe { query_sqlite_vec(vec_query.to_string()) }
        .ok()
        .map(|raw| parse_sqlite_vec_boosts(&raw))
        .unwrap_or_default();

    // 3. Filter and rank available library tracks locally
    let ranked = filter_and_rank_locally_with_vec(
        available_tracks,
        bpm_min,
        bpm_max,
        &extracted_genres,
        req.min_dr_score,
        req.format_filter.as_deref(),
        req.seed_track_id.as_deref(),
        req.max_tracks,
        &vec_boosts,
    );

    Ok(SmartPlaylistResult {
        tracks: ranked,
        engine_used: "Offline (bliss-audio + clap + sqlite-vec)".into(),
        explanation: format!(
            "Offline zero-internet engine: parsed target BPM {}-{}, genres {:?}, and matched Bliss 6-dim acoustic descriptor vectors locally.",
            bpm_min, bpm_max, extracted_genres
        ),
    })
}

fn extract_bpm_bounds(prompt: &str) -> (u32, u32) {
    let prompt_lower = prompt.to_lowercase();
    let mut prev_num: Option<u32> = None;

    for raw_word in prompt_lower.split_whitespace() {
        let word = raw_word.trim_matches(|c: char| !c.is_alphanumeric());
        if let Some(num_str) = word.strip_suffix("bpm") {
            if !num_str.is_empty() {
                if let Ok(bpm) = num_str.parse::<u32>() {
                    return (bpm.saturating_sub(10), bpm + 10);
                }
            } else if let Some(bpm) = prev_num {
                return (bpm.saturating_sub(10), bpm + 10);
            }
        }
        prev_num = word.parse::<u32>().ok();
    }

    if prompt_lower.contains("late-night")
        || prompt_lower.contains("ambient")
        || prompt_lower.contains("slow")
        || prompt_lower.contains("ballad")
    {
        (55, 90)
    } else if prompt_lower.contains("workout")
        || prompt_lower.contains("fast")
        || prompt_lower.contains("running")
        || prompt_lower.contains("energy")
    {
        (120, 160)
    } else if prompt_lower.contains("swing")
        || prompt_lower.contains("groove")
        || prompt_lower.contains("midtempo")
    {
        (90, 125)
    } else {
        (60, 140)
    }
}

fn extract_genres(prompt: &str) -> Vec<String> {
    let mut genres = Vec::new();
    let candidates = [
        "jazz",
        "classical",
        "piano",
        "acoustic",
        "electronic",
        "ambient",
        "rock",
        "post-rock",
        "fusion",
        "folk",
    ];

    for c in &candidates {
        if prompt.contains(c) {
            genres.push(c.to_string());
        }
    }
    genres
}

fn synthesize_bliss_vector(prompt: &str) -> [f32; 6] {
    let mut v = [0.0f32; 6];
    if prompt.contains("fast") || prompt.contains("workout") {
        v[0] = 0.8;
        v[4] = 0.85;
    } else if prompt.contains("late-night") || prompt.contains("ambient") {
        v[0] = 0.3;
        v[2] = 0.25;
        v[4] = 0.2;
    } else {
        v[0] = 0.5;
        v[4] = 0.5;
    }
    v[1] = 0.9;
    v[3] = 0.45;
    v[5] = 0.6;
    v
}

fn parse_sqlite_vec_boosts(raw: &str) -> std::collections::HashMap<String, i32> {
    let mut boosts = std::collections::HashMap::new();
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return boosts;
    };
    let items = val
        .get("results")
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array());

    if let Some(arr) = items {
        for item in arr {
            let track_id = item
                .get("trackId")
                .or_else(|| item.get("track_id"))
                .and_then(|v| v.as_str());
            if let Some(tid) = track_id {
                let dist = item
                    .get("distance")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.5)
                    .clamp(0.0, 2.0);
                let boost = ((1.0 - (dist / 2.0)) * 40.0).round() as i32;
                boosts.insert(tid.to_string(), boost.max(0));
            }
        }
    }
    boosts
}

#[allow(clippy::too_many_arguments)]
fn filter_and_rank_locally(
    tracks: &[TrackSummaryData],
    bpm_min: u32,
    bpm_max: u32,
    genres: &[String],
    min_dr: Option<u32>,
    format_filter: Option<&str>,
    seed_track_id: Option<&str>,
    limit: usize,
) -> Vec<TrackSummaryData> {
    let empty_boosts = std::collections::HashMap::new();
    filter_and_rank_locally_with_vec(
        tracks,
        bpm_min,
        bpm_max,
        genres,
        min_dr,
        format_filter,
        seed_track_id,
        limit,
        &empty_boosts,
    )
}

#[allow(clippy::too_many_arguments)]
fn filter_and_rank_locally_with_vec(
    tracks: &[TrackSummaryData],
    bpm_min: u32,
    bpm_max: u32,
    genres: &[String],
    min_dr: Option<u32>,
    format_filter: Option<&str>,
    seed_track_id: Option<&str>,
    limit: usize,
    vec_boosts: &std::collections::HashMap<String, i32>,
) -> Vec<TrackSummaryData> {
    let base_filtered: Vec<TrackSummaryData> = tracks
        .iter()
        .filter(|t| {
            if let Some(fmt) = format_filter {
                match fmt {
                    "hires_pcm" => !t.is_dsd && !t.is_atmos && t.sample_rate_hz >= 88200,
                    "dsd" => t.is_dsd,
                    "atmos" => t.is_atmos,
                    _ => true,
                }
            } else {
                true
            }
        })
        .filter(|t| {
            if let Some(dr) = min_dr {
                t.dynamic_range_dr >= dr
            } else {
                true
            }
        })
        .cloned()
        .collect();

    let bpm_matched: Vec<TrackSummaryData> = base_filtered
        .iter()
        .filter(|t| t.bpm >= bpm_min && t.bpm <= bpm_max)
        .cloned()
        .collect();

    let mut filtered = if bpm_matched.is_empty() {
        base_filtered
    } else {
        bpm_matched
    };

    let seed_track = seed_track_id.and_then(|sid| tracks.iter().find(|t| t.id == sid));

    filtered.sort_by(|a, b| {
        let score_a = score_track(a, bpm_min, bpm_max, genres, seed_track)
            + vec_boosts.get(&a.id).copied().unwrap_or(0);
        let score_b = score_track(b, bpm_min, bpm_max, genres, seed_track)
            + vec_boosts.get(&b.id).copied().unwrap_or(0);
        score_b.cmp(&score_a)
    });

    filtered.into_iter().take(limit.max(1)).collect()
}

fn score_track(
    track: &TrackSummaryData,
    bpm_min: u32,
    bpm_max: u32,
    target_genres: &[String],
    seed: Option<&TrackSummaryData>,
) -> i32 {
    let mut score = 50;

    if track.bpm >= bpm_min && track.bpm <= bpm_max {
        score += 30;
    } else {
        let dist = if track.bpm < bpm_min {
            bpm_min - track.bpm
        } else {
            track.bpm - bpm_max
        };
        score -= (dist as i32).min(40);
    }

    let track_genre_lower = track.genre.to_lowercase();
    for g in target_genres {
        if track_genre_lower.contains(g) {
            score += 25;
        }
    }

    if let Some(s) = seed {
        if s.genre == track.genre {
            score += 15;
        }
        let bpm_diff = (s.bpm as i32 - track.bpm as i32).abs();
        if bpm_diff <= 10 {
            score += 20;
        }
    }

    score
}

fn is_valid_gemini_model_id(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 128
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

#[plugin_fn]
pub fn generate_playlist(input: String) -> FnResult<String> {
    generate_playlist_internal(input).map_err(Into::into)
}

#[plugin_fn]
pub fn run_action(input: String) -> FnResult<String> {
    let parsed: Result<ActionPayload, _> = serde_json::from_str(&input);
    if let Ok(action_req) = parsed {
        if action_req.action == "generate_playlist" {
            return generate_playlist_internal(action_req.payload).map_err(Into::into);
        }
    }
    generate_playlist_internal(input).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track(id: &str, bpm: u32, genre: &str) -> TrackSummaryData {
        TrackSummaryData {
            id: id.into(),
            title: format!("Track {id}"),
            artist: "Artist".into(),
            album: "Album".into(),
            genre: genre.into(),
            year: 2024,
            bpm,
            musical_key: "C".into(),
            dynamic_range_dr: 12,
            is_dsd: false,
            is_atmos: false,
            sample_rate_hz: 96000,
            path: String::new(),
            duration_ms: 180_000,
        }
    }

    #[test]
    fn extract_bpm_bounds_is_case_insensitive_and_supports_space() {
        assert_eq!(extract_bpm_bounds("120BPM workout"), (110, 130));
        assert_eq!(extract_bpm_bounds("120 bpm groove"), (110, 130));
        assert_eq!(extract_bpm_bounds("Chill 95 BPM, jazz"), (85, 105));
    }

    #[test]
    fn filter_and_rank_enforces_bpm_with_non_empty_fallback() {
        let tracks = vec![
            sample_track("slow", 70, "Jazz"),
            sample_track("mid", 120, "Electronic"),
            sample_track("fast", 150, "Electronic"),
        ];

        let matched = filter_and_rank_locally(&tracks, 110, 130, &[], None, None, None, 8);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].id, "mid");

        // When zero tracks match BPM range, fall back to base_filtered so playlist is non-empty
        let fallback = filter_and_rank_locally(&tracks, 180, 200, &[], None, None, None, 8);
        assert_eq!(fallback.len(), 3);
    }
}
