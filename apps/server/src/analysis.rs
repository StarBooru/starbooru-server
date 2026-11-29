//! New posts the AI looks at after their upload, and how long that takes on
//! this server, so the apps can say how far along each one is.
//!
//! Each job is the work `ai::autotag_later` starts: tagging, then finding the
//! people. Every finished step's time is kept by what did it (`tag:wd-eva02`,
//! `people:api:llava`), the last few of each, and the middle one is what the
//! next is expected to take. Before a model has been timed here, its time
//! from the local AI's measurement stands in, or [`API_MS`] for an API.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use starbooru_core::Analysis;
use tracing::warn;

use crate::state::AppState;

/// Times kept per model.
const KEPT: usize = 9;
/// What an API is expected to take before it has been timed here.
pub const API_MS: u64 = 10_000;

/// The jobs under way, oldest first, and the times kept.
#[derive(Default)]
pub struct Analyses(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    jobs: Vec<Job>,
    /// `None` until read from the database.
    times: Option<Times>,
}

type Times = HashMap<String, VecDeque<u64>>;

#[derive(Clone, Debug)]
struct Job {
    post_id: i64,
    uploader: i64,
    /// When it started, or when it was queued.
    since: Instant,
    running: bool,
    expected_ms: Option<u64>,
}

impl Analyses {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A new post waits for the AI.
    pub fn queue(&self, post_id: i64, uploader: i64) {
        self.inner().jobs.push(Job {
            post_id,
            uploader,
            since: Instant::now(),
            running: false,
            expected_ms: None,
        });
    }

    pub fn expect(&self, post_id: i64, ms: u64) {
        if let Some(job) = self.inner().jobs.iter_mut().find(|j| j.post_id == post_id) {
            job.expected_ms = Some(ms);
        }
    }

    /// Its turn has come.
    pub fn start(&self, post_id: i64) {
        if let Some(job) = self.inner().jobs.iter_mut().find(|j| j.post_id == post_id) {
            job.running = true;
            job.since = Instant::now();
        }
    }

    pub fn end(&self, post_id: i64) {
        self.inner().jobs.retain(|j| j.post_id != post_id);
    }

    /// `uploader`'s posts under way, in the order the AI takes them.
    pub fn of(&self, uploader: i64) -> Vec<Analysis> {
        listed(&self.inner().jobs, uploader, Instant::now())
    }

    /// What a step done by `key` should take, from the times kept.
    pub fn expected(&self, key: &str) -> Option<u64> {
        self.inner().times.as_ref()?.get(key).and_then(middle)
    }

    /// Keeps a step's time; what to store.
    fn record(&self, key: &str, ms: u64) -> Option<String> {
        let mut inner = self.inner();
        let times = inner.times.as_mut()?;
        let kept = times.entry(key.to_owned()).or_default();
        kept.push_back(ms);
        while kept.len() > KEPT {
            kept.pop_front();
        }
        serde_json::to_string(times).ok()
    }
}

/// Removes its post from the jobs when the work ends, however it ends.
pub struct Watched {
    state: AppState,
    post_id: i64,
}

impl Watched {
    pub fn new(state: &AppState, post_id: i64) -> Self {
        Self {
            state: state.clone(),
            post_id,
        }
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.state.analyses.end(self.post_id);
    }
}

/// The middle of the times kept, so one slow start, while a model loads,
/// doesn't move it.
fn middle(times: &VecDeque<u64>) -> Option<u64> {
    let mut sorted: Vec<u64> = times.iter().copied().collect();
    sorted.sort_unstable();
    sorted.get(sorted.len() / 2).copied()
}

/// `uploader`'s jobs as the apps see them, with how many are ahead of each.
fn listed(jobs: &[Job], uploader: i64, now: Instant) -> Vec<Analysis> {
    jobs.iter()
        .enumerate()
        .filter(|(_, j)| j.uploader == uploader)
        .map(|(i, j)| Analysis {
            post_id: j.post_id,
            running: j.running,
            elapsed_ms: u64::try_from(now.saturating_duration_since(j.since).as_millis())
                .unwrap_or(u64::MAX),
            expected_ms: j.expected_ms,
            ahead: if j.running {
                0
            } else {
                u32::try_from(i).unwrap_or(u32::MAX)
            },
        })
        .collect()
}

/// Reads the times kept from the database, once.
pub async fn load(state: &AppState) {
    if state.analyses.inner().times.is_some() {
        return;
    }
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT ai_analysis::text FROM server_settings")
            .fetch_optional(&state.db)
            .await
            .unwrap_or_default();
    let times: Times = stored
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    let mut inner = state.analyses.inner();
    if inner.times.is_none() {
        inner.times = Some(times);
    }
}

/// Keeps a step's time and stores the times kept.
pub async fn record(state: &AppState, key: &str, ms: u64) {
    load(state).await;
    let Some(json) = state.analyses.record(key, ms) else {
        return;
    };
    let saved = sqlx::query(
        "INSERT INTO server_settings (id, ai_analysis) VALUES (true, $1::jsonb) \
         ON CONFLICT (id) DO UPDATE SET ai_analysis = $1::jsonb",
    )
    .bind(&json)
    .execute(&state.db)
    .await;
    if let Err(e) = saved {
        warn!("the AI's times weren't saved: {e}");
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_middle_time_stands_and_a_slow_start_does_not_move_it() {
        assert_eq!(middle(&VecDeque::new()), None);
        assert_eq!(middle(&VecDeque::from([400])), Some(400));
        // The first, while the model loaded, took ten times as long.
        assert_eq!(
            middle(&VecDeque::from([9000, 900, 950, 880, 910])),
            Some(910)
        );
    }

    #[test]
    fn only_the_last_times_are_kept() {
        let analyses = Analyses::default();
        analyses.inner().times = Some(Times::new());
        for ms in 1..=20 {
            analyses.record("tag:m", ms * 100);
        }
        let kept = analyses
            .inner()
            .times
            .as_ref()
            .and_then(|t| t.get("tag:m").cloned());
        assert_eq!(kept.map(|k| k.len()), Some(KEPT));
        assert_eq!(analyses.expected("tag:m"), Some(1600));
        assert_eq!(analyses.expected("tag:other"), None);
    }

    #[test]
    fn each_sees_its_own_posts_with_how_many_go_first() {
        let now = Instant::now();
        let job = |post_id, uploader, running, ago: u64| Job {
            post_id,
            uploader,
            since: now.checked_sub(Duration::from_millis(ago)).unwrap_or(now),
            running,
            expected_ms: Some(5000),
        };
        let jobs = [
            job(1, 7, true, 1200),
            job(2, 8, false, 900),
            job(3, 7, false, 300),
        ];
        let mine = listed(&jobs, 7, now);
        assert_eq!(mine.len(), 2);
        assert_eq!(
            (mine[0].post_id, mine[0].running, mine[0].ahead),
            (1, true, 0)
        );
        assert_eq!(mine[0].elapsed_ms, 1200);
        // Someone else's post is ahead of the second.
        assert_eq!(
            (mine[1].post_id, mine[1].running, mine[1].ahead),
            (3, false, 2)
        );
        assert!(listed(&jobs, 9, now).is_empty());
    }

    #[test]
    fn a_post_goes_from_waiting_to_running_to_gone() {
        let analyses = Analyses::default();
        analyses.queue(5, 1);
        analyses.expect(5, 3000);
        let waiting = analyses.of(1);
        assert_eq!(
            (waiting[0].running, waiting[0].expected_ms),
            (false, Some(3000))
        );
        analyses.start(5);
        assert!(analyses.of(1)[0].running);
        analyses.end(5);
        assert!(analyses.of(1).is_empty());
    }
}
