//! Team stats: the longer window behind the Teams view. Pulls every PR created
//! since stats.monthsBack (plus any still open) and every story/task still open
//! or closed since then. The page does the arithmetic; this only ships the
//! records, tied to roster ids.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use chrono::{Datelike, Local, Months, NaiveDate, TimeZone};
use futures_util::future::join_all;
use serde_json::{Value, json};

use crate::ado::{Ado, escape, str_at, values};
use crate::cache::Store;
use crate::collect::{area_clause, local, pr_pages, quote, wiql_ids};
use crate::config::Settings;
use crate::identity::Resolver;

pub struct Raw {
    from: NaiveDate,
    today: NaiveDate,
    prs: Vec<(String, Value)>,
    items: Vec<Item>,
    /// Every state seen, in ADO's workflow order, with its category.
    states: Vec<(String, String)>,
    /// PRs linked to a work item that aren't in the configured repos, by id.
    linked: HashMap<i64, Value>,
    /// Comments on each PR completed in the window, by id: (all, from reviewers).
    comments: HashMap<i64, (usize, usize)>,
    /// Stories, bugs and tasks left out for sitting under an excluded feature.
    excluded: usize,
}

/// A state the item moved into, when, and who it was assigned to at the time.
#[derive(Debug, PartialEq)]
struct Transition {
    state: String,
    at: String,
    name: String,
    email: String,
}

struct Item {
    id: i64,
    /// ADO's revision number: unchanged, so is the history.
    rev: Option<i64>,
    /// Index into Settings.work_item_projects.
    project: usize,
    /// Every state change, oldest first. Only fetched for stories and bugs
    /// that have started, for timing how long they take to reach review.
    history: Vec<Transition>,
    /// Pull requests linked to the item (its Development section).
    pull_requests: Vec<i64>,
    fields: Value,
    category: String,
    closed: Option<NaiveDate>,
    kind: Kind,
    parent: Option<i64>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Story,
    Bug,
    Task,
}

impl Kind {
    fn of(work_item_type: &str) -> Kind {
        if work_item_type.eq_ignore_ascii_case("Task") {
            Kind::Task
        } else if work_item_type.eq_ignore_ascii_case("Bug") {
            Kind::Bug
        } else {
            Kind::Story
        }
    }

    fn key(self) -> &'static str {
        match self {
            Kind::Story => "story",
            Kind::Bug => "bug",
            Kind::Task => "task",
        }
    }
}

/// Only stories carry points. Bugs and tasks are fetched as their own kinds,
/// and features and epics sit above stories, so their points would count the
/// same work twice.
fn query_types(story_types: &[String]) -> Vec<String> {
    let not_stories = ["Task", "Bug", "Feature", "Epic"];
    let mut types: Vec<String> = vec![];
    for t in story_types {
        let t = t.trim();
        if !t.is_empty() && !not_stories.iter().any(|n| n.eq_ignore_ascii_case(t)) && !types.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            types.push(t.to_string());
        }
    }
    types.push("Bug".into());
    types.push("Task".into());
    types
}

/// State names differ per process (Done vs Closed, Removed vs Cut). Used only
/// when ADO can't say which category a state belongs to.
fn fallback_category(state: &str) -> &'static str {
    let is = |names: &[&str]| names.iter().any(|n| n.eq_ignore_ascii_case(state));
    if is(&["Closed", "Done", "Completed"]) {
        "Completed"
    } else if is(&["Removed", "Cut"]) {
        "Removed"
    } else if is(&["Resolved"]) {
        "Resolved"
    } else if is(&["New", "Proposed", "To Do", "Approved", "Design"]) {
        "Proposed"
    } else {
        "InProgress"
    }
}

pub async fn fetch(ado: &Ado, s: &Settings, today: NaiveDate, cache: &Store) -> Result<Raw> {
    let c = &s.config;
    let from = today.checked_sub_months(Months::new(c.stats.months_back)).unwrap_or(today);
    let from_iso = Local
        .from_local_datetime(&from.and_hms_opt(0, 0, 0).unwrap_or_default())
        .earliest()
        .map(|d| d.to_utc().format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default();

    let pr_ado = ado.step("Stats: PRs");
    let (prs, items) = tokio::join!(fetch_prs(&pr_ado, s, &from_iso), fetch_items(ado, s, from, cache));
    let (items, states, excluded) = items?;
    let (linked_ado, comment_ado) = (ado.step("Stats: linked PRs"), ado.step("Stats: PR comments"));
    let (linked, comments) = tokio::join!(
        fetch_linked_prs(&linked_ado, s, &prs, &items, cache),
        fetch_pr_comments(&comment_ado, s, &prs, from, today, cache)
    );
    let raw = Raw { from, today, prs, items, states, linked, comments, excluded };
    println!("Team stats since {from}: {} PRs, {} stories/bugs/tasks", raw.prs.len(), raw.items.len());
    Ok(raw)
}

/// People's comments on a PR - not Azure DevOps' own notes (votes, pushes,
/// status changes) or deleted ones: (all of them, those from someone other
/// than the PR's author).
fn count_comments(threads: &[Value], author: &str) -> (usize, usize) {
    let mut all = 0;
    let mut reviewers = 0;
    for comment in threads.iter().filter_map(|t| t["comments"].as_array()).flatten() {
        if str_at(comment, &["commentType"]) == "system" || comment["isDeleted"].as_bool() == Some(true) {
            continue;
        }
        all += 1;
        if !str_at(comment, &["author", "uniqueName"]).eq_ignore_ascii_case(author) {
            reviewers += 1;
        }
    }
    (all, reviewers)
}

/// Comment counts for every PR completed inside the window, by PR id.
async fn fetch_pr_comments(
    ado: &Ado,
    s: &Settings,
    prs: &[(String, Value)],
    from: NaiveDate,
    today: NaiveDate,
    cache: &Store,
) -> HashMap<i64, (usize, usize)> {
    let base = format!("https://dev.azure.com/{}/{}/_apis", s.config.organization, escape(&s.config.project));
    let done: Vec<&(String, Value)> = prs
        .iter()
        .filter(|(_, pr)| str_at(pr, &["status"]) == "completed" && local(&pr["closedDate"]).is_some_and(|d| d.date_naive() >= from))
        .collect();
    let results = join_all(done.iter().map(|(repo, pr)| {
        let id = pr["pullRequestId"].as_i64().unwrap_or(0);
        let url = format!("{base}/git/repositories/{}/pullRequests/{id}", escape(repo));
        let closed = local(&pr["closedDate"]).map(|d| d.date_naive());
        async move {
            if let Some(counts) = cache.comments(&url, closed, today) {
                return (id, Ok(counts));
            }
            let result = ado.get(&format!("{url}/threads?api-version=7.1")).await;
            let counts = result.map(|threads| count_comments(&values(threads), str_at(pr, &["createdBy", "uniqueName"])));
            if let Ok(counts) = counts {
                cache.keep_comments(&url, counts);
            }
            (id, counts)
        }
    }))
    .await;
    let mut out = HashMap::new();
    for (id, result) in results {
        match result {
            Ok(counts) => {
                out.insert(id, counts);
            }
            Err(err) => println!("WARNING: comments on PR {id} - {err:#}"),
        }
    }
    println!("PR comments: {} completed PRs", out.len());
    out
}

/// "vstfs:///Git/PullRequestId/{project}%2F{repo}%2F{id}" - how a work item
/// links to a pull request.
fn linked_pr_id(url: &str) -> Option<i64> {
    const PREFIX: &str = "vstfs:///git/pullrequestid/";
    if url.len() <= PREFIX.len() || !url[..PREFIX.len()].eq_ignore_ascii_case(PREFIX) {
        return None;
    }
    let rest = url[PREFIX.len()..].replace("%2F", "/").replace("%2f", "/");
    rest.rsplit('/').next()?.parse().ok()
}

/// PRs linked to a timed story or bug but opened in a repo Snoop doesn't
/// watch - another team's, say - fetched one by one so the link still counts.
async fn fetch_linked_prs(ado: &Ado, s: &Settings, prs: &[(String, Value)], items: &[Item], cache: &Store) -> HashMap<i64, Value> {
    let known: HashSet<i64> = prs.iter().filter_map(|(_, pr)| pr["pullRequestId"].as_i64()).collect();
    let mut wanted: Vec<i64> = items
        .iter()
        .filter(|i| !i.history.is_empty())
        .flat_map(|i| i.pull_requests.iter().copied())
        .filter(|id| !known.contains(id))
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    if wanted.is_empty() {
        return HashMap::new();
    }
    let org = &s.config.organization;
    let results = join_all(wanted.iter().map(|id| {
        let url = format!("https://dev.azure.com/{org}/_apis/git/pullrequests/{id}?api-version=7.1");
        let key = format!("{org}/{id}");
        async move {
            if let Some(pr) = cache.linked(&key) {
                return (*id, Ok(pr));
            }
            let result = ado.get(&url).await;
            if let Ok(pr) = &result {
                cache.keep_linked(&key, pr);
            }
            (*id, result)
        }
    }))
    .await;
    let mut out = HashMap::new();
    for (id, result) in results {
        // A PR in another org, or one since deleted, just goes untimed.
        if let Ok(pr) = result {
            out.insert(id, pr);
        }
    }
    println!("Linked PRs outside the watched repos: {} of {} found", out.len(), wanted.len());
    out
}

/// Everything created in the window, plus anything still open, so a draft that
/// has sat for a year still shows up as a draft.
async fn fetch_prs(ado: &Ado, s: &Settings, from_iso: &str) -> Vec<(String, Value)> {
    let c = &s.config;
    let base = format!("https://dev.azure.com/{}/{}/_apis", c.organization, escape(&c.project));

    let created = format!("searchCriteria.status=all&searchCriteria.queryTimeRangeType=created&searchCriteria.minTime={from_iso}");
    let lists = join_all(s.repos.iter().map(|repo| {
        let (base, created) = (&base, &created);
        async move {
            let (recent, open) =
                tokio::join!(pr_pages(ado, base, repo, created), pr_pages(ado, base, repo, "searchCriteria.status=active"));
            let mut out = vec![];
            let mut ids = HashSet::new();
            for result in [recent, open] {
                match result {
                    Ok(list) => {
                        for pr in list {
                            if ids.insert(pr["pullRequestId"].as_i64().unwrap_or(-1)) {
                                out.push((repo.clone(), pr));
                            }
                        }
                    }
                    Err(err) => println!("WARNING: PRs for {repo} - {err:#}"),
                }
            }
            out
        }
    }))
    .await;
    lists.into_iter().flatten().collect()
}

async fn fetch_items(ado: &Ado, s: &Settings, from: NaiveDate, cache: &Store) -> Result<(Vec<Item>, Vec<(String, String)>, usize)> {
    let c = &s.config;
    let history_ado = ado.step("Stats: state history");
    let ado = &ado.step("Stats: work items");
    let types = query_types(&c.stats.story_types);
    let mut state_order: Vec<(String, String)> = vec![];

    // Narrow to the configured area paths, plus any team's own - a team's area
    // path need not sit under the global one.
    let mut areas = vec![];
    if !c.work_items.area_paths.is_empty() {
        let mut seen = HashSet::new();
        for path in c.work_items.area_paths.iter().chain(s.teams.iter().flat_map(|t| t.area_paths.iter())) {
            if seen.insert(path.to_lowercase()) {
                areas.push(path.clone());
            }
        }
    }

    let mut items = vec![];
    let mut excluded = 0;
    // Titles and parents of the features and epics above the work, as they're found.
    let mut tree: HashMap<i64, (String, Option<i64>)> = HashMap::new();
    for (project_index, project) in s.work_item_projects.iter().enumerate() {
        let base = format!("https://dev.azure.com/{}/{}/_apis", s.work_item_org, escape(project));

        // Ask ADO which category each state belongs to rather than hard-coding names.
        let states = join_all(types.iter().map(|t| {
            let url = format!("{base}/wit/workitemtypes/{}/states?api-version=7.1", escape(t));
            async move { (t.clone(), ado.get(&url).await) }
        }))
        .await;
        let mut categories: HashMap<(String, String), String> = HashMap::new();
        for (kind, result) in states {
            // An error means the type isn't in this process - fine.
            for state in result.map(values).unwrap_or_default() {
                let (name, category) = (str_at(&state, &["name"]).to_string(), str_at(&state, &["category"]).to_string());
                if !state_order.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)) {
                    state_order.push((name.clone(), category.clone()));
                }
                categories.insert((kind.clone(), name), category);
            }
        }
        let names_in = |category: &str, defaults: &[&str]| {
            let mut names: Vec<String> = defaults.iter().map(|s| s.to_string()).collect();
            for ((_, state), cat) in &categories {
                if cat == category && !names.contains(state) {
                    names.push(state.clone());
                }
            }
            names.iter().map(|n| quote(n)).collect::<Vec<_>>().join(", ")
        };

        let query = format!(
            "SELECT [System.Id] FROM WorkItems WHERE [System.TeamProject] = {} AND [System.WorkItemType] IN ({}) \
             AND [System.State] NOT IN ({}) AND ([System.State] NOT IN ({}) OR [System.ChangedDate] >= '{}'){}",
            quote(project),
            types.iter().map(|t| quote(t)).collect::<Vec<_>>().join(", "),
            names_in("Removed", &["Removed"]),
            names_in("Completed", &["Closed", "Done"]),
            from.format("%Y-%m-%d"),
            area_clause(&areas)
        );
        let ids = match wiql_ids(ado, &base, &query).await {
            Ok(ids) => ids,
            Err(err) => {
                println!("WARNING: stats query against {project} failed: {err:#}");
                println!("         On a big shared project, set workItems.areaPaths (or a team's areaPaths) to narrow it.");
                continue;
            }
        };

        // WIQL only returns ids; pull the fields in batches of 200.
        let batches = join_all(ids.chunks(200).map(|chunk| {
            let url = format!("{base}/wit/workitemsbatch?api-version=7.1");
            // The batch call leaves System.Parent out; relations carry it instead.
            let body = json!({ "ids": chunk, "$expand": "relations" });
            async move { ado.post(&url, &body).await }
        }))
        .await;

        for batch in batches {
            for mut item in values(batch?) {
                let fields = item["fields"].take();
                let kind = str_at(&fields, &["System.WorkItemType"]).to_string();
                let state = str_at(&fields, &["System.State"]).to_string();
                let category = categories
                    .get(&(kind.clone(), state.clone()))
                    .cloned()
                    .unwrap_or_else(|| fallback_category(&state).to_string());
                if category == "Removed" {
                    continue;
                }

                let mut closed = None;
                if category == "Completed" {
                    // Changed in the window isn't closed in the window.
                    let date = ["Microsoft.VSTS.Common.ClosedDate", "Microsoft.VSTS.Common.StateChangeDate", "System.ChangedDate"]
                        .iter()
                        .find_map(|f| local(&fields[*f]))
                        .map(|d| d.date_naive());
                    match date {
                        Some(day) if day >= from => closed = Some(day),
                        _ => continue,
                    }
                }
                let parent = parent_of(&item);
                let pull_requests = item["relations"]
                    .as_array()
                    .map(|links| {
                        links
                            .iter()
                            .filter(|l| str_at(l, &["rel"]) == "ArtifactLink")
                            .filter_map(|l| linked_pr_id(str_at(l, &["url"])))
                            .collect()
                    })
                    .unwrap_or_default();
                items.push(Item {
                    id: item["id"].as_i64().unwrap_or(0),
                    rev: item["rev"].as_i64(),
                    project: project_index,
                    history: vec![],
                    pull_requests,
                    fields,
                    category,
                    closed,
                    kind: Kind::of(&kind),
                    parent,
                });
            }
        }
        println!("Stories, bugs and tasks: {}/{project}  {}", s.work_item_org, ids.len());

        // Work under an excluded feature goes before anything else is fetched for it.
        if !c.stats.exclude_features.is_empty() {
            let before = items.len();
            drop_excluded(ado, &s.work_item_org, &c.stats.exclude_features, &mut items, &mut tree).await;
            if items.len() < before {
                println!("Left out under {}: {} stories, bugs and tasks", c.stats.exclude_features.join(", "), before - items.len());
            }
            excluded += before - items.len();
        }

        // State history, for how long work takes to reach review. Tasks don't
        // go through review, and nothing that hasn't started has a history yet.
        let wanted: Vec<usize> = (0..items.len())
            .filter(|&i| items[i].project == project_index && items[i].kind != Kind::Task && items[i].category != "Proposed")
            .collect();
        let histories = join_all(wanted.iter().map(|&i| {
            let url = format!("{base}/wit/workitems/{}/updates", items[i].id);
            let (ado, rev) = (&history_ado, items[i].rev);
            async move { cache.updates(ado, &url, rev).await }
        }))
        .await;
        let mut fetched = 0;
        for (&i, result) in wanted.iter().zip(histories) {
            match result {
                Ok(updates) => {
                    items[i].history = transitions(&updates);
                    fetched += 1;
                }
                Err(err) => println!("WARNING: history for #{} - {err:#}", items[i].id),
            }
        }
        println!("State history: {}/{project}  {fetched} stories and bugs", s.work_item_org);
    }
    Ok((items, state_order, excluded))
}

/// The work item's parent, from its relations.
fn parent_of(item: &Value) -> Option<i64> {
    item["relations"].as_array().and_then(|links| {
        links
            .iter()
            .find(|l| str_at(l, &["rel"]) == "System.LinkTypes.Hierarchy-Reverse")
            .and_then(|l| str_at(l, &["url"]).rsplit('/').next()?.parse().ok())
    })
}

/// Drops every item with an excluded feature (by title or id) anywhere above
/// it. Only stories, bugs and tasks are loaded, so the features and epics above
/// them are fetched here, a level at a time. One that can't be fetched just
/// ends the climb: its work stays in.
async fn drop_excluded(ado: &Ado, org: &str, excluded: &[String], items: &mut Vec<Item>, tree: &mut HashMap<i64, (String, Option<i64>)>) {
    for item in items.iter() {
        tree.insert(item.id, (str_at(&item.fields, &["System.Title"]).to_string(), item.parent));
    }
    let url = format!("https://dev.azure.com/{org}/_apis/wit/workitemsbatch?api-version=7.1");
    let mut tried: HashSet<i64> = HashSet::new();
    for _ in 0..6 {
        let mut missing: Vec<i64> =
            tree.values().filter_map(|(_, parent)| *parent).filter(|p| !tree.contains_key(p) && !tried.contains(p)).collect();
        missing.sort_unstable();
        missing.dedup();
        if missing.is_empty() {
            break;
        }
        tried.extend(&missing);
        let batches = join_all(missing.chunks(200).map(|chunk| {
            let body = json!({ "ids": chunk, "$expand": "relations", "errorPolicy": "omit" });
            let url = &url;
            async move { ado.post(url, &body).await }
        }))
        .await;
        for found in batches.into_iter().filter_map(Result::ok).flat_map(values) {
            if let Some(id) = found["id"].as_i64() {
                tree.insert(id, (str_at(&found["fields"], &["System.Title"]).to_string(), parent_of(&found)));
            }
        }
    }
    items.retain(|item| !under_excluded(tree, excluded, item.id));
}

/// Whether an item, or anything above it, is one of the excluded features:
/// an id, or a title in any case.
fn under_excluded(tree: &HashMap<i64, (String, Option<i64>)>, excluded: &[String], id: i64) -> bool {
    let ids: HashSet<i64> = excluded.iter().filter_map(|e| e.trim().parse().ok()).collect();
    let titles: Vec<&str> = excluded.iter().map(|e| e.trim()).filter(|e| !e.is_empty() && e.parse::<i64>().is_err()).collect();
    let mut at = Some(id);
    // Deep enough for any real hierarchy, and safe from a loop of links.
    for _ in 0..12 {
        let Some(current) = at else { return false };
        if ids.contains(&current) {
            return true;
        }
        let Some((title, parent)) = tree.get(&current) else { return false };
        if titles.iter().any(|t| t.eq_ignore_ascii_case(title.trim())) {
            return true;
        }
        at = *parent;
    }
    false
}

/// Local time to the minute, without a zone: the page measures it against
/// local weekends.
fn stamp(value: &Value) -> Option<String> {
    local(value).filter(|d| d.year() < 9000).map(|d| d.format("%Y-%m-%dT%H:%M").to_string())
}

/// Every state the item moved into, from its updates, oldest first, with
/// whoever it was assigned to at that moment.
fn transitions(updates: &[Value]) -> Vec<Transition> {
    let mut out = vec![];
    let (mut name, mut email) = (String::new(), String::new());
    for update in updates {
        let fields = &update["fields"];
        if let Some(assigned) = fields.get("System.AssignedTo") {
            // Cleared, the update has no newValue at all.
            name = str_at(&assigned["newValue"], &["displayName"]).to_string();
            email = str_at(&assigned["newValue"], &["uniqueName"]).to_string();
        }
        let Some(state) = fields["System.State"]["newValue"].as_str() else { continue };
        // ADO writes a year-9999 sentinel on some revisions.
        let Some(at) = stamp(&fields["System.ChangedDate"]["newValue"]).or_else(|| stamp(&update["revisedDate"])) else {
            continue;
        };
        out.push(Transition { state: state.to_string(), at, name: name.clone(), email: email.clone() });
    }
    out
}

/// Roster ids, plus an id of its own for each person not on the roster: -2,
/// -3 and so on, their names in `names`. The page can then say who did work
/// it can't put on anyone's row. -1 is still nobody at all.
struct People<'r, 'a> {
    resolver: &'r mut Resolver<'a>,
    names: Vec<String>,
    ids: HashMap<String, i64>,
}

impl People<'_, '_> {
    fn id(&mut self, name: &str, email: &str) -> i64 {
        if name.is_empty() && email.is_empty() {
            return -1;
        }
        let id = self.resolver.find(name, email);
        if id >= 0 {
            return id;
        }
        let key = if email.is_empty() { name.to_lowercase() } else { email.to_lowercase() };
        let next = -2 - self.names.len() as i64;
        *self.ids.entry(key).or_insert_with(|| {
            self.names.push(if name.is_empty() { email.to_string() } else { name.to_string() });
            next
        })
    }
}

pub fn build(raw: Raw, s: &Settings, resolver: &mut Resolver<'_>) -> Value {
    let st = &s.config.stats;
    let mut people = People { resolver, names: vec![], ids: HashMap::new() };

    // Every PR a work item might link to, by id.
    let by_id: HashMap<i64, &Value> = raw
        .prs
        .iter()
        .map(|(_, pr)| pr)
        .chain(raw.linked.values())
        .filter_map(|pr| Some((pr["pullRequestId"].as_i64()?, pr)))
        .collect();

    let prs: Vec<Value> = raw
        .prs
        .iter()
        .map(|(repo, pr)| {
            // Off-roster authors stay in, as -1: their PRs still count in the
            // team's totals, just not in anyone's row.
            let person = people.id(str_at(pr, &["createdBy", "displayName"]), str_at(pr, &["createdBy", "uniqueName"]));
            let mut status = str_at(pr, &["status"]);
            if status == "active" && pr["isDraft"].as_bool() == Some(true) {
                status = "draft";
            }
            let day = |key: &str| local(&pr[key]).map(|d| d.date_naive().format("%Y-%m-%d").to_string()).unwrap_or_default();
            json!({
                "id": pr["pullRequestId"].as_i64(),
                "p": person, "r": repo, "s": status, "c": day("creationDate"), "x": day("closedDate"),
                // To the minute, for time to merge.
                "ct": stamp(&pr["creationDate"]), "xt": stamp(&pr["closedDate"]),
                // Comments, for completed PRs: [all, from reviewers].
                "cm": pr["pullRequestId"].as_i64().and_then(|id| raw.comments.get(&id)).map(|(all, rev)| json!([all, rev])),
            })
        })
        .collect();

    let items: Vec<Value> = raw
        .items
        .iter()
        .map(|item| {
            let f = &item.fields;
            // Agile/CMMI use StoryPoints, Scrum uses Effort, CMMI requirements use Size.
            let points = ["Microsoft.VSTS.Scheduling.StoryPoints", "Microsoft.VSTS.Scheduling.Effort", "Microsoft.VSTS.Scheduling.Size"]
                .iter()
                .find_map(|k| f[*k].as_f64());
            let points = if item.kind == Kind::Story { points } else { None };
            let remaining = if item.kind == Kind::Task { f["Microsoft.VSTS.Scheduling.RemainingWork"].as_f64() } else { None };
            let assigned = &f["System.AssignedTo"];
            let person = if assigned.is_object() {
                people.id(str_at(assigned, &["displayName"]), str_at(assigned, &["uniqueName"]))
            } else {
                -1
            };
            json!({
                "id": item.id,
                "pj": item.project,
                "p": person,
                "k": item.kind.key(),
                "s": str_at(f, &["System.State"]),
                "g": item.category,
                "pts": points,
                "rem": remaining,
                "a": str_at(f, &["System.AreaPath"]),
                "t": str_at(f, &["System.Title"]),
                // A task or bug's team is its story's, since they rarely carry the title prefix.
                "par": item.parent,
                "c": item.closed.map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default(),
                // [state entered, when, who had it then]
                "h": (!item.history.is_empty()).then(|| {
                    item.history
                        .iter()
                        .map(|t| {
                            let who = people.id(&t.name, &t.email);
                            json!([t.state, t.at, who])
                        })
                        .collect::<Vec<_>>()
                }),
                // The first linked PR: [opened, its author], ending the "active to PR" clock.
                "lp": item
                    .pull_requests
                    .iter()
                    .filter_map(|id| by_id.get(id))
                    .filter_map(|pr| Some((stamp(&pr["creationDate"])?, *pr)))
                    .min_by(|a, b| a.0.cmp(&b.0))
                    .map(|(at, pr)| {
                        json!([at, people.id(str_at(pr, &["createdBy", "displayName"]), str_at(pr, &["createdBy", "uniqueName"]))])
                    }),
                // Linked PRs, found or not: none at all means the team doesn't link them.
                "lpn": item.pull_requests.len(),
                // Their ids: a PR linked to an item is the same work, not more of it,
                // and a PR in a team's repos ties the item to that team.
                "lk": item.pull_requests,
                // Created, to the minute: for lead time, and how the scope has grown.
                "cr": stamp(&f["System.CreatedDate"]),
            })
        })
        .collect();

    let outsiders = std::mem::take(&mut people.names);
    let resolver = people.resolver;

    // No teams configured means one team made of everyone on the roster.
    let everyone;
    let teams: Vec<(&str, &[String], &[String], &[String], Option<&[String]>)> = if s.teams.is_empty() {
        everyone = resolver.roster.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        vec![("Everyone", &s.repos[..], &[][..], &[][..], Some(&everyone[..]))]
    } else {
        s.teams
            .iter()
            .map(|t| {
                let members = (!t.members.is_empty()).then_some(&t.members[..]);
                (t.name.as_str(), &t.repos[..], &t.area_paths[..], &t.title_prefixes[..], members)
            })
            .collect()
    };
    let teams: Vec<Value> = teams
        .into_iter()
        .map(|(name, repos, area_paths, title_prefixes, members)| {
            // null tells the page to work the members out from who has PRs in the repos.
            let members = members.map(|names| {
                names
                    .iter()
                    .filter_map(|member| {
                        let id = resolver.find(member, "");
                        if id < 0 {
                            println!("WARNING: team '{name}': member '{member}' is not on the roster");
                        }
                        (id >= 0).then_some(id)
                    })
                    .collect::<Vec<_>>()
            });
            json!({ "name": name, "repos": repos, "areaPaths": area_paths, "titlePrefixes": title_prefixes, "members": members })
        })
        .collect();

    json!({
        "from": raw.from.format("%Y-%m-%d").to_string(),
        "to": raw.today.format("%Y-%m-%d").to_string(),
        "sprintDays": st.sprint_length_days,
        "anchor": st.sprint_anchor_date,
        "velocitySprints": st.velocity_sprints,
        "hoursPerDay": st.hours_per_dev_day,
        "stateOrder": st.state_order,
        "handedOffStates": st.handed_off_states,
        "holidays": st.holidays,
        // Left out as not developer work: the features, and how many items.
        "excluded": { "features": st.exclude_features, "items": raw.excluded },
        "teams": teams,
        "prs": prs,
        "items": items,
        "states": raw.states.iter().map(|(n, g)| json!({ "n": n, "g": g })).collect::<Vec<_>>(),
        // For links that open a set of items as a query in Azure DevOps.
        "wiOrg": s.work_item_org,
        "wiProjects": s.work_item_projects,
        // Who ids -2, -3... are: people not on the roster, in that order.
        "outsiders": outsiders,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn people_off_the_roster_keep_ids_of_their_own() {
        let roster = crate::identity::build_roster(&["Grant, Sam".to_string()]);
        let (known, aliases) = (HashMap::new(), HashMap::new());
        let mut resolver = Resolver::new(&known, &roster, &aliases);
        let mut people = People { resolver: &mut resolver, names: vec![], ids: HashMap::new() };
        assert_eq!(people.id("Grant, Sam", "sam@contoso.com"), 0);
        assert_eq!(people.id("", ""), -1);
        assert_eq!(people.id("Font, Yamil", "yamil@contoso.com"), -2);
        assert_eq!(people.id("Carvajal, Jon", ""), -3);
        // The same person again, however their name is written: the same id.
        assert_eq!(people.id("Yamil Font", "YAMIL@contoso.com"), -2);
        assert_eq!(people.names, ["Font, Yamil", "Carvajal, Jon"]);
    }

    #[test]
    fn work_under_an_excluded_feature_is_left_out() {
        let tree: HashMap<i64, (String, Option<i64>)> = [
            (1, ("Design".to_string(), Some(100))),        // the feature, under an epic
            (2, ("Wireframes".to_string(), Some(1))),     // a story under it
            (3, ("Sketch the login".to_string(), Some(2))), // a task under that
            (4, ("Groom the backlog".to_string(), Some(1))), // a task straight under it
            (5, ("Build the login".to_string(), Some(6))),
            (6, ("Login".to_string(), None)),
            (7, ("Orphan task".to_string(), Some(999))), // parent never found
            (100, ("Q3".to_string(), None)),
        ]
        .into_iter()
        .collect();
        let by_title = ["  design ".to_string()];
        for id in [1, 2, 3, 4] {
            assert!(under_excluded(&tree, &by_title, id), "{id} should be out");
        }
        for id in [5, 6, 7, 100] {
            assert!(!under_excluded(&tree, &by_title, id), "{id} should stay");
        }
        // By id, including one Snoop couldn't fetch.
        assert!(under_excluded(&tree, &["1".to_string()], 3));
        assert!(under_excluded(&tree, &["999".to_string()], 7));
        assert!(!under_excluded(&tree, &[], 3));
        // A loop of parent links doesn't hang.
        let looped: HashMap<i64, (String, Option<i64>)> =
            [(1, ("a".to_string(), Some(2))), (2, ("b".to_string(), Some(1)))].into_iter().collect();
        assert!(!under_excluded(&looped, &by_title, 1));
    }

    #[test]
    fn only_stories_count_as_stories() {
        let types = query_types(&["User Story".into(), "Feature".into(), "bug".into(), "Epic".into(), "Product Backlog Item".into()]);
        assert_eq!(types, ["User Story", "Product Backlog Item", "Bug", "Task"]);
        assert!(Kind::of("Bug") == Kind::Bug && Kind::of("Task") == Kind::Task && Kind::of("User Story") == Kind::Story);
    }

    #[test]
    fn counts_peoples_comments_only() {
        let threads: Vec<Value> = serde_json::from_str(
            r#"[
                { "comments": [
                    { "commentType": "text", "author": { "uniqueName": "sam@contoso.com" } },
                    { "commentType": "text", "author": { "uniqueName": "Robin@contoso.com" } } ] },
                { "comments": [ { "commentType": "system", "author": { "uniqueName": "sam@contoso.com" } } ] },
                { "comments": [ { "commentType": "text", "isDeleted": true, "author": { "uniqueName": "sam@contoso.com" } } ] },
                { "properties": {} }
            ]"#,
        )
        .unwrap();
        assert_eq!(count_comments(&threads, "robin@contoso.com"), (2, 1));
    }

    #[test]
    fn reads_pull_request_links() {
        assert_eq!(linked_pr_id("vstfs:///Git/PullRequestId/0a1b%2F2c3d%2F4417"), Some(4417));
        assert_eq!(linked_pr_id("vstfs:///git/pullrequestid/0a1b%2f2c3d%2f12"), Some(12));
        assert_eq!(linked_pr_id("vstfs:///Git/Commit/0a1b%2F2c3d%2Fabc123"), None);
        assert_eq!(linked_pr_id("vstfs:///Git/PullRequestId/"), None);
    }

    #[test]
    fn transitions_carry_the_assignee_at_the_time() {
        let at = |t: &str| chrono::DateTime::parse_from_rfc3339(t).unwrap().with_timezone(&Local).format("%Y-%m-%dT%H:%M").to_string();
        let updates: Vec<Value> = serde_json::from_str(
            r#"[
                { "fields": { "System.State": { "newValue": "New" }, "System.ChangedDate": { "newValue": "2026-08-03T15:00:00Z" } } },
                { "fields": { "System.AssignedTo": { "newValue": { "displayName": "Grant, Sam", "uniqueName": "sam@contoso.com" } },
                              "System.ChangedDate": { "newValue": "2026-08-04T15:00:00Z" } } },
                { "fields": { "System.State": { "oldValue": "New", "newValue": "Committed" }, "System.ChangedDate": { "newValue": "2026-08-05T15:00:00Z" } } },
                { "fields": { "System.Title": { "newValue": "renamed" }, "System.ChangedDate": { "newValue": "2026-08-06T15:00:00Z" } } },
                { "fields": { "System.AssignedTo": { "oldValue": {} },
                              "System.State": { "newValue": "PR Review" }, "System.ChangedDate": { "newValue": "2026-08-07T15:00:00Z" } } }
            ]"#,
        )
        .unwrap();
        let t = transitions(&updates);
        let summary: Vec<(&str, String, &str)> = t.iter().map(|t| (t.state.as_str(), t.at.clone(), t.name.as_str())).collect();
        assert_eq!(
            summary,
            [
                ("New", at("2026-08-03T15:00:00Z"), ""),
                ("Committed", at("2026-08-05T15:00:00Z"), "Grant, Sam"),
                ("PR Review", at("2026-08-07T15:00:00Z"), "")
            ]
        );
        // The cache keeps trimmed updates: they must read the same.
        let trimmed: Vec<Value> = updates.iter().map(crate::cache::trim).collect();
        assert_eq!(transitions(&trimmed), t);
    }
}
