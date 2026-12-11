use std::collections::HashMap;
use std::io;
use std::path::Path;

use barsql_core::HistoryEntry;
use barsql_core::clock::now_rfc3339;
use barsql_core::scope::{base_id, same_connection};

use crate::JsonStore;

pub const HISTORY_LIMIT: usize = 500;

// Stored oldest-first so appends are cheap. Listing walks back from the end for newest-first.
pub struct HistoryStore {
    store: JsonStore<Vec<HistoryEntry>>,
}

impl HistoryStore {
    pub fn open(data_dir: &Path) -> io::Result<Self> {
        let store: JsonStore<Vec<HistoryEntry>> = JsonStore::open(data_dir.join("query_history.json"))?;
        // A hand-edited file shouldn't stay oversized until the next add.
        store.lock().commit(trim);
        Ok(Self { store })
    }

    // The id and time `add` would give an entry that has none.
    pub fn stamped(mut entry: HistoryEntry) -> HistoryEntry {
        if entry.id.is_empty() {
            entry.id = uuid::Uuid::new_v4().to_string();
        }
        if entry.executed_at.is_empty() {
            entry.executed_at = now_rfc3339();
        }
        entry
    }

    pub fn add(&self, entry: HistoryEntry) -> io::Result<HistoryEntry> {
        Ok(self.add_all(vec![entry])?.remove(0))
    }

    // A whole run in one write, since each write saves the whole file. It saves a borrowed view, not a copy.
    pub fn add_all(&self, added: Vec<HistoryEntry>) -> io::Result<Vec<HistoryEntry>> {
        let mut entries = self.store.lock();
        let added: Vec<HistoryEntry> = added.into_iter().map(Self::stamped).collect();
        if added.is_empty() {
            return Ok(added);
        }
        {
            let all: Vec<&HistoryEntry> = entries.iter().chain(&added).collect();
            let keep = kept(&all);
            let next: Vec<&HistoryEntry> = all.iter().zip(keep).filter(|(_, keep)| *keep).map(|(e, _)| *e).collect();
            entries.write(&next)?;
        }
        entries.commit(|entries| {
            entries.extend(added.iter().cloned());
            trim(entries);
        });
        Ok(added)
    }

    pub fn list(&self, connection_id: &str, limit: usize) -> Vec<HistoryEntry> {
        let limit = if limit == 0 { 100 } else { limit };
        self.store.read(|entries| {
            entries
                .iter()
                .rev()
                .filter(|e| connection_id.is_empty() || same_connection(&e.connection_id, connection_id))
                .take(limit)
                .cloned()
                .collect()
        })
    }

    // Each connection's last run on any of its databases, newest first, without copying the SQL.
    pub fn last_runs(&self) -> Vec<(String, String)> {
        let mut last: Vec<(String, String)> = Vec::new();
        for entry in self.store.lock().iter().rev() {
            let id = base_id(&entry.connection_id);
            if !last.iter().any(|(seen, _)| seen == id) {
                last.push((id.to_string(), entry.executed_at.clone()));
            }
        }
        last
    }

    // Puts back a deleted entry where it was, by when it ran. For undoing a delete.
    pub fn restore(&self, entry: HistoryEntry) -> io::Result<()> {
        let mut entries = self.store.lock();
        if entries.iter().any(|e| e.id == entry.id) {
            return Ok(());
        }
        entries.update(|next| {
            let at = next.partition_point(|e| e.executed_at <= entry.executed_at);
            next.insert(at, entry);
            trim(next);
        })
    }

    pub fn delete(&self, id: &str) -> io::Result<bool> {
        let mut entries = self.store.lock();
        if !entries.iter().any(|e| e.id == id) {
            return Ok(false);
        }
        entries.update(|next| next.retain(|e| e.id != id))?;
        Ok(true)
    }

    pub fn clear(&self, connection_id: &str) -> io::Result<()> {
        self.store.update(|next| {
            next.retain(|e| !connection_id.is_empty() && !same_connection(&e.connection_id, connection_id))
        })
    }
}

fn trim(entries: &mut Vec<HistoryEntry>) {
    let mut keep = kept(&entries.iter().collect::<Vec<_>>()).into_iter();
    entries.retain(|_| keep.next().unwrap_or(true));
}

// Each connection keeps its newest HISTORY_LIMIT, so one long script can't push out the others' history.
fn kept(entries: &[&HistoryEntry]) -> Vec<bool> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut keep = vec![true; entries.len()];
    for (i, entry) in entries.iter().enumerate().rev() {
        let count = counts.entry(base_id(&entry.connection_id)).or_default();
        *count += 1;
        keep[i] = *count <= HISTORY_LIMIT;
    }
    keep
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn entry(connection_id: &str, sql: &str) -> HistoryEntry {
        HistoryEntry { connection_id: connection_id.into(), sql: sql.into(), ..Default::default() }
    }

    #[test]
    fn a_connection_s_databases_share_its_history() {
        let dir = tempfile::tempdir().unwrap();
        let h = HistoryStore::open(dir.path()).unwrap();
        for (id, sql) in [("c1", "SELECT 1"), ("c1/sales", "SELECT 2"), ("c2", "SELECT 3")] {
            h.add(entry(id, sql)).unwrap();
        }
        let sql = |id: &str| h.list(id, 0).into_iter().map(|e| e.sql).collect::<Vec<_>>();
        assert_eq!(sql("c1"), ["SELECT 2", "SELECT 1"]);
        assert_eq!(sql("c1/sales"), sql("c1"));
        let ids: Vec<String> = h.last_runs().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, ["c2", "c1"]);
        h.clear("c1").unwrap();
        assert_eq!(sql(""), ["SELECT 3"]);
    }

    #[test]
    fn clear_persists_per_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let h = HistoryStore::open(tmp.path()).unwrap();
        h.add(entry("c1", "SELECT 1")).unwrap();
        h.add(entry("c2", "SELECT 2")).unwrap();
        h.clear("c1").unwrap();
        let body = fs::read_to_string(tmp.path().join("query_history.json")).unwrap();
        assert!(!body.contains("\"connectionId\": \"c1\"") && !body.contains("SELECT 1"), "{body}");
        assert!(body.contains("\"connectionId\": \"c2\""), "{body}");
        let reloaded = HistoryStore::open(tmp.path()).unwrap();
        assert!(reloaded.list("c1", 100).is_empty());
        assert_eq!(reloaded.list("c2", 100).len(), 1);
    }

    #[test]
    fn a_restored_entry_goes_back_in_its_place() {
        let tmp = tempfile::tempdir().unwrap();
        let h = HistoryStore::open(tmp.path()).unwrap();
        let at =
            |n: u32| HistoryEntry { executed_at: format!("2026-01-0{n}T00:00:00Z"), ..entry("c1", &n.to_string()) };
        let (first, second, third) = (h.add(at(1)).unwrap(), h.add(at(2)).unwrap(), h.add(at(3)).unwrap());
        h.delete(&second.id).unwrap();
        h.restore(second.clone()).unwrap();
        h.restore(second.clone()).unwrap();
        let ids: Vec<String> = h.list("c1", 10).into_iter().map(|e| e.id).collect();
        assert_eq!(ids, [third.id, second.id, first.id], "newest first, once");
    }

    #[test]
    fn clear_all_writes_an_empty_array() {
        let tmp = tempfile::tempdir().unwrap();
        let h = HistoryStore::open(tmp.path()).unwrap();
        h.add(entry("c1", "SELECT 1")).unwrap();
        h.clear("").unwrap();
        assert_eq!(fs::read_to_string(tmp.path().join("query_history.json")).unwrap().trim(), "[]");
    }

    #[test]
    fn keeps_the_newest_500_and_lists_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let h = HistoryStore::open(tmp.path()).unwrap();
        for i in 0..HISTORY_LIMIT + 5 {
            h.add(entry("a", &format!("SELECT {i}"))).unwrap();
        }
        h.add(entry("b", "SELECT b")).unwrap();
        let all = h.list("a", HISTORY_LIMIT + 50);
        assert_eq!(all.len(), HISTORY_LIMIT);
        assert_eq!(all[0].sql, format!("SELECT {}", HISTORY_LIMIT + 4));
        assert_eq!(all.last().unwrap().sql, "SELECT 5");
        assert_eq!(h.list("", 0)[0].sql, "SELECT b");
        assert_eq!(h.list("a", 0).len(), 100);
        assert!(h.list("b", 3).iter().all(|e| e.connection_id == "b"));
        let first = all[0].clone();
        assert!(!first.id.is_empty() && !first.executed_at.is_empty());
        assert!(h.delete(&first.id).unwrap());
        assert!(!h.delete(&first.id).unwrap());
    }

    #[test]
    fn a_run_is_added_in_one_write_and_still_trimmed() {
        let tmp = tempfile::tempdir().unwrap();
        let h = HistoryStore::open(tmp.path()).unwrap();
        h.add(entry("c1", "SELECT 0")).unwrap();
        let run: Vec<HistoryEntry> = (1..=HISTORY_LIMIT).map(|i| entry("c1", &format!("SELECT {i}"))).collect();
        let added = h.add_all(run).unwrap();
        assert_eq!(added.len(), HISTORY_LIMIT);
        assert!(added.iter().all(|e| !e.id.is_empty() && !e.executed_at.is_empty()));
        let listed = h.list("c1", HISTORY_LIMIT + 1);
        assert_eq!(listed.len(), HISTORY_LIMIT, "the oldest one went");
        assert_eq!((listed[0].sql.as_str(), listed[HISTORY_LIMIT - 1].sql.as_str()), ("SELECT 500", "SELECT 1"));
        let reloaded = HistoryStore::open(tmp.path()).unwrap().list("c1", HISTORY_LIMIT);
        assert_eq!(reloaded, listed);
        assert!(h.add_all(Vec::new()).unwrap().is_empty());
    }

    #[test]
    fn a_long_script_keeps_the_other_connections_history() {
        let tmp = tempfile::tempdir().unwrap();
        let h = HistoryStore::open(tmp.path()).unwrap();
        h.add(entry("c2", "SELECT 2")).unwrap();
        h.add(entry("c1/sales", "SELECT 0")).unwrap();
        let run: Vec<HistoryEntry> = (1..=HISTORY_LIMIT).map(|i| entry("c1", &format!("SELECT {i}"))).collect();
        h.add_all(run).unwrap();
        assert_eq!(h.list("c2", 0).len(), 1);
        assert_eq!(h.list("c1", HISTORY_LIMIT + 1).len(), HISTORY_LIMIT, "a connection's databases share its limit");
        let reloaded = HistoryStore::open(tmp.path()).unwrap();
        assert_eq!(reloaded.list("", HISTORY_LIMIT + 5).len(), HISTORY_LIMIT + 1);
    }

    #[test]
    fn a_failed_write_leaves_the_store_as_the_file_is() {
        let tmp = tempfile::tempdir().unwrap();
        let h = HistoryStore::open(tmp.path()).unwrap();
        let kept = h.add(entry("c1", "SELECT 1")).unwrap();
        crate::block_writes(tmp.path(), "query_history.json");
        assert!(h.add(entry("c1", "SELECT 2")).is_err());
        assert!(h.restore(entry("c1", "SELECT 3")).is_err());
        assert!(h.delete(&kept.id).is_err());
        assert!(h.clear("").is_err());
        let ids: Vec<String> = h.list("", 10).into_iter().map(|e| e.id).collect();
        assert_eq!(ids, [kept.id]);
    }
}
