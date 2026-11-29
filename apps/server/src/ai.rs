//! AI features: tag suggestions and auto-tagging of uploads. Each tool runs
//! on StarBooru's own models (`crate::local_ai`), on an OpenAI-compatible API
//! (OpenAI, OpenRouter, Gemini's OpenAI endpoint, or a local Ollama / LM Studio
//! / vLLM) or nowhere, as the admin picks.
//!
//! The API is set by the admin and may sit on the LAN, so unlike URL import
//! any address is allowed. Proxies from the environment are ignored, the
//! answer is capped while it streams, and slow providers time out. The API key
//! is never logged or returned to clients; neither are images or answers.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};
use starbooru_core::ai::{ParsedSuggestions, TAG_PROMPT};
use starbooru_core::tag::normalize_tags;
use starbooru_core::{AiMode, AiPreset, AiTool, Figure, TagCategory, parse_suggestions};
use tokio::sync::Semaphore;
use tracing::warn;

use crate::error::{AppError, AppResult};
use crate::local_ai::{self, Active};
use crate::state::AppState;
use crate::storage::{Storage, Variant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest a whole answer may take: an API on a small machine needs minutes.
const TIMEOUT: Duration = Duration::from_secs(300);
/// Most bytes read from an answer.
const MAX_ANSWER_BYTES: usize = 1 << 20;
/// Largest image sent.
const MAX_IMAGE_BYTES: usize = 8 << 20;
const USER_AGENT: &str = concat!("StarBooru/", env!("CARGO_PKG_VERSION"));

/// New posts the AI looks at together: two through an API, one with the
/// built-in models, whose worker answers one request at a time, so that a
/// post's time is its own.
const ANALYSIS_SLOTS: u32 = 2;
static ANALYSIS: Semaphore = Semaphore::const_new(ANALYSIS_SLOTS as usize);

/// An OpenAI-compatible API.
#[derive(Clone, Default)]
pub struct Provider {
    /// Base URL, without a trailing slash. Empty means none.
    pub url: String,
    pub key: String,
    pub model: String,
}

impl Provider {
    pub fn new(url: String, key: String, model: String) -> Self {
        Self { url, key, model }
    }

    pub fn enabled(&self) -> bool {
        !self.url.is_empty() && !self.model.is_empty()
    }
}

/// How one tool is set up.
#[derive(Clone, Default)]
pub struct ToolSetup {
    pub tool: AiTool,
    pub mode: AiMode,
    pub preset: AiPreset,
    /// A model chosen by hand. Empty: the preset picks one.
    pub model: String,
    pub api: Provider,
}

/// The AI setup in force (see `settings::ai`).
#[derive(Clone, Default)]
pub struct AiSetup {
    pub tools: Vec<ToolSetup>,
    pub autotag: bool,
    /// Language new images with text are translated into; empty is off.
    pub auto_translate: String,
}

impl AiSetup {
    pub fn tool(&self, tool: AiTool) -> ToolSetup {
        self.tools
            .iter()
            .find(|t| t.tool == tool)
            .cloned()
            .unwrap_or_else(|| ToolSetup {
                tool,
                ..ToolSetup::default()
            })
    }
}

/// Where one request goes.
pub enum Route {
    Api(Provider),
    Local(Active),
}

/// Where a tool's requests go now.
pub async fn route(state: &AppState, setup: &ToolSetup) -> AppResult<Route> {
    match setup.mode {
        AiMode::Off => Err(turned_off()),
        AiMode::Api if setup.api.enabled() => Ok(Route::Api(setup.api.clone())),
        AiMode::Api => Err(turned_off()),
        AiMode::Local => Ok(Route::Local(local_ai::active(state, setup)?)),
    }
}

/// The error for a tool that is off.
pub fn turned_off() -> AppError {
    AppError::BadRequest("this AI feature is turned off on this server".into())
}

pub(crate) fn client() -> AppResult<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            // sqlx already uses ring; Err means a provider is installed already.
            let _ = rustls::crypto::ring::default_provider().install_default();
            reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .no_proxy()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(TIMEOUT)
                .build()
                .map_err(|e| warn!("cannot start the AI HTTP client: {e}"))
                .ok()
        })
        .as_ref()
        .ok_or_else(|| AppError::Internal("the AI HTTP client failed to start".into()))
}

fn request_error(e: &reqwest::Error) -> AppError {
    if e.is_timeout() {
        AppError::Upstream("the AI provider took too long to answer".into())
    } else {
        AppError::Upstream("can't reach the AI provider".into())
    }
}

/// Sends one user message, with an optional JPEG, to `{url}/chat/completions`
/// and returns the text of the first choice.
pub async fn chat(provider: &Provider, prompt: &str, jpeg: Option<&[u8]>) -> AppResult<String> {
    if !provider.enabled() {
        return Err(turned_off());
    }
    let content = match jpeg {
        None => json!(prompt),
        Some(bytes) => {
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            json!([
                { "type": "text", "text": prompt },
                { "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{data}") } },
            ])
        }
    };
    let body = json!({
        "model": provider.model,
        "messages": [{ "role": "user", "content": content }],
        "temperature": 0.2,
    });
    let body = serde_json::to_vec(&body).map_err(AppError::internal)?;
    let mut req = client()?
        .post(format!("{}/chat/completions", provider.url))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body);
    if !provider.key.is_empty() {
        req = req.bearer_auth(&provider.key);
    }
    let mut resp = req.send().await.map_err(|e| request_error(&e))?;
    let status = resp.status();
    if !status.is_success() {
        // The provider's own reason ("rate limited", "no credits") is what
        // the admin can act on. It can't hold the key: that went out only
        // in the header.
        let reason = read_capped(&mut resp)
            .await
            .ok()
            .and_then(|b| error_reason(&b));
        let code = status.as_u16();
        return Err(AppError::Upstream(match reason {
            Some(r) => format!("AI provider answered {code}: {r}"),
            None => format!("AI provider answered {code}"),
        }));
    }
    let answer = read_capped(&mut resp).await?;
    answer_text(&answer)
        .ok_or_else(|| AppError::Upstream("the AI provider's answer is not understood".into()))
}

/// Reads a whole answer, at most `MAX_ANSWER_BYTES`.
async fn read_capped(resp: &mut reqwest::Response) -> AppResult<Vec<u8>> {
    let mut answer = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| request_error(&e))? {
        if answer.len().saturating_add(chunk.len()) > MAX_ANSWER_BYTES {
            return Err(AppError::Upstream(
                "the AI provider's answer is too long".into(),
            ));
        }
        answer.extend_from_slice(&chunk);
    }
    Ok(answer)
}

/// The text of the first choice of a chat completion.
fn answer_text(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let content = value
        .get("choices")?
        .get(0)?
        .get("message")?
        .get("content")?;
    match content {
        Value::String(s) => Some(s.clone()),
        // Some providers answer with parts, like the request.
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(""),
        ),
        _ => None,
    }
}

/// Most characters of a provider's error message passed on.
const MAX_REASON_CHARS: usize = 200;

/// The message of an OpenAI-style error body (`{"error": {"message": …}}`),
/// on one line and capped. OpenRouter puts the upstream's reason in
/// `metadata.raw`; it is used when the message alone is generic.
fn error_reason(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let error = value.get("error")?;
    let message = match error {
        Value::String(s) => s.as_str(),
        _ => error.get("message").and_then(Value::as_str)?,
    };
    let raw = error
        .get("metadata")
        .and_then(|m| m.get("raw"))
        .and_then(Value::as_str)
        .filter(|r| !r.trim().is_empty());
    let text = match raw {
        Some(raw) if message.len() < 80 => format!("{message} ({raw})"),
        _ => message.to_owned(),
    };
    let text: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_REASON_CHARS)
        .collect();
    (!text.is_empty()).then_some(text)
}

/// The post's thumbnail (a JPEG), for showing to a model.
async fn thumbnail(state: &AppState, post_id: i64) -> AppResult<Vec<u8>> {
    let row: Option<(Vec<u8>, String, bool)> = sqlx::query_as(
        "SELECT sha256, ext, has_thumb FROM posts WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(post_id)
    .fetch_optional(&state.db)
    .await?;
    let (sha, ext, has_thumb) = row.ok_or(AppError::NotFound)?;
    if !has_thumb {
        return Err(AppError::BadRequest(
            "this post has no thumbnail to show the AI".into(),
        ));
    }
    let sha = hex::encode(sha);
    let path = state
        .storage
        .path_for_file(
            Variant::Thumb,
            &Storage::file_name(Variant::Thumb, &sha, &ext),
        )
        .ok_or_else(|| AppError::Internal("bad thumbnail name".into()))?;
    let bytes = tokio::fs::read(&path).await.map_err(AppError::internal)?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(AppError::BadRequest("the thumbnail is too large".into()));
    }
    Ok(bytes)
}

/// Asks the model for tags for a post. Changes nothing.
pub async fn suggest(
    state: &AppState,
    route: &Route,
    post_id: i64,
) -> AppResult<ParsedSuggestions> {
    let jpeg = thumbnail(state, post_id).await?;
    match route {
        Route::Api(provider) => {
            let answer = chat(provider, TAG_PROMPT, Some(&jpeg)).await?;
            let parsed = parse_suggestions(&answer);
            if parsed.tags.is_empty() && parsed.figures.is_empty() {
                // Hosted models often decline adult pictures.
                return Err(AppError::Upstream(
                    "the AI gave no tags for this picture; it may have declined it".into(),
                ));
            }
            Ok(parsed)
        }
        Route::Local(active) => local_ai::tag(state, active, &jpeg).await,
    }
}

/// Starts auto-tagging a new post in the background when it is wanted: by
/// the uploader, or else by the server's setting, then finding its people
/// when that tool is on. An uploader who turns auto-tagging off gets
/// neither. Failures are logged without content and never affect the
/// upload. The post is among the uploader's analyses from now on, so an
/// app that asks as soon as the upload is done finds it.
pub async fn autotag_later(state: &AppState, post_id: i64, uploader: i64, wanted: Option<bool>) {
    if wanted == Some(false) {
        return;
    }
    let plan = match plan(state, wanted).await {
        Ok(plan) => plan,
        Err(e) => {
            warn!(post_id, "automatic tagging failed: {e}");
            return;
        }
    };
    if plan.tagging.is_none() && !plan.people {
        return;
    }
    let expected: u64 = plan
        .tagger
        .iter()
        .chain(&plan.finder)
        .map(|w| expected_of(state, w))
        .sum();
    state.analyses.queue(post_id, uploader);
    state.analyses.expect(post_id, expected);
    let state = state.clone();
    tokio::spawn(async move { after_upload(&state, post_id, plan).await });
}

/// Who does each step for a new post: the tagger and the people finder,
/// each `None` when it doesn't run or can't answer now.
struct Plan {
    tagging: Option<ToolSetup>,
    tagger: Option<(String, u64, bool)>,
    people: bool,
    finder: Option<(String, u64, bool)>,
}

async fn plan(state: &AppState, wanted: Option<bool>) -> AppResult<Plan> {
    let setup = crate::settings::ai(state).await?;
    let tagging_tool = setup.tool(AiTool::Tagging);
    let tagging = wanted.unwrap_or(setup.autotag) && tagging_tool.mode != AiMode::Off;
    let people_tool = setup.tool(AiTool::People);
    let people = people_tool.mode != AiMode::Off;
    crate::analysis::load(state).await;
    let tagger = if tagging {
        worker_of(state, &tagging_tool, "tag").await
    } else {
        None
    };
    let finder = if people {
        worker_of(state, &people_tool, "people").await
    } else {
        None
    };
    Ok(Plan {
        tagging: tagging.then_some(tagging_tool),
        tagger,
        people,
        finder,
    })
}

/// What does a step of the analysis, as its times are kept (`tag:wd-eva02`),
/// and what it should take before it has been timed here. `None` when the
/// tool can't answer now.
async fn worker_of(state: &AppState, tool: &ToolSetup, step: &str) -> Option<(String, u64, bool)> {
    let route = route(state, tool).await.ok()?;
    let (estimate, local) = match &route {
        Route::Local(active) => (state.local_ai.estimate_ms(active.model), true),
        Route::Api(_) => (crate::analysis::API_MS, false),
    };
    Some((key_of(&route, step), estimate, local))
}

fn key_of(route: &Route, step: &str) -> String {
    match route {
        Route::Local(active) => format!("{step}:{}", active.model.id),
        Route::Api(provider) => format!("{step}:api:{}", provider.model),
    }
}

/// What tagging through `route` is timed as.
pub fn tag_key(route: &Route) -> String {
    key_of(route, "tag")
}

/// What a step should take now: its middle time here, or the estimate.
fn expected_of(state: &AppState, (key, estimate, _): &(String, u64, bool)) -> u64 {
    state.analyses.expected(key).unwrap_or(*estimate)
}

/// What a tag suggestion should take here now, `None` while tagging is off.
pub async fn suggest_ms(state: &AppState) -> Option<u64> {
    let setup = crate::settings::ai(state).await.ok()?;
    let tagger = worker_of(state, &setup.tool(AiTool::Tagging), "tag").await?;
    crate::analysis::load(state).await;
    Some(expected_of(state, &tagger))
}

/// What [`autotag_later`] runs.
async fn after_upload(state: &AppState, post_id: i64, plan: Plan) {
    let _watched = crate::analysis::Watched::new(state, post_id);
    let Plan {
        tagging,
        tagger,
        people,
        finder,
    } = plan;
    let local = tagger.iter().chain(&finder).any(|(_, _, local)| *local);
    let permits = if local { ANALYSIS_SLOTS } else { 1 };
    let Ok(_turn) = ANALYSIS.acquire_many(permits).await else {
        return;
    };
    state.analyses.start(post_id);
    let held = if let Some(tagging_tool) = &tagging {
        let started = Instant::now();
        match autotag(state, post_id, tagging_tool, people).await {
            Ok(held) => {
                if let Some((key, _, _)) = &tagger {
                    crate::analysis::record(state, key, elapsed_ms(started)).await;
                }
                held
            }
            Err(e) => {
                warn!(post_id, "automatic tagging failed: {e}");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    if !people {
        return;
    }
    // After the tags, which count towards the post's limit.
    let started = Instant::now();
    let found = match crate::people_ai::find_for_new_post(state, post_id).await {
        Ok(saved) => {
            if let Some((key, _, _)) = &finder {
                crate::analysis::record(state, key, elapsed_ms(started)).await;
            }
            saved
        }
        Err(e) => {
            warn!(post_id, "finding people failed: {e}");
            false
        }
    };
    // The tagging model's people, without faces, only when the people
    // tool found none.
    if !found && let Err(e) = add_figures(state, post_id, held).await {
        warn!(post_id, "automatic tagging failed: {e}");
    }
}

fn elapsed_ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Tags a new post. With `hold_figures` the model's people aren't saved but
/// returned, for the people tool to go first.
async fn autotag(
    state: &AppState,
    post_id: i64,
    tool: &ToolSetup,
    hold_figures: bool,
) -> AppResult<Vec<Figure>> {
    let route = route(state, tool).await?;
    let mut parsed = suggest(state, &route, post_id).await?;
    let held = if hold_figures {
        std::mem::take(&mut parsed.figures)
    } else {
        Vec::new()
    };
    add_tags(state, post_id, &parsed).await?;
    Ok(held)
}

/// Saves suggested figures on a locked post when it has none yet and they
/// fit under the tag limit with its `tags`.
async fn save_new_figures(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    post_id: i64,
    tags: usize,
    figures: &[Figure],
) -> AppResult<Option<crate::routes::Saved>> {
    if figures.is_empty() {
        return Ok(None);
    }
    let has_figures: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM figures WHERE post_id = $1)")
            .bind(post_id)
            .fetch_one(&mut **tx)
            .await?;
    // An answer too long to fit on the post still gives its tags.
    let figure_tags: usize = figures.iter().map(|f| f.tag_names().len()).sum();
    let fits = tags + figure_tags + figures.len() < starbooru_core::tag::MAX_TAGS_PER_POST;
    if has_figures || !fits {
        return Ok(None);
    }
    // The franchises filled in and the count tags can still take the post
    // over its limit: then the people go, back to this point, and the tags
    // stay.
    let mut point = sqlx::Acquire::begin(&mut *tx).await?;
    match crate::routes::replace_figures(&mut point, post_id, figures.to_vec(), true).await {
        Ok(saved) => {
            point.commit().await?;
            Ok(Some(saved))
        }
        Err(AppError::BadRequest(_)) => {
            point.rollback().await?;
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Saves found people on a post that has none yet, through the normal
/// path: their tags join the post's and the crops follow. Whether they were
/// saved.
pub async fn add_figures(state: &AppState, post_id: i64, figures: Vec<Figure>) -> AppResult<bool> {
    if figures.is_empty() {
        return Ok(false);
    }
    let mut tx = state.db.begin().await?;
    let tags: Option<i32> = sqlx::query_scalar(
        "SELECT cardinality(tag_ids) FROM posts WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(post_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(tags) = tags else {
        return Ok(false); // deleted meanwhile
    };
    let tags = usize::try_from(tags).unwrap_or(0);
    let saved = save_new_figures(&mut tx, post_id, tags, &figures).await?;
    tx.commit().await?;
    let Some(saved) = saved else {
        return Ok(false);
    };
    saved.settle(state).await;
    Ok(true)
}

/// Adds suggested tags to a post through the normal tag path. New tags get
/// the category the model gave, or general. The suggested figures are
/// saved when the post has none yet, and the rating when nobody chose one.
pub async fn add_tags(state: &AppState, post_id: i64, parsed: &ParsedSuggestions) -> AppResult<()> {
    if parsed.tags.is_empty() && parsed.figures.is_empty() && parsed.rating.is_none() {
        return Ok(());
    }
    let mut tx = state.db.begin().await?;
    let current: Option<Vec<String>> = sqlx::query_scalar(
        "SELECT COALESCE((SELECT array_agg(t.name) FROM tags t WHERE t.id = ANY(p.tag_ids)), \
         '{}') FROM posts p WHERE p.id = $1 AND p.deleted_at IS NULL FOR UPDATE",
    )
    .bind(post_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(mut names) = current else {
        return Ok(()); // deleted meanwhile
    };
    for (name, category) in &parsed.tags {
        // New tags only: an existing tag keeps its category.
        if let Some(cat) = category.filter(|c| *c != TagCategory::General) {
            sqlx::query(
                "INSERT INTO tags (name, category) SELECT $1, $2 \
                 WHERE NOT EXISTS (SELECT 1 FROM tag_aliases WHERE alias = $1) \
                 ON CONFLICT (name) DO NOTHING",
            )
            .bind(name)
            .bind(cat.to_db())
            .execute(&mut *tx)
            .await?;
        }
        names.push(name.clone());
    }
    let names = normalize_tags(names.iter().map(String::as_str))?;
    crate::routes::set_post_tags(&mut tx, post_id, &names).await?;
    // Only a rating nobody chose: the uploader's, or one set since, stays.
    if let Some(rating) =
        starbooru_core::rate::ai_rating(parsed.rating, names.iter().map(String::as_str))
    {
        sqlx::query(
            "UPDATE posts SET rating = $2, rating_unchosen = false, updated_at = now() \
             WHERE id = $1 AND rating_unchosen",
        )
        .bind(post_id)
        .bind(rating.to_db())
        .execute(&mut *tx)
        .await?;
    }
    let saved = save_new_figures(&mut tx, post_id, names.len(), &parsed.figures).await?;
    tx.commit().await?;
    if let Some(saved) = saved {
        saved.settle(state).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_answers() {
        let body = br#"{"choices":[{"message":{"role":"assistant","content":"hi"}}]}"#;
        assert_eq!(answer_text(body).as_deref(), Some("hi"));
        let parts =
            br#"{"choices":[{"message":{"content":[{"type":"text","text":"a"},{"text":"b"}]}}]}"#;
        assert_eq!(answer_text(parts).as_deref(), Some("ab"));
        assert_eq!(answer_text(b"{}"), None);
        assert_eq!(answer_text(b"not json"), None);
    }

    #[test]
    fn reads_error_reasons() {
        let openai = br#"{"error":{"message":"Incorrect API key\nprovided","type":"invalid"}}"#;
        assert_eq!(
            error_reason(openai).as_deref(),
            Some("Incorrect API key provided")
        );
        let openrouter = br#"{"error":{"message":"Provider returned error","code":429,
            "metadata":{"raw":"qwen is temporarily rate-limited upstream"}}}"#;
        assert_eq!(
            error_reason(openrouter).as_deref(),
            Some("Provider returned error (qwen is temporarily rate-limited upstream)")
        );
        assert_eq!(
            error_reason(br#"{"error":"busy"}"#).as_deref(),
            Some("busy")
        );
        let long = format!(r#"{{"error":{{"message":"{}"}}}}"#, "x".repeat(500));
        assert_eq!(error_reason(long.as_bytes()).map(|r| r.len()), Some(200));
        assert_eq!(error_reason(b"<html>bad gateway</html>"), None);
        assert_eq!(error_reason(br#"{"error":{"message":"  "}}"#), None);
    }
}
