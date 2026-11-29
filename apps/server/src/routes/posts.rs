use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::body::Bytes;
use axum::extract::multipart::MultipartError;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use sqlx::{FromRow, Postgres, QueryBuilder, Transaction};
use starbooru_core::color::{COLOR_REACHES, EXCLUDE_REACH, cells_near, stored_hex};
use starbooru_core::filter::SizeField;
use starbooru_core::query::{FigureTerm, Order, SearchQuery, SortKey};
use starbooru_core::tag::{MAX_TAGS_PER_POST, normalize_tags};
use starbooru_core::{
    BulkEdit, BulkResult, DEFAULT_PAGE_LIMIT, DEFAULT_RELATED_LIMIT, ImportRequest, MAX_BULK_POSTS,
    MAX_PAGE_LIMIT, MAX_RELATED_LIMIT, MediaKind, Mode, Neighbors, Post, PostPage, PostUpdate,
    Rating, RelatedPosts, ScoreKind, TagCorrection, VoteRequest, average_stars, is_count_tag,
    parse_query, parse_tag_list, required_tags, split_category,
};
use tracing::warn;

use super::blacklist::{Hidden, hidden_for};
use crate::auth::AuthUser;
use crate::error::{AppError, AppResult};
use crate::guests::Viewer;
use crate::scores::{self, Vote};
use crate::state::AppState;
use crate::storage::{Ingested, Storage, Variant};
use crate::uploads::PostFields;
use crate::{settings, similar};

const MAX_PAGE: u32 = 10_000;
const MAX_SOURCE_CHARS: usize = 2048;

#[derive(FromRow)]
pub(super) struct PostRow {
    id: i64,
    sha256: Vec<u8>,
    ext: String,
    mime: String,
    kind: i16,
    file_size: i64,
    width: Option<i32>,
    height: Option<i32>,
    duration_ms: Option<i64>,
    has_thumb: bool,
    has_sample: Option<bool>,
    rating: i16,
    source: Option<String>,
    score: i32,
    star_sum: i32,
    star_count: i32,
    created_at: DateTime<Utc>,
    file_date: Option<DateTime<Utc>>,
    palette: Vec<i32>,
    deleted_at: Option<DateTime<Utc>>,
    tags: Vec<String>,
    my_vote: i16,
    my_stars: i16,
    /// Public instances only: the uploader as `{name, display_name, avatar}`.
    #[sqlx(default)]
    uploader: Option<String>,
    /// Public instances only: `{tag: {score, mine}}`.
    #[sqlx(default)]
    tag_votes: Option<String>,
    #[sqlx(default)]
    voted_off: Vec<String>,
}

/// `SELECT <post columns>` with the caller's vote resolved, for `posts p`.
/// `public` adds the uploader and the votes on the tags, each worked out
/// for the post alone through its own index.
fn post_columns(user_id: i64, public: bool) -> QueryBuilder<Postgres> {
    let mut qb = QueryBuilder::new(
        "SELECT p.id, p.sha256, p.ext, p.mime, p.kind, p.file_size, p.width, p.height, \
         p.duration_ms, p.has_thumb, p.has_sample, p.rating, p.source, p.score, \
         p.star_sum, p.star_count, p.created_at, p.file_date, p.palette, p.deleted_at, \
         COALESCE((SELECT array_agg(t.name ORDER BY t.name) FROM tags t \
                   WHERE t.id = ANY(p.tag_ids)), '{}'::text[]) AS tags, \
         COALESCE((SELECT v.value FROM post_votes v \
                   WHERE v.post_id = p.id AND v.user_id = ",
    );
    qb.push_bind(user_id);
    qb.push(
        "), 0::smallint) AS my_vote, \
         COALESCE((SELECT v.stars FROM post_votes v WHERE v.post_id = p.id AND v.user_id = ",
    );
    qb.push_bind(user_id);
    qb.push("), 0::smallint) AS my_stars");
    if public {
        qb.push(
            ", (SELECT json_build_object('name', u.username, 'display_name', u.display_name, \
                   'avatar', encode(u.avatar_sha, 'hex'))::text \
                FROM users u WHERE u.id = p.uploader_id) AS uploader, \
             (SELECT json_object_agg(t.name, json_build_object('score', s.score, 'mine', s.mine))::text \
              FROM (SELECT tv.tag_id, sum(tv.value)::int AS score, \
                           COALESCE(max(tv.value) FILTER (WHERE tv.user_id = ",
        );
        qb.push_bind(user_id);
        qb.push(
            "), 0) AS mine \
                    FROM tag_votes tv WHERE tv.post_id = p.id AND tv.tag_id = ANY(p.tag_ids) \
                    GROUP BY tv.tag_id) s \
              JOIN tags t ON t.id = s.tag_id) AS tag_votes, \
             ARRAY(SELECT t.name FROM tag_removals r JOIN tags t ON t.id = r.tag_id \
                   WHERE r.post_id = p.id ORDER BY t.name) AS voted_off",
        );
    }
    qb
}

/// `SELECT <post columns> FROM posts p` with the caller's vote resolved.
pub(super) fn select_posts(user_id: i64, public: bool) -> QueryBuilder<Postgres> {
    let mut qb = post_columns(user_id, public);
    qb.push(" FROM posts p");
    qb
}

/// Starts a query for a page of posts in two steps: the caller pushes the
/// rest of `SELECT p.id FROM posts p …` (filters, order, limit, offset),
/// then `end_page` turns those ids into posts in the same order. Only the
/// rows on the page are built, not every row an `OFFSET` skips or a sort
/// looks at, which keeps deep pages and big sorts fast.
pub(super) fn select_page(user_id: i64, public: bool) -> QueryBuilder<Postgres> {
    let mut qb = post_columns(user_id, public);
    qb.push(" FROM unnest(ARRAY(SELECT p.id FROM posts p");
    qb
}

pub(super) fn end_page(qb: &mut QueryBuilder<Postgres>) {
    qb.push(")) WITH ORDINALITY AS page(id, n) JOIN posts p ON p.id = page.id ORDER BY page.n");
}

/// Signed URLs of a post's original and, if it has one, its thumbnail.
pub(super) fn media_urls(
    state: &AppState,
    sha: &str,
    ext: &str,
    has_thumb: bool,
) -> (String, Option<String>) {
    let now = Utc::now().timestamp();
    let file_url = state.signer.url(
        Variant::Original,
        &Storage::file_name(Variant::Original, sha, ext),
        now,
    );
    let thumb_url = has_thumb.then(|| {
        state.signer.url(
            Variant::Thumb,
            &Storage::file_name(Variant::Thumb, sha, ext),
            now,
        )
    });
    (file_url, thumb_url)
}

/// Signed URL of a post's sample, if it has one.
pub(super) fn sample_url(state: &AppState, sha: &str, has_sample: Option<bool>) -> Option<String> {
    (has_sample == Some(true)).then(|| {
        state.signer.url(
            Variant::Sample,
            &Storage::file_name(Variant::Sample, sha, ""),
            Utc::now().timestamp(),
        )
    })
}

/// The uploader as `post_columns` gives it.
#[derive(Deserialize)]
struct UploaderRow {
    name: String,
    display_name: Option<String>,
    /// SHA-256 of the picture, hex.
    avatar: Option<String>,
}

pub(super) fn to_post(state: &AppState, row: PostRow) -> Post {
    let sha = hex::encode(&row.sha256);
    let (file_url, thumb_url) = media_urls(state, &sha, &row.ext, row.has_thumb);
    let sample_url = sample_url(state, &sha, row.has_sample);
    let uploader = row
        .uploader
        .and_then(|json| serde_json::from_str::<UploaderRow>(&json).ok())
        .map(|u| crate::avatars::card(state, u.name, u.display_name, u.avatar.as_deref()));
    let tag_votes = row
        .tag_votes
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    Post {
        id: row.id,
        kind: MediaKind::from_db(row.kind).unwrap_or(MediaKind::Image),
        mime: row.mime,
        file_size: row.file_size,
        width: row.width,
        height: row.height,
        duration_ms: row.duration_ms,
        sha256: sha,
        rating: Rating::from_db(row.rating).unwrap_or_default(),
        score: row.score,
        my_vote: row.my_vote,
        stars: average_stars(i64::from(row.star_sum), i64::from(row.star_count)),
        votes: u32::try_from(row.star_count).unwrap_or(0),
        my_stars: u8::try_from(row.my_stars).unwrap_or(0),
        source: row.source,
        tags: row.tags,
        created_at: row.created_at,
        file_date: row.file_date,
        palette: row.palette.iter().copied().map(stored_hex).collect(),
        deleted: row.deleted_at.is_some(),
        file_url,
        thumb_url,
        sample_url,
        ocr_text: None,
        tag_details: Vec::new(),
        figures: Vec::new(),
        uploader,
        tag_votes,
        voted_off: row.voted_off,
        blacklisted: Vec::new(),
    }
}

/// Whether posts carry what public instances add to them.
pub(super) async fn is_public(state: &AppState) -> AppResult<bool> {
    Ok(settings::mode(state).await? == Mode::Public)
}

async fn load_row(state: &AppState, user_id: i64, id: i64) -> AppResult<PostRow> {
    let mut qb = select_posts(user_id, is_public(state).await?);
    qb.push(" WHERE p.id = ").push_bind(id);
    qb.build_query_as::<PostRow>()
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)
}

pub(super) async fn load(state: &AppState, user_id: i64, id: i64) -> AppResult<Post> {
    Ok(to_post(state, load_row(state, user_id, id).await?))
}

/// Ids of the tags `names` refer to (aliases resolved), and how many distinct
/// tags were asked for.
async fn tag_ids(state: &AppState, names: &[String]) -> AppResult<(Vec<i64>, usize)> {
    let names = super::tags::canonical_names(&state.db, names).await?;
    if names.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let ids = sqlx::query_scalar("SELECT id FROM tags WHERE name = ANY($1)")
        .bind(&names)
        .fetch_all(&state.db)
        .await?;
    Ok((ids, names.len()))
}

/// The tags of a search, resolved. A searched tag also matches the tags
/// below it in the tree, and an excluded one excludes them.
#[derive(Clone, Debug, Default)]
pub(super) struct TagFilter {
    /// The searched tags themselves.
    pub(super) include: Vec<i64>,
    /// Searched tags without children: a post needs all of them.
    all: Vec<i64>,
    /// A searched parent and its tree: a post needs one of each group.
    any: Vec<Vec<i64>>,
    none: Vec<i64>,
    /// `{...}` terms: some figure matches each.
    figures: Vec<FigureFilter>,
    /// `-{...}` terms: no figure matches any.
    no_figures: Vec<FigureFilter>,
    /// `color:` terms: the post has a colour in each list of grid cells.
    colors: Vec<Vec<i16>>,
    /// `-color:` terms: it has none of these.
    no_colors: Vec<i16>,
    /// Ratings the reader's blacklist leaves out, as stored.
    no_ratings: Vec<i16>,
    /// The tags the reader's blacklist leaves out of this search (`none`
    /// has them with the search's own exclusions).
    pub(super) hidden: Vec<i64>,
}

impl TagFilter {
    /// Leaves out what the reader's blacklist hides, as `-tag` terms would,
    /// except what the search names itself: its tags, with the tags under
    /// them, and its ratings. The recycle bin shows everything it holds.
    pub(super) fn hide(&mut self, query: &SearchQuery, hidden: &Hidden) {
        if query.deleted || hidden.is_empty() {
            return;
        }
        let asked: HashSet<i64> = self
            .all
            .iter()
            .chain(self.any.iter().flatten())
            .copied()
            .collect();
        self.leave_out(
            hidden.tags_except(&asked),
            hidden.ratings_except(&query.ratings),
        );
    }

    /// Leaves out everything the blacklist hides, for a search the reader
    /// didn't type: the home page's.
    pub(super) fn hide_all(&mut self, hidden: &Hidden) {
        self.leave_out(
            hidden.tags_except(&HashSet::new()),
            hidden.ratings_except(&[]),
        );
    }

    fn leave_out(&mut self, tags: Vec<i64>, ratings: Vec<i16>) {
        self.none.extend(tags.iter().copied());
        self.none.sort_unstable();
        self.none.dedup();
        self.hidden.extend(tags);
        self.hidden.sort_unstable();
        self.hidden.dedup();
        self.no_ratings.extend(ratings);
    }
}

/// A figure term, resolved: the kind, and for each tag the tag and its tree.
#[derive(Clone, Debug, Default)]
struct FigureFilter {
    kind: Option<i16>,
    groups: Vec<Vec<i64>>,
}

/// Resolves a `{...}` term; `None` when one of its tags doesn't exist.
async fn figure_filter(state: &AppState, term: &FigureTerm) -> AppResult<Option<FigureFilter>> {
    let (ids, wanted) = tag_ids(state, &term.tags).await?;
    if ids.len() < wanted {
        return Ok(None);
    }
    let mut trees = super::tags::descendants(&state.db, &ids).await?;
    Ok(Some(FigureFilter {
        kind: term.kind.map(|k| k.to_db()),
        groups: ids
            .iter()
            .map(|id| trees.remove(id).unwrap_or_else(|| vec![*id]))
            .collect(),
    }))
}

/// Corrects a search's unknown tags to the closest tags in use, unless it says
/// `exact:true`, and says which it changed.
pub(super) async fn correct_typos(
    state: &AppState,
    mut query: SearchQuery,
) -> AppResult<(SearchQuery, Vec<TagCorrection>)> {
    if query.exact {
        return Ok((query, Vec::new()));
    }
    let names: Vec<String> = query
        .include
        .iter()
        .chain(&query.exclude)
        .chain(query.figures.iter().flat_map(|f| &f.tags))
        .chain(query.exclude_figures.iter().flat_map(|f| &f.tags))
        .cloned()
        .collect();
    let corrected = super::tags::corrections(&state.db, &names, true).await?;
    if !corrected.is_empty() {
        let lists = [&mut query.include, &mut query.exclude]
            .into_iter()
            .chain(query.figures.iter_mut().map(|f| &mut f.tags))
            .chain(query.exclude_figures.iter_mut().map(|f| &mut f.tags));
        for name in lists.flatten() {
            if let Some(fix) = corrected.iter().find(|c| c.from == *name) {
                name.clone_from(&fix.to);
            }
        }
    }
    Ok((query, corrected))
}

/// Resolves a search's tags, and leaves out what `hidden` lists; `None`
/// when a searched tag doesn't exist, so nothing can match.
pub(super) async fn tag_filter(
    state: &AppState,
    query: &SearchQuery,
    hidden: &Hidden,
) -> AppResult<Option<TagFilter>> {
    let (include, wanted) = tag_ids(state, &query.include).await?;
    if include.len() < wanted {
        return Ok(None);
    }
    let (exclude, _) = tag_ids(state, &query.exclude).await?;
    let mut trees = super::tags::descendants(&state.db, &include).await?;
    let mut filter = TagFilter::default();
    for id in &include {
        match trees.remove(id) {
            Some(tree) if tree.len() > 1 => filter.any.push(tree),
            _ => filter.all.push(*id),
        }
    }
    filter.include = include;
    let mut none: Vec<i64> = super::tags::descendants(&state.db, &exclude)
        .await?
        .into_values()
        .flatten()
        .chain(exclude)
        .collect();
    none.sort_unstable();
    none.dedup();
    filter.none = none;
    for term in &query.figures {
        match figure_filter(state, term).await? {
            Some(f) => {
                // A figure's tags are on the post too, and those are indexed.
                filter.any.extend(f.groups.iter().cloned());
                filter.figures.push(f);
            }
            None => return Ok(None),
        }
    }
    for term in &query.exclude_figures {
        // a term with an unknown tag matches no one, so excludes nothing
        filter.no_figures.extend(figure_filter(state, term).await?);
    }
    // Before the colours, so their reach is found among what is shown.
    filter.hide(query, hidden);
    resolve_colors(state, query, &mut filter).await?;
    Ok(Some(filter))
}

/// Sets how far a search's `color:` terms reach: the narrowest reach that
/// finds a post with the rest of the search, so it gets the nearest colours
/// stored.
async fn resolve_colors(
    state: &AppState,
    query: &SearchQuery,
    filter: &mut TagFilter,
) -> AppResult<()> {
    let mut none: Vec<i16> = query
        .exclude_colors
        .iter()
        .flat_map(|c| cells_near(c.rgb, EXCLUDE_REACH))
        .collect();
    none.sort_unstable();
    none.dedup();
    filter.no_colors = none;
    if query.colors.is_empty() {
        return Ok(());
    }
    for reach in COLOR_REACHES {
        filter.colors = query
            .colors
            .iter()
            .map(|c| cells_near(c.rgb, reach))
            .collect();
        let mut qb = QueryBuilder::new("SELECT EXISTS (SELECT 1 FROM posts p");
        push_filters(&mut qb, query, filter);
        qb.push(")");
        if qb.build_query_scalar::<bool>().fetch_one(&state.db).await? {
            break;
        }
    }
    Ok(())
}

/// `order:score` under stars: `starbooru_core::fair_rating`, as the index of
/// migration 0035 has it.
const STARS_RANK: &str = "((p.star_sum + 15)::float8 / (p.star_count + 5))";

/// Sort expression for a key; the id is always the tie-breaker. These match
/// the partial indexes in migrations 0002, 0024 and 0035.
fn sort_column(key: SortKey, kind: ScoreKind) -> Option<&'static str> {
    match key {
        SortKey::Id | SortKey::Random => None,
        SortKey::Score => Some(match kind {
            ScoreKind::Likes => "p.score",
            ScoreKind::Stars => STARS_RANK,
        }),
        SortKey::Size => Some("p.file_size"),
        SortKey::Pixels => Some("(p.width::bigint * p.height)"),
        SortKey::LongSide => Some("GREATEST(p.width, p.height)"),
        SortKey::TagCount => Some("cardinality(p.tag_ids)"),
        SortKey::Updated => Some("p.updated_at"),
    }
}

/// What a search sorts by before the id, as SQL. A seeded shuffle needs its
/// seed bound, so it isn't a plain string.
#[derive(Clone, Copy)]
enum SortExpr {
    Sql(&'static str),
    /// `order:random` with a seed: the same shuffle for the same seed, so
    /// pages don't overlap and the viewer can step through it.
    Shuffle(i64),
}

impl SortExpr {
    fn push(self, qb: &mut QueryBuilder<Postgres>) {
        match self {
            Self::Sql(sql) => {
                qb.push(sql);
            }
            Self::Shuffle(seed) => {
                qb.push("hashint8extended(p.id, ").push_bind(seed).push(")");
            }
        }
    }
}

/// The sort expression for a search, if it sorts by more than the id.
/// `order:random` without a seed has none: it is sorted by `random()`.
fn sort_expr(key: SortKey, seed: Option<i64>, kind: ScoreKind) -> Option<SortExpr> {
    match key {
        SortKey::Random => seed.map(SortExpr::Shuffle),
        _ => sort_column(key, kind).map(SortExpr::Sql),
    }
}

/// ` ORDER BY …` for a search: its sort, then the id. `order:random`
/// without a seed sorts by `random()`.
pub(super) fn push_order(
    qb: &mut QueryBuilder<Postgres>,
    order: Order,
    seed: Option<i64>,
    kind: ScoreKind,
) {
    if order.key == SortKey::Random && seed.is_none() {
        qb.push(" ORDER BY random()");
        return;
    }
    let dir = if order.descending { " DESC" } else { " ASC" };
    qb.push(" ORDER BY ");
    if let Some(column) = sort_expr(order.key, seed, kind) {
        column.push(qb);
        qb.push(dir);
        if matches!(order.key, SortKey::Pixels | SortKey::LongSide) {
            qb.push(" NULLS LAST");
        }
        qb.push(", ");
    }
    qb.push("p.id").push(dir);
}

/// A size term's column, in the term's unit. These match the indexes of
/// migrations 0002 and 0024.
fn size_column(field: SizeField) -> &'static str {
    match field {
        SizeField::Width => "p.width",
        SizeField::Height => "p.height",
        SizeField::Pixels => "(p.width::bigint * p.height)",
        SizeField::Ratio => "(p.width::bigint * 1000 / NULLIF(p.height, 0))",
    }
}

/// ` WHERE ...` for a parsed search, given its resolved tags.
pub(super) fn push_filters(qb: &mut QueryBuilder<Postgres>, query: &SearchQuery, tags: &TagFilter) {
    qb.push(if query.deleted {
        " WHERE p.deleted_at IS NOT NULL"
    } else {
        " WHERE p.deleted_at IS NULL"
    });
    if !tags.all.is_empty() {
        qb.push(" AND p.tag_ids @> ").push_bind(tags.all.clone());
    }
    for group in &tags.any {
        qb.push(" AND p.tag_ids && ").push_bind(group.clone());
    }
    if !tags.none.is_empty() {
        qb.push(" AND NOT (p.tag_ids && ")
            .push_bind(tags.none.clone())
            .push(")");
    }
    for (figures, negated) in [(&tags.figures, false), (&tags.no_figures, true)] {
        for figure in figures {
            qb.push(if negated { " AND NOT" } else { " AND" });
            qb.push(" EXISTS (SELECT 1 FROM figures f WHERE f.post_id = p.id");
            if let Some(kind) = figure.kind {
                qb.push(" AND f.kind = ").push_bind(kind);
            }
            for group in &figure.groups {
                qb.push(
                    " AND EXISTS (SELECT 1 FROM figure_tags ft \
                     WHERE ft.figure_id = f.id AND ft.tag_id = ANY(",
                )
                .push_bind(group.clone())
                .push("))");
            }
            qb.push(")");
        }
    }
    if !query.ratings.is_empty() {
        let r: Vec<i16> = query.ratings.iter().map(|r| r.to_db()).collect();
        qb.push(" AND p.rating = ANY(").push_bind(r).push(")");
    }
    if !query.exclude_ratings.is_empty() {
        let r: Vec<i16> = query.exclude_ratings.iter().map(|r| r.to_db()).collect();
        qb.push(" AND NOT (p.rating = ANY(").push_bind(r).push("))");
    }
    if !tags.no_ratings.is_empty() {
        qb.push(" AND NOT (p.rating = ANY(")
            .push_bind(tags.no_ratings.clone())
            .push("))");
    }
    if let Some(kind) = query.kind {
        qb.push(" AND p.kind = ").push_bind(kind.to_db());
    }
    // Matches the GIN index of migration 0017.
    for text in &query.text {
        qb.push(
            " AND to_tsvector('simple', coalesce(p.ocr_text, '')) @@ plainto_tsquery('simple', ",
        )
        .push_bind(text.clone())
        .push(")");
    }
    for text in &query.exclude_text {
        qb.push(
            " AND NOT (to_tsvector('simple', coalesce(p.ocr_text, '')) @@ plainto_tsquery('simple', ",
        )
        .push_bind(text.clone())
        .push("))");
    }
    let now = Utc::now();
    for (dates, negated) in [(&query.dates, false), (&query.exclude_dates, true)] {
        for date in dates {
            let (from, to) = date.bounds(now);
            qb.push(if negated {
                " AND NOT (TRUE"
            } else {
                " AND (TRUE"
            });
            if let Some(from) = from {
                qb.push(" AND COALESCE(p.file_date, p.created_at) >= ")
                    .push_bind(from);
            }
            if let Some(to) = to {
                qb.push(" AND COALESCE(p.file_date, p.created_at) < ")
                    .push_bind(to);
            }
            qb.push(")");
        }
    }
    for (sizes, negated) in [(&query.sizes, false), (&query.exclude_sizes, true)] {
        for size in sizes {
            let column = size_column(size.field);
            qb.push(" AND (TRUE");
            if let Some(min) = size.min {
                qb.push(" AND ").push(column).push(" >= ").push_bind(min);
            }
            if let Some(max) = size.max {
                qb.push(" AND ").push(column).push(" <= ").push_bind(max);
            }
            // A post of unknown size isn't known to be in the range.
            qb.push(if negated { ") IS NOT TRUE" } else { ")" });
        }
    }
    // Matches the GIN index of migration 0025.
    for cells in &tags.colors {
        qb.push(" AND p.colors && ").push_bind(cells.clone());
    }
    if !tags.no_colors.is_empty() {
        qb.push(" AND NOT (p.colors && ")
            .push_bind(tags.no_colors.clone())
            .push(")");
    }
}

#[derive(Deserialize)]
pub struct SearchParams {
    #[serde(default)]
    q: String,
    page: Option<u32>,
    limit: Option<u32>,
    /// Shuffles `order:random` the same way every time this is given.
    seed: Option<i64>,
    /// A guest's own blacklist.
    exclude: Option<String>,
}

/// The reader's blacklist for a search, unless it browses the recycle bin,
/// which shows everything.
async fn hidden_from(
    state: &AppState,
    viewer: &Viewer,
    query: &SearchQuery,
    exclude: Option<&str>,
) -> AppResult<Hidden> {
    if query.deleted {
        Ok(Hidden::default())
    } else {
        hidden_for(state, viewer, exclude).await
    }
}

/// `GET /posts?q=&page=&limit=&seed=&exclude=`. Query language:
/// `starbooru_core::query`.
pub async fn search(
    State(state): State<AppState>,
    viewer: Viewer,
    Query(params): Query<SearchParams>,
) -> AppResult<Json<PostPage>> {
    let page = params.page.unwrap_or(1).clamp(1, MAX_PAGE);
    let limit = params
        .limit
        .unwrap_or(DEFAULT_PAGE_LIMIT)
        .clamp(1, MAX_PAGE_LIMIT);
    let query = parse_query(&params.q)?;
    if query.deleted {
        viewer.require_account()?;
    }
    let hidden = hidden_from(&state, &viewer, &query, params.exclude.as_deref()).await?;
    let (mode, kind) = settings::scoring(&state.db).await?;
    let (query, corrected) = correct_typos(&state, query).await?;

    let Some(tags) = tag_filter(&state, &query, &hidden).await? else {
        // a required tag does not exist
        return Ok(Json(PostPage {
            posts: Vec::new(),
            page,
            limit,
            has_more: false,
            corrected,
        }));
    };

    let mut qb = select_page(viewer.id(), mode == Mode::Public);
    push_filters(&mut qb, &query, &tags);
    push_order(&mut qb, query.order, params.seed, kind);
    let offset = i64::from(page - 1) * i64::from(limit);
    qb.push(" LIMIT ")
        .push_bind(i64::from(limit) + 1)
        .push(" OFFSET ")
        .push_bind(offset);
    end_page(&mut qb);

    let mut rows = qb.build_query_as::<PostRow>().fetch_all(&state.db).await?;
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    Ok(Json(PostPage {
        posts: rows.into_iter().map(|r| to_post(&state, r)).collect(),
        page,
        limit,
        has_more,
        corrected,
    }))
}

#[derive(Deserialize)]
pub struct NeighborParams {
    #[serde(default)]
    q: String,
    /// The seed the search was shuffled with, for `order:random`.
    seed: Option<i64>,
    /// A guest's own blacklist.
    exclude: Option<String>,
}

/// The sort expression used to step from one post to the next. Unlike
/// `sort_expr` it is never NULL, so row comparisons work: posts without
/// dimensions sort last either way, as in `search`.
fn step_column(
    key: SortKey,
    descending: bool,
    seed: Option<i64>,
    kind: ScoreKind,
) -> Option<SortExpr> {
    let sql = match (key, descending) {
        (SortKey::Pixels, true) => "COALESCE(p.width::bigint * p.height, -1)",
        (SortKey::Pixels, false) => "COALESCE(p.width::bigint * p.height, 9223372036854775807)",
        (SortKey::LongSide, true) => "COALESCE(GREATEST(p.width, p.height), -1)",
        (SortKey::LongSide, false) => "COALESCE(GREATEST(p.width, p.height), 2147483647)",
        _ => return sort_expr(key, seed, kind),
    };
    Some(SortExpr::Sql(sql))
}

/// `GET /posts/{id}/neighbors?q=&seed=`: the posts just before and after
/// `id` in the results of search `q`, for previous/next in the viewer.
/// `order:random` has neighbours only with the seed its search was given.
pub async fn neighbors(
    State(state): State<AppState>,
    viewer: Viewer,
    Path(id): Path<i64>,
    Query(params): Query<NeighborParams>,
) -> AppResult<Json<Neighbors>> {
    let query = parse_query(&params.q)?;
    if query.deleted {
        viewer.require_account()?;
    }
    let none = Neighbors {
        prev: None,
        next: None,
    };
    if query.order.key == SortKey::Random && params.seed.is_none() {
        return Ok(Json(none));
    }
    let hidden = hidden_from(&state, &viewer, &query, params.exclude.as_deref()).await?;
    let kind = settings::score_kind(&state).await?;
    let (query, _) = correct_typos(&state, query).await?;
    let Some(tags) = tag_filter(&state, &query, &hidden).await? else {
        return Ok(Json(none));
    };
    let column = step_column(query.order.key, query.order.descending, params.seed, kind);

    let step = |forward: bool| {
        // Forward follows the gallery order; backward reverses it.
        let ascending = forward != query.order.descending;
        let (op, dir) = if ascending {
            (" > ", " ASC")
        } else {
            (" < ", " DESC")
        };
        let mut qb = QueryBuilder::<Postgres>::new("SELECT p.id FROM posts p");
        push_filters(&mut qb, &query, &tags);
        qb.push(" AND p.id <> ").push_bind(id).push(" AND ");
        match column {
            Some(c) => {
                qb.push("(");
                c.push(&mut qb);
                qb.push(", p.id)").push(op).push("(SELECT ");
                c.push(&mut qb);
                qb.push(", p.id FROM posts p WHERE p.id = ")
                    .push_bind(id)
                    .push(") ORDER BY ");
                c.push(&mut qb);
                qb.push(dir).push(", p.id").push(dir);
            }
            None => {
                qb.push("p.id")
                    .push(op)
                    .push_bind(id)
                    .push(" ORDER BY p.id")
                    .push(dir);
            }
        }
        qb.push(" LIMIT 1");
        qb
    };
    let mut next = step(true);
    let mut prev = step(false);
    Ok(Json(Neighbors {
        prev: prev.build_query_scalar().fetch_optional(&state.db).await?,
        next: next.build_query_scalar().fetch_optional(&state.db).await?,
    }))
}

#[derive(Deserialize)]
pub struct RelatedParams {
    limit: Option<u32>,
    /// A guest's own blacklist.
    exclude: Option<String>,
}

/// Leaves out posts with any of `tags` or `ratings`, for a query on `p`.
fn push_hidden(qb: &mut QueryBuilder<Postgres>, tags: &[i64], ratings: &[i16]) {
    if !tags.is_empty() {
        qb.push(" AND NOT (p.tag_ids && ")
            .push_bind(tags.to_vec())
            .push(")");
    }
    if !ratings.is_empty() {
        qb.push(" AND NOT (p.rating = ANY(")
            .push_bind(ratings.to_vec())
            .push("))");
    }
}

/// Related posts are found through the post's rarest tags: this many, each
/// giving up to `RELATED_PER_TAG` of its newest posts.
const RELATED_SEED_TAGS: usize = 8;
const RELATED_PER_TAG: i64 = 200;
/// Look-alikes found per probed hash chunk value, at most.
const RELATED_PER_CHUNK: i64 = 25;
/// Hamming distance below which a hash adds to the score, and the worth of
/// each bit under it: an identical hash adds 9, about what a tag on one
/// post in 10,000 is worth.
const RELATED_LOOK_BITS: i64 = 12;
const RELATED_LOOK_WEIGHT: f64 = 0.75;
/// The planner's row estimate stands in for an exact count from this size.
const ESTIMATE_FROM: f32 = 10_000.0;

/// How much sharing a tag on `count` of `total` posts says: its inverse
/// document frequency. A tag on three posts says a lot, one on half the
/// collection almost nothing, one on every post nothing.
fn tag_weight(total: f64, count: i32) -> f64 {
    ((total + 1.0) / (f64::from(count.max(0)) + 1.0))
        .ln()
        .max(0.0)
}

/// `GET /posts/{id}/related?limit=`: live posts like `id`, most alike
/// first. Shared tags count by rarity and close hashes count too, so
/// look-alikes show up even without tags.
///
/// Only cheap lookups find candidates: the newest posts of each of the
/// rarest tags (the GIN index), and posts whose hash has a 16-bit chunk
/// within one bit of the post's (the chunk indexes of migration 0015, which
/// catch every hash within 7 bits). The queries are one-shot, so each is
/// planned for its actual tags: a rare tag through the GIN index, a common
/// one by walking the newest posts.
pub async fn related(
    State(state): State<AppState>,
    viewer: Viewer,
    Path(id): Path<i64>,
    Query(params): Query<RelatedParams>,
) -> AppResult<Json<RelatedPosts>> {
    let limit = params
        .limit
        .unwrap_or(DEFAULT_RELATED_LIMIT)
        .clamp(1, MAX_RELATED_LIMIT);
    let (tags, hash, binned): (Vec<i64>, Option<i64>, bool) =
        sqlx::query_as("SELECT tag_ids, phash, deleted_at IS NOT NULL FROM posts WHERE id = $1")
            .bind(id)
            .fetch_optional(&state.db)
            .await?
            .ok_or(AppError::NotFound)?;
    if binned && viewer.is_guest() {
        return Err(AppError::NotFound);
    }

    // Tags no other post has can't relate it to anything.
    let mut counts: Vec<(i64, i32)> =
        sqlx::query_as("SELECT id, post_count FROM tags WHERE id = ANY($1) AND post_count > 1")
            .bind(&tags)
            .fetch_all(&state.db)
            .await?;
    let total = if counts.is_empty() {
        0.0
    } else {
        live_posts(&state).await?
    };
    counts.sort_by_key(|&(id, count)| (count, id));
    let weighted: Vec<(i64, f64)> = counts
        .iter()
        .map(|&(id, count)| (id, tag_weight(total, count)))
        .filter(|&(_, w)| w > 0.0)
        .collect();
    let reach = hash
        .map(|h| similar::chunk_reach(u64::from_be_bytes(h.to_be_bytes()), 1))
        .unwrap_or_default();
    if weighted.is_empty() && reach.is_empty() {
        return Ok(Json(RelatedPosts::default()));
    }
    // Left out as candidates, so the list stays full.
    let hidden = hidden_for(&state, &viewer, params.exclude.as_deref()).await?;
    let hidden_tags = hidden.tags_except(&HashSet::new());
    let hidden_ratings = hidden.ratings_except(&[]);

    let (ids, weights): (Vec<i64>, Vec<f64>) = weighted.iter().copied().unzip();
    let mut qb = QueryBuilder::<Postgres>::new("WITH w(id, w) AS (SELECT * FROM unnest(");
    qb.push_bind(ids)
        .push("::bigint[], ")
        .push_bind(weights)
        .push("::float8[])), cand AS (SELECT NULL::bigint AS id");
    for &(tag, _) in weighted.iter().take(RELATED_SEED_TAGS) {
        qb.push(
            " UNION (SELECT p.id FROM posts p WHERE p.deleted_at IS NULL AND p.tag_ids @> ARRAY[",
        )
        .push_bind(tag)
        .push("]::bigint[]");
        push_hidden(&mut qb, &hidden_tags, &hidden_ratings);
        qb.push(" ORDER BY p.id DESC LIMIT ")
            .push_bind(RELATED_PER_TAG)
            .push(")");
    }
    for (chunk, values) in reach.into_iter().enumerate() {
        let column = match chunk {
            0 => "(p.phash & 65535)",
            1 => "((p.phash >> 16) & 65535)",
            2 => "((p.phash >> 32) & 65535)",
            _ => "((p.phash >> 48) & 65535)",
        };
        qb.push(" UNION (SELECT l.id FROM unnest(")
            .push_bind(values)
            .push("::bigint[]) v CROSS JOIN LATERAL (SELECT p.id FROM posts p WHERE p.deleted_at IS NULL AND ")
            .push(column)
            .push(" = v");
        push_hidden(&mut qb, &hidden_tags, &hidden_ratings);
        qb.push(" LIMIT ").push_bind(RELATED_PER_CHUNK).push(") l)");
    }
    qb.push(
        ") SELECT p.id FROM cand JOIN posts p ON p.id = cand.id \
         CROSS JOIN LATERAL (SELECT \
             COALESCE((SELECT sum(w.w) FROM w WHERE w.id = ANY(p.tag_ids)), 0) \
             + COALESCE(GREATEST(",
    )
    .push_bind(RELATED_LOOK_BITS)
    .push(" - bit_count((p.phash # ")
    .push_bind(hash)
    .push("::bigint)::bit(64)), 0) * ")
    .push_bind(RELATED_LOOK_WEIGHT)
    .push(", 0) AS score) s WHERE p.id <> ")
    .push_bind(id)
    .push(" AND s.score > 0 ORDER BY s.score DESC, p.id DESC LIMIT ")
    .push_bind(i64::from(limit));
    let ranked: Vec<i64> = qb
        .build_query_scalar()
        .persistent(false)
        .fetch_all(&state.db)
        .await?;

    let mut qb = select_posts(viewer.id(), is_public(&state).await?);
    qb.push(" WHERE p.id = ANY(").push_bind(&ranked).push(")");
    let mut rows: HashMap<i64, PostRow> = qb
        .build_query_as::<PostRow>()
        .fetch_all(&state.db)
        .await?
        .into_iter()
        .map(|r| (r.id, r))
        .collect();
    let posts = ranked
        .iter()
        .filter_map(|id| rows.remove(id))
        .map(|r| to_post(&state, r))
        .collect();
    Ok(Json(RelatedPosts { posts }))
}

/// About how many live posts there are: exact for a small collection, the
/// planner's estimate (`reltuples`, -1 before the first `ANALYZE`) for a
/// big one, where counting would read the whole table.
async fn live_posts(state: &AppState) -> AppResult<f64> {
    let (estimate,): (f32,) =
        sqlx::query_as("SELECT reltuples FROM pg_class WHERE oid = 'posts'::regclass")
            .fetch_one(&state.db)
            .await?;
    if estimate >= ESTIMATE_FROM {
        return Ok(f64::from(estimate));
    }
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM posts WHERE deleted_at IS NULL")
        .fetch_one(&state.db)
        .await?;
    // Exact: below `ESTIMATE_FROM` posts, or barely past it before an `ANALYZE`.
    Ok(f64::from(i32::try_from(count).unwrap_or(i32::MAX)))
}

#[derive(Deserialize)]
pub struct ExcludeParams {
    /// A guest's own blacklist.
    exclude: Option<String>,
}

/// `GET /posts/{id}`. A post the reader's blacklist matches still opens,
/// saying which entries it matches.
pub async fn get_one(
    State(state): State<AppState>,
    viewer: Viewer,
    Path(id): Path<i64>,
    Query(params): Query<ExcludeParams>,
) -> AppResult<Json<Post>> {
    let mut post = load_full(&state, viewer.id(), id).await?;
    // Guests don't see the recycle bin.
    if post.deleted && viewer.is_guest() {
        return Err(AppError::NotFound);
    }
    let hidden = hidden_for(&state, &viewer, params.exclude.as_deref()).await?;
    if !hidden.is_empty() {
        let tags: Vec<i64> = sqlx::query_scalar("SELECT tag_ids FROM posts WHERE id = $1")
            .bind(id)
            .fetch_one(&state.db)
            .await?;
        post.blacklisted = hidden.matched(&tags, post.rating);
    }
    Ok(Json(post))
}

/// The single-post response: the post with its OCR text and tag details.
pub(super) async fn load_full(state: &AppState, user_id: i64, id: i64) -> AppResult<Post> {
    let mut post = load(state, user_id, id).await?;
    post.ocr_text = ocr_text(state, id).await?;
    post.tag_details = super::tags::post_tags(&state.db, id).await?;
    post.figures = super::figures::for_answer(state, id).await?;
    Ok(post)
}

/// The text OCR found in a post's image, if any.
async fn ocr_text(state: &AppState, id: i64) -> AppResult<Option<String>> {
    let text: Option<Option<String>> =
        sqlx::query_scalar("SELECT ocr_text FROM posts WHERE id = $1")
            .bind(id)
            .fetch_optional(&state.db)
            .await?;
    Ok(text.flatten())
}

/// `POST /posts/{id}/ocr`: scans the post again and returns it.
pub async fn rescan_ocr(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<Post>> {
    load(&state, user.id, id).await?; // 404 before 400
    if state.ocr.is_none() {
        return Err(AppError::BadRequest(
            "text in images (OCR) is off on this server".into(),
        ));
    }
    crate::ocr::scan_post(&state, id).await;
    Ok(Json(load_full(&state, user.id, id).await?))
}

/// `true` or `false`, as a form field.
fn parse_flag(text: &str) -> Option<bool> {
    match text.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn multipart_error(e: MultipartError) -> AppError {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        AppError::PayloadTooLarge
    } else {
        AppError::BadRequest(e.body_text())
    }
}

/// `POST /posts` (multipart): `file`, optional `tags`, `rating`, `source`,
/// `autotag`.
pub async fn upload(
    State(state): State<AppState>,
    user: AuthUser,
    mut form: Multipart,
) -> AppResult<Json<Post>> {
    let mut file = None;
    let mut tags = Vec::new();
    let mut rating = None;
    let mut source = None;
    let mut autotag = None;
    while let Some(field) = form.next_field().await.map_err(multipart_error)? {
        match field.name().unwrap_or_default() {
            "file" => file = Some(field.bytes().await.map_err(multipart_error)?),
            "tags" => tags = parse_tag_list(&field.text().await.map_err(multipart_error)?)?,
            "rating" => {
                let text = field.text().await.map_err(multipart_error)?;
                rating = Some(
                    Rating::parse(text.trim())
                        .ok_or_else(|| AppError::BadRequest(format!("unknown rating `{text}`")))?,
                );
            }
            "source" => source = clean_source(field.text().await.map_err(multipart_error)?)?,
            "autotag" => {
                let text = field.text().await.map_err(multipart_error)?;
                autotag = Some(parse_flag(&text).ok_or_else(|| {
                    AppError::BadRequest(format!("`autotag` is true or false, not `{text}`"))
                })?);
            }
            _ => {} // ignore unknown fields for forward compatibility
        }
    }
    let bytes = file.ok_or_else(|| AppError::BadRequest("missing `file` field".into()))?;
    let fields = PostFields {
        tags,
        rating,
        source,
        autotag,
    };
    create_post(&state, user.id, bytes, &fields).await.map(Json)
}

/// `POST /posts/import`: downloads a URL and adds it like an upload.
pub async fn import(
    State(state): State<AppState>,
    user: AuthUser,
    Json(req): Json<ImportRequest>,
) -> AppResult<Json<Post>> {
    import_one(&state, user.id, req, None).await.map(Json)
}

/// Downloads `req.url` and adds it for `user_id`; also runs background
/// imports, whose progress is kept under their `job` number.
pub(super) async fn import_one(
    state: &AppState,
    user_id: i64,
    req: ImportRequest,
    job: Option<i64>,
) -> AppResult<Post> {
    let fetcher = state
        .fetcher
        .as_ref()
        .ok_or_else(|| AppError::BadRequest("URL import is turned off on this server".into()))?;
    // Checked before anything is downloaded.
    normalize_tags(req.tags.iter().map(String::as_str))?;
    let watch = |done: u64, total: Option<u64>| {
        if let Some(job) = job {
            state.transfers.seen(job, done, total, Utc::now());
        }
    };
    let limit = state.config.max_upload_bytes;
    let accounts = crate::remote::accounts::load(state, user_id).await?;
    let (fetched, req) =
        crate::remote::lookup::fetch(fetcher, &state.pace, &accounts, req, limit, &watch).await?;
    let tags = normalize_tags(req.tags.iter().map(String::as_str))?;
    let source = clean_source(req.source.unwrap_or(req.url))?;
    let fields = PostFields {
        tags,
        rating: req.rating,
        source,
        autotag: req.autotag,
    };
    create_post(state, user_id, Bytes::from(fetched), &fields).await
}

/// Stores `bytes` and inserts the post, refusing exact duplicates.
pub(super) async fn create_post(
    state: &AppState,
    user_id: i64,
    bytes: Bytes,
    fields: &PostFields,
) -> AppResult<Post> {
    match store_post(state, user_id, bytes, fields).await? {
        Stored::Added(id) => load(state, user_id, id).await,
        Stored::Exists(id) => Err(duplicate_of(state, id).await?),
    }
}

/// What became of a file being stored.
pub(super) enum Stored {
    Added(i64),
    /// The same file is already this post (which may be in the recycle bin).
    Exists(i64),
}

/// Stores `bytes` and inserts the post, unless the same file is already here.
pub(super) async fn store_post(
    state: &AppState,
    user_id: i64,
    bytes: Bytes,
    fields: &PostFields,
) -> AppResult<Stored> {
    let file_size = i64::try_from(bytes.len()).map_err(AppError::internal)?;
    // Early, so a file over the limit isn't processed; checked again below.
    check_quota(&state.db, user_id, file_size).await?;

    let worker = state.clone();
    let info = tokio::task::spawn_blocking(move || worker.storage.ingest(&bytes)).await??;
    record_post(state, user_id, &info, file_size, fields).await
}

/// Inserts the post for a stored file, unless the same file is already here.
pub(super) async fn record_post(
    state: &AppState,
    user_id: i64,
    info: &Ingested,
    file_size: i64,
    fields: &PostFields,
) -> AppResult<Stored> {
    let existing: Option<i64> = sqlx::query_scalar("SELECT id FROM posts WHERE sha256 = $1")
        .bind(info.sha256.as_slice())
        .fetch_optional(&state.db)
        .await?;
    if let Some(id) = existing {
        return Ok(Stored::Exists(id));
    }

    let PostFields {
        tags,
        rating,
        source,
        autotag,
    } = fields;
    match insert_post(
        state,
        user_id,
        info,
        file_size,
        *rating,
        source.clone(),
        tags,
    )
    .await
    {
        Ok(id) => {
            crate::ai::autotag_later(state, id, user_id, *autotag).await;
            crate::ocr::spawn_scan(state, id);
            Ok(Stored::Added(id))
        }
        Err(e) => {
            discard_orphan(state, info).await;
            // Someone else's upload of the same file got in first.
            if matches!(
                e,
                AppError::Conflict {
                    code: "duplicate",
                    ..
                }
            ) {
                let winner: Option<i64> =
                    sqlx::query_scalar("SELECT id FROM posts WHERE sha256 = $1")
                        .bind(info.sha256.as_slice())
                        .fetch_optional(&state.db)
                        .await?;
                if let Some(id) = winner {
                    return Ok(Stored::Exists(id));
                }
            }
            Err(e)
        }
    }
}

/// Adds `tags` to a post, and a source if it has none. A post in the recycle bin
/// stays as it is: it was thrown away on purpose.
pub(super) async fn merge_into(
    state: &AppState,
    post_id: i64,
    source: Option<&str>,
    tags: &[String],
) -> AppResult<()> {
    let mut tx = state.db.begin().await?;
    let live: Option<bool> =
        sqlx::query_scalar("SELECT deleted_at IS NULL FROM posts WHERE id = $1 FOR UPDATE")
            .bind(post_id)
            .fetch_optional(&mut *tx)
            .await?;
    if live != Some(true) {
        return Ok(());
    }
    let mut names: Vec<String> = sqlx::query_scalar(
        "SELECT t.name FROM tags t JOIN posts p ON t.id = ANY(p.tag_ids) WHERE p.id = $1",
    )
    .bind(post_id)
    .fetch_all(&mut *tx)
    .await?;
    for tag in tags {
        if names.len() >= MAX_TAGS_PER_POST {
            break;
        }
        if !names.contains(tag) {
            names.push(tag.clone());
        }
    }
    set_tags(&mut tx, post_id, &names).await?;
    if let Some(source) = source {
        sqlx::query(
            "UPDATE posts SET source = $2 WHERE id = $1 AND (source IS NULL OR source = '')",
        )
        .bind(post_id)
        .bind(source)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Carries over a post's opinion from another site, unless the account has
/// already voted here or the post is in the recycle bin.
pub(super) async fn import_vote(
    state: &AppState,
    post_id: i64,
    user_id: i64,
    value: i16,
) -> AppResult<()> {
    let mut tx = state.db.begin().await?;
    crate::modes::lock_shared(&mut tx).await?;
    let live: Option<i64> =
        sqlx::query_scalar("SELECT id FROM posts WHERE id = $1 AND deleted_at IS NULL FOR UPDATE")
            .bind(post_id)
            .fetch_optional(&mut *tx)
            .await?;
    if live.is_none() {
        return Ok(());
    }
    let (_, kind) = settings::scoring(&mut *tx).await?;
    let old = current_vote(&mut tx, post_id, user_id).await?;
    if old.is_none() {
        apply_vote(&mut tx, post_id, user_id, old, Vote::imported(kind, value)).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn current_vote(
    tx: &mut Transaction<'_, Postgres>,
    post_id: i64,
    user_id: i64,
) -> AppResult<Option<Vote>> {
    let row: Option<(i16, Option<i16>)> =
        sqlx::query_as("SELECT value, stars FROM post_votes WHERE post_id = $1 AND user_id = $2")
            .bind(post_id)
            .bind(user_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(row.map(|(like, stars)| Vote { like, stars }))
}

/// Changes an account's vote from `old` to `new` (`None` is no vote), and
/// the post's tallies with it.
async fn apply_vote(
    tx: &mut Transaction<'_, Postgres>,
    post_id: i64,
    user_id: i64,
    old: Option<Vote>,
    new: Option<Vote>,
) -> AppResult<()> {
    match new {
        None => {
            sqlx::query("DELETE FROM post_votes WHERE post_id = $1 AND user_id = $2")
                .bind(post_id)
                .bind(user_id)
                .execute(&mut **tx)
                .await?;
        }
        Some(vote) => {
            sqlx::query(
                "INSERT INTO post_votes (post_id, user_id, value, stars) VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (post_id, user_id) DO UPDATE SET value = EXCLUDED.value, \
                 stars = EXCLUDED.stars, \
                 voted_at = CASE WHEN post_votes.value = EXCLUDED.value \
                                  AND post_votes.stars IS NOT DISTINCT FROM EXCLUDED.stars \
                             THEN post_votes.voted_at ELSE now() END",
            )
            .bind(post_id)
            .bind(user_id)
            .bind(vote.like)
            .bind(vote.stars)
            .execute(&mut **tx)
            .await?;
        }
    }
    let (score, star_sum, star_count) = scores::tally_change(old, new);
    sqlx::query(
        "UPDATE posts SET score = score + $2, star_sum = star_sum + $3, \
         star_count = star_count + $4 WHERE id = $1",
    )
    .bind(post_id)
    .bind(score)
    .bind(star_sum)
    .bind(star_count)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Refuses a file that would take the uploader past their storage limit.
/// Locks the account row, so one account's uploads can't race past it.
pub(super) async fn check_quota(
    db: impl sqlx::PgExecutor<'_>,
    user_id: i64,
    adding: i64,
) -> AppResult<()> {
    let (quota, used): (Option<i64>, i64) = sqlx::query_as(
        "SELECT quota_bytes, CASE WHEN quota_bytes IS NULL THEN 0 ELSE \
             (SELECT coalesce(sum(file_size), 0)::bigint FROM posts WHERE uploader_id = $1) END \
         FROM users WHERE id = $1 FOR UPDATE",
    )
    .bind(user_id)
    .fetch_one(db)
    .await?;
    match quota {
        Some(q) if used.saturating_add(adding) > q => Err(AppError::QuotaExceeded),
        _ => Ok(()),
    }
}

/// After a failed insert, deletes the stored files unless a post owns them.
async fn discard_orphan(state: &AppState, info: &Ingested) {
    let owned: Result<bool, _> =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM posts WHERE sha256 = $1)")
            .bind(info.sha256.as_slice())
            .fetch_one(&state.db)
            .await;
    if let Ok(false) = owned
        && let Err(e) = state.storage.remove(&hex::encode(info.sha256), info.ext)
    {
        warn!("cannot remove orphan upload files: {e}");
    }
}

async fn insert_post(
    state: &AppState,
    user_id: i64,
    info: &Ingested,
    file_size: i64,
    rating: Option<Rating>,
    source: Option<String>,
    tags: &[String],
) -> AppResult<i64> {
    let auto_tags = crate::settings::current(state).await?.auto_meta_tags;
    let palette = info.palette.clone().unwrap_or_default();
    let mut tx = state.db.begin().await?;
    check_quota(&mut *tx, user_id, file_size).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO posts (sha256, ext, mime, kind, file_size, width, height, duration_ms, \
         has_thumb, rating, source, uploader_id, phash, pcolor, has_sample, file_date, \
         file_date_scanned, colors, palette, colors_scanned, rating_unchosen) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, true, \
                 $17, $18, $19, $20) \
         RETURNING id",
    )
    .bind(info.sha256.as_slice())
    .bind(info.ext)
    .bind(info.mime)
    .bind(info.kind.to_db())
    .bind(file_size)
    .bind(info.width)
    .bind(info.height)
    .bind(info.duration_ms)
    .bind(info.has_thumb)
    .bind(rating.unwrap_or_default().to_db())
    .bind(source)
    .bind(user_id)
    .bind(info.print.map(|p| p.hash_db()))
    .bind(info.print.map(|p| p.color_db()))
    .bind(info.has_sample)
    .bind(info.file_date)
    .bind(palette.cells)
    .bind(palette.colors)
    .bind(info.palette.is_some())
    .bind(rating.is_none())
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match AppError::from(e) {
        AppError::Conflict { .. } => duplicate(0),
        other => other,
    })?;
    set_tags(&mut tx, id, tags).await?;
    if auto_tags {
        let facts = super::autotag::facts(
            info.kind,
            info.width,
            info.height,
            info.duration_ms,
            info.has_audio,
        );
        super::autotag::tag_post(&mut tx, id, &facts).await?;
    }
    tx.commit().await?;
    Ok(id)
}

/// id, sha256, ext, kind.
type BackfillRow = (i64, Vec<u8>, String, i16);

/// At startup: thumbnails, dimensions and duration for posts that have no
/// thumbnail yet and that ffmpeg can read (uploaded before it was installed,
/// or before this existed). Files ffmpeg can't read are retried next start.
pub async fn backfill_media(state: AppState) {
    if !state.storage.has_tools() {
        return;
    }
    let mut after = 0i64;
    let mut done = 0u64;
    loop {
        let batch: Result<Vec<BackfillRow>, _> = sqlx::query_as(
            "SELECT id, sha256, ext, kind FROM posts \
             WHERE NOT has_thumb AND (kind = $1 OR ext IN ('avif', 'jxl')) AND id > $2 \
             ORDER BY id LIMIT 50",
        )
        .bind(MediaKind::Video.to_db())
        .bind(after)
        .fetch_all(&state.db)
        .await;
        let batch = match batch {
            Ok(b) if !b.is_empty() => b,
            Ok(_) => break,
            Err(e) => {
                warn!("media backfill stopped: {e}");
                return;
            }
        };
        for (id, sha, ext, kind) in batch {
            after = id;
            let kind = MediaKind::from_db(kind).unwrap_or(MediaKind::Image);
            let sha_hex = hex::encode(sha);
            let st = state.clone();
            let derived =
                tokio::task::spawn_blocking(move || st.storage.derive(&sha_hex, &ext, kind)).await;
            let derived = match derived {
                Ok(Ok(d)) => d,
                Ok(Err(e)) => {
                    warn!("media backfill: post {id}: {e}");
                    continue;
                }
                Err(e) => {
                    warn!("media backfill: post {id}: {e}");
                    continue;
                }
            };
            if !derived.has_thumb && derived.width.is_none() && derived.duration_ms.is_none() {
                continue;
            }
            let updated = sqlx::query(
                "UPDATE posts SET has_thumb = has_thumb OR $2, width = COALESCE(width, $3), \
                 height = COALESCE(height, $4), duration_ms = COALESCE(duration_ms, $5), \
                 phash = COALESCE(phash, $6), pcolor = COALESCE(pcolor, $7) WHERE id = $1",
            )
            .bind(id)
            .bind(derived.has_thumb)
            .bind(derived.width)
            .bind(derived.height)
            .bind(derived.duration_ms)
            .bind(derived.print.map(|p| p.hash_db()))
            .bind(derived.print.map(|p| p.color_db()))
            .execute(&state.db)
            .await;
            match updated {
                Ok(_) => done += 1,
                Err(e) => warn!("media backfill: post {id}: {e}"),
            }
        }
    }
    if done > 0 {
        tracing::info!("media backfill: updated {done} posts");
    }
}

/// At startup: the date in the file, for posts not looked at yet (uploaded
/// before this existed). Videos wait for a server with ffprobe. A post that
/// gains a date hasn't been edited, so `updated_at` stays.
pub async fn backfill_file_dates(state: AppState) {
    let mut after = 0i64;
    let mut found = 0u64;
    loop {
        let batch: Result<Vec<BackfillRow>, _> = sqlx::query_as(
            "SELECT id, sha256, ext, kind FROM posts \
             WHERE NOT file_date_scanned AND (kind <> $1 OR $2) AND id > $3 \
             ORDER BY id LIMIT 200",
        )
        .bind(MediaKind::Video.to_db())
        .bind(state.storage.has_tools())
        .bind(after)
        .fetch_all(&state.db)
        .await;
        let batch = match batch {
            Ok(b) if !b.is_empty() => b,
            Ok(_) => break,
            Err(e) => {
                warn!("file date backfill stopped: {e}");
                return;
            }
        };
        for (id, sha, ext, kind) in batch {
            after = id;
            let kind = MediaKind::from_db(kind).unwrap_or(MediaKind::Image);
            let sha_hex = hex::encode(sha);
            let st = state.clone();
            let date =
                tokio::task::spawn_blocking(move || st.storage.file_date(&sha_hex, &ext, kind))
                    .await;
            let date = match date {
                Ok(Ok(d)) => d,
                Ok(Err(e)) => {
                    warn!("file date backfill: post {id}: {e}");
                    continue;
                }
                Err(e) => {
                    warn!("file date backfill: post {id}: {e}");
                    continue;
                }
            };
            let updated = sqlx::query(
                "UPDATE posts SET file_date = $2, file_date_scanned = true WHERE id = $1",
            )
            .bind(id)
            .bind(date)
            .execute(&state.db)
            .await;
            match updated {
                Ok(_) => found += u64::from(date.is_some()),
                Err(e) => warn!("file date backfill: post {id}: {e}"),
            }
        }
    }
    if found > 0 {
        tracing::info!("file date backfill: found {found} dates");
    }
}

/// At startup: samples for big images not looked at yet (uploaded before
/// samples existed, or while they were off).
pub async fn backfill_samples(state: AppState) {
    if !state.storage.makes_samples() {
        return;
    }
    let mut after = 0i64;
    let mut made = 0u64;
    loop {
        let batch: Result<Vec<(i64, Vec<u8>, String)>, _> = sqlx::query_as(
            "SELECT id, sha256, ext FROM posts WHERE has_sample IS NULL AND id > $1 \
             ORDER BY id LIMIT 50",
        )
        .bind(after)
        .fetch_all(&state.db)
        .await;
        let batch = match batch {
            Ok(b) if !b.is_empty() => b,
            Ok(_) => break,
            Err(e) => {
                warn!("sample backfill stopped: {e}");
                return;
            }
        };
        for (id, sha, ext) in batch {
            after = id;
            let sha_hex = hex::encode(sha);
            let st = state.clone();
            let made_one =
                tokio::task::spawn_blocking(move || st.storage.make_sample_for(&sha_hex, &ext))
                    .await;
            let has_sample = match made_one {
                Ok(Ok(made_one)) => made_one,
                Ok(Err(e)) => {
                    warn!("sample backfill: post {id}: {e}");
                    continue;
                }
                Err(e) => {
                    warn!("sample backfill: post {id}: {e}");
                    continue;
                }
            };
            let updated = sqlx::query("UPDATE posts SET has_sample = $2 WHERE id = $1")
                .bind(id)
                .bind(has_sample)
                .execute(&state.db)
                .await;
            match updated {
                Ok(_) => made += u64::from(has_sample),
                Err(e) => warn!("sample backfill: post {id}: {e}"),
            }
        }
    }
    if made > 0 {
        tracing::info!("sample backfill: made {made} samples");
    }
}

/// Fingerprints posts that have a thumbnail but no hash yet (uploaded
/// before the duplicate finder existed). Runs once at startup.
pub async fn backfill_hashes(state: AppState) {
    let mut after = 0i64;
    let mut done = 0u64;
    loop {
        let batch: Result<Vec<(i64, Vec<u8>, String)>, _> = sqlx::query_as(
            "SELECT id, sha256, ext FROM posts \
             WHERE (phash IS NULL OR pcolor IS NULL) AND has_thumb AND id > $1 \
             ORDER BY id LIMIT 200",
        )
        .bind(after)
        .fetch_all(&state.db)
        .await;
        let batch = match batch {
            Ok(b) if !b.is_empty() => b,
            Ok(_) => break,
            Err(e) => {
                warn!("hash backfill stopped: {e}");
                return;
            }
        };
        let Some(&(last, ..)) = batch.last() else {
            break;
        };
        after = last;
        let st = state.clone();
        let hashed = tokio::task::spawn_blocking(move || {
            batch
                .into_iter()
                .filter_map(|(id, sha, ext)| {
                    st.storage
                        .thumb_print(&hex::encode(sha), &ext)
                        .map(|p| (id, p.hash_db(), p.color_db()))
                })
                .collect::<Vec<(i64, i64, i32)>>()
        })
        .await;
        let Ok(hashed) = hashed else {
            warn!("hash backfill stopped: worker failed");
            return;
        };
        let ids: Vec<i64> = hashed.iter().map(|h| h.0).collect();
        let hashes: Vec<i64> = hashed.iter().map(|h| h.1).collect();
        let colors: Vec<i32> = hashed.iter().map(|h| h.2).collect();
        let updated = sqlx::query(
            "UPDATE posts p SET phash = h.phash, pcolor = h.pcolor \
             FROM UNNEST($1::bigint[], $2::bigint[], $3::int[]) AS h(id, phash, pcolor) \
             WHERE p.id = h.id",
        )
        .bind(&ids)
        .bind(&hashes)
        .bind(&colors)
        .execute(&state.db)
        .await;
        match updated {
            Ok(r) => done += r.rows_affected(),
            Err(e) => {
                warn!("hash backfill stopped: {e}");
                return;
            }
        }
    }
    if done > 0 {
        tracing::info!("hash backfill: fingerprinted {done} posts");
    }
}

/// At startup: new thumbnails for long pictures whose old one came out too
/// small to look sharp. What can't be read is tried again next start. A post
/// with a sharper thumbnail hasn't been edited, so `updated_at` stays.
pub async fn backfill_thumbs(state: AppState) {
    let mut after = 0i64;
    let mut done = 0u64;
    loop {
        let batch: Result<Vec<BackfillRow>, _> = sqlx::query_as(
            "SELECT id, sha256, ext, kind FROM posts \
             WHERE thumb_stale AND id > $1 ORDER BY id LIMIT 50",
        )
        .bind(after)
        .fetch_all(&state.db)
        .await;
        let batch = match batch {
            Ok(b) if !b.is_empty() => b,
            Ok(_) => break,
            Err(e) => {
                warn!("thumbnail backfill stopped: {e}");
                return;
            }
        };
        for (id, sha, ext, kind) in batch {
            after = id;
            let kind = MediaKind::from_db(kind).unwrap_or(MediaKind::Image);
            let sha_hex = hex::encode(sha);
            let st = state.clone();
            let made =
                tokio::task::spawn_blocking(move || st.storage.remake_thumb(&sha_hex, &ext, kind))
                    .await;
            match made {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => continue,
                Ok(Err(e)) => {
                    warn!("thumbnail backfill: post {id}: {e}");
                    continue;
                }
                Err(e) => {
                    warn!("thumbnail backfill: post {id}: {e}");
                    continue;
                }
            }
            let updated = sqlx::query("UPDATE posts SET thumb_stale = false WHERE id = $1")
                .bind(id)
                .execute(&state.db)
                .await;
            match updated {
                Ok(_) => done += 1,
                Err(e) => warn!("thumbnail backfill: post {id}: {e}"),
            }
        }
    }
    if done > 0 {
        tracing::info!("thumbnail backfill: {done} posts");
    }
}

/// At startup: the colours of posts not looked at yet (uploaded before colour
/// search existed, or whose thumbnail came later). A thumbnail that can't be
/// read is tried again next start. A post that gains colours hasn't been
/// edited, so `updated_at` stays.
pub async fn backfill_colors(state: AppState) {
    let mut after = 0i64;
    let mut done = 0u64;
    loop {
        let batch: Result<Vec<(i64, Vec<u8>, String)>, _> = sqlx::query_as(
            "SELECT id, sha256, ext FROM posts \
             WHERE NOT colors_scanned AND has_thumb AND id > $1 \
             ORDER BY id LIMIT 200",
        )
        .bind(after)
        .fetch_all(&state.db)
        .await;
        let batch = match batch {
            Ok(b) if !b.is_empty() => b,
            Ok(_) => break,
            Err(e) => {
                warn!("colour backfill stopped: {e}");
                return;
            }
        };
        let Some(&(last, ..)) = batch.last() else {
            break;
        };
        after = last;
        let st = state.clone();
        let read = tokio::task::spawn_blocking(move || {
            batch
                .into_iter()
                .filter_map(|(id, sha, ext)| {
                    st.storage
                        .thumb_palette(&hex::encode(sha), &ext)
                        .map(|p| (id, p))
                })
                .collect::<Vec<_>>()
        })
        .await;
        let Ok(read) = read else {
            warn!("colour backfill stopped: worker failed");
            return;
        };
        for (id, palette) in read {
            let updated = sqlx::query(
                "UPDATE posts SET colors = $2, palette = $3, colors_scanned = true WHERE id = $1",
            )
            .bind(id)
            .bind(&palette.cells)
            .bind(&palette.colors)
            .execute(&state.db)
            .await;
            match updated {
                Ok(_) => done += 1,
                Err(e) => warn!("colour backfill: post {id}: {e}"),
            }
        }
    }
    if done > 0 {
        tracing::info!("colour backfill: read {done} posts");
    }
}

/// The refusal of a file that is already post `id`, saying where it is: a post
/// in the recycle bin shows up nowhere else.
pub(super) async fn duplicate_of(state: &AppState, id: i64) -> AppResult<AppError> {
    let binned: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM posts WHERE id = $1 AND deleted_at IS NOT NULL)",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    Ok(if binned {
        AppError::Conflict {
            code: "duplicate",
            message: format!("this file is post #{id}, in the recycle bin: restore it from there"),
        }
    } else {
        duplicate(id)
    })
}

fn duplicate(id: i64) -> AppError {
    AppError::Conflict {
        code: "duplicate",
        message: if id > 0 {
            format!("this file is already post #{id}")
        } else {
            "this file was already uploaded".into()
        },
    }
}

pub(super) fn clean_source(raw: String) -> AppResult<Option<String>> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(None);
    }
    if s.chars().count() > MAX_SOURCE_CHARS {
        return Err(AppError::BadRequest("source is too long".into()));
    }
    Ok(Some(s.to_owned()))
}

/// Replaces a live post's tags (aliases resolved, implications added),
/// creating missing tags and keeping `tags.post_count` in step. Tags voted
/// off the post stay off, whatever `names` says.
pub(crate) async fn set_tags(
    tx: &mut Transaction<'_, Postgres>,
    post_id: i64,
    names: &[String],
) -> AppResult<()> {
    let figures = super::figures::load(&mut **tx, post_id).await?;
    // With figures, the count tags come from them.
    let names: Vec<String> = names
        .iter()
        .filter(|n| figures.is_empty() || !is_count_tag(split_category(n).1))
        .cloned()
        .collect();
    let mut new_ids = super::tags::resolve_for_post(tx, &names).await?;
    let old_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT tag_ids FROM posts WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(post_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(AppError::NotFound)?;
    let voted_off: Vec<i64> =
        sqlx::query_scalar("SELECT tag_id FROM tag_removals WHERE post_id = $1")
            .bind(post_id)
            .fetch_all(&mut **tx)
            .await?;
    new_ids.retain(|id| !voted_off.contains(id));
    if !figures.is_empty() {
        super::figures::prune(tx, post_id, &new_ids).await?;
        let figures = super::figures::load(&mut **tx, post_id).await?;
        for id in super::tags::resolve_for_post(tx, &required_tags(&figures)).await? {
            if !new_ids.contains(&id) && !voted_off.contains(&id) {
                new_ids.push(id);
            }
        }
    }

    let added: Vec<i64> = new_ids
        .iter()
        .filter(|id| !old_ids.contains(id))
        .copied()
        .collect();
    let removed: Vec<i64> = old_ids
        .iter()
        .filter(|id| !new_ids.contains(id))
        .copied()
        .collect();
    sqlx::query("UPDATE posts SET tag_ids = $2, updated_at = now() WHERE id = $1")
        .bind(post_id)
        .bind(&new_ids)
        .execute(&mut **tx)
        .await?;
    adjust_counts(tx, &added, 1).await?;
    adjust_counts(tx, &removed, -1).await
}

pub(super) async fn adjust_counts(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[i64],
    delta: i32,
) -> AppResult<()> {
    if !ids.is_empty() {
        sqlx::query("UPDATE tags SET post_count = GREATEST(post_count + $2, 0) WHERE id = ANY($1)")
            .bind(ids)
            .bind(delta)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Locks a post for editing: 404 when missing, 409 when in the recycle bin.
pub(super) async fn lock_live(tx: &mut Transaction<'_, Postgres>, id: i64) -> AppResult<()> {
    let live: Option<bool> =
        sqlx::query_scalar("SELECT deleted_at IS NULL FROM posts WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?;
    match live {
        None => Err(AppError::NotFound),
        Some(false) => Err(AppError::Conflict {
            code: "deleted",
            message: "restore the post before editing it".into(),
        }),
        Some(true) => Ok(()),
    }
}

pub async fn update(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    Json(update): Json<PostUpdate>,
) -> AppResult<Json<Post>> {
    let mut tx = state.db.begin().await?;
    lock_live(&mut tx, id).await?;
    if let Some(tags) = &update.tags {
        let tags = normalize_tags(tags.iter().map(String::as_str))?;
        set_tags(&mut tx, id, &tags).await?;
    }
    if let Some(rating) = update.rating {
        sqlx::query(
            "UPDATE posts SET rating = $2, rating_unchosen = false, updated_at = now() \
             WHERE id = $1",
        )
        .bind(id)
        .bind(rating.to_db())
        .execute(&mut *tx)
        .await?;
    }
    if let Some(source) = update.source {
        sqlx::query("UPDATE posts SET source = $2, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(clean_source(source)?)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Json(load_full(&state, user.id, id).await?))
}

/// `POST /posts/bulk`: adds and removes tags and sets the rating on many
/// posts in one transaction, or moves them to the recycle bin.
pub async fn bulk(
    State(state): State<AppState>,
    user: AuthUser,
    Json(edit): Json<BulkEdit>,
) -> AppResult<Json<BulkResult>> {
    let mut ids = edit.ids.clone();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() || ids.len() > MAX_BULK_POSTS {
        return Err(AppError::BadRequest(format!(
            "select between 1 and {MAX_BULK_POSTS} posts"
        )));
    }
    let edits = !edit.add_tags.is_empty() || !edit.remove_tags.is_empty() || edit.rating.is_some();
    if edit.delete {
        if edits {
            return Err(AppError::BadRequest(
                "delete posts or edit them, not both at once".into(),
            ));
        }
        let mut result = BulkResult::default();
        for id in ids {
            match set_deleted(&state, &user, id, true).await {
                Ok(()) => result.updated += 1,
                Err(AppError::NotFound | AppError::Forbidden | AppError::Conflict { .. }) => {
                    result.skipped += 1;
                }
                Err(e) => return Err(e),
            }
        }
        return Ok(Json(result));
    }
    if !edits {
        return Err(AppError::BadRequest("nothing to change".into()));
    }
    let add = normalize_tags(edit.add_tags.iter().map(String::as_str))?;
    let remove = normalize_tags(edit.remove_tags.iter().map(String::as_str))?;

    let mut tx = state.db.begin().await?;
    // Removing an alias removes its tag.
    let remove = super::tags::canonical_names(&mut *tx, &remove).await?;
    // Locked in id order, so concurrent bulk edits can't deadlock.
    let live: Vec<(i64, Vec<String>)> = sqlx::query_as(
        "SELECT p.id, ARRAY(SELECT t.name FROM tags t WHERE t.id = ANY(p.tag_ids) ORDER BY t.name) \
         FROM posts p WHERE p.id = ANY($1) AND p.deleted_at IS NULL ORDER BY p.id FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    if !add.is_empty() || !remove.is_empty() {
        for (id, current) in &live {
            let mut names: Vec<String> = current
                .iter()
                .filter(|t| !remove.contains(t))
                .cloned()
                .collect();
            names.extend(
                add.iter()
                    .filter(|t| !names.contains(t))
                    .cloned()
                    .collect::<Vec<_>>(),
            );
            if names.len() > starbooru_core::tag::MAX_TAGS_PER_POST {
                return Err(starbooru_core::tag::TagError::TooMany.into());
            }
            set_tags(&mut tx, *id, &names).await?;
        }
    }
    let live_ids: Vec<i64> = live.iter().map(|(id, _)| *id).collect();
    if let Some(rating) = edit.rating {
        sqlx::query(
            "UPDATE posts SET rating = $2, rating_unchosen = false, updated_at = now() \
             WHERE id = ANY($1)",
        )
        .bind(&live_ids)
        .bind(rating.to_db())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let updated = live_ids.len() as u64;
    Ok(Json(BulkResult {
        updated,
        skipped: (ids.len() as u64).saturating_sub(updated),
    }))
}

/// Soft delete: moves the post to the recycle bin.
pub async fn delete(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<StatusCode> {
    set_deleted(&state, &user, id, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn restore(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<Post>> {
    set_deleted(&state, &user, id, false).await?;
    Ok(Json(load_full(&state, user.id, id).await?))
}

pub(super) async fn set_deleted(
    state: &AppState,
    user: &AuthUser,
    id: i64,
    delete: bool,
) -> AppResult<()> {
    let mut tx = state.db.begin().await?;
    let (uploader, deleted, tag_ids): (Option<i64>, bool, Vec<i64>) = sqlx::query_as(
        "SELECT uploader_id, deleted_at IS NOT NULL, tag_ids FROM posts WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AppError::NotFound)?;
    if !user.can_moderate(uploader) {
        return Err(AppError::Forbidden);
    }
    if deleted == delete {
        return Ok(()); // already in the requested state
    }
    sqlx::query(
        "UPDATE posts SET deleted_at = CASE WHEN $2 THEN now() ELSE NULL END, \
         updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(delete)
    .execute(&mut *tx)
    .await?;
    adjust_counts(&mut tx, &tag_ids, if delete { -1 } else { 1 }).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn vote(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    Json(req): Json<VoteRequest>,
) -> AppResult<Json<Post>> {
    let mut tx = state.db.begin().await?;
    // The score kind can't change until this vote is in.
    crate::modes::lock_shared(&mut tx).await?;
    let (_, kind) = settings::scoring(&mut *tx).await?;
    let new = scores::requested(kind, req).map_err(|e| AppError::BadRequest(e.into()))?;
    let exists: Option<i64> =
        sqlx::query_scalar("SELECT id FROM posts WHERE id = $1 AND deleted_at IS NULL FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    exists.ok_or(AppError::NotFound)?;
    let old = current_vote(&mut tx, id, user.id).await?;
    apply_vote(&mut tx, id, user.id, old, new).await?;
    tx.commit().await?;
    Ok(Json(load_full(&state, user.id, id).await?))
}

/// `POST /posts/{id}/purge`: permanently deletes a post that is in the recycle bin.
pub async fn purge(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<StatusCode> {
    let row: (Option<i64>, bool) =
        sqlx::query_as("SELECT uploader_id, deleted_at IS NOT NULL FROM posts WHERE id = $1")
            .bind(id)
            .fetch_optional(&state.db)
            .await?
            .ok_or(AppError::NotFound)?;
    if !user.can_moderate(row.0) {
        return Err(AppError::Forbidden);
    }
    if !row.1 {
        return Err(AppError::Conflict {
            code: "not_deleted",
            message: "move the post to the recycle bin first".into(),
        });
    }
    purge_posts(&state, Purge::One(id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Which recycle-bin posts to purge.
pub enum Purge {
    One(i64),
    OlderThanDays(u32),
}

/// Deletes recycle-bin posts and their files, the crops of their faces
/// included. Tag counts were already lowered when the posts were
/// soft-deleted.
pub async fn purge_posts(state: &AppState, which: Purge) -> AppResult<u64> {
    // The figures go with their posts, after the statement: they are still
    // there for the crops' names.
    let query = match which {
        Purge::One(id) => sqlx::query_as(
            "WITH gone AS (DELETE FROM posts WHERE deleted_at IS NOT NULL AND id = $1 \
             RETURNING id, sha256, ext) \
             SELECT g.sha256, g.ext, ARRAY(SELECT f.face_sha FROM figures f \
                 WHERE f.post_id = g.id AND f.face_sha IS NOT NULL) FROM gone g",
        )
        .bind(id),
        Purge::OlderThanDays(days) => sqlx::query_as(
            "WITH gone AS (DELETE FROM posts WHERE deleted_at IS NOT NULL \
             AND deleted_at <= now() - make_interval(days => $1) RETURNING id, sha256, ext) \
             SELECT g.sha256, g.ext, ARRAY(SELECT f.face_sha FROM figures f \
                 WHERE f.post_id = g.id AND f.face_sha IS NOT NULL) FROM gone g",
        )
        .bind(i32::try_from(days).unwrap_or(i32::MAX)),
    };
    let rows: Vec<(Vec<u8>, String, Vec<Vec<u8>>)> = query.fetch_all(&state.db).await?;
    let count = rows.len() as u64;
    let faces: Vec<Vec<u8>> = rows
        .iter()
        .flat_map(|(_, _, f)| f.iter().cloned())
        .collect();
    let worker = state.clone();
    tokio::task::spawn_blocking(move || {
        for (sha, ext, _) in rows {
            if let Err(e) = worker.storage.remove(&hex::encode(sha), &ext) {
                warn!("purged post left files behind: {e}");
            }
        }
    })
    .await?;
    if let Err(e) = crate::faces::release(state, faces).await {
        warn!("purged posts left face crops behind: {e}");
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use serde_json::json;

    use super::tag_weight;

    use crate::testing;

    async fn order_of(app: &testing::TestApp, token: &str, q: &str) -> Vec<i64> {
        let page = app.get(&format!("/api/v1/posts?q={q}"), token).await.json();
        page["posts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_i64().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn uploading_a_binned_file_says_where_it_is() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("binner").await;
        let png = flat_png([12, 34, 56]);
        let id = upload_file(&app, &t, &png).await["id"].as_i64().unwrap();
        let again = app.upload(&t, &png, &[]).await;
        assert_eq!(again.status, StatusCode::CONFLICT);
        assert_eq!(again.json()["code"], "duplicate");
        let live = again.json()["message"].as_str().unwrap().to_owned();
        assert!(live.contains(&format!("#{id}")), "{live}");
        assert!(!live.contains("recycle bin"), "{live}");

        let path = format!("/api/v1/posts/{id}");
        let r = app.call(Method::DELETE, &path, Some(&t), None).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
        let again = app.upload(&t, &png, &[]).await;
        assert_eq!(again.status, StatusCode::CONFLICT);
        assert_eq!(again.json()["code"], "duplicate");
        let binned = again.json()["message"].as_str().unwrap().to_owned();
        assert!(binned.contains(&format!("#{id}")), "{binned}");
        assert!(binned.contains("recycle bin"), "{binned}");
    }

    /// Uploads a file and returns its post.
    async fn upload_file(app: &testing::TestApp, token: &str, bytes: &[u8]) -> serde_json::Value {
        let r = app.upload(token, bytes, &[("tags", "")]).await;
        assert_eq!(r.status, 200, "{:?}", r.json());
        r.json()
    }

    /// A flat picture of one colour, big enough to get a thumbnail.
    fn flat_png(rgb: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(64, 64, image::Rgb(rgb));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    async fn upload_color(app: &testing::TestApp, token: &str, rgb: [u8; 3], tags: &str) -> i64 {
        let r = app.upload(token, &flat_png(rgb), &[("tags", tags)]).await;
        assert_eq!(r.status, 200, "{:?}", r.json());
        r.json()["id"].as_i64().unwrap()
    }

    async fn found(app: &testing::TestApp, token: &str, q: &str) -> Vec<i64> {
        let r = app.get(&format!("/api/v1/posts?q={q}"), token).await;
        assert_eq!(r.status, 200, "{q}: {:?}", r.json());
        let mut ids: Vec<i64> = r.json()["posts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_i64().unwrap())
            .collect();
        ids.sort_unstable();
        ids
    }

    #[tokio::test]
    async fn filters_by_color() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let red = upload_color(&app, &t, [224, 32, 42], "first").await;
        let blue = upload_color(&app, &t, [32, 96, 224], "second").await;
        let white = upload_color(&app, &t, [255, 255, 255], "second").await;

        // The colours show on the post.
        let post = app.get(&format!("/api/v1/posts/{red}"), &t).await.json();
        let swatch = post["palette"][0].as_str().unwrap();
        assert!(swatch.starts_with('#') && swatch.len() == 7, "{swatch}");

        for (q, expected) in [
            ("color:red", vec![red]),
            ("colour:blue", vec![blue]),
            ("color:2060e0", vec![blue]),
            ("color:%232060e0", vec![blue]),
            ("color:white", vec![white]),
            ("-color:red", vec![blue, white]),
            ("-color:red+-color:white", vec![blue]),
            ("color:red+color:blue", vec![]),
            ("color:blue+second", vec![blue]),
            ("color:blue+first", vec![]),
            // Too far from anything stored: no grey or blue for a green.
            ("color:green", vec![]),
        ] {
            assert_eq!(found(&app, &t, q).await, expected, "{q}");
        }

        let r = app.get("/api/v1/posts?q=color:bluish", &t).await;
        assert_eq!(r.status, 400);
        assert!(r.json()["message"].as_str().unwrap().contains("colour"));
    }

    #[tokio::test]
    async fn a_color_search_finds_the_nearest_stored() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        // A dull, dark red: only the widest reach of `color:red` gets it.
        let dull = upload_color(&app, &t, [120, 60, 52], "dull").await;
        assert_eq!(found(&app, &t, "color:red").await, vec![dull]);
        // Once a closer red is stored, only that one is the nearest…
        let bright = upload_color(&app, &t, [224, 32, 42], "bright").await;
        assert_eq!(found(&app, &t, "color:red").await, vec![bright]);
        // …but the nearest is taken with the rest of the search.
        assert_eq!(found(&app, &t, "color:red+dull").await, vec![dull]);
        // Excluding isn't widened by what is stored.
        assert_eq!(found(&app, &t, "-color:red").await, vec![dull]);
    }

    fn corrected(body: &serde_json::Value) -> Vec<(String, String)> {
        body["corrected"]
            .as_array()
            .map(|list| {
                list.iter()
                    .map(|c| {
                        (
                            c["from"].as_str().unwrap().to_owned(),
                            c["to"].as_str().unwrap().to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn an_unknown_tag_is_corrected_with_a_way_back() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let blonde = upload_color(&app, &t, [10, 10, 10], "blonde_hair").await;
        let cat = upload_color(&app, &t, [240, 240, 240], "cat").await;
        let fix = |from: &str, to: &str| (from.to_owned(), to.to_owned());

        assert_eq!(found(&app, &t, "blnde_hair").await, vec![blonde]);
        let page = app.get("/api/v1/posts?q=blnde_hair", &t).await.json();
        assert_eq!(corrected(&page), [fix("blnde_hair", "blonde_hair")]);

        // short words too, where trigrams barely overlap
        assert_eq!(found(&app, &t, "cta").await, vec![cat]);

        // an excluded tag: without the fix it would exclude nothing
        assert_eq!(found(&app, &t, "-blnde_hair").await, vec![cat]);
        let page = app.get("/api/v1/posts?q=-blnde_hair", &t).await.json();
        assert_eq!(corrected(&page), [fix("blnde_hair", "blonde_hair")]);

        // inside a figure term, reported even when nothing matches
        let page = app.get("/api/v1/posts?q=%7Bblnde_hair%7D", &t).await.json();
        assert_eq!(corrected(&page), [fix("blnde_hair", "blonde_hair")]);

        // one fixed and one hopeless: nothing matches, and it says what it did
        let page = app
            .get("/api/v1/posts?q=blnde_hair+qqqqqqqq", &t)
            .await
            .json();
        assert_eq!(page["posts"], json!([]));
        assert_eq!(corrected(&page), [fix("blnde_hair", "blonde_hair")]);

        // the way back
        let page = app
            .get("/api/v1/posts?q=exact:true+blnde_hair", &t)
            .await
            .json();
        assert_eq!(page["posts"], json!([]));
        assert!(page.get("corrected").is_none(), "{page}");

        // the same search in the viewer and on Explore
        let r = app
            .get(&format!("/api/v1/posts/{cat}/neighbors?q=blnde_hair"), &t)
            .await
            .json();
        assert_eq!(r["next"], blonde);
        let r = app
            .get(
                &format!("/api/v1/posts/{cat}/neighbors?q=exact:true+blnde_hair"),
                &t,
            )
            .await
            .json();
        assert_eq!(r["next"], json!(null));
        let r = app.get("/api/v1/explore?q=blnde_hair", &t).await.json();
        assert_eq!(r["random"].as_array().unwrap().len(), 1);
        assert_eq!(corrected(&r), [fix("blnde_hair", "blonde_hair")]);
        app.finish().await;
    }

    #[tokio::test]
    async fn only_unknown_tags_are_corrected_and_only_to_tags_in_use() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        upload_color(&app, &t, [10, 10, 10], "red_hat 4k tag_1").await;

        // a tag that exists is meant, even with no posts
        let r = app
            .call(
                axum::http::Method::PATCH,
                "/api/v1/tags/red_hair",
                Some(&t),
                Some(json!({"category": "general"})),
            )
            .await;
        assert_eq!(r.status, 200);
        let page = app.get("/api/v1/posts?q=red_hair", &t).await.json();
        assert_eq!(page["posts"], json!([]));
        assert!(page.get("corrected").is_none(), "{page}");

        // an unused tag isn't a correction: it would find nothing
        let page = app.get("/api/v1/posts?q=red_hiar", &t).await.json();
        assert_eq!(
            corrected(&page),
            [("red_hiar".to_owned(), "red_hat".to_owned())]
        );
        let page = app.get("/api/v1/posts?q=rde_hair", &t).await.json();
        assert!(page.get("corrected").is_none(), "{page}");

        // numbers stay
        for q in ["8k", "tag_2", "qqqqqqqq"] {
            let page = app.get(&format!("/api/v1/posts?q={q}"), &t).await.json();
            assert_eq!(page["posts"], json!([]), "{q}");
            assert!(page.get("corrected").is_none(), "{q}: {page}");
        }
        app.finish().await;
    }

    #[tokio::test]
    async fn the_recycle_bin_searches_by_color() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let red = upload_color(&app, &t, [224, 32, 42], "").await;
        let r = app
            .call(
                axum::http::Method::DELETE,
                &format!("/api/v1/posts/{red}"),
                Some(&t),
                None,
            )
            .await;
        assert!(r.status.is_success(), "{:?}", r.status);
        assert_eq!(found(&app, &t, "color:red").await, Vec::<i64>::new());
        assert_eq!(found(&app, &t, "color:red+status:deleted").await, vec![red]);
    }

    #[tokio::test]
    async fn backfill_remakes_small_thumbnails_of_long_pictures() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let r = app
            .upload(&t, &testing::noise_png(630, 4096, 41), &[("tags", "")])
            .await;
        assert!(r.status.is_success(), "{:?}", r.status);
        let long = r.json()["id"].as_i64().unwrap();
        let ordinary = app.upload_png(&t, 42, "").await;
        // A new upload needs no second go.
        let stale = |id: i64| {
            sqlx::query_scalar::<_, bool>("SELECT thumb_stale FROM posts WHERE id = $1")
                .bind(id)
                .fetch_one(app.db())
        };
        assert!(!stale(long).await.unwrap());
        assert!(!stale(ordinary).await.unwrap());
        // As it was left by an earlier version.
        let (sha, before): (Vec<u8>, chrono::DateTime<chrono::Utc>) =
            sqlx::query_as("SELECT sha256, updated_at FROM posts WHERE id = $1")
                .bind(long)
                .fetch_one(app.db())
                .await
                .unwrap();
        let thumb = app
            .state
            .storage
            .path_for_file(
                crate::storage::Variant::Thumb,
                &crate::storage::Storage::file_name(
                    crate::storage::Variant::Thumb,
                    &hex::encode(&sha),
                    "png",
                ),
            )
            .unwrap();
        image::DynamicImage::ImageRgb8(image::RgbImage::new(79, 512))
            .save_with_format(&thumb, image::ImageFormat::Jpeg)
            .unwrap();
        sqlx::query("UPDATE posts SET thumb_stale = true WHERE id = $1")
            .bind(long)
            .execute(app.db())
            .await
            .unwrap();

        super::backfill_thumbs(app.state.clone()).await;

        let made = image::open(&thumb).unwrap();
        assert_eq!((made.width(), made.height()), (384, 2496));
        assert!(!stale(long).await.unwrap());
        let after: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT updated_at FROM posts WHERE id = $1")
                .bind(long)
                .fetch_one(app.db())
                .await
                .unwrap();
        assert_eq!(after, before, "not an edit");
    }

    #[tokio::test]
    async fn the_migration_marks_only_long_pictures_with_small_thumbnails() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let id = app.upload_png(&t, 43, "").await;
        // The condition from the migration that marks posts for the backfill.
        let marks = |width: i32, height: i32, has_thumb: bool| {
            sqlx::query_scalar::<_, bool>(
                "SELECT $3 AND GREATEST($1::int, $2::int) > 2 * LEAST($1::int, $2::int) \
                 AND GREATEST($1::int, $2::int) > 512 FROM posts WHERE id = $4",
            )
            .bind(width)
            .bind(height)
            .bind(has_thumb)
            .bind(id)
            .fetch_one(app.db())
        };
        assert!(marks(630, 4096, true).await.unwrap());
        assert!(marks(4096, 630, true).await.unwrap());
        assert!(!marks(630, 4096, false).await.unwrap());
        assert!(!marks(4000, 6000, true).await.unwrap());
        assert!(!marks(100, 400, true).await.unwrap());
    }

    #[tokio::test]
    async fn backfill_reads_colors() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let red = upload_color(&app, &t, [224, 32, 42], "").await;
        // One from before colours were stored, and one with no thumbnail file.
        let old = upload_color(&app, &t, [32, 96, 224], "").await;
        let gone = upload_color(&app, &t, [32, 176, 32], "").await;
        let before: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT updated_at FROM posts WHERE id = $1")
                .bind(old)
                .fetch_one(app.db())
                .await
                .unwrap();
        sqlx::query(
            "UPDATE posts SET colors = '{}', palette = '{}', colors_scanned = false \
             WHERE id = ANY($1)",
        )
        .bind(vec![old, gone])
        .execute(app.db())
        .await
        .unwrap();
        let sha: Vec<u8> = sqlx::query_scalar("SELECT sha256 FROM posts WHERE id = $1")
            .bind(gone)
            .fetch_one(app.db())
            .await
            .unwrap();
        let thumb = app
            .state
            .storage
            .path_for_file(
                crate::storage::Variant::Thumb,
                &crate::storage::Storage::file_name(
                    crate::storage::Variant::Thumb,
                    &hex::encode(sha),
                    "png",
                ),
            )
            .unwrap();
        std::fs::remove_file(thumb).unwrap();
        assert_eq!(found(&app, &t, "color:blue").await, Vec::<i64>::new());

        super::backfill_colors(app.state.clone()).await;

        assert_eq!(found(&app, &t, "color:blue").await, vec![old]);
        assert_eq!(found(&app, &t, "color:red").await, vec![red]);
        let row: (bool, chrono::DateTime<chrono::Utc>) =
            sqlx::query_as("SELECT colors_scanned, updated_at FROM posts WHERE id = $1")
                .bind(old)
                .fetch_one(app.db())
                .await
                .unwrap();
        assert_eq!(row, (true, before));
        // Its thumbnail is gone, so it waits for the next start.
        let scanned: bool = sqlx::query_scalar("SELECT colors_scanned FROM posts WHERE id = $1")
            .bind(gone)
            .fetch_one(app.db())
            .await
            .unwrap();
        assert!(!scanned);
    }

    #[tokio::test]
    async fn filters_by_size() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let mut ids = Vec::new();
        for (seed, (w, h)) in [(2000, 1000), (600, 1200), (800, 800), (64, 36)]
            .into_iter()
            .enumerate()
        {
            let post = upload_file(&app, &t, &testing::png(w, h, seed as u32)).await;
            ids.push(post["id"].as_i64().unwrap());
        }
        let &[wide, tall, square, small] = ids.as_slice() else {
            panic!("four posts");
        };
        // A post whose size the server couldn't read.
        let unknown = upload_file(&app, &t, &testing::png(10, 10, 9)).await["id"]
            .as_i64()
            .unwrap();
        sqlx::query("UPDATE posts SET width = NULL, height = NULL WHERE id = $1")
            .bind(unknown)
            .execute(app.db())
            .await
            .unwrap();

        for (q, expected) in [
            ("width:%3E1000", vec![wide]),
            ("width:2000", vec![wide]),
            ("width:%3E=800", vec![square, wide]),
            ("width:%3C800", vec![small, tall]),
            ("width:600..800", vec![square, tall]),
            ("height:1200", vec![tall]),
            ("height:..800", vec![small, square]),
            ("mpixels:2", vec![wide]),
            ("mpixels:%3E0.7", vec![tall, wide]),
            ("mpixels:0.72", vec![tall]),
            ("ratio:2", vec![wide]),
            ("ratio:1", vec![square]),
            ("ratio:0.5", vec![tall]),
            ("ratio:16:9", vec![small]),
            ("ratio:%3E1", vec![small, wide]),
            ("ratio:%3C1", vec![tall]),
            ("width:%3E500+height:%3E1000", vec![tall]),
            ("width:9999", vec![]),
            // Excluding keeps posts of unknown size.
            ("-width:%3E1000", vec![unknown, small, square, tall]),
            ("-ratio:%3E=1", vec![unknown, tall]),
        ] {
            assert_eq!(order_of(&app, &t, q).await, expected, "{q}");
        }

        // A bad value says so, rather than searching a tag.
        for q in ["width:wide", "ratio:1:0", "mpixels:lots", "date:soon"] {
            let r = app.get(&format!("/api/v1/posts?q={q}"), &t).await;
            assert_eq!(r.status, 400, "{q}");
            assert!(r.json()["message"].as_str().is_some(), "{q}");
        }

        // Longest side first, unknown sizes last, in either direction.
        assert_eq!(
            order_of(&app, &t, "order:longside").await,
            [wide, tall, square, small, unknown]
        );
        assert_eq!(
            order_of(&app, &t, "order:longside_asc").await,
            [small, square, tall, wide, unknown]
        );
        assert_eq!(
            order_of(&app, &t, "order:mpixels").await,
            [wide, tall, square, small, unknown]
        );
        for (q, id, prev, next) in [
            ("order:longside", tall, Some(wide), Some(square)),
            ("order:longside", small, Some(square), Some(unknown)),
            ("order:longside", unknown, Some(small), None),
            ("order:longside_asc", wide, Some(tall), Some(unknown)),
            ("order:longside_asc", unknown, Some(wide), None),
        ] {
            let n = app
                .get(&format!("/api/v1/posts/{id}/neighbors?q={q}"), &t)
                .await
                .json();
            assert_eq!(n["prev"].as_i64(), prev, "{q} {id}");
            assert_eq!(n["next"].as_i64(), next, "{q} {id}");
        }
        app.finish().await;
    }

    #[tokio::test]
    async fn filters_by_date() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let photo =
            testing::jpeg_with_exif(32, 32, 1, "2021:01:01 00:00:00", "2019:05:06 23:30:00");
        let old = upload_file(&app, &t, &photo).await;
        assert_eq!(old["file_date"], "2019-05-06T23:30:00Z");
        let old = old["id"].as_i64().unwrap();
        // No date in the file: the upload date counts.
        let fresh = upload_file(&app, &t, &testing::png(32, 32, 2)).await;
        assert!(fresh["file_date"].is_null());
        let fresh = fresh["id"].as_i64().unwrap();
        let year = chrono::Utc::now().format("%Y").to_string();

        for (q, expected) in [
            ("date:2019".to_owned(), vec![old]),
            ("date:2019-05".to_owned(), vec![old]),
            ("date:2019-05-06".to_owned(), vec![old]),
            ("date:2019-05-07".to_owned(), vec![]),
            ("date:2021".to_owned(), vec![]),
            ("date:2018..2019".to_owned(), vec![old]),
            ("date:2020..".to_owned(), vec![fresh]),
            ("date:..2019-04".to_owned(), vec![]),
            ("date:%3E2019".to_owned(), vec![fresh]),
            ("date:%3E=2019".to_owned(), vec![fresh, old]),
            ("date:%3C2020".to_owned(), vec![old]),
            ("date:%3C=2018".to_owned(), vec![]),
            ("date:%3E30d".to_owned(), vec![old]),
            ("date:%3C1d".to_owned(), vec![fresh]),
            ("date:7d".to_owned(), vec![fresh]),
            (format!("date:{year}"), vec![fresh]),
            ("-date:2019".to_owned(), vec![fresh]),
            ("-date:%3E30d".to_owned(), vec![fresh]),
            ("date:2019+-date:2019-05".to_owned(), vec![]),
        ] {
            assert_eq!(order_of(&app, &t, &q).await, expected, "{q}");
        }
        app.finish().await;
    }

    #[tokio::test]
    async fn backfill_reads_file_dates() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let photo =
            testing::jpeg_with_exif(32, 32, 1, "2021:01:01 00:00:00", "2019:05:06 23:30:00");
        let dated = upload_file(&app, &t, &photo).await["id"].as_i64().unwrap();
        let plain = upload_file(&app, &t, &testing::png(32, 32, 2)).await["id"]
            .as_i64()
            .unwrap();
        // Scanned already: left alone, even though the file has a date.
        let done = testing::jpeg_with_exif(32, 32, 3, "2021:01:01 00:00:00", "2018:01:01 00:00:00");
        let done = upload_file(&app, &t, &done).await["id"].as_i64().unwrap();
        let binned =
            testing::jpeg_with_exif(32, 32, 4, "2021:01:01 00:00:00", "2017:01:01 00:00:00");
        let binned = upload_file(&app, &t, &binned).await["id"].as_i64().unwrap();
        // The file of this one is gone.
        let lost = upload_file(&app, &t, &testing::png(32, 32, 5)).await;
        let lost_id = lost["id"].as_i64().unwrap();
        let path = app
            .state
            .storage
            .original_path(lost["sha256"].as_str().unwrap(), "png")
            .unwrap();
        std::fs::remove_file(path).unwrap();
        sqlx::query(
            "UPDATE posts SET file_date = NULL, file_date_scanned = false, \
             updated_at = '2020-01-01T00:00:00Z' WHERE id = ANY($1)",
        )
        .bind(vec![dated, plain, binned, lost_id])
        .execute(app.db())
        .await
        .unwrap();
        sqlx::query("UPDATE posts SET deleted_at = now() WHERE id = $1")
            .bind(binned)
            .execute(app.db())
            .await
            .unwrap();
        sqlx::query("UPDATE posts SET file_date = NULL WHERE id = $1")
            .bind(done)
            .execute(app.db())
            .await
            .unwrap();

        super::backfill_file_dates(app.state.clone()).await;

        type Row = (
            Option<chrono::DateTime<chrono::Utc>>,
            bool,
            chrono::DateTime<chrono::Utc>,
        );
        let row = |id: i64| {
            let db = app.db().clone();
            async move {
                sqlx::query_as::<_, Row>(
                    "SELECT file_date, file_date_scanned, updated_at FROM posts WHERE id = $1",
                )
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap()
            }
        };
        let (date, scanned, updated) = row(dated).await;
        assert_eq!(date, "2019-05-06T23:30:00Z".parse().ok());
        assert!(scanned);
        // It isn't an edit.
        assert_eq!(
            updated,
            "2020-01-01T00:00:00Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
        assert_eq!(row(binned).await.0, "2017-01-01T00:00:00Z".parse().ok());
        assert_eq!(row(done).await.0, None);
        for id in [plain, lost_id] {
            let (date, scanned, _) = row(id).await;
            assert_eq!(date, None);
            assert!(scanned);
        }
        assert_eq!(order_of(&app, &t, "date:2019").await, [dated]);
        app.finish().await;
    }

    #[tokio::test]
    async fn backfill_reads_video_dates_only_with_ffprobe() {
        let Some(tools) = crate::probe::tests::tools() else {
            return;
        };
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let src = tempfile::tempdir().unwrap();
        let Some(clip) = crate::probe::tests::generate(
            src.path(),
            "clip.mp4",
            "testsrc=duration=1:size=64x48:rate=10",
            &[
                "-pix_fmt",
                "yuv420p",
                "-metadata",
                "creation_time=2021-05-06T07:08:09Z",
            ],
        ) else {
            return app.finish().await;
        };
        // The test app has no ffmpeg, so the upload can't read the date.
        let id = upload_file(&app, &t, &clip).await["id"].as_i64().unwrap();
        sqlx::query("UPDATE posts SET file_date_scanned = false WHERE id = $1")
            .bind(id)
            .execute(app.db())
            .await
            .unwrap();
        super::backfill_file_dates(app.state.clone()).await;
        let scanned: bool = sqlx::query_scalar("SELECT file_date_scanned FROM posts WHERE id = $1")
            .bind(id)
            .fetch_one(app.db())
            .await
            .unwrap();
        assert!(!scanned, "waits for a server with ffprobe");

        let mut config = app.state.config.clone();
        config.tools = Some(tools.clone());
        let storage = crate::storage::Storage::open(&config.data_dir)
            .await
            .unwrap()
            .with_tools(Some(tools));
        let with_ffmpeg = crate::state::AppState::new(config, app.state.db.clone(), storage);
        super::backfill_file_dates(with_ffmpeg).await;
        let p = app.get(&format!("/api/v1/posts/{id}"), &t).await.json();
        assert_eq!(p["file_date"], "2021-05-06T07:08:09Z");
        app.finish().await;
    }

    #[tokio::test]
    async fn sorts_by_every_key() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        // Distinct sizes, dimensions and tag counts.
        let small = app
            .upload(&t, &testing::png(4, 4, 1), &[("tags", "a b c")])
            .await
            .json()["id"]
            .as_i64()
            .unwrap();
        let big = app
            .upload(&t, &testing::png(64, 64, 2), &[("tags", "a")])
            .await
            .json()["id"]
            .as_i64()
            .unwrap();
        let mid = app
            .upload(&t, &testing::png(16, 16, 3), &[("tags", "a b")])
            .await
            .json()["id"]
            .as_i64()
            .unwrap();

        assert_eq!(order_of(&app, &t, "").await, vec![mid, big, small]);
        assert_eq!(order_of(&app, &t, "order:old").await, vec![small, big, mid]);
        assert_eq!(
            order_of(&app, &t, "order:size").await,
            vec![big, mid, small]
        );
        assert_eq!(
            order_of(&app, &t, "order:size_asc").await,
            vec![small, mid, big]
        );
        assert_eq!(
            order_of(&app, &t, "order:pixels").await,
            vec![big, mid, small]
        );
        assert_eq!(
            order_of(&app, &t, "order:tags").await,
            vec![small, mid, big]
        );
        assert_eq!(
            order_of(&app, &t, "order:tags_asc").await,
            vec![big, mid, small]
        );
        app.call(
            axum::http::Method::PATCH,
            &format!("/api/v1/posts/{small}"),
            Some(&t),
            Some(serde_json::json!({"rating": "sensitive"})),
        )
        .await;
        assert_eq!(
            order_of(&app, &t, "order:updated").await.first(),
            Some(&small)
        );
        let mut random = order_of(&app, &t, "order:random").await;
        random.sort_unstable();
        assert_eq!(random.len(), 3);
        // A seed shuffles the same way each time, and pages carry on from
        // each other.
        let seeded = order_of(&app, &t, "order:random&seed=42").await;
        assert_eq!(order_of(&app, &t, "order:random&seed=42").await, seeded);
        let mut paged = Vec::new();
        for page in 1..=3 {
            let q = format!("order:random&seed=42&limit=1&page={page}");
            paged.extend(order_of(&app, &t, &q).await);
        }
        assert_eq!(paged, seeded);
        let mut sorted = seeded.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, random);
        // Another seed, another order.
        let mut orders = std::collections::HashSet::new();
        for seed in 0..8 {
            orders.insert(order_of(&app, &t, &format!("order:random&seed={seed}")).await);
        }
        assert!(orders.len() > 1);
        let r = app.get("/api/v1/posts?q=order:sideways", &t).await;
        assert_eq!(r.status, axum::http::StatusCode::BAD_REQUEST);
        app.finish().await;
    }

    #[tokio::test]
    async fn neighbors_follow_the_search_order() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        // Ties on score and tag count, so the id tie-breaker matters too.
        for (i, (size, tags)) in [(4, "a b"), (64, "a"), (16, "a b"), (32, "a c"), (8, "b")]
            .into_iter()
            .enumerate()
        {
            let png = testing::png(size, size, u32::try_from(i).unwrap());
            app.upload(&t, &png, &[("tags", tags)]).await;
        }
        let step = |id: i64, q: &'static str| {
            let app = &app;
            let t = t.clone();
            async move {
                let path = format!("/api/v1/posts/{id}/neighbors?q={q}");
                let n = app.get(&path, &t).await.json();
                (n["prev"].as_i64(), n["next"].as_i64())
            }
        };
        for q in [
            "",
            "order:old",
            "order:score",
            "order:size",
            "order:size_asc",
            "order:pixels",
            "order:pixels_asc",
            "order:tags",
            "order:tags_asc",
            "order:updated_asc",
            "a",
            "a+-c+order:size",
            "order:random&seed=42",
            "a+order:random&seed=-7",
        ] {
            let expected = order_of(&app, &t, q).await;
            assert!(!expected.is_empty(), "{q}");
            let mut walked = vec![expected[0]];
            let mut prev_of_first = None;
            loop {
                let current = *walked.last().unwrap();
                let (prev, next) = step(current, q).await;
                if walked.len() == 1 {
                    prev_of_first = prev;
                } else {
                    assert_eq!(
                        prev,
                        Some(walked[walked.len() - 2]),
                        "{q}: prev of {current}"
                    );
                }
                match next {
                    Some(n) => walked.push(n),
                    None => break,
                }
            }
            assert_eq!(prev_of_first, None, "{q}");
            assert_eq!(walked, expected, "{q}");
        }
        assert_eq!(step(1, "order:random").await, (None, None));
        assert_eq!(step(1, "missing_tag").await, (None, None));
        app.finish().await;
    }

    #[test]
    fn rare_tags_weigh_more() {
        let w = |count| tag_weight(1_000_000.0, count);
        assert!(w(3) > w(1_000) && w(1_000) > w(500_000));
        assert!((w(3) - (1_000_001f64 / 4.0).ln()).abs() < 1e-9);
        // On every post, or counted on more than the estimate: worthless, never negative.
        assert_eq!(w(1_000_000), 0.0);
        assert_eq!(tag_weight(10.0, 50), 0.0);
        assert_eq!(tag_weight(0.0, -3), 0.0);
    }

    #[tokio::test]
    async fn related_ranks_rare_tags_and_look_alikes_first() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let mut ids = Vec::new();
        for (seed, tags) in [
            "common rare_x mid_a", // the post
            "common rare_x mid_a", // a: shares everything
            "common mid_a",        // b
            "common",              // c
            "other",               // d: nothing in common
            "rare_x",              // e: deleted below
            "",                    // f: no tags, but looks alike
            "common mid_a",        // g
            "common",              // h
        ]
        .into_iter()
        .enumerate()
        {
            ids.push(
                app.upload_png(&t, 100 + u32::try_from(seed).unwrap(), tags)
                    .await,
            );
        }
        let [post, a, b, c, _d, e, f, g, h]: [i64; 9] = ids.try_into().unwrap();
        let hash: i64 = 0x0f0f_3c3c_5a5a_9696;
        sqlx::query("UPDATE posts SET phash = $1")
            .bind(!hash)
            .execute(app.db())
            .await
            .unwrap();
        for (id, value) in [(post, hash), (f, hash ^ 0b101)] {
            sqlx::query("UPDATE posts SET phash = $2 WHERE id = $1")
                .bind(id)
                .bind(value)
                .execute(app.db())
                .await
                .unwrap();
        }
        let r = app
            .call(
                Method::DELETE,
                &format!("/api/v1/posts/{e}"),
                Some(&t),
                None,
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);

        let related = |path: String| {
            let app = &app;
            let t = t.clone();
            async move {
                let r = app.get(&path, &t).await;
                assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
                r.json()["posts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| p["id"].as_i64().unwrap())
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(
            related(format!("/api/v1/posts/{post}/related")).await,
            [f, a, g, b, h, c]
        );
        assert_eq!(
            related(format!("/api/v1/posts/{post}/related?limit=2")).await,
            [f, a]
        );
        // Without a hash only the tags count.
        sqlx::query("UPDATE posts SET phash = NULL WHERE id = $1")
            .bind(post)
            .execute(app.db())
            .await
            .unwrap();
        assert_eq!(
            related(format!("/api/v1/posts/{post}/related")).await,
            [a, g, b, h, c]
        );
        let r = app.get("/api/v1/posts/999999/related", &t).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        app.finish().await;
    }

    #[tokio::test]
    async fn backfill_adds_video_thumbnails() {
        let Some(tools) = crate::probe::tests::tools() else {
            return;
        };
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let src = tempfile::tempdir().unwrap();
        let Some(clip) = crate::probe::tests::generate(
            src.path(),
            "clip.mp4",
            "testsrc=duration=2:size=64x48:rate=10",
            &["-pix_fmt", "yuv420p"],
        ) else {
            return app.finish().await;
        };
        // The test app has no ffmpeg, like a server that predates it.
        let r = app.upload(&t, &clip, &[("tags", "clip")]).await.json();
        let id = r["id"].as_i64().unwrap();
        assert!(r["thumb_url"].is_null());
        assert!(r["duration_ms"].is_null());

        let mut config = app.state.config.clone();
        config.tools = Some(tools.clone());
        let storage = crate::storage::Storage::open(&config.data_dir)
            .await
            .unwrap()
            .with_tools(Some(tools));
        let with_ffmpeg = crate::state::AppState::new(config, app.state.db.clone(), storage);
        super::backfill_media(with_ffmpeg).await;

        let p = app.get(&format!("/api/v1/posts/{id}"), &t).await.json();
        assert!(p["thumb_url"].is_string());
        assert_eq!(p["duration_ms"], 2000);
        assert_eq!(
            (p["width"].as_i64(), p["height"].as_i64()),
            (Some(64), Some(48))
        );
        let thumb = app.get(p["thumb_url"].as_str().unwrap(), &t).await;
        assert_eq!(thumb.status, axum::http::StatusCode::OK);
        app.finish().await;
    }

    #[tokio::test]
    async fn big_images_get_samples() {
        let Some(app) = testing::app_with(|c| c.samples = false).await else {
            return;
        };
        let t = app.register("admin").await;
        let big = testing::noise_png(800, 600, 1);
        let r = app.upload(&t, &big, &[("tags", "noise")]).await.json();
        let late = r["id"].as_i64().unwrap();
        assert!(r["sample_url"].is_null());
        let small = app.upload_png(&t, 1, "small").await;

        // Turned on later: the backfill makes the missing ones.
        let mut config = app.state.config.clone();
        config.samples = true;
        let storage = crate::storage::Storage::open(&config.data_dir)
            .await
            .unwrap();
        let on = crate::state::AppState::new(config, app.state.db.clone(), storage);
        super::backfill_samples(on.clone()).await;
        let p = app.get(&format!("/api/v1/posts/{late}"), &t).await.json();
        let url = p["sample_url"].as_str().unwrap().to_owned();
        assert!(url.starts_with("/media/sample/"), "{url}");
        let sample = app.call(Method::GET, &url, None, None).await;
        assert_eq!(sample.status, StatusCode::OK);
        assert_eq!(sample.headers["content-type"], "image/jpeg");
        assert!(sample.body.len() < big.len());
        let p = app.get(&format!("/api/v1/posts/{small}"), &t).await.json();
        assert!(p["sample_url"].is_null());
        let pending: i64 =
            sqlx::query_scalar("SELECT count(*) FROM posts WHERE has_sample IS NULL")
                .fetch_one(app.db())
                .await
                .unwrap();
        assert_eq!(pending, 0);

        // With samples on, an upload gets one at once, and so does an edit.
        let router = crate::routes::router(on);
        let req = |method: Method, path: String, body: Option<serde_json::Value>| {
            let mut b = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {t}"));
            let body = match body {
                Some(v) => {
                    b = b.header("content-type", "application/json");
                    axum::body::Body::from(v.to_string())
                }
                None => axum::body::Body::empty(),
            };
            b.body(body).unwrap()
        };
        use tower::ServiceExt;
        let edited = router
            .clone()
            .oneshot(req(
                Method::POST,
                format!("/api/v1/posts/{late}/edit"),
                Some(serde_json::json!({ "rotate": 90 })),
            ))
            .await
            .unwrap();
        assert_eq!(edited.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(edited.into_body(), usize::MAX)
            .await
            .unwrap();
        let edited: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(edited["sample_url"].is_string(), "{edited}");
        app.finish().await;
    }

    /// Serves a PNG, a redirect to it, a redirect loop, a 404 and a big file.
    async fn remote_server() -> String {
        use axum::response::Redirect;
        use axum::routing::get;
        let png = testing::png(16, 12, 7);
        let app = axum::Router::new()
            .route("/a.png", get(move || async move { png.clone() }))
            .route("/hop", get(|| async { Redirect::temporary("/a.png") }))
            .route("/loop", get(|| async { Redirect::temporary("/loop") }))
            .route("/big", get(|| async { vec![0u8; 2 * 1024 * 1024] }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn imports_from_a_url() {
        let Some(app) = testing::app_with(|c| {
            c.url_import = Some(crate::fetch::Reach::Any);
            c.max_upload_bytes = 1024 * 1024;
        })
        .await
        else {
            return;
        };
        let t = app.register("admin").await;
        let base = remote_server().await;
        let import = |url: String, tags: &[&str]| serde_json::json!({ "url": url, "tags": tags, "rating": "sensitive" });

        let r = app
            .call(
                Method::POST,
                "/api/v1/posts/import",
                Some(&t),
                Some(import(format!("{base}/hop"), &["Blue Sky", "x"])),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
        let p = r.json();
        assert_eq!(p["width"], 16);
        assert_eq!(p["rating"], "sensitive");
        assert_eq!(p["source"], format!("{base}/hop"));
        assert_eq!(p["tags"], serde_json::json!(["blue_sky", "x"]));

        let again = app
            .call(
                Method::POST,
                "/api/v1/posts/import",
                Some(&t),
                Some(import(format!("{base}/a.png"), &[])),
            )
            .await;
        assert_eq!(again.status, StatusCode::CONFLICT);
        assert_eq!(again.json()["code"], "duplicate");

        for (path, status, code) in [
            ("/missing", StatusCode::FAILED_DEPENDENCY, "fetch_failed"),
            ("/loop", StatusCode::FAILED_DEPENDENCY, "fetch_failed"),
            ("/big", StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
        ] {
            let r = app
                .call(
                    Method::POST,
                    "/api/v1/posts/import",
                    Some(&t),
                    Some(import(format!("{base}{path}"), &[])),
                )
                .await;
            assert_eq!(
                (r.status, r.json()["code"].as_str()),
                (status, Some(code)),
                "{path}"
            );
        }
        let bad = app
            .call(
                Method::POST,
                "/api/v1/posts/import",
                Some(&t),
                Some(import("ftp://x/y".into(), &[])),
            )
            .await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST);
        let no_auth = app
            .call(
                Method::POST,
                "/api/v1/posts/import",
                None,
                Some(import(format!("{base}/a.png"), &[])),
            )
            .await;
        assert_eq!(no_auth.status, StatusCode::UNAUTHORIZED);
        app.finish().await;
    }

    #[tokio::test]
    async fn import_refuses_private_addresses_by_default() {
        let Some(app) = testing::app().await else {
            return;
        };
        let t = app.register("admin").await;
        let base = remote_server().await;
        assert_eq!(app.get("/api/v1/info", &t).await.json()["url_import"], true);
        for url in [
            format!("{base}/a.png"),
            base.replace("127.0.0.1", "localhost") + "/a.png",
        ] {
            let r = app
                .call(
                    Method::POST,
                    "/api/v1/posts/import",
                    Some(&t),
                    Some(serde_json::json!({ "url": url })),
                )
                .await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{url}");
            assert!(
                r.json()["message"]
                    .as_str()
                    .unwrap()
                    .contains("private network")
            );
        }
        app.finish().await;

        let Some(off) = testing::app_with(|c| c.url_import = None).await else {
            return;
        };
        let t = off.register("admin").await;
        assert_eq!(
            off.get("/api/v1/info", &t).await.json()["url_import"],
            false
        );
        let r = off
            .call(
                Method::POST,
                "/api/v1/posts/import",
                Some(&t),
                Some(serde_json::json!({ "url": "https://example.com/a.png" })),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        off.finish().await;
    }

    #[tokio::test]
    async fn bulk_edits_tags_rating_and_deletes() {
        let Some(app) = testing::app().await else {
            return;
        };
        let admin = app.register("admin").await;
        let user = app.register("user").await;
        app.call(
            Method::POST,
            "/api/v1/tags/cat/aliases",
            Some(&admin),
            Some(serde_json::json!({ "alias": "kitty" })),
        )
        .await;
        app.call(
            Method::POST,
            "/api/v1/tags/cat/implications",
            Some(&admin),
            Some(serde_json::json!({ "implies": "animal" })),
        )
        .await;
        let a = app.upload_png(&admin, 1, "cat sky").await;
        let b = app.upload_png(&admin, 2, "sky old").await;
        let c = app.upload_png(&user, 3, "sky").await;
        let gone = app.upload_png(&admin, 4, "sky").await;
        app.call(
            Method::DELETE,
            &format!("/api/v1/posts/{gone}"),
            Some(&admin),
            None,
        )
        .await;

        let r = app
            .call(
                Method::POST,
                "/api/v1/posts/bulk",
                Some(&user),
                Some(serde_json::json!({
                    "ids": [a, b, c, gone, 999_999, a],
                    "add_tags": ["Kitty", "night"],
                    "remove_tags": ["old", "sky"],
                    "rating": "questionable",
                })),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
        assert_eq!(r.json(), serde_json::json!({ "updated": 3, "skipped": 2 }));
        for id in [a, b, c] {
            let p = app.get(&format!("/api/v1/posts/{id}"), &user).await.json();
            assert_eq!(
                p["tags"],
                serde_json::json!(["animal", "cat", "night"]),
                "{id}"
            );
            assert_eq!(p["rating"], "questionable");
        }
        // The deleted post is untouched, and counts follow.
        let p = app
            .get(&format!("/api/v1/posts/{gone}"), &admin)
            .await
            .json();
        assert_eq!(p["tags"], serde_json::json!(["sky"]));
        let sky = app.get("/api/v1/tags/sky", &user).await.json();
        assert_eq!(sky["tag"]["post_count"], 0);

        // Removing an alias removes its tag; implied tags come back while cat stays.
        let r = app
            .call(
                Method::POST,
                "/api/v1/posts/bulk",
                Some(&user),
                Some(serde_json::json!({ "ids": [a], "remove_tags": ["kitty", "animal"] })),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK);
        let p = app.get(&format!("/api/v1/posts/{a}"), &user).await.json();
        assert_eq!(p["tags"], serde_json::json!(["night"]));

        // Deleting: only your own posts unless you're an admin.
        let r = app
            .call(
                Method::POST,
                "/api/v1/posts/bulk",
                Some(&user),
                Some(serde_json::json!({ "ids": [a, c], "delete": true })),
            )
            .await;
        assert_eq!(r.json(), serde_json::json!({ "updated": 1, "skipped": 1 }));
        let r = app
            .call(
                Method::POST,
                "/api/v1/posts/bulk",
                Some(&admin),
                Some(serde_json::json!({ "ids": [a, b], "delete": true })),
            )
            .await;
        assert_eq!(r.json(), serde_json::json!({ "updated": 2, "skipped": 0 }));

        for body in [
            serde_json::json!({ "ids": [] , "rating": "general" }),
            serde_json::json!({ "ids": [a] }),
            serde_json::json!({ "ids": [a], "delete": true, "rating": "general" }),
            serde_json::json!({ "ids": (1..=501).collect::<Vec<i64>>(), "rating": "general" }),
            serde_json::json!({ "ids": [a], "add_tags": ["-bad"] }),
        ] {
            let r = app
                .call(
                    Method::POST,
                    "/api/v1/posts/bulk",
                    Some(&admin),
                    Some(body.clone()),
                )
                .await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}");
        }
        app.finish().await;
    }
}
