//! Resource subscription fan-out (`resources/subscribe`, `subscriptions/listen`),
//! `ResourceUpdateHub`, and canonical `2brain://<repo>/<path>` resource URI parsing.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};

use rmcp::RoleServer;
use rmcp::model::{CallToolResult, ResourceUpdatedNotificationParam};
use rmcp::service::{Peer, SubscriptionContext};
use serde_json::{Map, Value};
use tb_contracts::Locator;
use tokio::sync::broadcast;

use crate::policy::is_mutating_tool;
use crate::{TwoBrainMcp, opt_str};

pub(crate) const MAX_RESOURCE_SUBSCRIPTIONS: usize = 1024;
const RESOURCE_EVENT_BUFFER: usize = 256;
pub(crate) const LAGGED_SENTINEL: &str = "__2brain_lagged__";

/// Broadcast hub connecting workspace watchers and mutations to MCP resource subscribers
/// (`resources/subscribe` and MCP 2.0 `subscriptions/listen` -> `notifications/resources/updated`).
#[derive(Clone, Debug)]
pub struct ResourceUpdateHub {
    tx: broadcast::Sender<String>,
}

impl Default for ResourceUpdateHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceUpdateHub {
    #[must_use]
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(RESOURCE_EVENT_BUFFER);
        Self { tx }
    }

    /// Publish an updated resource URI (`2brain://<repo>/<path>`).
    pub fn notify_uri(&self, uri: impl Into<String>) {
        let _ = self.tx.send(uri.into());
    }

    /// Publish an updated workspace note locator as `2brain://<repo>/<path>`.
    pub fn notify_locator(&self, locator: &Locator) {
        self.notify_uri(note_resource_uri(locator));
    }

    /// Signal downstream subscribers that one or more upstream events were dropped under load
    /// so MCP clients receive a resync notification (`notifications/resources/list_changed`).
    pub fn notify_lagged(&self) {
        let _ = self.tx.send(LAGGED_SENTINEL.to_owned());
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.tx.subscribe()
    }
}

/// Format a workspace [`Locator`] as its canonical MCP resource URI (`2brain://<repo>/<path>`).
#[must_use]
pub fn note_resource_uri(locator: &Locator) -> String {
    format!("2brain://{}/{}", locator.repo, locator.path)
}

/// Parse and validate a `2brain://<repo>/<path>` resource URI into a canonical [`Locator`].
pub fn parse_note_resource_uri(uri: &str) -> Result<Locator, String> {
    let rest = uri
        .strip_prefix("2brain://")
        .ok_or_else(|| format!("unsupported resource URI scheme in '{uri}'"))?;
    let (repo, path) = rest.split_once('/').ok_or_else(|| {
        format!("malformed resource URI '{uri}' (expected 2brain://<repo>/<path>)")
    })?;
    if repo == "workflow" {
        return Err(format!(
            "'{uri}' is a static workflow resource, not a subscribable note"
        ));
    }
    Locator::new(repo, path).map_err(|e| format!("invalid resource URI '{uri}': {e}"))
}

#[derive(Default)]
pub(crate) struct LegacySubscriptionStore {
    /// Session-scoped URI -> subscribed server peer.
    by_uri: HashMap<String, Peer<RoleServer>>,
}

impl LegacySubscriptionStore {
    pub(crate) fn add(&mut self, uri: String, peer: Peer<RoleServer>) -> Result<(), String> {
        if !self.by_uri.contains_key(&uri) && self.by_uri.len() >= MAX_RESOURCE_SUBSCRIPTIONS {
            return Err(format!(
                "policy/subscription_quota: at most {MAX_RESOURCE_SUBSCRIPTIONS} active resource subscriptions permitted"
            ));
        }
        self.by_uri.insert(uri, peer);
        Ok(())
    }

    pub(crate) fn remove(&mut self, uri: &str) {
        self.by_uri.remove(uri);
    }

    pub(crate) fn peer_for(&self, uri: &str) -> Option<Peer<RoleServer>> {
        self.by_uri.get(uri).cloned()
    }

    pub(crate) fn distinct_peers(&self) -> Vec<Peer<RoleServer>> {
        let mut seen_info_ptrs = HashSet::new();
        self.by_uri
            .values()
            .filter(|peer| !peer.is_transport_closed())
            .filter(|peer| {
                peer.peer_info()
                    .is_none_or(|info| seen_info_ptrs.insert(Arc::as_ptr(&info) as usize))
            })
            .cloned()
            .collect()
    }
}

async fn fanout_lagged_resync(
    egress: Option<&crate::policy::EgressPolicy>,
    weak_subs: &Weak<Mutex<LegacySubscriptionStore>>,
) -> bool {
    if egress.is_some_and(crate::policy::EgressPolicy::is_egress_blocked) {
        return true;
    }
    let Some(subs) = weak_subs.upgrade() else {
        return false;
    };
    let peers = subs
        .lock()
        .ok()
        .map(|s| s.distinct_peers())
        .unwrap_or_default();
    for peer in peers {
        let _ = peer.notify_resource_list_changed().await;
    }
    true
}

async fn fanout_uri_update(
    uri: String,
    egress: Option<&crate::policy::EgressPolicy>,
    weak_subs: &Weak<Mutex<LegacySubscriptionStore>>,
) -> bool {
    if let Some(pol) = egress {
        if pol.is_egress_blocked() {
            return true;
        }
        if let Ok(loc) = parse_note_resource_uri(&uri)
            && pol.is_repo_revoked(&loc.repo)
        {
            return true;
        }
    }
    let Some(subs) = weak_subs.upgrade() else {
        return false;
    };
    let Some(peer) = subs.lock().ok().and_then(|s| s.peer_for(&uri)) else {
        return true;
    };
    if peer
        .notify_resource_updated(ResourceUpdatedNotificationParam::new(uri.clone()))
        .await
        .is_err()
        && let Ok(mut guard) = subs.lock()
    {
        guard.remove(&uri);
    }
    true
}

impl TwoBrainMcp {
    pub(crate) fn ensure_legacy_fanout_running(&self) {
        let Some(ref hub) = self.resource_updates else {
            return;
        };
        if self.legacy_fanout_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut rx = hub.subscribe();
        let weak_subs: Weak<Mutex<LegacySubscriptionStore>> =
            Arc::downgrade(&self.legacy_subscriptions);
        let cancel = self.session_cancel.clone();
        let egress = self.policy.egress.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    recv = rx.recv() => {
                        let keep_running = match recv {
                            Ok(uri) if uri == LAGGED_SENTINEL => {
                                fanout_lagged_resync(egress.as_ref(), &weak_subs).await
                            }
                            Ok(uri) => {
                                fanout_uri_update(uri, egress.as_ref(), &weak_subs).await
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                fanout_lagged_resync(egress.as_ref(), &weak_subs).await
                            }
                            Err(broadcast::error::RecvError::Closed) => false,
                        };
                        if !keep_running {
                            break;
                        }
                    }
                }
            }
        });
    }

    pub(crate) async fn resync_accepted_subscriptions(
        &self,
        accepted: &HashSet<String>,
        context: &SubscriptionContext,
    ) -> bool {
        if let Some(ref egress) = self.policy.egress
            && egress.is_egress_blocked()
        {
            return false;
        }
        let mut sorted_uris: Vec<&String> = accepted.iter().collect();
        sorted_uris.sort();
        for sub_uri in sorted_uris {
            if let Some(ref egress) = self.policy.egress
                && let Ok(loc) = parse_note_resource_uri(sub_uri)
                && egress.is_repo_revoked(&loc.repo)
            {
                continue;
            }
            if context
                .sink()
                .notify_resource_updated(sub_uri.clone())
                .await
                .is_err()
            {
                return false;
            }
        }
        true
    }

    pub(crate) async fn forward_subscription_update(
        &self,
        uri: String,
        accepted: &HashSet<String>,
        context: &SubscriptionContext,
    ) -> bool {
        if !accepted.contains(&uri) {
            return true;
        }
        if let Some(ref egress) = self.policy.egress {
            if egress.is_egress_blocked() {
                return false;
            }
            if let Ok(loc) = parse_note_resource_uri(&uri)
                && egress.is_repo_revoked(&loc.repo)
            {
                return true;
            }
        }
        context.sink().notify_resource_updated(uri).await.is_ok()
    }

    pub(crate) fn notify_mutated_uri_if_needed(
        &self,
        name: &str,
        args: &Map<String, Value>,
        res: &CallToolResult,
    ) {
        if !self.local_mutation_notifications
            || res.is_error == Some(true)
            || !is_mutating_tool(name)
        {
            return;
        }
        let Some(ref hub) = self.resource_updates else {
            return;
        };
        if let (Some(repo), Some(path)) = (opt_str(args, "repo"), opt_str(args, "path"))
            && let Ok(loc) = Locator::new(repo, path)
        {
            hub.notify_locator(&loc);
        }
        if name == "tb_rename"
            && let (Some(repo), Some(new_path)) = (opt_str(args, "repo"), opt_str(args, "new_path"))
            && let Ok(loc) = Locator::new(repo, new_path)
        {
            hub.notify_locator(&loc);
        }
    }
}
