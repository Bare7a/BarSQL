use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use barsql_db::Cancel;

use crate::lock;

// Keyed by tab or job id. New work under a key cancels the old, and ids are assigned under the same
// lock so id order matches cancel order.
#[derive(Default)]
pub(crate) struct Jobs {
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    seq: u64,
    running: HashMap<String, Job>,
}

struct Job {
    id: u64,
    connection_id: String,
    cancel: Cancel,
}

// Ends its job when dropped, so a panic or an early return can't leave it running.
pub(crate) struct Running {
    pub(crate) id: u64,
    pub(crate) cancel: Cancel,
    key: String,
    state: Arc<Mutex<State>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        if state.running.get(&self.key).is_some_and(|job| job.id == self.id) {
            state.running.remove(&self.key);
        }
    }
}

impl Jobs {
    pub(crate) fn start(&self, key: &str, connection_id: &str) -> Running {
        let mut state = lock(&self.state);
        if let Some(old) = state.running.remove(key) {
            old.cancel.cancel();
        }
        state.seq += 1;
        let id = state.seq;
        let cancel = Cancel::new();
        state
            .running
            .insert(key.to_string(), Job { id, connection_id: connection_id.to_string(), cancel: cancel.clone() });
        Running { id, cancel, key: key.to_string(), state: self.state.clone() }
    }

    pub(crate) fn cancel(&self, key: &str) -> bool {
        let job = lock(&self.state).running.remove(key);
        match job {
            Some(job) => {
                job.cancel.cancel();
                true
            }
            None => false,
        }
    }

    pub(crate) fn cancel_connection(&self, connection_id: &str) {
        let mut state = lock(&self.state);
        let keys: Vec<String> = state
            .running
            .iter()
            .filter(|(_, job)| job.connection_id == connection_id)
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            if let Some(job) = state.running.remove(&key) {
                job.cancel.cancel();
            }
        }
    }

    pub(crate) fn has_connection(&self, connection_id: &str) -> bool {
        lock(&self.state).running.values().any(|job| job.connection_id == connection_id)
    }

    pub(crate) fn cancel_all(&self) {
        for (_, job) in lock(&self.state).running.drain() {
            job.cancel.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_job_supersedes_the_old_one_under_the_same_key() {
        let jobs = Jobs::default();
        let first = jobs.start("tab", "c1");
        let second = jobs.start("tab", "c1");
        assert!(second.id > first.id);
        assert!(first.cancel.is_cancelled());
        assert!(!second.cancel.is_cancelled());
        drop(first);
        assert!(jobs.cancel("tab"), "ending a superseded job must not unregister its successor");
        assert!(second.cancel.is_cancelled());
        assert!(!jobs.cancel("tab"));
    }

    #[test]
    fn an_ended_job_cannot_be_cancelled() {
        let jobs = Jobs::default();
        let job = jobs.start("tab", "c1");
        let cancel = job.cancel.clone();
        assert!(!cancel.is_cancelled());
        drop(job);
        assert!(!jobs.cancel("tab"));
        assert!(!cancel.is_cancelled());
    }

    #[test]
    fn ids_increase_across_keys() {
        let jobs = Jobs::default();
        let first = jobs.start("c1", "conn").id;
        let second = jobs.start("c1", "conn").id;
        let third = jobs.start("c2", "conn").id;
        assert!(first < second && second < third);
    }

    #[test]
    fn keys_are_independent_and_connections_cancel_together() {
        let jobs = Jobs::default();
        let a = jobs.start("tab-a", "c1");
        let b = jobs.start("import-1", "c1");
        let c = jobs.start("tab-c", "c2");
        assert!(!a.cancel.is_cancelled() && !b.cancel.is_cancelled());
        jobs.cancel_connection("c1");
        assert!(a.cancel.is_cancelled() && b.cancel.is_cancelled() && !c.cancel.is_cancelled());
    }

    #[test]
    fn a_job_whose_work_panics_still_ends() {
        let jobs = Jobs::default();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _job = jobs.start("tab", "c1");
            assert!(jobs.has_connection("c1"));
            panic!("boom");
        }));
        assert!(panicked.is_err());
        assert!(!jobs.has_connection("c1"), "a panicked job must not keep its connection busy");
    }
}
