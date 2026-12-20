//! Kubernetes Watch stream implementation for [`crate::mock_service::MockService`].

use crate::error::Error;
use crate::label_selector;
use crate::mock_service::{BoxError, MockService, ResponseBody};
use crate::tracker::{ObjectTracker, WatchEventType, WatchLogEntry, GVR};
use bytes::Bytes;
use futures::future::{select, Either};
use futures::{pin_mut, stream};
use http_body::Frame;
use http_body_util::{BodyExt, StreamBody};
use kube::core::Selector;
use serde_json::Value;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Parsed query parameters for a Watch request (`GET /.../{resource}?watch=true`).
#[derive(Debug, Default, Clone)]
pub(crate) struct WatchQuery {
    pub resource_version: Option<u64>,
    #[allow(dead_code)] // Used by WatchInterceptor context in Phase 2
    pub label_selector: Option<String>,
    pub parsed_label_selector: Option<Selector>,
    pub field_selector: Option<String>,
    pub timeout_seconds: Option<u64>,
}

/// Returns `true` when the URL query string requests a Kubernetes Watch stream.
pub(crate) fn is_watch_request(query: Option<&str>) -> bool {
    let Some(query_str) = query else {
        return false;
    };
    query_str.split('&').any(|pair| match pair.split_once('=') {
        Some(("watch", val)) => val == "true" || val == "1",
        None => pair == "watch",
        _ => false,
    })
}

impl WatchQuery {
    /// Parse watch query parameters, returning a user-facing validation message
    /// for malformed numeric parameters (HTTP 400).
    pub(crate) fn parse(query: Option<&str>) -> std::result::Result<Self, String> {
        let mut parsed = Self::default();
        let Some(query_str) = query else {
            return Ok(parsed);
        };

        for pair in query_str.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                let decoded = MockService::decode_query_value(value);
                match key {
                    "resourceVersion" if !decoded.is_empty() => {
                        let rv = decoded.parse::<u64>().map_err(|_| {
                            format!(
                                "invalid resourceVersion {decoded:?}: must be an unsigned integer"
                            )
                        })?;
                        parsed.resource_version = Some(rv);
                    }
                    "labelSelector" if !decoded.is_empty() => {
                        let sel = label_selector::parse_label_selector(&decoded)
                            .map_err(|e| format!("invalid labelSelector {decoded:?}: {e}"))?;
                        parsed.label_selector = Some(decoded);
                        parsed.parsed_label_selector = Some(sel);
                    }
                    "fieldSelector" if !decoded.is_empty() => {
                        parsed.field_selector = Some(decoded);
                    }
                    "timeoutSeconds" if !decoded.is_empty() => {
                        let secs = decoded.parse::<u64>().map_err(|_| {
                            format!(
                                "invalid timeoutSeconds {decoded:?}: must be an unsigned integer"
                            )
                        })?;
                        parsed.timeout_seconds = Some(secs);
                    }
                    _ => {}
                }
            }
        }

        Ok(parsed)
    }
}

pub(crate) struct WatchStreamConfig {
    pub tracker: Arc<ObjectTracker>,
    pub gvr: GVR,
    pub namespace: Option<String>,
    pub query: WatchQuery,
}

struct WatchStreamState {
    tracker: Arc<ObjectTracker>,
    gvr: GVR,
    namespace: Option<String>,
    label_selector: Option<Selector>,
    field_selector: Option<String>,
    cursor: u64,
    pending: VecDeque<Bytes>,
    rev_rx: tokio::sync::watch::Receiver<u64>,
    deadline: Option<Pin<Box<tokio::time::Sleep>>>,
}

/// Build a streaming watch HTTP response body.
pub(crate) fn build_watch_body(config: WatchStreamConfig) -> Result<ResponseBody, Error> {
    // Subscribe before taking the initial snapshot/replay so no revision
    // notification can be missed between initial read and the first wait.
    let rev_rx = config.tracker.subscribe_revisions();
    let mut pending = VecDeque::new();

    let cursor = match config.query.resource_version {
        None | Some(0) => {
            let (objects, snapshot_rv) = config
                .tracker
                .list_with_version(&config.gvr, config.namespace.as_deref())?;
            for obj in objects {
                if matches_selectors(
                    &obj,
                    config.query.parsed_label_selector.as_ref(),
                    config.query.field_selector.as_deref(),
                ) {
                    pending.push_back(encode_event("ADDED", &obj));
                }
            }
            snapshot_rv
        }
        Some(rv) => {
            let (entries, latest_rv) = config.tracker.events_since(rv);
            for entry in entries {
                if let Some(frame) = transform_entry(
                    &config.gvr,
                    config.namespace.as_deref(),
                    config.query.parsed_label_selector.as_ref(),
                    config.query.field_selector.as_deref(),
                    entry,
                ) {
                    pending.push_back(frame);
                }
            }
            rv.max(latest_rv)
        }
    };

    // Per kube-apiserver, timeoutSeconds=0 means "no client-specified timeout".
    let deadline = config
        .query
        .timeout_seconds
        .filter(|&secs| secs > 0)
        .map(|secs| Box::pin(tokio::time::sleep(Duration::from_secs(secs))));

    let state = WatchStreamState {
        tracker: config.tracker,
        gvr: config.gvr,
        namespace: config.namespace,
        label_selector: config.query.parsed_label_selector,
        field_selector: config.query.field_selector,
        cursor,
        pending,
        rev_rx,
        deadline,
    };

    let event_stream = stream::unfold(state, |mut state| async move {
        loop {
            if let Some(bytes) = state.pending.pop_front() {
                return Some((Ok::<Frame<Bytes>, BoxError>(Frame::data(bytes)), state));
            }

            let (entries, latest_rv) = state.tracker.events_since(state.cursor);
            if latest_rv > state.cursor {
                state.cursor = latest_rv;
                for entry in entries {
                    if let Some(frame) = transform_entry(
                        &state.gvr,
                        state.namespace.as_deref(),
                        state.label_selector.as_ref(),
                        state.field_selector.as_deref(),
                        entry,
                    ) {
                        state.pending.push_back(frame);
                    }
                }
                if let Some(bytes) = state.pending.pop_front() {
                    return Some((Ok::<Frame<Bytes>, BoxError>(Frame::data(bytes)), state));
                }
            }

            let cursor = state.cursor;
            if let Some(deadline) = state.deadline.as_mut() {
                let wait = state.rev_rx.wait_for(|&rv| rv > cursor);
                pin_mut!(wait);
                match select(deadline.as_mut(), wait).await {
                    Either::Left(_) => return None,
                    Either::Right((res, _)) => {
                        if res.is_err() {
                            return None;
                        }
                    }
                }
            } else if state.rev_rx.wait_for(|&rv| rv > cursor).await.is_err() {
                return None;
            }
        }
    });

    Ok(StreamBody::new(event_stream).boxed_unsync())
}

fn matches_selectors(
    obj: &Value,
    label_selector: Option<&Selector>,
    field_selector: Option<&str>,
) -> bool {
    if let Some(ls) = label_selector {
        if !MockService::matches_parsed_label_selector(obj, ls) {
            return false;
        }
    }
    if let Some(fs) = field_selector {
        if !MockService::matches_field_selector(obj, fs) {
            return false;
        }
    }
    true
}

fn transform_entry(
    gvr: &GVR,
    namespace: Option<&str>,
    label_selector: Option<&Selector>,
    field_selector: Option<&str>,
    entry: WatchLogEntry,
) -> Option<Bytes> {
    if entry.gvr != *gvr {
        return None;
    }
    if let Some(ns) = namespace {
        if entry.namespace != ns {
            return None;
        }
    }

    let matches = |obj: &Value| matches_selectors(obj, label_selector, field_selector);

    match entry.event_type {
        WatchEventType::Added => {
            matches(&entry.object).then(|| encode_event("ADDED", &entry.object))
        }
        WatchEventType::Deleted => {
            let filter_target = entry.prev_object.as_ref().unwrap_or(&entry.object);
            matches(filter_target).then(|| encode_event("DELETED", &entry.object))
        }
        WatchEventType::Modified => {
            let prev_matched = entry.prev_object.as_ref().is_some_and(matches);
            let curr_matched = matches(&entry.object);
            match (prev_matched, curr_matched) {
                (true, true) => Some(encode_event("MODIFIED", &entry.object)),
                (false, true) => Some(encode_event("ADDED", &entry.object)),
                (true, false) => {
                    let mut prev = entry.prev_object.unwrap_or(entry.object);
                    prev["metadata"]["resourceVersion"] = Value::from(entry.rv.to_string());
                    Some(encode_event("DELETED", &prev))
                }
                (false, false) => None,
            }
        }
    }
}

pub(crate) fn encode_event(event_type: &str, object: &Value) -> Bytes {
    let mut line = serde_json::json!({
        "type": event_type,
        "object": object,
    })
    .to_string();
    line.push('\n');
    Bytes::from(line)
}
