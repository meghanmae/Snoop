//! What one refresh can reuse from the last, kept next to the config as
//! <name>.cache.json. It holds real names and work item history, like the
//! config, so it stays out of git.
//!
//! - Work item history, by revision number: an item whose revision hasn't
//!   moved has no new updates, so its history is reused as it is. Fetched
//!   once per refresh, too, however many parts of the refresh want it.
//! - Comment counts on PRs completed more than a week ago.
//! - Linked PRs outside the watched repos, once they're closed.
//! - The last dashboard data, shown while the next refresh runs.
//!
//! Only what a refresh used is saved, so the file doesn't grow without end.
//! Delete the file to start afresh: nothing is lost but time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Result;
use chrono::{Days, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::OnceCell;

use crate::ado::{Ado, values};

/// Bumped whenever what's saved changes shape: an older file is just ignored.
const VERSION: u32 = 1;
/// ADO's most updates per call.
const UPDATES_PAGE: usize = 200;
/// A comment can still land on a PR just after it completes.
const COMMENTS_SETTLE_DAYS: u64 = 7;

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    version: u32,
    /// Trimmed updates by the work item's updates URL.
    history: HashMap<String, History>,
    /// (all, from reviewers) by the PR's URL.
    comments: HashMap<String, (usize, usize)>,
    /// Closed PRs by id.
    linked: HashMap<String, Value>,
    last: Option<Last>,
}

#[derive(Serialize, Deserialize, Clone)]
struct History {
    rev: i64,
    updates: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
struct Last {
    organization: String,
    project: String,
    payload: Value,
}

/// The file for a config: snoop.config.json keeps snoop.cache.json.
pub fn path_for(config: &Path) -> PathBuf {
    let stem = config.file_stem().and_then(|s| s.to_str()).unwrap_or("snoop");
    let stem = stem.strip_suffix(".config").unwrap_or(stem);
    config.with_file_name(format!("{stem}.cache.json"))
}

fn load(path: &Path) -> Saved {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Saved>(&text).ok())
        .filter(|saved| saved.version == VERSION)
        .unwrap_or_default()
}

/// The last refresh's dashboard data, if it was for this org and project.
pub fn last_payload(path: &Path, organization: &str, project: &str) -> Option<Value> {
    let last = load(path).last?;
    (last.organization.eq_ignore_ascii_case(organization) && last.project.eq_ignore_ascii_case(project)).then_some(last.payload)
}

type Pending = Arc<OnceCell<Arc<Vec<Value>>>>;

/// One refresh's view of the cache: reads from the last, records what this
/// one used.
pub struct Store {
    path: PathBuf,
    old: Saved,
    next: Mutex<Saved>,
    /// One fetch per work item, however many ask for it at once.
    pending: Mutex<HashMap<String, Pending>>,
    pub history_reused: AtomicUsize,
    pub history_fetched: AtomicUsize,
    pub comments_reused: AtomicUsize,
    pub linked_reused: AtomicUsize,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Store {
    pub fn open(path: PathBuf) -> Store {
        let old = load(&path);
        Store {
            path,
            old,
            next: Mutex::new(Saved { version: VERSION, ..Saved::default() }),
            pending: Mutex::default(),
            history_reused: AtomicUsize::new(0),
            history_fetched: AtomicUsize::new(0),
            comments_reused: AtomicUsize::new(0),
            linked_reused: AtomicUsize::new(0),
        }
    }

    /// A work item's updates, oldest first, trimmed to what Snoop reads (see
    /// trim). `url` is its updates URL without a query; `rev` its current
    /// revision, when known - without one the result isn't kept.
    pub async fn updates(&self, ado: &Ado, url: &str, rev: Option<i64>) -> Result<Arc<Vec<Value>>> {
        let cell = Arc::clone(lock(&self.pending).entry(url.to_string()).or_default());
        let updates = cell
            .get_or_try_init(|| async {
                if let Some(saved) = rev.and_then(|rev| self.old.history.get(url).filter(|h| h.rev == rev)) {
                    self.history_reused.fetch_add(1, Ordering::Relaxed);
                    lock(&self.next).history.insert(url.to_string(), saved.clone());
                    return Ok::<_, anyhow::Error>(Arc::new(saved.updates.clone()));
                }
                let mut all = vec![];
                loop {
                    let page = values(ado.get(&format!("{url}?$top={UPDATES_PAGE}&$skip={}&api-version=7.1", all.len())).await?);
                    let n = page.len();
                    all.extend(page.iter().map(trim));
                    if n < UPDATES_PAGE {
                        break;
                    }
                }
                self.history_fetched.fetch_add(1, Ordering::Relaxed);
                if let Some(rev) = rev {
                    lock(&self.next).history.insert(url.to_string(), History { rev, updates: all.clone() });
                }
                Ok(Arc::new(all))
            })
            .await?;
        Ok(Arc::clone(updates))
    }

    /// Comment counts saved for a PR that completed a while before today.
    pub fn comments(&self, url: &str, closed: Option<NaiveDate>, today: NaiveDate) -> Option<(usize, usize)> {
        let settled = closed.is_some_and(|day| day + Days::new(COMMENTS_SETTLE_DAYS) < today);
        let counts = *self.old.comments.get(url).filter(|_| settled)?;
        self.comments_reused.fetch_add(1, Ordering::Relaxed);
        self.keep_comments(url, counts);
        Some(counts)
    }

    pub fn keep_comments(&self, url: &str, counts: (usize, usize)) {
        lock(&self.next).comments.insert(url.to_string(), counts);
    }

    /// A linked PR saved once it had closed.
    pub fn linked(&self, key: &str) -> Option<Value> {
        let pr = self.old.linked.get(key)?.clone();
        self.linked_reused.fetch_add(1, Ordering::Relaxed);
        self.keep_linked(key, &pr);
        Some(pr)
    }

    /// Keeps a linked PR for next time, unless it's still open.
    pub fn keep_linked(&self, key: &str, pr: &Value) {
        if pr["status"].as_str().is_some_and(|s| s != "active") {
            lock(&self.next).linked.insert(key.to_string(), pr.clone());
        }
    }

    /// Writes what this refresh used, with its dashboard data. A failure only
    /// costs the next refresh some time, so it's a warning, not an error.
    pub fn save(self, organization: &str, project: &str, payload: &Value) {
        let mut next = self.next.into_inner().unwrap_or_else(PoisonError::into_inner);
        next.last = Some(Last { organization: organization.into(), project: project.into(), payload: payload.clone() });
        let write = || -> Result<()> {
            let partial = self.path.with_extension("json.partial");
            std::fs::write(&partial, serde_json::to_vec(&next)?)?;
            std::fs::rename(&partial, &self.path)?;
            Ok(())
        };
        if let Err(err) = write() {
            println!("WARNING: could not save {} - {err:#}", self.path.display());
        }
    }
}

/// An update cut down to what Snoop reads: who made it and when, which fields
/// changed, the new state, assignee and changed date, and whether links
/// changed. The rest (descriptions, comments) would only bloat the cache.
pub fn trim(update: &Value) -> Value {
    let mut fields = Map::new();
    for (key, change) in update["fields"].as_object().into_iter().flatten() {
        let kept = match key.as_str() {
            "System.State" | "System.ChangedDate" => json!({ "newValue": change["newValue"] }),
            "System.AssignedTo" => match change.get("newValue") {
                Some(who) => json!({ "newValue": { "displayName": who["displayName"], "uniqueName": who["uniqueName"] } }),
                None => json!({}),
            },
            _ => Value::Null,
        };
        fields.insert(key.clone(), kept);
    }
    let mut out = json!({ "fields": fields, "revisedDate": update["revisedDate"] });
    if let Some(who) = update["revisedBy"].as_object() {
        out["revisedBy"] = json!({ "displayName": who.get("displayName"), "uniqueName": who.get("uniqueName") });
    }
    if !update["relations"].is_null() {
        out["relations"] = json!(true);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_file_sits_beside_the_config() {
        assert_eq!(path_for(Path::new("C:/x/snoop.config.json")), PathBuf::from("C:/x/snoop.cache.json"));
        assert_eq!(path_for(Path::new("team.json")), PathBuf::from("team.cache.json"));
    }

    fn temp_file(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("snoop-test-{}-{name}.cache.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn seeded(name: &str) -> PathBuf {
        let path = temp_file(name);
        let mut saved = Saved { version: VERSION, ..Saved::default() };
        let updates = vec![json!({ "fields": { "System.State": { "newValue": "Active" } } })];
        saved.history.insert("u/1".into(), History { rev: 5, updates: updates.clone() });
        saved.history.insert("u/2".into(), History { rev: 9, updates });
        saved.comments.insert("pr/1".into(), (4, 3));
        saved.linked.insert("org/7".into(), json!({ "status": "completed" }));
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        path
    }

    #[tokio::test]
    async fn unchanged_history_is_reused_once_and_unused_dropped() {
        let path = seeded("reuse");
        let store = Store::open(path.clone());
        let ado = Ado::offline();
        // Same revision: from the cache, no request made (offline would fail).
        let first = store.updates(&ado, "u/1", Some(5)).await.unwrap();
        assert_eq!(first[0]["fields"]["System.State"]["newValue"], "Active");
        // Asked again in the same refresh: the same answer, not a second lookup.
        store.updates(&ado, "u/1", Some(5)).await.unwrap();
        assert_eq!(store.history_reused.load(Ordering::Relaxed), 1);
        assert_eq!(store.history_fetched.load(Ordering::Relaxed), 0);

        store.save("Org", "Proj", &json!({ "meta": { "run": 1 } }));
        let saved = load(&path);
        // u/2 wasn't used this refresh, so it's gone.
        assert!(saved.history.contains_key("u/1"));
        assert!(!saved.history.contains_key("u/2"));
        assert_eq!(last_payload(&path, "org", "PROJ").unwrap()["meta"]["run"], 1);
        assert!(last_payload(&path, "other", "Proj").is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn comments_are_reused_once_settled() {
        let path = seeded("comments");
        let store = Store::open(path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let day = |d| NaiveDate::from_ymd_opt(2026, 12, d);
        assert_eq!(store.comments("pr/1", day(1), today), Some((4, 3)));
        // Closed a few days ago: comments may still come, so fetch again.
        assert_eq!(store.comments("pr/1", day(13), today), None);
        assert_eq!(store.comments("pr/1", None, today), None);
        assert_eq!(store.comments("pr/2", day(1), today), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn only_closed_linked_prs_are_kept() {
        let path = seeded("linked");
        let store = Store::open(path.clone());
        assert!(store.linked("org/7").is_some());
        store.keep_linked("org/8", &json!({ "status": "active" }));
        store.keep_linked("org/9", &json!({ "status": "abandoned" }));
        store.save("o", "p", &json!({}));
        let saved = load(&path);
        assert!(saved.linked.contains_key("org/7"));
        assert!(!saved.linked.contains_key("org/8"));
        assert!(saved.linked.contains_key("org/9"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_older_cache_version_is_ignored() {
        let path = temp_file("version");
        std::fs::write(&path, r#"{"version":0,"history":{},"comments":{},"linked":{},"last":{"organization":"o","project":"p","payload":{}}}"#).unwrap();
        assert!(last_payload(&path, "o", "p").is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn trim_keeps_what_is_read() {
        let update = json!({
            "revisedBy": { "displayName": "Ann", "uniqueName": "ann@x", "imageUrl": "big" },
            "revisedDate": "2026-01-02T03:04:05Z",
            "relations": { "added": [{ "rel": "ArtifactLink" }] },
            "fields": {
                "System.State": { "oldValue": "New", "newValue": "Active" },
                "System.AssignedTo": { "newValue": { "displayName": "Bo", "uniqueName": "bo@x", "descriptor": "d" } },
                "System.ChangedDate": { "newValue": "2026-01-02T03:04:05Z" },
                "System.Description": { "newValue": "a very long description" }
            }
        });
        let t = trim(&update);
        assert_eq!(t["fields"]["System.State"]["newValue"], "Active");
        assert_eq!(t["fields"]["System.AssignedTo"]["newValue"]["uniqueName"], "bo@x");
        assert_eq!(t["fields"]["System.ChangedDate"]["newValue"], "2026-01-02T03:04:05Z");
        assert!(t["fields"].as_object().unwrap().contains_key("System.Description"));
        assert!(t["fields"]["System.Description"].is_null());
        assert_eq!(t["revisedBy"]["displayName"], "Ann");
        assert!(t["revisedBy"].get("imageUrl").is_none());
        assert_eq!(t["relations"], true);

        // A cleared assignee has no newValue, and must stay that way.
        let cleared = trim(&json!({ "fields": { "System.AssignedTo": { "oldValue": { "displayName": "Bo" } } } }));
        assert!(cleared["fields"]["System.AssignedTo"].get("newValue").is_none());
        assert!(cleared.get("revisedBy").is_none());
        assert!(cleared.get("relations").is_none());
    }
}
