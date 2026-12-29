//! Shared StarBooru types used by the server and every client.
//!
//! This crate does no I/O so it compiles everywhere the clients run
//! (native, `wasm32-unknown-unknown`, Android).

pub mod admin;
pub mod agent;
pub mod ai;
pub mod ai_catalog;
mod ai_files;
pub mod ai_worker;
pub mod autotag;
pub mod blacklist;
pub mod color;
pub mod e621;
pub mod edit;
pub mod figure;
pub mod filter;
pub mod forum;
pub mod home;
pub mod keys;
pub mod library;
pub mod local_ai;
pub mod media;
pub mod mode;
pub mod model;
pub mod oidc;
pub mod panels;
pub mod password;
pub mod people;
pub mod people_ai;
pub mod profile;
pub mod query;
pub mod rate;
pub mod remote;
pub mod saved;
pub mod share;
pub mod tag;
pub mod tag_vote;
pub mod transfer;
pub mod typo;
pub mod update;
pub mod vocab;

pub use admin::{
    AdminUser, Backup, BackupSchedule, Backups, DayCount, PasswordReset, ServerSettings,
    ServerStats, Usage, UserUpdate, clean_settings,
};
pub use agent::describe_user_agent;
pub use ai::{
    AiAdminStatus, AiGeneralUpdate, AiInstallProgress, AiModelOption, AiPresetOption,
    AiRuntimeStatus, AiStatus, AiTestResult, AiToolSettings, AiToolState, AiToolStatus,
    AiToolUpdate, Analysis, AnalysisQueue, TagSuggestion, TagSuggestions, TranslateRequest,
    Translation, clean_general_update, clean_language, clean_tool_update, clean_translation,
    parse_suggestions, translate_prompt,
};
pub use ai_catalog::{AiMode, AiPreset, AiTool};
pub use autotag::{META_TAGS, META_VERSION, MediaFacts, meta_tags, meta_tags_since};
pub use blacklist::{Blacklist, BlacklistError};
pub use edit::{
    Crop, EditError, EditKind, MAX_STRAIGHTEN, MediaEdit, STILL_MAX_MS, Trim, edit_kind,
    still_at_ms,
};
pub use figure::{
    COSPLAY_TAG, FACE_SCALE, FACE_SIZE, FaceBox, Figure, FigureError, FigureKind, FiguresUpdate,
    MAX_FIGURE_TAGS, MAX_FIGURES, Sent, Slot, clean_each, clean_figures, cosplay_name, cosplay_tag,
    count_tags, is_count_tag, keep_unsent, required_tags,
};
pub use forum::{
    CategoryUpdate, ForumCategory, ForumError, ForumPost, ForumPostBody, ForumThread, NewCategory,
    NewThread, PostMention, ThreadPage, ThreadUpdate, ThreadView, post_mentions,
};
pub use home::{Home, HomeError, HomePost, HomeSettings};
pub use keys::clean_api_key;
pub use library::{
    LibraryCheck, LibraryError, LibraryFailure, LibraryImport, LibraryKey, LibraryPhase,
    LibraryRetry, LibrarySite, LibrarySource, LibraryState, MAX_ACTIVE_LIBRARY_IMPORTS,
    clean_credentials,
};
pub use local_ai::{Gpu, GpuKind, Hardware};
pub use media::{FORMATS, SIZE_BYTES, SNIFF_BYTES, detect_mime, is_media, picture_size};
pub use mode::{
    Change, MAX_STARS, Mode, ModePreview, ModeSwitch, ModeSwitched, ScoreKind, ScorePreview,
    average_stars, fair_rating, like_of, stars_of,
};
pub use model::*;
pub use oidc::{Identity, OidcBegin, OidcError, OidcFinish, OidcStart, SignInMethods};
pub use panels::{PanelTranslation, TextBlock, panel_prompt, parse_panel_blocks};
pub use password::{password_is_weak, password_strength, strength_hue};
pub use people::{Franchise, FranchisePage, PeopleOrder, PeoplePage, PeopleQuery, Person};
pub use people_ai::FoundPeople;
pub use profile::{
    AvatarCrop, Profile, ProfileError, ProfileUpdate, UserCard, avatar_square, clean_about,
    clean_display_name,
};
pub use query::{
    FigureTerm, Order, SearchQuery, SortKey, names_order, parse_query, with_color, with_exact,
    with_order,
};
pub use remote::{
    BooruAccount, BooruApi, BooruSite, Limits, MAX_BOORU_ACCOUNTS, MAX_REMOTE_SEARCHES,
    MAX_SEARCH_SITES, PostLink, PostRef, RemoteError, RemotePage, RemotePost, RemotePostQuery,
    RemoteSearch, RemoteSite, RemoteTag, RemoteTagQuery, SITES, SaveBooruAccount, SaveRemoteSearch,
    SavedRemoteSearch, TagGroups, counted_tags, for_site, guarded_by, post_link, remote_tags,
};
pub use saved::clean_saved_search;
pub use share::{
    NewShare, Share, ShareError, ShareUpdate, SharedPost, SharedView, SharingSettings, preview_on,
};
pub use tag::{normalize_tag, parse_tag_list};
pub use tag_vote::{TagRemoval, TagRemovalPage, TagVote, TagVoteRequest, voted_off};
pub use transfer::{Meter, Transfer};
pub use typo::closest_tag;
pub use update::{
    Release, UpdateBlock, UpdateInstall, UpdateKind, UpdateMethod, UpdateRun, UpdateSettings,
    UpdateState, UpdateStatus, Version, is_newer,
};
pub use vocab::{SECTIONS, VARIANTS, VOCAB, VOCAB_VERSION, split_category};

/// Path prefix of the versioned JSON API.
pub const API_PREFIX: &str = "/api/v1";

/// The version people see. Release builds pass their tag, as Cargo's version
/// stays numeric for the Windows installer and can't say which beta this is.
pub const VERSION: &str = match option_env!("STARBOORU_VERSION") {
    Some(tag) if !tag.is_empty() => without_v(tag),
    _ => env!("CARGO_PKG_VERSION"),
};

/// `v0.1.0-beta.2` → `0.1.0-beta.2`
const fn without_v(tag: &str) -> &str {
    match tag.as_bytes() {
        [b'v', ..] => tag.split_at(1).1,
        _ => tag,
    }
}

/// Largest page a client may request from list endpoints.
pub const MAX_PAGE_LIMIT: u32 = 200;
/// Page size used when the client does not ask for one.
pub const DEFAULT_PAGE_LIMIT: u32 = 60;
/// Samples, the smaller copies the server makes of big images for viewing,
/// fit in this square (pixels).
pub const SAMPLE_SIZE: u32 = 2560;

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn a_tag_loses_its_v() {
        assert_eq!(without_v("v0.1.0-beta.2"), "0.1.0-beta.2");
        assert_eq!(without_v("0.1.0"), "0.1.0");
        assert_eq!(without_v("main"), "main");
    }

    #[test]
    fn there_is_always_a_version() {
        assert!(!VERSION.is_empty());
    }
}
