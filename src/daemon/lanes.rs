//! One lane per issue or PR: its events are processed one at a time, in
//! order. What arrives meanwhile waits here instead of being dropped.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use super::processor::WebhookEvent;
use super::DaemonState;

/// (repo slug, issue or PR number). The slug is empty for a single repo.
pub(super) type Key = (String, u64);

pub(super) struct Job {
    pub state: Arc<DaemonState>,
    pub event: WebhookEvent,
}

#[derive(Default)]
struct Lane {
    running: bool,
    queue: VecDeque<Job>,
    /// Push received too soon after an analysis, until its timer ends.
    held: Option<Job>,
    /// No PR run before this: the last one called the AI.
    not_before: Option<Instant>,
}

impl Lane {
    /// Queue `job`. Of several waiting events that say "this PR changed"
    /// (or "its reviews changed"), only the last one is kept: the pipeline
    /// reads the current state anyway. A comment can be a command and a label
    /// an approval, so none of those replaces another. Returns the jobs that
    /// will not run.
    fn push(&mut self, job: Job) -> Vec<Job> {
        let kind = job.event.event_type.clone();
        if !matches!(kind.as_str(), "pull_request" | "pull_request_review") {
            self.queue.push_back(job);
            return Vec::new();
        }
        let same = |j: &Job| j.event.event_type == kind;
        let push_waits = |j: &Job| same(j) && j.event.action == "synchronize";
        // `opened` is skipped for a PR already analyzed: it must not take the
        // place of a push.
        if job.event.action == "opened" && self.queue.iter().chain(&self.held).any(push_waits) {
            return vec![job];
        }
        let (mut replaced, kept): (Vec<_>, Vec<_>) = self.queue.drain(..).partition(same);
        self.queue = kept.into();
        if kind == "pull_request" {
            if let Some(old) = self.held.take() {
                replaced.push(old);
                if job.event.action == "synchronize" {
                    self.held = Some(job);
                    return replaced;
                }
            }
        }
        self.queue.push_back(job);
        replaced
    }

    fn is_idle(&self) -> bool {
        !self.running
            && self.queue.is_empty()
            && self.held.is_none()
            && self.not_before.is_none_or(|t| t <= Instant::now())
    }
}

#[derive(Default)]
pub(super) struct Lanes(Mutex<HashMap<Key, Lane>>);

impl Lanes {
    fn lock(&self) -> MutexGuard<'_, HashMap<Key, Lane>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue `job`. Returns whether the caller must start the lane, and the
    /// jobs that will not run.
    pub fn push(&self, key: &Key, job: Job) -> (bool, Vec<Job>) {
        let mut lanes = self.lock();
        let lane = lanes.entry(key.clone()).or_default();
        let replaced = lane.push(job);
        let start = !lane.running && !lane.queue.is_empty();
        lane.running |= start;
        (start, replaced)
    }

    /// Next job of a started lane, and when a PR may run again. `None` stops
    /// the lane.
    pub fn next(&self, key: &Key) -> Option<(Job, Option<Instant>)> {
        let mut lanes = self.lock();
        let lane = lanes.get_mut(key)?;
        if let Some(job) = lane.queue.pop_front() {
            return Some((job, lane.not_before));
        }
        lane.running = false;
        lanes.retain(|_, lane| !lane.is_idle());
        None
    }

    pub fn set_not_before(&self, key: &Key, at: Instant) {
        if let Some(lane) = self.lock().get_mut(key) {
            lane.not_before = Some(at);
        }
    }

    /// Keep a push for later. Gives it back when a newer event of the PR is
    /// already queued.
    pub fn hold(&self, key: &Key, job: Job) -> Option<Job> {
        let mut lanes = self.lock();
        let lane = lanes.entry(key.clone()).or_default();
        if lane
            .queue
            .iter()
            .any(|j| j.event.event_type == "pull_request")
        {
            return Some(job);
        }
        lane.held.replace(job)
    }

    pub fn take_held(&self, key: &Key) -> Option<Job> {
        self.lock().get_mut(key)?.held.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::git_provider::recording::RecordingForge;

    fn key() -> Key {
        ("o/r".into(), 7)
    }

    fn job(id: i64, event_type: &str, action: &str) -> Job {
        let db = Arc::new(crate::Database::open_memory().unwrap());
        let gh = Arc::new(RecordingForge::default());
        Job {
            state: Arc::new(DaemonState::new(db, gh, Arc::new(Config::default()), false)),
            event: WebhookEvent {
                id,
                event_type: event_type.into(),
                action: action.into(),
                number: Some(7),
                payload: "{}".into(),
            },
        }
    }

    fn push(lanes: &Lanes, id: i64, event_type: &str, action: &str) -> Vec<i64> {
        let (_, replaced) = lanes.push(&key(), job(id, event_type, action));
        replaced.iter().map(|j| j.event.id).collect()
    }

    fn next(lanes: &Lanes) -> Option<i64> {
        lanes.next(&key()).map(|(j, _)| j.event.id)
    }

    #[test]
    fn events_received_while_running_are_kept_and_pushes_grouped() {
        let lanes = Lanes::default();
        assert!(lanes.push(&key(), job(1, "pull_request", "opened")).0);
        assert_eq!(next(&lanes), Some(1));
        assert!(push(&lanes, 2, "pull_request", "synchronize").is_empty());
        assert!(push(&lanes, 3, "issue_comment", "created").is_empty());
        assert_eq!(push(&lanes, 4, "pull_request", "synchronize"), [2]);
        assert!(push(&lanes, 5, "issue_comment", "created").is_empty());
        assert_eq!(push(&lanes, 6, "pull_request", "opened"), [6]);
        // The lane is running: nobody else may start it.
        assert!(!lanes.push(&key(), job(7, "issue_comment", "created")).0);
        let order: Vec<_> = std::iter::from_fn(|| next(&lanes)).collect();
        assert_eq!(order, [3, 4, 5, 7]);
        assert!(lanes.lock().is_empty());
    }

    #[test]
    fn a_held_push_gives_way_to_a_newer_one_or_to_a_close() {
        let lanes = Lanes::default();
        lanes.push(&key(), job(1, "pull_request", "synchronize"));
        let (held, _) = lanes.next(&key()).unwrap();
        assert!(lanes.hold(&key(), held).is_none());
        assert_eq!(next(&lanes), None);
        // The timer is running: the new push takes the place, nothing starts.
        let (start, replaced) = lanes.push(&key(), job(2, "pull_request", "synchronize"));
        assert_eq!((start, replaced[0].event.id), (false, 1));
        assert_eq!(push(&lanes, 3, "pull_request", "opened"), [3]);
        // Commands do not wait for the timer.
        assert!(lanes.push(&key(), job(4, "issue_comment", "created")).0);
        assert_eq!(push(&lanes, 5, "pull_request", "closed"), [2]);
        assert!(lanes.take_held(&key()).is_none());
        assert_eq!((next(&lanes), next(&lanes)), (Some(4), Some(5)));
        // Held too late: a newer event of the PR is queued already.
        push(&lanes, 6, "pull_request", "synchronize");
        let late = lanes.hold(&key(), job(5, "pull_request", "synchronize"));
        assert_eq!(late.unwrap().event.id, 5);
    }

    #[test]
    fn a_lane_remembers_when_its_pr_may_run_again() {
        let lanes = Lanes::default();
        lanes.push(&key(), job(1, "pull_request", "opened"));
        assert!(lanes.next(&key()).unwrap().1.is_none());
        let at = Instant::now() + std::time::Duration::from_millis(200);
        lanes.set_not_before(&key(), at);
        assert_eq!(next(&lanes), None);
        lanes.push(&key(), job(2, "pull_request", "synchronize"));
        assert_eq!(lanes.next(&key()).unwrap().1, Some(at));
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert_eq!(next(&lanes), None);
        assert!(lanes.lock().is_empty());
    }
}
