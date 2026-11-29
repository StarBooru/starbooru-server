//! Typed client for the StarBooru HTTP API.
//!
//! Works on native targets (rustls) and on `wasm32-unknown-unknown`
//! (browser `fetch`), so the web, desktop and Android apps share it.

mod chunked;
#[cfg(not(target_arch = "wasm32"))]
mod roots;

pub use chunked::FileUpload;
use reqwest::{Method, RequestBuilder, StatusCode, header};
use serde::Serialize;
use serde::de::DeserializeOwned;
use starbooru_core::{
    API_PREFIX, AdminUser, AliasRequest, ApiError, ApiKey, AuthResponse, Backup, BackupSchedule,
    Backups, BulkEdit, BulkResult, CreatedApiKey, Credentials, DismissDuplicates, Duplicates,
    Explore, Figure, FiguresUpdate, Identity, ImplicationRequest, ImportBatch, ImportJob,
    ImportRequest, LibraryCheck, LibraryFailure, LibraryImport, LibraryRetry, LibrarySite,
    MediaEdit, Neighbors, NewApiKey, NewShare, OidcBegin, OidcFinish, OidcStart, PasswordChange,
    PasswordReset, Post, PostPage, PostUpdate, PurgeResult, Rating, RelatedPosts, RemotePage,
    RemoteSearch, ResolveDuplicates, RevokeResult, SaveSearchRequest, SavedSearch, ServerInfo,
    ServerSettings, ServerStats, SessionInfo, Share, ShareUpdate, SharedView, SharingSettings,
    SignInMethods, Tag, TagCorrection, TagDetail, TagOrder, TagUpdate, Usage, User, UserUpdate,
    VoteRequest,
};
use starbooru_core::{
    AiAdminStatus, AiGeneralUpdate, AiStatus, AiTestResult, AiTool, AiToolUpdate, AnalysisQueue,
    BooruAccount, PanelTranslation, RemotePost, RemotePostQuery, RemoteTag, RemoteTagQuery,
    SaveBooruAccount, SaveRemoteSearch, SavedRemoteSearch, TagSuggestions, TranslateRequest,
    Translation, UpdateInstall, UpdateSettings, UpdateStatus,
};
use starbooru_core::{
    AvatarCrop, CategoryUpdate, ForumCategory, ForumPost, ForumPostBody, ForumThread, NewCategory,
    NewThread, Profile, ProfileUpdate, TagRemovalPage, TagVoteRequest, ThreadPage, ThreadUpdate,
    ThreadView,
};
use starbooru_core::{Blacklist, FoundPeople, FranchisePage, Home, PeoplePage, PeopleQuery};
use starbooru_core::{Mode, ModePreview, ModeSwitch, ModeSwitched, ScoreKind, ScorePreview};
use std::time::Duration;
use thiserror::Error;
use url::Url;

/// How many times a rate-limited request is sent again before giving up.
const RATE_LIMIT_RETRIES: u32 = 2;
/// A longer `Retry-After` than this is returned to the caller instead of
/// waited out, so the UI never hangs on one request.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);
/// How long to wait before sending a read again after it never reached the
/// server, one entry per try. A phone that just woke up or changed network
/// fails the first request on its old connection, and the next one works.
const RECONNECT_WAITS: [Duration; 2] = [Duration::from_millis(300), Duration::from_secs(1)];
/// How long a connection may take to open. Without a limit a server that isn't
/// there keeps a page waiting for minutes, until the system gives up.
#[cfg(not(target_arch = "wasm32"))]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a connection in use is checked, and how long it has to answer.
/// A connection that died without a word (Wi-Fi to mobile data, a sleeping
/// phone) is dropped after these, and the request fails instead of hanging.
#[cfg(not(target_arch = "wasm32"))]
const KEEP_ALIVE_EVERY: Duration = Duration::from_secs(20);
#[cfg(not(target_arch = "wasm32"))]
const KEEP_ALIVE_ANSWER: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid server URL: {0}")]
    InvalidUrl(String),
    #[error("network error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("{}", .error.message)]
    Api { status: u16, error: ApiError },
    /// HTTP 429 that is still there after the automatic retries.
    /// `retry_after` is in seconds when the server sent one.
    #[error("{}", rate_limited_message(*.retry_after))]
    RateLimited { retry_after: Option<u64> },
    /// A download was bigger than the caller allowed.
    #[error("the file is larger than {limit} bytes")]
    TooLarge { limit: u64 },
    /// Writing a download to disk failed.
    #[error("cannot save the file: {0}")]
    Io(#[from] std::io::Error),
    /// Reading a file to upload failed.
    #[error("cannot read the file: {0}")]
    Read(String),
}

impl ClientError {
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, ClientError::Api { status: 401, .. })
    }

    /// Stable error code from the server, if this is an API error.
    pub fn code(&self) -> Option<&str> {
        match self {
            ClientError::Api { error, .. } => Some(&error.code),
            _ => None,
        }
    }
}

fn rate_limited_message(retry_after: Option<u64>) -> String {
    match retry_after.map(|s| s.div_ceil(60)) {
        None => "too many requests, try again later".to_owned(),
        Some(0 | 1) => "too many attempts, try again in a minute".to_owned(),
        Some(m) => format!("too many attempts, try again in {m} minutes"),
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

/// One file to upload, already read into memory.
pub struct Upload {
    pub file_name: String,
    pub bytes: Vec<u8>,
    pub tags: Vec<String>,
    /// `None` when nobody chose one: the AI rates the post when it tags it,
    /// else it is safe.
    pub rating: Option<Rating>,
    pub source: Option<String>,
    /// Whether AI tags the post. `None` leaves it to the server's setting.
    pub autotag: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct Client {
    http: reqwest::Client,
    base: Url,
    token: Option<String>,
    /// A guest's own blacklist, entries separated by spaces.
    exclude: Option<String>,
}

/// Native builds name themselves generically (app, version and OS) so the
/// server can label the session; browsers send their own User-Agent.
#[cfg(not(target_arch = "wasm32"))]
fn http_client() -> Result<reqwest::Client> {
    let agent = format!(
        "{}/{} ({})",
        starbooru_core::agent::APP_AGENT,
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS
    );
    let builder = reqwest::Client::builder()
        .user_agent(agent)
        .connect_timeout(CONNECT_TIMEOUT)
        .tcp_keepalive(KEEP_ALIVE_EVERY)
        .http2_keep_alive_interval(KEEP_ALIVE_EVERY)
        .http2_keep_alive_timeout(KEEP_ALIVE_ANSWER);
    // Android's platform verifier needs JNI setup the app doesn't do;
    // trust the system's CA folder instead (see `roots`).
    #[cfg(target_os = "android")]
    let builder = builder.tls_certs_only(roots::first_store(&roots::ANDROID_CA_DIRS));
    Ok(builder.build()?)
}

#[cfg(target_arch = "wasm32")]
fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::new())
}

impl Client {
    /// `base_url` is the instance root, e.g. `https://booru.example.com`.
    pub fn new(base_url: &str) -> Result<Self> {
        let trimmed = base_url.trim().trim_end_matches('/');
        let base = Url::parse(&format!("{trimmed}/"))
            .map_err(|e| ClientError::InvalidUrl(format!("{base_url}: {e}")))?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(ClientError::InvalidUrl(format!(
                "{base_url}: only http and https are supported"
            )));
        }
        Ok(Self {
            http: http_client()?,
            base,
            token: None,
            exclude: None,
        })
    }

    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token;
        self
    }

    /// For a guest of a public server: the device's own blacklist, sent
    /// with the reads of posts as `exclude` (at most
    /// `blacklist::MAX_EXCLUDE` entries). `None` leaves the server's
    /// default; an empty list hides nothing. Signed in, the account's own
    /// list applies and this isn't sent.
    pub fn with_guest_blacklist(mut self, entries: Option<&[String]>) -> Self {
        self.exclude = entries.map(|e| e.join(" "));
        self
    }

    /// Adds the guest's blacklist to a read of posts.
    fn excluding(&self, req: RequestBuilder) -> RequestBuilder {
        match (&self.token, &self.exclude) {
            (None, Some(exclude)) => req.query(&[("exclude", exclude)]),
            _ => req,
        }
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn base_url(&self) -> &str {
        self.base.as_str().trim_end_matches('/')
    }

    /// Resolves a server-relative URL (e.g. a post's `file_url`).
    pub fn absolute(&self, path: &str) -> String {
        self.base
            .join(path.trim_start_matches('/'))
            .map(String::from)
            .unwrap_or_else(|_| path.to_owned())
    }

    /// Downloads a signed media path as the API returned it
    /// (`/media/…?exp=…&sig=…`) from this server, up to `max_bytes`. The
    /// signature is the permission, so the token is not sent.
    pub async fn media_bytes(&self, path: &str, max_bytes: u64) -> Result<Vec<u8>> {
        if !path.starts_with("/media/") {
            return Err(ClientError::InvalidUrl(format!("{path}: not a media path")));
        }
        let too_large = ClientError::TooLarge { limit: max_bytes };
        #[allow(unused_mut, reason = "read in chunks natively only")]
        let mut resp = self.signed(path).await?;
        if resp.content_length().is_some_and(|n| n > max_bytes) {
            return Err(too_large);
        }
        // Natively, stop reading once past the limit, whatever the length
        // said. The browser has no chunked reads.
        #[cfg(not(target_arch = "wasm32"))]
        let body = {
            let mut body = Vec::new();
            while let Some(chunk) = resp.chunk().await? {
                if body.len().saturating_add(chunk.len()) as u64 > max_bytes {
                    return Err(too_large);
                }
                body.extend_from_slice(&chunk);
            }
            body
        };
        #[cfg(target_arch = "wasm32")]
        let body = resp.bytes().await?.to_vec();
        if body.len() as u64 > max_bytes {
            return Err(too_large);
        }
        Ok(body)
    }

    /// Saves a signed media or backup path (`/media/…`, `/backups/…`) as
    /// `dest`, streaming it through `<dest>.part`. Returns the size.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn download_to(&self, path: &str, dest: &std::path::Path) -> Result<u64> {
        use tokio::io::AsyncWriteExt;
        if !path.starts_with("/media/") && !path.starts_with("/backups/") {
            return Err(ClientError::InvalidUrl(format!("{path}: not a download")));
        }
        let mut resp = self.signed(path).await?;
        let mut part = dest.as_os_str().to_owned();
        part.push(".part");
        let part = std::path::PathBuf::from(part);
        let written = async {
            let mut file = tokio::fs::File::create(&part).await?;
            let mut size = 0u64;
            while let Some(chunk) = resp.chunk().await? {
                file.write_all(&chunk).await?;
                size = size.saturating_add(chunk.len() as u64);
            }
            file.flush().await?;
            file.sync_all().await?;
            tokio::fs::rename(&part, dest).await?;
            Ok(size)
        }
        .await;
        if written.is_err() {
            let _ = tokio::fs::remove_file(&part).await;
        }
        written
    }

    /// GETs a signed path. The signature is the permission, so the token
    /// is not sent.
    async fn signed(&self, path: &str) -> Result<reqwest::Response> {
        send_patiently(self.http.get(self.absolute(path))).await
    }

    fn request(&self, method: Method, path: &str) -> Result<RequestBuilder> {
        let url = self
            .base
            .join(&format!("{}{path}", API_PREFIX.trim_start_matches('/')))
            .map_err(|e| ClientError::InvalidUrl(e.to_string()))?;
        let mut req = self.http.request(method, url);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        Ok(req)
    }

    async fn send<T: DeserializeOwned>(req: RequestBuilder) -> Result<T> {
        let resp = send_patiently(req).await?;
        Ok(resp.json().await?)
    }

    async fn send_empty(req: RequestBuilder) -> Result<()> {
        send_patiently(req).await?;
        Ok(())
    }

    async fn json<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &B,
    ) -> Result<T> {
        Self::send(self.request(method, path)?.json(body)).await
    }

    pub async fn info(&self) -> Result<ServerInfo> {
        Self::send(self.request(Method::GET, "/info")?).await
    }

    pub async fn login(&self, creds: &Credentials) -> Result<AuthResponse> {
        self.json(Method::POST, "/auth/login", creds).await
    }

    pub async fn register(&self, creds: &Credentials) -> Result<AuthResponse> {
        self.json(Method::POST, "/auth/register", creds).await
    }

    pub async fn logout(&self) -> Result<()> {
        Self::send_empty(self.request(Method::POST, "/auth/logout")?).await
    }

    /// Starts a sign-in with the server's identity provider. The browser
    /// goes to `url`; the provider's answer comes back to `return_to` as an
    /// `oidc_code` (or `oidc_error`) query parameter, which
    /// [`Self::oidc_finish`] redeems together with the `handle`.
    pub async fn oidc_begin(&self, return_to: &str) -> Result<OidcStart> {
        let body = OidcBegin {
            return_to: return_to.to_owned(),
        };
        self.json(Method::POST, "/auth/oidc/begin", &body).await
    }

    /// Like [`Self::oidc_begin`], to add the provider sign-in to the
    /// signed-in account with [`Self::oidc_link`].
    pub async fn oidc_begin_link(&self, return_to: &str) -> Result<OidcStart> {
        let body = OidcBegin {
            return_to: return_to.to_owned(),
        };
        self.json(Method::POST, "/auth/oidc/begin-link", &body)
            .await
    }

    pub async fn oidc_finish(&self, finish: &OidcFinish) -> Result<AuthResponse> {
        self.json(Method::POST, "/auth/oidc/finish", finish).await
    }

    pub async fn oidc_link(&self, finish: &OidcFinish) -> Result<Identity> {
        self.json(Method::POST, "/auth/oidc/link", finish).await
    }

    /// Whether the account has a password, and its provider sign-ins.
    pub async fn sign_in_methods(&self) -> Result<SignInMethods> {
        Self::send(self.request(Method::GET, "/auth/identities")?).await
    }

    pub async fn unlink_identity(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/auth/identities/{id}"))?).await
    }

    /// Needs the current password, if the account has one; signs out every
    /// other session.
    pub async fn change_password(&self, current: &str, new: &str) -> Result<()> {
        let body = PasswordChange {
            current: current.to_owned(),
            new: new.to_owned(),
        };
        Self::send_empty(self.request(Method::PUT, "/auth/password")?.json(&body)).await
    }

    pub async fn sessions(&self) -> Result<Vec<SessionInfo>> {
        Self::send(self.request(Method::GET, "/auth/sessions")?).await
    }

    pub async fn revoke_session(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/auth/sessions/{id}"))?).await
    }

    /// Signs out everywhere but here.
    pub async fn revoke_other_sessions(&self) -> Result<RevokeResult> {
        Self::send(self.request(Method::DELETE, "/auth/sessions")?).await
    }

    /// The caller's API keys. Needs a sign-in session, not a key.
    pub async fn api_keys(&self) -> Result<Vec<ApiKey>> {
        Self::send(self.request(Method::GET, "/keys")?).await
    }

    /// The answer holds the only copy of the new key's token.
    pub async fn create_api_key(&self, key: &NewApiKey) -> Result<CreatedApiKey> {
        self.json(Method::POST, "/keys", key).await
    }

    pub async fn delete_api_key(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/keys/{id}"))?).await
    }

    /// The caller's share links, newest first.
    pub async fn shares(&self) -> Result<Vec<Share>> {
        Self::send(self.request(Method::GET, "/shares")?).await
    }

    pub async fn create_share(&self, share: &NewShare) -> Result<Share> {
        self.json(Method::POST, "/shares", share).await
    }

    /// Changes one of the caller's links; the answer is the link as kept.
    pub async fn update_share(&self, id: i64, update: &ShareUpdate) -> Result<Share> {
        self.json(Method::PATCH, &format!("/shares/{id}"), update)
            .await
    }

    /// The account's defaults for its share links.
    pub async fn sharing(&self) -> Result<SharingSettings> {
        Self::send(self.request(Method::GET, "/auth/sharing")?).await
    }

    pub async fn set_sharing(&self, settings: &SharingSettings) -> Result<SharingSettings> {
        self.json(Method::PUT, "/auth/sharing", settings).await
    }

    /// Stops the link working at once.
    pub async fn delete_share(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/shares/{id}"))?).await
    }

    /// What a share link shows; needs no account.
    pub async fn shared(&self, token: &str) -> Result<SharedView> {
        Self::send(self.request(Method::GET, &format!("/shared/{}", segment(token)))?).await
    }

    pub async fn me(&self) -> Result<User> {
        Self::send(self.request(Method::GET, "/auth/me")?).await
    }

    /// What the signed-in account has uploaded, against its storage limit.
    pub async fn usage(&self) -> Result<Usage> {
        Self::send(self.request(Method::GET, "/auth/usage")?).await
    }

    pub async fn admin_stats(&self) -> Result<ServerStats> {
        Self::send(self.request(Method::GET, "/admin/stats")?).await
    }

    pub async fn admin_settings(&self) -> Result<ServerSettings> {
        Self::send(self.request(Method::GET, "/admin/settings")?).await
    }

    pub async fn set_admin_settings(&self, settings: &ServerSettings) -> Result<ServerSettings> {
        self.json(Method::PUT, "/admin/settings", settings).await
    }

    /// Whether the server offers AI features.
    pub async fn ai_status(&self) -> Result<AiStatus> {
        Self::send(self.request(Method::GET, "/ai")?).await
    }

    /// The caller's new posts the AI is still looking at, and how long it
    /// takes here.
    pub async fn analyzing(&self) -> Result<AnalysisQueue> {
        Self::send(self.request(Method::GET, "/ai/analyzing")?).await
    }

    /// Tags an AI model suggests for a post. The post is not changed.
    pub async fn suggest_tags(&self, id: i64) -> Result<TagSuggestions> {
        Self::send(self.request(Method::POST, &format!("/posts/{id}/suggest-tags"))?).await
    }

    /// The people an AI model finds in a post's picture, each with a face
    /// box and a preview of its crop. The post is not changed: saving them
    /// is [`Client::set_figures`].
    pub async fn find_people(&self, id: i64) -> Result<FoundPeople> {
        Self::send(self.request(Method::POST, &format!("/posts/{id}/find-people"))?).await
    }

    /// Translates the text in a post's image (OCR) into the language with
    /// BCP 47 code `to`, through the server's AI provider.
    pub async fn translate_text(&self, id: i64, to: &str) -> Result<Translation> {
        let req = TranslateRequest { to: to.to_owned() };
        self.json(Method::POST, &format!("/posts/{id}/translate"), &req)
            .await
    }

    /// The translated text kept for a post's image, one per language.
    pub async fn panel_translations(&self, id: i64) -> Result<Vec<PanelTranslation>> {
        Self::send(self.request(Method::GET, &format!("/posts/{id}/translations"))?).await
    }

    /// Reads and translates the text in a post's image (comic and manga
    /// panels) into `to`; the server keeps the result. Sends the image to
    /// the server's translation model.
    pub async fn translate_panels(&self, id: i64, to: &str) -> Result<PanelTranslation> {
        let req = TranslateRequest { to: to.to_owned() };
        self.json(Method::POST, &format!("/posts/{id}/translations"), &req)
            .await
    }

    /// Every AI tool, this machine and what can run on it.
    pub async fn admin_ai(&self) -> Result<AiAdminStatus> {
        Self::send(self.request(Method::GET, "/admin/ai")?).await
    }

    /// The settings all AI tools share.
    pub async fn set_ai_general(&self, update: &AiGeneralUpdate) -> Result<AiAdminStatus> {
        self.json(Method::PUT, "/admin/ai", update).await
    }

    /// How one AI tool runs. A model it needs starts downloading.
    pub async fn set_ai_tool(&self, tool: AiTool, update: &AiToolUpdate) -> Result<AiAdminStatus> {
        let path = format!("/admin/ai/tools/{}", tool.as_str());
        self.json(Method::PUT, &path, update).await
    }

    /// Whether a tool's API answers.
    pub async fn test_ai_tool(&self, tool: AiTool) -> Result<AiTestResult> {
        let path = format!("/admin/ai/tools/{}/test", tool.as_str());
        Self::send(self.request(Method::POST, &path)?).await
    }

    /// Starts downloading a built-in model.
    pub async fn install_ai_model(&self, id: &str) -> Result<AiAdminStatus> {
        let path = format!("/admin/ai/models/{id}/install");
        Self::send(self.request(Method::POST, &path)?).await
    }

    /// Removes a built-in model.
    pub async fn uninstall_ai_model(&self, id: &str) -> Result<AiAdminStatus> {
        let path = format!("/admin/ai/models/{id}");
        Self::send(self.request(Method::DELETE, &path)?).await
    }

    pub async fn admin_users(&self) -> Result<Vec<AdminUser>> {
        Self::send(self.request(Method::GET, "/admin/users")?).await
    }

    pub async fn update_user(&self, id: i64, update: &UserUpdate) -> Result<AdminUser> {
        self.json(Method::PATCH, &format!("/admin/users/{id}"), update)
            .await
    }

    /// Signs that account out everywhere.
    pub async fn reset_user_password(&self, id: i64, new: &str) -> Result<()> {
        let body = PasswordReset {
            new: new.to_owned(),
        };
        let req = self
            .request(Method::POST, &format!("/admin/users/{id}/password"))?
            .json(&body);
        Self::send_empty(req).await
    }

    pub async fn delete_user(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/admin/users/{id}"))?).await
    }

    /// The database backups, with signed download links (see [`Self::absolute`]).
    pub async fn backups(&self) -> Result<Backups> {
        Self::send(self.request(Method::GET, "/admin/backups")?).await
    }

    /// Answers once the backup is written, which takes a while on a large
    /// collection.
    pub async fn create_backup(&self) -> Result<Backup> {
        Self::send(self.request(Method::POST, "/admin/backups")?).await
    }

    pub async fn set_backup_schedule(&self, schedule: &BackupSchedule) -> Result<BackupSchedule> {
        self.json(Method::PUT, "/admin/backups/schedule", schedule)
            .await
    }

    pub async fn delete_backup(&self, name: &str) -> Result<()> {
        let path = format!("/admin/backups/{}", segment(name));
        Self::send_empty(self.request(Method::DELETE, &path)?).await
    }

    /// The version running, the newest release, how this server updates and
    /// the update under way or the last one's result. Admins only.
    pub async fn update_status(&self) -> Result<UpdateStatus> {
        Self::send(self.request(Method::GET, "/admin/updates")?).await
    }

    /// Asks for the newest release now. The server allows one a minute;
    /// sooner is `RateLimited`.
    pub async fn check_for_updates(&self) -> Result<UpdateStatus> {
        Self::send(self.request(Method::POST, "/admin/updates/check")?).await
    }

    /// Checks for new releases and automatic updates.
    pub async fn set_update_settings(&self, settings: &UpdateSettings) -> Result<UpdateStatus> {
        self.json(Method::PUT, "/admin/updates/settings", settings)
            .await
    }

    /// Starts installing the newest release and answers at once. Follow it
    /// with [`Self::update_status`]: the server goes away for a moment while
    /// it restarts, and its `version` in [`Self::info`] changes after.
    pub async fn install_update(&self, install: &UpdateInstall) -> Result<UpdateStatus> {
        self.json(Method::POST, "/admin/updates/install", install)
            .await
    }

    /// What switching to `to` would delete and convert. Admins only.
    pub async fn mode_preview(&self, to: Mode) -> Result<ModePreview> {
        let req = self
            .request(Method::GET, "/admin/mode/preview")?
            .query(&[("to", to.as_str())]);
        Self::send(req).await
    }

    /// Switches between private and public, after a backup unless
    /// `switch.backup` is false. Answers once it is done. Needs a sign-in
    /// session, not an API key.
    pub async fn switch_mode(&self, switch: &ModeSwitch) -> Result<ModeSwitched> {
        self.json(Method::POST, "/admin/mode", switch).await
    }

    /// What changing the score kind to `to` with `set_admin_settings` would
    /// convert and delete. Admins only.
    pub async fn score_preview(&self, to: ScoreKind) -> Result<ScorePreview> {
        let req = self
            .request(Method::GET, "/admin/scores/preview")?
            .query(&[("to", to.as_str())]);
        Self::send(req).await
    }

    /// One page of the results of search `query`. A `seed` shuffles
    /// `order:random` the same way on every page; other orders ignore it.
    pub async fn search_posts(
        &self,
        query: &str,
        seed: Option<i64>,
        page: u32,
        limit: u32,
    ) -> Result<PostPage> {
        let mut req = self.request(Method::GET, "/posts")?.query(&[
            ("q", query.to_owned()),
            ("page", page.to_string()),
            ("limit", limit.to_string()),
        ]);
        if let Some(seed) = seed {
            req = req.query(&[("seed", seed)]);
        }
        Self::send(self.excluding(req)).await
    }

    /// One post. One the reader's blacklist matches still comes, with the
    /// entries it matches in `blacklisted`.
    pub async fn post(&self, id: i64) -> Result<Post> {
        let req = self.request(Method::GET, &format!("/posts/{id}"))?;
        Self::send(self.excluding(req)).await
    }

    /// The posts before and after `id` in the results of search `query`,
    /// shuffled with `seed` for `order:random`.
    pub async fn neighbors(&self, id: i64, query: &str, seed: Option<i64>) -> Result<Neighbors> {
        let mut req = self
            .request(Method::GET, &format!("/posts/{id}/neighbors"))?
            .query(&[("q", query)]);
        if let Some(seed) = seed {
            req = req.query(&[("seed", seed)]);
        }
        Self::send(self.excluding(req)).await
    }

    /// Up to `limit` posts like `id`, most alike first.
    pub async fn related(&self, id: i64, limit: u32) -> Result<RelatedPosts> {
        let req = self
            .request(Method::GET, &format!("/posts/{id}/related"))?
            .query(&[("limit", limit)]);
        Self::send(self.excluding(req)).await
    }

    /// The account's blacklist; for a guest, the server's default.
    pub async fn blacklist(&self) -> Result<Blacklist> {
        Self::send(self.request(Method::GET, "/auth/blacklist")?).await
    }

    /// Replaces the account's blacklist: tags, and ratings as
    /// `rating:explicit`. The answer has the names as kept, aliases
    /// resolved.
    pub async fn set_blacklist(&self, entries: &[String]) -> Result<Blacklist> {
        let body = Blacklist {
            entries: entries.to_vec(),
        };
        self.json(Method::PUT, "/auth/blacklist", &body).await
    }

    /// The home page: its title and line, and its background unless it is
    /// off or this is a private server and nobody is signed in.
    pub async fn home(&self) -> Result<Home> {
        let req = self.request(Method::GET, "/home")?;
        Self::send(self.excluding(req)).await
    }

    pub async fn update_post(&self, id: i64, update: &PostUpdate) -> Result<Post> {
        self.json(Method::PATCH, &format!("/posts/{id}"), update)
            .await
    }

    /// Replaces the people in a post (their kinds and tags by slot). The
    /// post's tags follow, count tags like `1girl` included.
    pub async fn set_figures(&self, id: i64, figures: Vec<Figure>) -> Result<Post> {
        self.json(
            Method::PUT,
            &format!("/posts/{id}/figures"),
            &FiguresUpdate { figures },
        )
        .await
    }

    /// Tags, rating or deletion for many posts at once.
    pub async fn bulk_edit(&self, edit: &BulkEdit) -> Result<BulkResult> {
        self.json(Method::POST, "/posts/bulk", edit).await
    }

    pub async fn delete_post(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/posts/{id}"))?).await
    }

    /// Reads the text in a post's image again (OCR) and returns the post
    /// with it.
    pub async fn rescan_ocr(&self, id: i64) -> Result<Post> {
        Self::send(self.request(Method::POST, &format!("/posts/{id}/ocr"))?).await
    }

    pub async fn restore_post(&self, id: i64) -> Result<Post> {
        Self::send(self.request(Method::POST, &format!("/posts/{id}/restore"))?).await
    }

    /// Permanently deletes a post that is already in the recycle bin.
    pub async fn purge_post(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::POST, &format!("/posts/{id}/purge"))?).await
    }

    /// Admins: purges every post in the recycle bin.
    pub async fn empty_trash(&self) -> Result<PurgeResult> {
        Self::send(self.request(Method::POST, "/trash/empty")?).await
    }

    /// Saves a turned, flipped, cropped or trimmed copy as a new post.
    pub async fn edit_post(&self, id: i64, edit: &MediaEdit) -> Result<Post> {
        self.json(Method::POST, &format!("/posts/{id}/edit"), edit)
            .await
    }

    /// A like (1), a dislike (-1), or no vote (0). On a server that counts
    /// stars, a like gives 5 and a dislike 1.
    pub async fn vote(&self, id: i64, value: i16) -> Result<Post> {
        self.json(
            Method::PUT,
            &format!("/posts/{id}/vote"),
            &VoteRequest::like(value),
        )
        .await
    }

    /// 1 to 5 stars, or 0 to remove the vote, where `ServerInfo::score_kind`
    /// is stars.
    pub async fn vote_stars(&self, id: i64, stars: u8) -> Result<Post> {
        self.json(
            Method::PUT,
            &format!("/posts/{id}/vote"),
            &VoteRequest::stars(stars),
        )
        .await
    }

    pub async fn upload(&self, upload: Upload) -> Result<Post> {
        let file = reqwest::multipart::Part::bytes(upload.bytes).file_name(upload.file_name);
        let mut form = reqwest::multipart::Form::new()
            .part("file", file)
            .text("tags", upload.tags.join(" "));
        if let Some(rating) = upload.rating {
            form = form.text("rating", rating.as_str());
        }
        if let Some(source) = upload.source {
            form = form.text("source", source);
        }
        if let Some(autotag) = upload.autotag {
            form = form.text("autotag", autotag.to_string());
        }
        Self::send(self.request(Method::POST, "/posts")?.multipart(form)).await
    }

    /// Asks the server to download `request.url` and add it as a post.
    pub async fn import_url(&self, request: &ImportRequest) -> Result<Post> {
        self.json(Method::POST, "/posts/import", request).await
    }

    /// Queues addresses for the server to download in the background; the
    /// import goes on when this app is closed. Follow it with [`Client::imports`].
    pub async fn queue_imports(&self, items: Vec<ImportRequest>) -> Result<Vec<ImportJob>> {
        self.json(Method::POST, "/imports", &ImportBatch { items })
            .await
    }

    /// Background imports still waiting or running, and those finished in the
    /// last day, newest first.
    pub async fn imports(&self) -> Result<Vec<ImportJob>> {
        Self::send(self.request(Method::GET, "/imports")?).await
    }

    /// Cancels a waiting import or hides a finished one.
    pub async fn delete_import(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/imports/{id}"))?).await
    }

    /// Hides finished imports.
    pub async fn clear_imports(&self) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, "/imports")?).await
    }

    /// One page of a search on another booru, fetched by the server. Import
    /// a result with [`Client::import_url`].
    pub async fn remote_search(&self, search: &RemoteSearch) -> Result<RemotePage> {
        self.json(Method::POST, "/remote/search", search).await
    }

    /// Tags on another site that start with `term`, for its search box.
    pub async fn remote_tags(&self, query: &RemoteTagQuery) -> Result<Vec<RemoteTag>> {
        self.json(Method::POST, "/remote/tags", query).await
    }

    /// One post on another site in full, from a link to it.
    pub async fn remote_post(&self, url: &str) -> Result<RemotePost> {
        let query = RemotePostQuery {
            url: url.to_owned(),
        };
        self.json(Method::POST, "/remote/post", &query).await
    }

    /// The searches on other sites the user kept, by name.
    pub async fn remote_searches(&self) -> Result<Vec<SavedRemoteSearch>> {
        Self::send(self.request(Method::GET, "/remote/searches")?).await
    }

    pub async fn save_remote_search(&self, search: &SaveRemoteSearch) -> Result<SavedRemoteSearch> {
        self.json(Method::POST, "/remote/searches", search).await
    }

    pub async fn delete_remote_search(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/remote/searches/{id}"))?).await
    }

    /// The accounts on other boorus saved on the server, without their keys.
    pub async fn booru_accounts(&self) -> Result<Vec<BooruAccount>> {
        Self::send(self.request(Method::GET, "/remote/accounts")?).await
    }

    /// Saves the account for a site on the server, which keeps its key
    /// encrypted and uses it for that site from then on.
    pub async fn save_booru_account(&self, account: &SaveBooruAccount) -> Result<BooruAccount> {
        self.json(Method::PUT, "/remote/accounts", account).await
    }

    pub async fn delete_booru_account(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/remote/accounts/{id}"))?).await
    }

    /// Reads a site's first page to see that it answers and how much it has.
    pub async fn check_library(&self, site: &LibrarySite) -> Result<LibraryCheck> {
        self.json(Method::POST, "/library-imports/check", site)
            .await
    }

    /// Starts moving a whole library over; it goes on when this app is closed.
    pub async fn start_library_import(&self, site: &LibrarySite) -> Result<LibraryImport> {
        self.json(Method::POST, "/library-imports", site).await
    }

    /// The signed-in user's library imports, newest first.
    pub async fn library_imports(&self) -> Result<Vec<LibraryImport>> {
        Self::send(self.request(Method::GET, "/library-imports")?).await
    }

    /// Stops an import at the post it has reached.
    pub async fn stop_library_import(&self, id: i64) -> Result<LibraryImport> {
        let path = format!("/library-imports/{id}/stop");
        Self::send(self.request(Method::POST, &path)?).await
    }

    /// Reads the site again, downloading what's missing or failed. An import
    /// doesn't keep its key once it ends, so the key comes along again.
    pub async fn retry_library_import(
        &self,
        id: i64,
        account: &LibraryRetry,
    ) -> Result<LibraryImport> {
        let path = format!("/library-imports/{id}/retry");
        self.json(Method::POST, &path, account).await
    }

    /// Forgets a finished import. The posts it brought stay.
    pub async fn delete_library_import(&self, id: i64) -> Result<()> {
        let path = format!("/library-imports/{id}");
        Self::send_empty(self.request(Method::DELETE, &path)?).await
    }

    /// The posts an import couldn't bring, with the reason for each.
    pub async fn library_failures(&self, id: i64) -> Result<Vec<LibraryFailure>> {
        let path = format!("/library-imports/{id}/failures");
        Self::send(self.request(Method::GET, &path)?).await
    }

    /// The signed-in user's saved searches, by name.
    pub async fn saved_searches(&self) -> Result<Vec<SavedSearch>> {
        Self::send(self.request(Method::GET, "/searches")?).await
    }

    pub async fn save_search(&self, name: &str, query: &str) -> Result<SavedSearch> {
        let body = SaveSearchRequest {
            name: name.to_owned(),
            query: query.to_owned(),
        };
        self.json(Method::POST, "/searches", &body).await
    }

    pub async fn delete_search(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/searches/{id}"))?).await
    }

    /// Trending posts and tags over the last `days`, narrowed by `query`.
    pub async fn explore(&self, days: u32, query: &str) -> Result<Explore> {
        let req = self
            .request(Method::GET, "/explore")?
            .query(&[("days", days.to_string()), ("q", query.to_owned())]);
        Self::send(self.excluding(req)).await
    }

    /// One page of the collection's people (its characters), each with their
    /// posts, franchise and a face or thumbnail to show.
    pub async fn people(&self, query: &PeopleQuery) -> Result<PeoplePage> {
        let mut req = self.request(Method::GET, "/people")?.query(&[
            ("q", query.q.clone()),
            ("order", query.order.as_str().to_owned()),
            ("page", query.page.to_string()),
            ("limit", query.limit.to_string()),
        ]);
        if let Some(franchise) = &query.franchise {
            req = req.query(&[("franchise", franchise)]);
        }
        Self::send(self.excluding(req)).await
    }

    /// One page of the franchises with people, the most people first,
    /// narrowed to names holding `q`.
    pub async fn franchises(&self, q: &str, page: u32, limit: u32) -> Result<FranchisePage> {
        let req = self.request(Method::GET, "/franchises")?.query(&[
            ("q", q.to_owned()),
            ("page", page.to_string()),
            ("limit", limit.to_string()),
        ]);
        Self::send(self.excluding(req)).await
    }

    /// Groups of posts that look alike, within `distance` bits.
    pub async fn duplicates(&self, distance: u32, limit: u32) -> Result<Duplicates> {
        let req = self
            .request(Method::GET, "/duplicates")?
            .query(&[("distance", distance), ("limit", limit)]);
        Self::send(req).await
    }

    /// Keeps one post of a group and moves the others to the recycle bin.
    pub async fn resolve_duplicates(&self, req: &ResolveDuplicates) -> Result<Post> {
        self.json(Method::POST, "/duplicates/resolve", req).await
    }

    /// Marks posts as not duplicates of each other.
    pub async fn dismiss_duplicates(&self, ids: Vec<i64>) -> Result<()> {
        Self::send_empty(
            self.request(Method::POST, "/duplicates/dismiss")?
                .json(&DismissDuplicates { ids }),
        )
        .await
    }

    /// Tag autocomplete: tags starting with `prefix`, most used first.
    pub async fn tags(&self, prefix: &str, limit: u32) -> Result<Vec<Tag>> {
        let req = self
            .request(Method::GET, "/tags")?
            .query(&[("q", prefix.to_owned()), ("limit", limit.to_string())]);
        Self::send(req).await
    }

    /// "Did you mean" for the unknown names in a whitespace-separated list.
    pub async fn tag_corrections(&self, names: &str) -> Result<Vec<TagCorrection>> {
        let req = self
            .request(Method::GET, "/tag-corrections")?
            .query(&[("q", names.to_owned())]);
        Self::send(req).await
    }

    /// One page of the tag list, optionally filtered by a name prefix.
    pub async fn tag_list(
        &self,
        prefix: &str,
        order: TagOrder,
        page: u32,
        limit: u32,
    ) -> Result<Vec<Tag>> {
        let order = match order {
            TagOrder::Count => "count",
            TagOrder::Name => "name",
        };
        let req = self.request(Method::GET, "/tags")?.query(&[
            ("q", prefix.to_owned()),
            ("order", order.to_owned()),
            ("page", page.to_string()),
            ("limit", limit.to_string()),
        ]);
        Self::send(req).await
    }

    /// A tag with its aliases and implications. An alias resolves to its tag.
    pub async fn tag(&self, name: &str) -> Result<TagDetail> {
        Self::send(self.request(Method::GET, &format!("/tags/{}", segment(name)))?).await
    }

    pub async fn update_tag(&self, name: &str, update: &TagUpdate) -> Result<Tag> {
        self.json(Method::PATCH, &format!("/tags/{}", segment(name)), update)
            .await
    }

    /// Admins: makes `alias` another name for the tag, merging an existing
    /// tag of that name into it.
    pub async fn add_alias(&self, name: &str, alias: &str) -> Result<TagDetail> {
        let body = AliasRequest {
            alias: alias.to_owned(),
        };
        self.json(
            Method::POST,
            &format!("/tags/{}/aliases", segment(name)),
            &body,
        )
        .await
    }

    pub async fn remove_alias(&self, name: &str, alias: &str) -> Result<TagDetail> {
        let path = format!("/tags/{}/aliases/{}", segment(name), segment(alias));
        Self::send(self.request(Method::DELETE, &path)?).await
    }

    /// Admins: every post tagged `name` also gets `implies`.
    pub async fn add_implication(&self, name: &str, implies: &str) -> Result<TagDetail> {
        let body = ImplicationRequest {
            implies: implies.to_owned(),
        };
        let path = format!("/tags/{}/implications", segment(name));
        self.json(Method::POST, &path, &body).await
    }

    pub async fn remove_implication(&self, name: &str, implied: &str) -> Result<TagDetail> {
        let path = format!("/tags/{}/implications/{}", segment(name), segment(implied));
        Self::send(self.request(Method::DELETE, &path)?).await
    }

    /// Anyone's profile by username, on a public server (without signing
    /// in too). A private one answers `profiles_off`.
    pub async fn profile(&self, name: &str) -> Result<Profile> {
        Self::send(self.request(Method::GET, &format!("/users/{}", segment(name)))?).await
    }

    /// The signed-in account's own profile, in either mode.
    pub async fn my_profile(&self) -> Result<Profile> {
        Self::send(self.request(Method::GET, "/auth/profile")?).await
    }

    /// Changes the display name or the text about the account; see
    /// [`ProfileUpdate`] for leaving one alone or clearing it.
    pub async fn update_profile(&self, update: &ProfileUpdate) -> Result<Profile> {
        self.json(Method::PATCH, "/auth/profile", update).await
    }

    /// Makes `bytes` (a JPEG, PNG, WebP or GIF of at most
    /// `profile::MAX_AVATAR_BYTES`) the profile picture, cut to `crop` or to
    /// the middle square. Public servers only.
    pub async fn set_avatar(&self, bytes: Vec<u8>, crop: Option<AvatarCrop>) -> Result<Profile> {
        let mut req = self
            .request(Method::PUT, "/auth/avatar")?
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(bytes);
        if let Some(c) = crop {
            req = req.query(&[("x", c.x), ("y", c.y), ("size", c.size)]);
        }
        Self::send(req).await
    }

    pub async fn remove_avatar(&self) -> Result<Profile> {
        Self::send(self.request(Method::DELETE, "/auth/avatar")?).await
    }

    /// The forum's categories, in order. A private server answers
    /// `forum_off`.
    pub async fn forum(&self) -> Result<Vec<ForumCategory>> {
        Self::send(self.request(Method::GET, "/forum")?).await
    }

    /// Admins.
    pub async fn create_forum_category(&self, category: &NewCategory) -> Result<ForumCategory> {
        self.json(Method::POST, "/forum/categories", category).await
    }

    /// Admins.
    pub async fn update_forum_category(
        &self,
        id: i64,
        update: &CategoryUpdate,
    ) -> Result<ForumCategory> {
        self.json(Method::PATCH, &format!("/forum/categories/{id}"), update)
            .await
    }

    /// Admins; only an empty category.
    pub async fn delete_forum_category(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/forum/categories/{id}"))?).await
    }

    /// A page of threads: one category's, pinned first, or every one's.
    /// A non-empty `query` finds threads whose title or a post has its words.
    pub async fn forum_threads(
        &self,
        category: Option<i64>,
        query: &str,
        page: u32,
        limit: u32,
    ) -> Result<ThreadPage> {
        let mut req = self.request(Method::GET, "/forum/threads")?.query(&[
            ("q", query.to_owned()),
            ("page", page.to_string()),
            ("limit", limit.to_string()),
        ]);
        if let Some(category) = category {
            req = req.query(&[("category", category)]);
        }
        Self::send(req).await
    }

    /// A thread with a page of its posts, oldest first.
    pub async fn forum_thread(&self, id: i64, page: u32, limit: u32) -> Result<ThreadView> {
        let req = self
            .request(Method::GET, &format!("/forum/threads/{id}"))?
            .query(&[("page", page), ("limit", limit)]);
        Self::send(req).await
    }

    pub async fn create_forum_thread(&self, thread: &NewThread) -> Result<ForumThread> {
        self.json(Method::POST, "/forum/threads", thread).await
    }

    /// The title (its author or an admin), or pinned, locked and the
    /// category (admins).
    pub async fn update_forum_thread(&self, id: i64, update: &ThreadUpdate) -> Result<ForumThread> {
        self.json(Method::PATCH, &format!("/forum/threads/{id}"), update)
            .await
    }

    /// Admins: the thread with all its posts.
    pub async fn delete_forum_thread(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/forum/threads/{id}"))?).await
    }

    pub async fn reply_in_forum(&self, thread_id: i64, body: &str) -> Result<ForumPost> {
        let body = ForumPostBody {
            body: body.to_owned(),
        };
        self.json(
            Method::POST,
            &format!("/forum/threads/{thread_id}/posts"),
            &body,
        )
        .await
    }

    /// Its author only.
    pub async fn edit_forum_post(&self, id: i64, body: &str) -> Result<ForumPost> {
        let body = ForumPostBody {
            body: body.to_owned(),
        };
        self.json(Method::PATCH, &format!("/forum/posts/{id}"), &body)
            .await
    }

    /// Its author or an admin; the post keeps its place, empty.
    pub async fn delete_forum_post(&self, id: i64) -> Result<()> {
        Self::send_empty(self.request(Method::DELETE, &format!("/forum/posts/{id}"))?).await
    }

    /// A vote on one of a post's tags: 1 it belongs, -1 it doesn't, 0 takes
    /// the vote back. Public servers only.
    pub async fn vote_tag(&self, post_id: i64, tag: &str, value: i16) -> Result<Post> {
        let path = format!("/posts/{post_id}/tags/{}/vote", segment(tag));
        self.json(Method::PUT, &path, &TagVoteRequest { value })
            .await
    }

    /// Admins: tags the votes took off posts, newest first.
    pub async fn tag_removals(&self, page: u32, limit: u32) -> Result<TagRemovalPage> {
        let req = self
            .request(Method::GET, "/admin/tag-removals")?
            .query(&[("page", page), ("limit", limit)]);
        Self::send(req).await
    }

    /// Admins: puts a voted-off tag back on its post, its votes cleared.
    pub async fn undo_tag_removal(&self, id: i64) -> Result<Post> {
        Self::send(self.request(Method::DELETE, &format!("/admin/tag-removals/{id}"))?).await
    }
}

/// Percent-encodes one URL path segment.
fn segment(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

/// Sends `req`, and on a 429 waits as the server asks and sends it again
/// (a rate-limited request wasn't processed, so this is safe for any
/// method). Requests whose body can't be replayed, like streamed uploads,
/// are sent once.
async fn send_patiently(req: RequestBuilder) -> Result<reqwest::Response> {
    // Only a read is safe to send twice: a write may have arrived.
    let read = req
        .try_clone()
        .and_then(|copy| copy.build().ok())
        .is_some_and(|r| matches!(*r.method(), Method::GET | Method::HEAD));
    let mut attempt = 0;
    let mut lost = 0;
    let mut next = req;
    loop {
        let spare = next.try_clone();
        let answer = match next.send().await {
            Ok(answer) => answer,
            Err(e) => {
                let wait = reconnect_delay(lost, read && never_arrived(&e));
                let (Some(wait), Some(again)) = (wait, spare) else {
                    return Err(e.into());
                };
                sleep(wait).await;
                lost += 1;
                next = again;
                continue;
            }
        };
        match check(answer).await {
            Err(ClientError::RateLimited { retry_after }) => {
                let wait = retry_delay(attempt, retry_after);
                let (Some(wait), Some(again)) = (wait, spare) else {
                    return Err(ClientError::RateLimited { retry_after });
                };
                sleep(wait).await;
                attempt += 1;
                next = again;
            }
            other => return other,
        }
    }
}

/// Whether a request failed on the way, before any answer. Not a timeout:
/// waiting that long again helps nobody.
fn never_arrived(e: &reqwest::Error) -> bool {
    // The browser doesn't say why a fetch failed, only that the request did.
    #[cfg(not(target_arch = "wasm32"))]
    let on_the_way = e.is_connect() || e.is_request();
    #[cfg(target_arch = "wasm32")]
    let on_the_way = e.is_request();
    on_the_way && !e.is_timeout() && e.status().is_none()
}

/// How long to wait before sending a request again after `lost` failures on
/// the way, or `None` to give up. `resendable` says whether this request and
/// this failure allow it at all.
fn reconnect_delay(lost: usize, resendable: bool) -> Option<Duration> {
    RECONNECT_WAITS.get(lost).copied().filter(|_| resendable)
}

/// How long to wait before retry number `attempt + 1`, or `None` to give
/// up. Honours `Retry-After` (seconds) up to [`MAX_RETRY_WAIT`]; without
/// it, backs off 1 s, 2 s, …
fn retry_delay(attempt: u32, retry_after: Option<u64>) -> Option<Duration> {
    if attempt >= RATE_LIMIT_RETRIES {
        return None;
    }
    let wait = match retry_after {
        Some(secs) => Duration::from_secs(secs),
        None => Duration::from_secs(1u64 << attempt.min(5)),
    };
    (wait <= MAX_RETRY_WAIT).then_some(wait)
}

#[cfg(not(target_arch = "wasm32"))]
async fn sleep(wait: Duration) {
    tokio::time::sleep(wait).await;
}

#[cfg(target_arch = "wasm32")]
async fn sleep(wait: Duration) {
    let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
    gloo_timers::future::TimeoutFuture::new(ms).await;
}

async fn check(resp: reqwest::Response) -> Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        let retry_after = resp
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        return Err(ClientError::RateLimited { retry_after });
    }
    let error = resp.json::<ApiError>().await.unwrap_or_else(|_| ApiError {
        code: "http_error".into(),
        message: format!("server answered {status}"),
    });
    Err(ClientError::Api {
        status: status.as_u16(),
        error,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn rejects_bad_urls() {
        assert!(Client::new("not a url").is_err());
        assert!(Client::new("ftp://x").is_err());
        assert!(Client::new("").is_err());
    }

    #[test]
    fn resolves_media_paths() {
        let c = Client::new("https://b.example.com/sub/").unwrap();
        assert_eq!(c.base_url(), "https://b.example.com/sub");
        assert_eq!(
            c.absolute("/media/thumb/ab.jpg?sig=1"),
            "https://b.example.com/sub/media/thumb/ab.jpg?sig=1"
        );
    }

    #[test]
    fn plans_rate_limit_retries() {
        assert_eq!(retry_delay(0, None), Some(Duration::from_secs(1)));
        assert_eq!(retry_delay(1, None), Some(Duration::from_secs(2)));
        assert_eq!(retry_delay(2, None), None);
        assert_eq!(retry_delay(0, Some(0)), Some(Duration::ZERO));
        assert_eq!(retry_delay(1, Some(30)), Some(MAX_RETRY_WAIT));
        assert_eq!(retry_delay(0, Some(31)), None);
        assert_eq!(retry_delay(u32::MAX, Some(1)), None);
        let limited = |retry_after| ClientError::RateLimited { retry_after }.to_string();
        assert_eq!(limited(None), "too many requests, try again later");
        assert_eq!(
            limited(Some(30)),
            "too many attempts, try again in a minute"
        );
        assert_eq!(
            limited(Some(840)),
            "too many attempts, try again in 14 minutes"
        );
    }

    #[test]
    fn plans_reconnects() {
        assert_eq!(reconnect_delay(0, true), Some(Duration::from_millis(300)));
        assert_eq!(reconnect_delay(1, true), Some(Duration::from_secs(1)));
        assert_eq!(reconnect_delay(2, true), None);
        assert_eq!(reconnect_delay(usize::MAX, true), None);
        // A write, or a failure that isn't the connection's.
        assert_eq!(reconnect_delay(0, false), None);
    }

    /// Hangs up on the first `drops` connections without a word and answers
    /// `response` on the ones after. Counts the connections.
    async fn flaky(drops: usize, response: String) -> (String, std::sync::Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(AtomicUsize::new(0));
        let count = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                if count.fetch_add(1, Ordering::SeqCst) >= drops {
                    sock.write_all(response.as_bytes()).await.unwrap();
                    sock.shutdown().await.unwrap();
                }
            }
        });
        (url, seen)
    }

    #[tokio::test]
    async fn a_read_that_never_arrived_is_sent_again() {
        let (url, seen) = flaky(2, ok_info()).await;
        let info = Client::new(&url).unwrap().info().await.unwrap();
        assert_eq!(info.name, "StarBooru");
        assert_eq!(seen.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_read_gives_up_after_two_more_tries() {
        let (url, seen) = flaky(usize::MAX, String::new()).await;
        let err = Client::new(&url).unwrap().info().await.unwrap_err();
        assert!(matches!(err, ClientError::Http(_)));
        assert_eq!(seen.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_write_is_never_sent_twice() {
        let (url, seen) = flaky(1, ok_info()).await;
        let err = Client::new(&url).unwrap().logout().await.unwrap_err();
        assert!(matches!(err, ClientError::Http(_)));
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn nobody_listening_fails_at_once() {
        // A port that was just free: refused, sent again twice, then an error.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let started = std::time::Instant::now();
        let err = Client::new(&url).unwrap().info().await.unwrap_err();
        assert!(matches!(err, ClientError::Http(_)));
        assert!(started.elapsed() < CONNECT_TIMEOUT);
    }

    #[tokio::test]
    async fn compressed_answers_are_read() {
        use std::io::Write;
        let info = ok_info();
        let json = info.split("\r\n\r\n").nth(1).unwrap();
        let mut packer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        packer.write_all(json.as_bytes()).unwrap();
        let mut gzip = packer.finish().unwrap();
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            gzip.len()
        )
        .into_bytes();
        response.append(&mut gzip);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            sock.write_all(&response).await.unwrap();
            sock.shutdown().await.unwrap();
            String::from_utf8_lossy(&buf[..n]).to_lowercase()
        });
        let got = Client::new(&url).unwrap().info().await.unwrap();
        assert_eq!(got.name, "StarBooru");
        let request = server.await.unwrap();
        let accepts = request
            .lines()
            .find(|l| l.starts_with("accept-encoding:"))
            .unwrap()
            .to_owned();
        assert!(
            accepts.contains("gzip") && accepts.contains("br"),
            "{accepts}"
        );
    }

    /// Serves canned HTTP responses, one per connection, and counts them.
    async fn canned(responses: Vec<String>) -> (String, tokio::task::JoinHandle<usize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut served = 0;
            for body in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                sock.write_all(body.as_bytes()).await.unwrap();
                sock.shutdown().await.unwrap();
                served += 1;
            }
            served
        });
        (url, task)
    }

    const LIMITED: &str = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
    const LIMITED_LONG: &str = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
    fn ok_info() -> String {
        let body = serde_json::to_string(&ServerInfo {
            name: "StarBooru".into(),
            version: "1".into(),
            has_users: true,
            registration_open: false,
            max_upload_bytes: 1,
            url_import: false,
            oidc: None,
            video_editing: false,
            mode: Mode::Public,
            score_kind: ScoreKind::Likes,
            guests: true,
            home: false,
            link_previews: false,
        })
        .unwrap();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// Answers one request with `body` as JSON and hands back the request.
    async fn recorded(body: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Until the head and as much body as it announces are in.
            let mut seen = Vec::new();
            loop {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                seen.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&seen).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let wanted = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= wanted {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(answer.as_bytes()).await.unwrap();
            sock.shutdown().await.unwrap();
            String::from_utf8_lossy(&seen).into_owned()
        });
        (url, task)
    }

    #[tokio::test]
    async fn asks_for_mode_previews_and_switches() {
        let (url, server) = recorded(r#"{"to":"public","changes":[]}"#).await;
        let preview = Client::new(&url)
            .unwrap()
            .mode_preview(Mode::Public)
            .await
            .unwrap();
        assert_eq!(preview.to, Mode::Public);
        let request = server.await.unwrap();
        assert!(request.starts_with("GET /api/v1/admin/mode/preview?to=public "));

        let (url, server) = recorded(r#"{"to":"stars","changes":[]}"#).await;
        let scores = Client::new(&url)
            .unwrap()
            .score_preview(ScoreKind::Stars)
            .await
            .unwrap();
        assert_eq!(scores.to, ScoreKind::Stars);
        assert!(
            server
                .await
                .unwrap()
                .starts_with("GET /api/v1/admin/scores/preview?to=stars ")
        );

        let answer = r#"{"settings":{"name":"S","allow_registration":true,"trash_days":0,
            "mode":"public","score_kind":"likes"},
            "changes":[{"kind":"share_links","count":2,"message":"2 share links were deleted"}],
            "backup":"starbooru-20261124-020000.dump"}"#;
        let (url, server) = recorded(answer).await;
        let switched = Client::new(&url)
            .unwrap()
            .switch_mode(&ModeSwitch {
                to: Mode::Public,
                backup: true,
            })
            .await
            .unwrap();
        assert_eq!(switched.settings.mode, Mode::Public);
        assert_eq!(switched.changes[0].count, 2);
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /api/v1/admin/mode "));
        assert!(
            request.ends_with(r#"{"to":"public","backup":true}"#),
            "{request}"
        );
    }

    #[tokio::test]
    async fn votes_with_likes_or_stars() {
        let post = r#"{"id":1,"kind":"image","mime":"image/png","file_size":1,"width":1,
            "height":1,"sha256":"00","rating":"safe","score":1,"my_vote":1,"stars":4.0,
            "votes":1,"my_stars":4,"source":null,"tags":[],"created_at":"2026-11-24T00:00:00Z",
            "deleted":false,"file_url":"/media/x","thumb_url":null}"#;
        let (url, server) = recorded(post).await;
        let got = Client::new(&url).unwrap().vote_stars(1, 4).await.unwrap();
        assert_eq!((got.stars, got.votes, got.my_stars), (Some(4.0), 1, 4));
        let request = server.await.unwrap();
        assert!(request.starts_with("PUT /api/v1/posts/1/vote "));
        assert!(request.ends_with(r#"{"value":0,"stars":4}"#), "{request}");

        let (url, server) = recorded(post).await;
        Client::new(&url).unwrap().vote(1, -1).await.unwrap();
        assert!(server.await.unwrap().ends_with(r#"{"value":-1}"#));
    }

    #[tokio::test]
    async fn sends_pictures_tag_votes_and_forum_posts() {
        let profile = r#"{"name":"ann","display_name":"Ann","about":null,
            "avatar_url":"/media/avatar/a.jpg","avatar_small_url":"/media/avatar64/a.jpg",
            "role":"user","joined":"2026-11-24T00:00:00Z","posts":2,"forum_posts":1}"#;
        let (url, server) = recorded(profile).await;
        let crop = AvatarCrop {
            x: 10,
            y: 20,
            size: 300,
        };
        let got = Client::new(&url)
            .unwrap()
            .set_avatar(b"picture".to_vec(), Some(crop))
            .await
            .unwrap();
        assert_eq!(got.display_name.as_deref(), Some("Ann"));
        let request = server.await.unwrap();
        assert!(
            request.starts_with("PUT /api/v1/auth/avatar?x=10&y=20&size=300 "),
            "{request}"
        );
        assert!(request.ends_with("picture"));

        let post = r#"{"id":1,"kind":"image","mime":"image/png","file_size":1,"width":1,
            "height":1,"sha256":"00","rating":"safe","score":0,"my_vote":0,"source":null,
            "tags":["blue sky"],"created_at":"2026-11-24T00:00:00Z","deleted":false,
            "file_url":"/media/x","thumb_url":null,"tag_votes":{"blue sky":{"score":-2,"mine":-1}},
            "uploader":{"name":"ann"}}"#;
        let (url, server) = recorded(post).await;
        let got = Client::new(&url)
            .unwrap()
            .vote_tag(1, "blue sky", -1)
            .await
            .unwrap();
        assert_eq!(got.tag_votes["blue sky"].score, -2);
        assert_eq!(got.uploader.unwrap().name, "ann");
        let request = server.await.unwrap();
        assert!(
            request.starts_with("PUT /api/v1/posts/1/tags/blue%20sky/vote "),
            "{request}"
        );
        assert!(request.ends_with(r#"{"value":-1}"#));

        let reply = r#"{"id":5,"thread_id":2,"author":null,"body":"hi","created_at":
            "2026-11-24T00:00:00Z","edited_at":null,"deleted":false}"#;
        let (url, server) = recorded(reply).await;
        let got = Client::new(&url)
            .unwrap()
            .reply_in_forum(2, "hi")
            .await
            .unwrap();
        assert_eq!(got.body, "hi");
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /api/v1/forum/threads/2/posts "));
        assert!(request.ends_with(r#"{"body":"hi"}"#));
    }

    #[tokio::test]
    async fn a_guest_sends_their_blacklist_and_an_account_doesnt() {
        let page = r#"{"posts":[],"page":1,"limit":60,"has_more":false}"#;
        let list = ["cat".to_owned(), "rating:explicit".to_owned()];
        let (url, server) = recorded(page).await;
        Client::new(&url)
            .unwrap()
            .with_guest_blacklist(Some(&list))
            .search_posts("sky", None, 1, 60)
            .await
            .unwrap();
        let request = server.await.unwrap();
        assert!(
            request.starts_with(
                "GET /api/v1/posts?q=sky&page=1&limit=60&exclude=cat+rating%3Aexplicit "
            ),
            "{request}"
        );

        // An empty list is sent too: it hides nothing.
        let (url, server) = recorded(r#"{"prev":null,"next":3}"#).await;
        Client::new(&url)
            .unwrap()
            .with_guest_blacklist(Some(&[]))
            .neighbors(1, "", None)
            .await
            .unwrap();
        assert!(
            server
                .await
                .unwrap()
                .starts_with("GET /api/v1/posts/1/neighbors?q=&exclude= ")
        );

        let (url, server) = recorded(page).await;
        Client::new(&url)
            .unwrap()
            .with_guest_blacklist(Some(&list))
            .with_token(Some("sb_x".into()))
            .search_posts("", None, 1, 60)
            .await
            .unwrap();
        assert!(!server.await.unwrap().contains("exclude"));

        let home = r#"{"enabled":true,"title":"S","subtitle":null,"posts":[{"id":4,
            "thumb_url":"/media/thumb/a.jpg","sample_url":null,"width":8,"height":6}]}"#;
        let (url, server) = recorded(home).await;
        let got = Client::new(&url)
            .unwrap()
            .with_guest_blacklist(Some(&list))
            .home()
            .await
            .unwrap();
        assert_eq!((got.posts[0].id, got.posts[0].width), (4, 8));
        assert!(
            server
                .await
                .unwrap()
                .starts_with("GET /api/v1/home?exclude=cat+rating%3Aexplicit ")
        );

        let (url, server) = recorded(r#"{"entries":["cat"]}"#).await;
        let got = Client::new(&url)
            .unwrap()
            .with_token(Some("sb_x".into()))
            .set_blacklist(&["Kitty".to_owned()])
            .await
            .unwrap();
        assert_eq!(got.entries, ["cat"]);
        let request = server.await.unwrap();
        assert!(request.starts_with("PUT /api/v1/auth/blacklist "));
        assert!(request.ends_with(r#"{"entries":["Kitty"]}"#), "{request}");
    }

    #[tokio::test]
    async fn asks_for_people_and_franchises() {
        let page = r#"{"people":[{"name":"saber","posts":3,"franchise":"fate",
            "face_url":"/media/face/a.jpg","thumb_url":null}],"page":2,"limit":10,"has_more":false}"#;
        let (url, server) = recorded(page).await;
        let list = ["cat".to_owned()];
        let query = PeopleQuery {
            q: "sab".into(),
            franchise: Some(String::new()),
            order: starbooru_core::PeopleOrder::Franchise,
            page: 2,
            limit: 10,
        };
        let got = Client::new(&url)
            .unwrap()
            .with_guest_blacklist(Some(&list))
            .people(&query)
            .await
            .unwrap();
        assert_eq!(got.people[0].franchise.as_deref(), Some("fate"));
        assert_eq!(got.people[0].votes, None);
        assert!(server.await.unwrap().starts_with(
            "GET /api/v1/people?q=sab&order=franchise&page=2&limit=10&franchise=&exclude=cat "
        ));

        let page = r#"{"franchises":[{"name":"fate","people":2,"posts":4}],"page":1,
            "limit":50,"has_more":false,"without":1}"#;
        let (url, server) = recorded(page).await;
        let got = Client::new(&url)
            .unwrap()
            .franchises("fa", 1, 50)
            .await
            .unwrap();
        assert_eq!((got.franchises[0].people, got.without), (2, 1));
        assert!(
            server
                .await
                .unwrap()
                .starts_with("GET /api/v1/franchises?q=fa&page=1&limit=50 ")
        );
    }

    #[tokio::test]
    async fn retries_after_rate_limit() {
        let (url, server) = canned(vec![LIMITED.into(), LIMITED.into(), ok_info()]).await;
        let info = Client::new(&url).unwrap().info().await.unwrap();
        assert_eq!(info.name, "StarBooru");
        assert_eq!(server.await.unwrap(), 3);
    }

    #[tokio::test]
    async fn gives_up_when_still_limited_or_asked_to_wait_long() {
        let (url, server) = canned(vec![LIMITED.into(); 3]).await;
        let err = Client::new(&url).unwrap().info().await.unwrap_err();
        assert!(matches!(
            err,
            ClientError::RateLimited {
                retry_after: Some(0)
            }
        ));
        assert_eq!(server.await.unwrap(), 3);

        let (url, server) = canned(vec![LIMITED_LONG.into()]).await;
        let err = Client::new(&url).unwrap().info().await.unwrap_err();
        assert!(matches!(
            err,
            ClientError::RateLimited {
                retry_after: Some(3600)
            }
        ));
        assert_eq!(server.await.unwrap(), 1);
    }

    fn media_response(body: &str, length: usize) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n{body}"
        )
    }

    #[tokio::test]
    async fn downloads_media_up_to_a_limit() {
        let (url, server) = canned(vec![media_response("jpeg!", 5)]).await;
        let client = Client::new(&url).unwrap().with_token(Some("secret".into()));
        let bytes = client
            .media_bytes("/media/thumb/ab.jpg?exp=1&sig=2", 5)
            .await
            .unwrap();
        assert_eq!(bytes, b"jpeg!");
        assert_eq!(server.await.unwrap(), 1);

        // Refused from the announced length, before reading the body.
        let (url, _server) = canned(vec![media_response("jpeg!", 5)]).await;
        let err = Client::new(&url)
            .unwrap()
            .media_bytes("/media/thumb/ab.jpg", 4)
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::TooLarge { limit: 4 }));

        // Only media paths, so it can't be pointed at the API.
        let err = client.media_bytes("/api/v1/posts", 5).await.unwrap_err();
        assert!(matches!(err, ClientError::InvalidUrl(_)));
    }

    #[tokio::test]
    async fn downloads_to_a_file() {
        let dir = std::env::temp_dir().join(format!("sb-client-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.dump");

        let (url, _server) = canned(vec![media_response("backup", 6)]).await;
        let client = Client::new(&url).unwrap();
        let size = client
            .download_to("/backups/a.dump?exp=1&sig=2", &dest)
            .await
            .unwrap();
        assert_eq!(size, 6);
        assert_eq!(std::fs::read(&dest).unwrap(), b"backup");
        assert!(!dir.join("a.dump.part").exists());

        // A failed download leaves neither the file nor its part behind.
        let (url, _server) = canned(vec![LIMITED_LONG.into()]).await;
        let other = dir.join("b.dump");
        let err = Client::new(&url)
            .unwrap()
            .download_to("/backups/b.dump", &other)
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::RateLimited { .. }));
        assert!(!other.exists());

        // Only signed downloads, never the API.
        let err = client
            .download_to("/api/v1/posts", &other)
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::InvalidUrl(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn starts_an_update_and_reads_its_state() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let body = serde_json::json!({
            "current": "0.2.0",
            "latest": { "version": "0.3.0", "name": "StarBooru server 0.3.0", "published_at": "2026-12-01T09:00:00Z",
                        "notes": "- Faster search", "url": "https://github.com/StarBooru/starbooru-server/releases/tag/v0.3.0" },
            "available": true,
            "checked_at": "2026-12-01T10:00:00Z",
            "check_error": null,
            "settings": { "check": true, "auto": false, "auto_hour": 4 },
            "method": { "kind": "docker", "can_update": true, "image": "ghcr.io/starbooru/starbooru-server:latest", "pinned": false },
            "server_time": "2026-12-01T11:00:00+01:00",
            "run": { "state": "downloading", "from": "0.2.0", "to": "0.3.0", "automatic": false,
                     "started_at": "2026-12-01T10:00:05Z", "finished_at": null, "error": null, "backup": null }
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            sock.write_all(response.as_bytes()).await.unwrap();
            sock.shutdown().await.unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let status = Client::new(&url)
            .unwrap()
            .with_token(Some("sb_x".into()))
            .install_update(&starbooru_core::UpdateInstall { backup: false })
            .await
            .unwrap();
        assert!(status.available);
        assert_eq!(status.method.kind, starbooru_core::UpdateKind::Docker);
        assert_eq!(
            status.run.unwrap().state,
            starbooru_core::UpdateState::Downloading
        );
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /api/v1/admin/updates/install HTTP/1.1"));
        assert!(request.ends_with("{\"backup\":false}"));
    }

    #[test]
    fn encodes_path_segments() {
        assert_eq!(segment("blue_sky"), "blue_sky");
        assert_eq!(segment("a/b?c#d"), "a%2Fb%3Fc%23d");
        assert_eq!(segment("c++ x"), "c%2B%2B%20x");
        assert_eq!(segment("città"), "citt%C3%A0");
    }
}
