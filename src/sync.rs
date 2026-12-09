// SPDX-License-Identifier: GPL-2.0-or-later

//! Background synchronisation of the local message index with Microsoft
//! Graph delta queries. One task per account walks every folder: the first
//! round lists the folder in full (resumably, page by page), later rounds
//! fetch only what changed since the stored delta link.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};

use crate::config::SyncConfig;
use crate::graph::{
    GraphClient, MailFolder, MessageSummary, WELL_KNOWN_FOLDERS, is_resync_required,
};
use crate::service::{AccountRuntime, Runtime};
use crate::store::{Store, StoredFolder, SyncState};

/// Folders polled at the fast interval and listed first.
const HOT_FOLDERS: &[&str] = &["\\Inbox", "\\Sent", "\\Drafts"];
/// Bodies prefetched per cycle when `download_bodies` is on.
const PREFETCH_BATCH: usize = 100;
/// The fastest the hot folders are ever polled, however the pace is set.
pub const MIN_INBOX_POLL: Duration = Duration::from_secs(15);
/// The pinned set of a folder is re-read at most this often. Delta can't
/// report a pin, so each read is a Graph request of its own: at the fast
/// inbox pace that doubled the requests of a round in which nothing changed.
const PIN_POLL: Duration = Duration::from_secs(60);
/// A `sync_now` within this long of the last hot-folder poll is ignored, so
/// a burst of nudges costs one round of Graph requests.
const NUDGE_GAP: Duration = Duration::from_secs(5);

/// How the hot folders are polled, changeable while the bridge runs: an
/// embedding program polls faster while someone is looking at the mailbox
/// and asks for a poll outright when they come back to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pace {
    /// Time between delta polls of Inbox, Sent, and Drafts.
    pub inbox_poll: Duration,
    /// Bumped by `Runtime::sync_now`; a sync task that sees a new value
    /// polls the hot folders straight away.
    pub sync_now: u64,
}

impl Pace {
    pub fn from_config(config: &SyncConfig) -> Self {
        Self {
            inbox_poll: Duration::from_secs(config.inbox_poll_secs).max(MIN_INBOX_POLL),
            sync_now: 0,
        }
    }
}

/// Outcome of an on-demand sync (`POST /sync`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub folders_synced: usize,
    pub changed_folders: usize,
}

/// Published on the runtime's broadcast channel whenever a folder's index
/// changed, so idling IMAP sessions can push updates promptly.
#[derive(Clone, Debug)]
pub struct FolderChange {
    pub account: String,
    pub folder_id: String,
}

pub fn spawn(runtime: Arc<Runtime>, account: Arc<AccountRuntime>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        run(runtime, account).await;
    })
}

/// Poll `account`'s hot folders (Inbox, Sent, Drafts) and optionally one extra
/// folder (named by its IMAP path, e.g. `Archive` or `Work/Subfolder`) right
/// now, waiting until Microsoft Graph answers and the local index is updated.
pub async fn sync_now(
    runtime: &Runtime,
    account: &AccountRuntime,
    extra_folder: Option<&str>,
) -> Result<SyncReport> {
    let config = &runtime.config.sync;
    let name = account.config.name.as_str();
    let extra = extra_folder
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let mut folders = runtime.store.folders(name)?;
    if folders.is_empty() {
        refresh_folders(runtime, account).await?;
        folders = runtime.store.folders(name)?;
    } else if let Some(requested) = extra
        && find_folder_by_imap_name(&folders, requested).is_none()
        && refresh_folders(runtime, account).await.is_ok()
    {
        folders = runtime.store.folders(name)?;
    }

    let targets = target_folders(folders, extra);
    let mut report = SyncReport::default();
    for folder in &targets {
        let state = runtime
            .store
            .sync_state(name, &folder.id)
            .unwrap_or_default();
        let lock = account.folder_lock(&folder.id);
        let _guard = if state.full_sync_done {
            lock.lock().await
        } else {
            // An initial full sync may be paging thousands of messages; don't
            // block an interactive refresh behind it if it is already running.
            match lock.try_lock() {
                Ok(guard) => guard,
                Err(_) => continue,
            }
        };
        let mut changed = match sync_folder(runtime, account, folder, config).await {
            Ok(changed) => changed,
            Err(error) => {
                let mut state = runtime
                    .store
                    .sync_state(name, &folder.id)
                    .unwrap_or_default();
                state.last_error = Some(format!("{error:#}"));
                let _ = runtime.store.save_sync_state(name, &folder.id, &state);
                return Err(error);
            }
        };
        account.record_synced(&folder.id, Instant::now());
        if let Err(error) = backfill_sizes(runtime, account, folder, config).await {
            tracing::debug!(
                account = name,
                folder = %folder.display_name,
                %error,
                "size backfill failed"
            );
        }
        match refresh_pins(runtime, account, folder, config).await {
            Ok(pins_changed) => changed |= pins_changed,
            Err(error) => {
                tracing::debug!(
                    account = name,
                    folder = %folder.display_name,
                    %error,
                    "pin refresh failed"
                );
            }
        }
        report.folders_synced += 1;
        if changed {
            report.changed_folders += 1;
        }
    }
    Ok(report)
}

async fn run(runtime: Arc<Runtime>, account: Arc<AccountRuntime>) {
    let config = &runtime.config.sync;
    let name = account.config.name.as_str();
    let folder_poll = Duration::from_secs(config.folder_poll_secs);
    let mut pace: watch::Receiver<Pace> = runtime.pace.subscribe();
    let mut seen_nudge = pace.borrow().sync_now;
    let mut last_folder_refresh: Option<Instant> = None;
    let mut last_pins: HashMap<String, Instant> = HashMap::new();
    let mut backoff = Duration::from_secs(30);
    tracing::info!(account = name, "mailbox sync started");
    loop {
        let Pace {
            inbox_poll,
            sync_now,
        } = *pace.borrow_and_update();
        let nudged = sync_now != seen_nudge;
        seen_nudge = sync_now;
        let mut failed = false;
        if last_folder_refresh.is_none_or(|at| at.elapsed() >= folder_poll) {
            match refresh_folders(&runtime, &account).await {
                Ok(()) => last_folder_refresh = Some(Instant::now()),
                Err(error) => {
                    tracing::warn!(account = name, %error, "folder list refresh failed");
                    failed = true;
                }
            }
        }
        let folders = match runtime.store.folders(name) {
            Ok(folders) => order_folders(folders),
            Err(error) => {
                tracing::warn!(account = name, %error, "could not read folder list");
                Vec::new()
            }
        };
        for folder in &folders {
            let state = runtime
                .store
                .sync_state(name, &folder.id)
                .unwrap_or_default();
            let hot = is_hot(folder);
            let interval = if hot { inbox_poll } else { folder_poll };
            let since = account.last_synced(&folder.id).map(|at| at.elapsed());
            if !is_due(state.full_sync_done, hot && nudged, since, interval) {
                continue;
            }
            let lock = account.folder_lock(&folder.id);
            let _guard = lock.lock().await;
            let state = runtime
                .store
                .sync_state(name, &folder.id)
                .unwrap_or_default();
            let since = account.last_synced(&folder.id).map(|at| at.elapsed());
            if !is_due(state.full_sync_done, hot && nudged, since, interval) {
                continue;
            }
            match sync_folder(&runtime, &account, folder, config).await {
                Ok(_) => {
                    account.record_synced(&folder.id, Instant::now());
                    if let Err(error) = backfill_sizes(&runtime, &account, folder, config).await {
                        tracing::debug!(account = name, folder = %folder.display_name, %error, "size backfill failed");
                    }
                    if last_pins
                        .get(&folder.id)
                        .is_none_or(|at| at.elapsed() >= PIN_POLL)
                    {
                        last_pins.insert(folder.id.clone(), Instant::now());
                        if let Err(error) = refresh_pins(&runtime, &account, folder, config).await {
                            tracing::debug!(account = name, folder = %folder.display_name, %error, "pin refresh failed");
                        }
                    }
                }
                Err(error) => {
                    failed = true;
                    tracing::warn!(account = name, folder = %folder.display_name, error = format!("{error:#}"), "folder sync failed");
                    let mut state = runtime
                        .store
                        .sync_state(name, &folder.id)
                        .unwrap_or_default();
                    state.last_error = Some(format!("{error:#}"));
                    let _ = runtime.store.save_sync_state(name, &folder.id, &state);
                    // Retry failing folders on the next cycle rather than spinning.
                    account.record_synced(&folder.id, Instant::now());
                }
            }
        }
        if config.download_bodies
            && let Err(error) = prefetch_bodies(&runtime, &account, &folders, config).await
        {
            tracing::warn!(account = name, %error, "body prefetch failed");
        }
        let pause = if failed {
            let pause = backoff;
            backoff = (backoff * 2).min(Duration::from_secs(900));
            pause
        } else {
            backoff = Duration::from_secs(30);
            inbox_poll
        };
        // A new pace cuts the wait short: the next round re-checks what is
        // due under it.
        tokio::select! {
            _ = tokio::time::sleep(pause) => {}
            changed = pace.changed() => {
                if changed.is_err() {
                    // The runtime, and the sender with it, is gone.
                    return;
                }
            }
        }
    }
}

/// Whether a folder last polled `since` ago (never, when None) is polled in
/// this round. A nudge brings a hot folder forward unless it was polled a
/// moment ago.
fn is_due(full_sync_done: bool, nudged: bool, since: Option<Duration>, interval: Duration) -> bool {
    if !full_sync_done {
        return true;
    }
    match since {
        None => true,
        Some(since) => since >= interval || (nudged && since >= NUDGE_GAP),
    }
}

fn is_hot(folder: &StoredFolder) -> bool {
    folder
        .special_use
        .as_deref()
        .is_some_and(|flag| HOT_FOLDERS.contains(&flag))
}

/// Hot folders first, then the rest smallest-first so most folders become
/// fully usable early in the initial sync.
fn order_folders(mut folders: Vec<StoredFolder>) -> Vec<StoredFolder> {
    folders.sort_by_key(|folder| {
        let hot_rank = HOT_FOLDERS
            .iter()
            .position(|flag| folder.special_use.as_deref() == Some(flag))
            .unwrap_or(HOT_FOLDERS.len());
        (hot_rank, folder.total_item_count)
    });
    folders
}

/// The IMAP mailbox path of `folder` within `stored`, matching `imap::mailboxes_from`.
fn imap_folder_name(folder: &StoredFolder, by_id: &HashMap<&str, &StoredFolder>) -> String {
    let leaf_name = |item: &StoredFolder| {
        if item.special_use.as_deref() == Some("\\Inbox") {
            "INBOX".to_owned()
        } else {
            item.display_name.replace('/', "-")
        }
    };
    let mut path = vec![leaf_name(folder)];
    let mut parent = folder.parent_id.as_deref().and_then(|id| by_id.get(id));
    let mut depth = 0;
    while let Some(ancestor) = parent {
        path.push(leaf_name(ancestor));
        parent = ancestor.parent_id.as_deref().and_then(|id| by_id.get(id));
        depth += 1;
        if depth > 64 {
            break;
        }
    }
    path.reverse();
    path.join("/")
}

/// Look up a folder by its IMAP path (e.g. `INBOX`, `Archive`, `Work/Subfolder`),
/// case-insensitively and ignoring a trailing `/`.
fn find_folder_by_imap_name<'a>(
    stored: &'a [StoredFolder],
    name: &str,
) -> Option<&'a StoredFolder> {
    let wanted = name.trim().trim_end_matches('/');
    if wanted.is_empty() {
        return None;
    }
    let by_id: HashMap<&str, &StoredFolder> = stored
        .iter()
        .map(|folder| (folder.id.as_str(), folder))
        .collect();
    stored
        .iter()
        .find(|folder| imap_folder_name(folder, &by_id).eq_ignore_ascii_case(wanted))
}

/// The folders an on-demand sync checks: the requested extra folder first (if
/// any and known), followed by the hot folders (`\Inbox`, `\Sent`, `\Drafts`)
/// without duplicates.
fn target_folders(folders: Vec<StoredFolder>, extra: Option<&str>) -> Vec<StoredFolder> {
    let extra_id = extra
        .and_then(|name| find_folder_by_imap_name(&folders, name))
        .map(|folder| folder.id.clone());
    let ordered = order_folders(folders);
    let mut targets = Vec::new();
    if let Some(ref id) = extra_id
        && let Some(folder) = ordered.iter().find(|folder| &folder.id == id)
    {
        targets.push(folder.clone());
    }
    for folder in ordered {
        if is_hot(&folder) && Some(&folder.id) != extra_id.as_ref() {
            targets.push(folder);
        }
    }
    targets
}

/// Walk the folder tree on Graph and replace the stored list.
async fn refresh_folders(runtime: &Runtime, account: &AccountRuntime) -> Result<()> {
    let folders = fetch_folder_tree(&account.graph).await?;
    let vanished = runtime
        .store
        .replace_folders(&account.config.name, &folders)?;
    for folder_id in vanished {
        notify(runtime, &account.config.name, &folder_id);
    }
    Ok(())
}

/// Every folder in the mailbox, with SPECIAL-USE flags resolved through
/// Graph's locale-independent well-known names.
pub async fn fetch_folder_tree(graph: &GraphClient) -> Result<Vec<StoredFolder>> {
    let mut special_ids: HashMap<String, &'static str> = HashMap::new();
    for (well_known, flag) in WELL_KNOWN_FOLDERS {
        match graph.well_known_folder(well_known).await {
            Ok(folder) => {
                special_ids.insert(folder.id, flag);
            }
            Err(error) => {
                tracing::debug!(%well_known, %error, "well-known folder unavailable");
            }
        }
    }
    let mut folders = Vec::new();
    let mut stack: Vec<MailFolder> = graph.folders().await?;
    while let Some(folder) = stack.pop() {
        if folder.child_folder_count > 0 {
            stack.extend(graph.child_folders(&folder.id).await?);
        }
        let mut stored = StoredFolder::from(&folder);
        stored.special_use = special_ids.get(&folder.id).map(|flag| (*flag).to_owned());
        folders.push(stored);
    }
    Ok(folders)
}

/// Run one delta round for a folder, persisting progress after every page.
/// Returns whether any message was added, updated, or removed.
async fn sync_folder(
    runtime: &Runtime,
    account: &AccountRuntime,
    folder: &StoredFolder,
    config: &SyncConfig,
) -> Result<bool> {
    let store = &runtime.store;
    let name = account.config.name.as_str();
    let mut state = store.sync_state(name, &folder.id)?;
    let initial = GraphClient::messages_delta_url(&folder.id);
    let mut url = state
        .next_link
        .clone()
        .or_else(|| state.delta_link.clone())
        .unwrap_or_else(|| initial.clone());
    let mut tried_plain = false;
    let mut pages = 0usize;
    let mut any_changed = false;
    loop {
        let page = match account
            .graph
            .delta_page::<MessageSummary>(&url, config.page_size)
            .await
        {
            Ok(page) => page,
            Err(error) if is_resync_required(&error) => {
                tracing::warn!(account = name, folder = %folder.display_name, "delta token expired; re-listing folder");
                store.clear_mailbox(name, &folder.id, false)?;
                state = SyncState::default();
                url = initial.clone();
                any_changed = true;
                notify(runtime, name, &folder.id);
                continue;
            }
            Err(error) if !tried_plain && url == initial && rejects_expand(&error) => {
                tracing::info!(
                    account = name,
                    "Graph rejected $expand on delta; syncing without message sizes"
                );
                tried_plain = true;
                url = GraphClient::messages_delta_url_plain(&folder.id);
                continue;
            }
            Err(error) => return Err(error).context("delta page request failed"),
        };
        pages += 1;
        let (removed, upserts): (Vec<_>, Vec<_>) = page
            .value
            .into_iter()
            .partition(|message| message.removed.is_some());
        let changed = !removed.is_empty() || !upserts.is_empty();
        any_changed |= changed;
        if !upserts.is_empty() {
            store.upsert_messages(name, &folder.id, &upserts)?;
            state.synced_count += upserts.len() as u64;
        }
        if !removed.is_empty() {
            let ids: Vec<String> = removed.into_iter().map(|message| message.id).collect();
            store.remove_messages(name, &folder.id, &ids)?;
        }
        state.last_error = None;
        match (page.next_link, page.delta_link) {
            (Some(next), _) => {
                state.next_link = Some(next.clone());
                store.save_sync_state(name, &folder.id, &state)?;
                if changed {
                    notify(runtime, name, &folder.id);
                }
                url = next;
                tokio::time::sleep(Duration::from_millis(config.page_delay_ms)).await;
            }
            (None, Some(delta)) => {
                let first_completion = !state.full_sync_done;
                state.next_link = None;
                state.delta_link = Some(delta);
                state.full_sync_done = true;
                state.last_sync = Some(chrono::Utc::now().timestamp());
                store.save_sync_state(name, &folder.id, &state)?;
                if changed {
                    notify(runtime, name, &folder.id);
                }
                if first_completion {
                    tracing::info!(account = name, folder = %folder.display_name, messages = state.synced_count, pages, "initial folder sync complete");
                } else if changed {
                    tracing::debug!(account = name, folder = %folder.display_name, "folder changes applied");
                }
                return Ok(any_changed);
            }
            (None, None) => bail!("delta page carried neither nextLink nor deltaLink"),
        }
    }
}

/// Delta responses cannot carry the MAPI size property, so page the compact
/// list endpoint (newest first) until every indexed message has a size. New
/// arrivals sit on the first page, so steady-state cost is one request.
async fn backfill_sizes(
    runtime: &Runtime,
    account: &AccountRuntime,
    folder: &StoredFolder,
    config: &SyncConfig,
) -> Result<()> {
    let store = &runtime.store;
    let name = account.config.name.as_str();
    if !store.sync_state(name, &folder.id)?.full_sync_done {
        return Ok(());
    }
    let mut remaining = store.missing_size_count(name, &folder.id)?;
    if remaining == 0 {
        return Ok(());
    }
    let mut url = GraphClient::sizes_url(&folder.id);
    loop {
        let (sizes, next) = account.graph.sizes_page(&url).await?;
        let changed = store.set_sizes(name, &sizes)? as u64;
        remaining = remaining.saturating_sub(changed);
        match next {
            Some(next) if remaining > 0 => {
                url = next;
                tokio::time::sleep(Duration::from_millis(config.page_delay_ms)).await;
            }
            _ => return Ok(()),
        }
    }
}

/// Delta responses cannot carry the pin marker either, and a pin changes
/// nothing else about a message, so ask Graph for the folder's pinned set
/// each cycle (one request: pins are few) and mirror it into the index.
async fn refresh_pins(
    runtime: &Runtime,
    account: &AccountRuntime,
    folder: &StoredFolder,
    config: &SyncConfig,
) -> Result<bool> {
    let store = &runtime.store;
    let name = account.config.name.as_str();
    if !store.sync_state(name, &folder.id)?.full_sync_done {
        return Ok(false);
    }
    let mut pinned = Vec::new();
    let mut url = GraphClient::pinned_url(&folder.id);
    loop {
        let (ids, next) = account.graph.pinned_page(&url).await?;
        pinned.extend(ids);
        match next {
            Some(next) => {
                url = next;
                tokio::time::sleep(Duration::from_millis(config.page_delay_ms)).await;
            }
            None => break,
        }
    }
    if store.set_pinned_messages(name, &folder.id, &pinned)? {
        tracing::debug!(account = name, folder = %folder.display_name, pinned = pinned.len(), "pinned set changed");
        notify(runtime, name, &folder.id);
        return Ok(true);
    }
    Ok(false)
}

fn rejects_expand(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("400") && text.to_ascii_lowercase().contains("expand")
}

/// Download bodies newest-first for fully synced folders until the cache is
/// near its cap, a bounded batch per cycle so polling keeps its cadence.
async fn prefetch_bodies(
    runtime: &Runtime,
    account: &AccountRuntime,
    folders: &[StoredFolder],
    config: &SyncConfig,
) -> Result<()> {
    let store: &Store = &runtime.store;
    let name = account.config.name.as_str();
    let cap = config.body_cache_max_bytes();
    let mut remaining = PREFETCH_BATCH;
    for folder in folders {
        if remaining == 0 {
            break;
        }
        if !store.sync_state(name, &folder.id)?.full_sync_done {
            continue;
        }
        let ids = store.uncached_message_ids(name, &folder.id, remaining)?;
        for id in ids {
            let (used, _) = store.body_cache_stats()?;
            if used >= cap / 100 * 95 {
                tracing::info!(account = name, "body cache is full; prefetch paused");
                return Ok(());
            }
            match account.graph.mime(&id).await {
                Ok(mime) => store.body_put(name, &id, &mime, cap)?,
                Err(error) => {
                    tracing::debug!(account = name, %error, "body prefetch skipped a message")
                }
            }
            remaining = remaining.saturating_sub(1);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    Ok(())
}

fn notify(runtime: &Runtime, account: &str, folder_id: &str) {
    // Nobody idling is not an error.
    let _ = runtime.changes.send(FolderChange {
        account: account.to_owned(),
        folder_id: folder_id.to_owned(),
    });
}

/// Subscribe to folder change notifications.
pub fn subscribe(runtime: &Runtime) -> broadcast::Receiver<FolderChange> {
    runtime.changes.subscribe()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(id: &str, special: Option<&str>, total: u32) -> StoredFolder {
        StoredFolder {
            id: id.into(),
            display_name: id.into(),
            parent_id: None,
            child_folder_count: 0,
            total_item_count: total,
            unread_item_count: 0,
            special_use: special.map(str::to_owned),
        }
    }

    #[test]
    fn hot_folders_come_first_then_smallest() {
        let ordered = order_folders(vec![
            folder("big", None, 5000),
            folder("sent", Some("\\Sent"), 100),
            folder("small", None, 3),
            folder("inbox", Some("\\Inbox"), 9000),
            folder("junk", Some("\\Junk"), 1),
        ]);
        let ids: Vec<&str> = ordered.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["inbox", "sent", "junk", "small", "big"]);
    }

    #[test]
    fn a_folder_is_due_on_its_interval_or_a_fresh_nudge() {
        let minute = Duration::from_secs(60);
        assert!(is_due(false, false, Some(Duration::ZERO), minute));
        assert!(is_due(true, false, None, minute));
        assert!(!is_due(true, false, Some(Duration::from_secs(30)), minute));
        assert!(is_due(true, false, Some(minute), minute));
        assert!(is_due(true, true, Some(Duration::from_secs(30)), minute));
        assert!(!is_due(true, true, Some(Duration::from_secs(2)), minute));
    }

    #[test]
    fn the_configured_pace_never_goes_under_the_floor() {
        let fast = SyncConfig {
            inbox_poll_secs: 1,
            ..Default::default()
        };
        assert_eq!(Pace::from_config(&fast).inbox_poll, MIN_INBOX_POLL);
        let slow = SyncConfig {
            inbox_poll_secs: 90,
            ..Default::default()
        };
        assert_eq!(Pace::from_config(&slow).inbox_poll, Duration::from_secs(90));
    }

    #[test]
    fn expand_rejection_is_detected_from_error_text() {
        assert!(rejects_expand(&anyhow::anyhow!(
            "Microsoft Graph returned 400 Bad Request: The query parameter '$expand' is not supported"
        )));
        assert!(!rejects_expand(&anyhow::anyhow!(
            "Microsoft Graph returned 503"
        )));
    }

    #[test]
    fn target_folders_puts_requested_folder_first_and_deduplicates_hot_folders() {
        let mut inbox = folder("inbox-id", Some("\\Inbox"), 100);
        inbox.display_name = "Inbox".into();
        let mut sent = folder("sent-id", Some("\\Sent"), 20);
        sent.display_name = "Sent Items".into();
        let mut work = folder("work-id", None, 10);
        work.display_name = "Work".into();
        let mut sub = folder("sub-id", None, 5);
        sub.display_name = "Receipts/2026".into();
        sub.parent_id = Some("work-id".into());

        let all = vec![inbox, sent, work, sub];

        let with_sub = target_folders(all.clone(), Some("work/receipts-2026/"));
        let ids: Vec<&str> = with_sub.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["sub-id", "inbox-id", "sent-id"]);

        let with_inbox = target_folders(all.clone(), Some("INBOX"));
        let ids: Vec<&str> = with_inbox.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["inbox-id", "sent-id"]);

        let with_unknown = target_folders(all, Some("NoSuchFolder"));
        let ids: Vec<&str> = with_unknown.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["inbox-id", "sent-id"]);
    }
}
