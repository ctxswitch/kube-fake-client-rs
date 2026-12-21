//! Mock tower service that routes HTTP requests to the fake client

use crate::client::FakeClient;
use crate::client_utils::extract_gvk;
use crate::discovery::Discovery;
use crate::error::Error;
use crate::field_selectors::extract_preregistered_field_value;
use crate::interceptor;
use crate::label_selector;
use crate::managed_fields::{apply_field_ownership, scope_apply_patch};
use crate::scale;
use crate::tracker::{DeletePropagation, GVK, GVR};
use crate::watch::{self, WatchQuery, WatchStreamConfig};
use bytes::Bytes;
use futures::future::{BoxFuture, FutureExt};
use http::{Request, Response, StatusCode};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full};
use kube::api::{ListParams, PatchParams, PostParams};
use kube::client::Body as KubeBody;
use kube::core::SelectorExt;
use serde_json::Value;
use std::collections::BTreeMap;
use std::task::{Context, Poll};
use tower::Service;

pub(crate) type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub(crate) type ResponseBody = UnsyncBoxBody<Bytes, BoxError>;

/// Content type constants
const CONTENT_TYPE_JSON: &str = "application/json";
const CONTENT_TYPE_JSON_PATCH: &str = "application/json-patch+json";
const CONTENT_TYPE_MERGE_PATCH: &str = "application/merge-patch+json";
const CONTENT_TYPE_STRATEGIC_MERGE: &str = "application/strategic-merge-patch+json";
const CONTENT_TYPE_APPLY_PATCH: &str = "application/apply-patch+yaml";

/// Segments kube-apiserver reads as a Namespace subresource after `/api/v1/namespaces/{name}`.
const NAMESPACE_SUBRESOURCES: [&str; 2] = ["status", "finalize"];

/// Macro to handle crate::Error conversion to HTTP response
macro_rules! handle_error {
    ($result:expr) => {
        match $result {
            Ok(val) => val,
            Err(e) => return MockService::error_to_response(e),
        }
    };
}

/// Parsed Kubernetes API path information
#[derive(Debug, Clone)]
struct ParsedPath {
    group: Option<String>,
    version: String,
    namespace: Option<String>,
    resource: String,
    name: Option<String>,
    /// Path segments after the object name, joined with `/`.
    subresource: Option<String>,
}

/// Patch types based on Content-Type header
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PatchType {
    /// RFC 6902 JSON Patch - application/json-patch+json
    JsonPatch,
    /// RFC 7386 JSON Merge Patch - application/merge-patch+json
    MergePatch,
    /// Kubernetes Strategic Merge Patch - application/strategic-merge-patch+json
    StrategicMergePatch,
    /// Server-Side Apply - application/apply-patch+yaml
    ApplyPatch,
}

/// Mock HTTP service that routes requests to the fake client backend
#[derive(Clone)]
pub struct MockService {
    client: FakeClient,
}

impl MockService {
    pub fn new(client: FakeClient) -> Self {
        Self { client }
    }

    /// Parse URL path to extract API info
    ///
    /// Examples:
    /// - `/api/v1/namespaces/default/pods` (namespaced)
    /// - `/api/v1/namespaces/default/pods/my-pod` (namespaced with name)
    /// - `/api/v1/namespaces/default/pods/my-pod/status` (namespaced with subresource `status`)
    /// - `/apis/apps/v1/namespaces/default/deployments` (namespaced with group)
    /// - `/api/v1/namespaces` (Namespace collection, cluster-scoped)
    /// - `/api/v1/namespaces/my-ns` (Namespace with name)
    /// - `/api/v1/namespaces/my-ns/status` (Namespace with subresource `status`)
    /// - `/api/v1/nodes` (cluster-scoped)
    /// - `/api/v1/nodes/my-node/proxy` (cluster-scoped with subresource `proxy`)
    ///
    /// Under `/api/v1/namespaces/{name}`, only `status` and `finalize` are read as Namespace
    /// subresources; any other segment names a namespaced resource in that namespace.
    ///
    /// Segments after the subresource are joined with `/`, so
    /// `/api/v1/namespaces/default/pods/my-pod/status/extra` yields subresource `status/extra`.
    fn parse_path(path: &str) -> Option<ParsedPath> {
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

        if parts.is_empty() {
            return None;
        }

        // Determine API group and version index
        let (group, version_idx) = if parts[0] == "api" {
            (None, 1)
        } else if parts[0] == "apis" && parts.len() > 2 {
            (Some(parts[1].to_string()), 2)
        } else {
            return None;
        };

        // Need at least version + resource
        if parts.len() < version_idx + 2 {
            return None;
        }

        let version = parts[version_idx].to_string();

        let is_namespace_path = group.is_none()
            && parts.get(version_idx + 1) == Some(&"namespaces")
            && (parts.len() < version_idx + 4
                || NAMESPACE_SUBRESOURCES.contains(&parts[version_idx + 3]));

        // Check if this is a namespaced resource path
        if parts.get(version_idx + 1) == Some(&"namespaces") && !is_namespace_path {
            // Namespaced resource: /api/v1/namespaces/{namespace}/{resource}[/{name}]
            if parts.len() < version_idx + 4 {
                return None;
            }

            Some(ParsedPath {
                group,
                version,
                namespace: Some(parts[version_idx + 2].to_string()),
                resource: parts[version_idx + 3].to_string(),
                name: parts.get(version_idx + 4).map(|s| s.to_string()),
                subresource: parts
                    .get(version_idx + 5..)
                    .filter(|rest| !rest.is_empty())
                    .map(|rest| rest.join("/")),
            })
        } else {
            // Cluster-scoped resource: /api/v1/{resource}[/{name}]
            Some(ParsedPath {
                group,
                version,
                namespace: None,
                resource: parts[version_idx + 1].to_string(),
                name: parts.get(version_idx + 2).map(|s| s.to_string()),
                subresource: parts
                    .get(version_idx + 3..)
                    .filter(|rest| !rest.is_empty())
                    .map(|rest| rest.join("/")),
            })
        }
    }

    /// Whether the fake handles `method` on `subresource`. Only `status` and `scale` with GET, PUT
    /// or PATCH are handled.
    fn is_implemented_subresource(method: &str, subresource: &str) -> bool {
        matches!(subresource, "status" | "scale") && matches!(method, "GET" | "PUT" | "PATCH")
    }

    /// Convert resource plural to Kind using discovery + registry
    fn resource_to_kind(
        &self,
        group: &str,
        version: &str,
        resource: &str,
    ) -> Result<String, Error> {
        Discovery::plural_to_kind_with_registry(group, version, resource, &self.client.registry)
            .map(|k| k.into_owned())
            .ok_or_else(|| Error::ResourceNotRegistered {
                group: group.to_string(),
                version: version.to_string(),
                resource: resource.to_string(),
            })
    }

    /// Extract namespace from parsed path, defaulting to empty string for cluster-scoped
    fn extract_namespace(parsed: &ParsedPath) -> String {
        parsed.namespace.as_deref().unwrap_or("").to_string()
    }

    /// Build API version string from group and version
    fn build_api_version(group: &Option<String>, version: &str) -> String {
        match group {
            Some(g) => format!("{g}/{version}"),
            None => version.to_string(),
        }
    }

    /// Extract object name from metadata
    fn extract_object_name(obj: &Value) -> Option<String> {
        obj.get("metadata")
            .and_then(|m| m.get("name"))
            .and_then(|n| n.as_str())
            .map(|s| s.to_string())
    }

    /// Check the query before `PatchParams` collapses an omitted `force` and `force=false`.
    fn validate_patch_force(patch_type: PatchType, query: Option<&str>) -> Result<(), Error> {
        if patch_type == PatchType::ApplyPatch {
            return Ok(());
        }

        for pair in query.unwrap_or_default().split('&') {
            let key = pair.split_once('=').map_or(pair, |(key, _)| key);
            if urlencoding::decode(key).is_ok_and(|key| key == "force") {
                return Err(Error::InvalidRequest(
                    "force: Forbidden: may not be specified for non-apply patch".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Decode an `application/x-www-form-urlencoded` query parameter value
    /// (converting `+` to space before percent-decoding so `%2B` decodes to `+`).
    pub(crate) fn decode_query_value(value: &str) -> String {
        let with_spaces = value.replace('+', " ");
        urlencoding::decode(&with_spaces)
            .map(std::borrow::Cow::into_owned)
            .unwrap_or(with_spaces)
    }

    /// Parse query parameters from URL and create `PatchParams`
    ///
    /// Extracts `fieldManager` and `force` from URL query string. All other
    /// parameters are ignored.
    pub(crate) fn parse_patch_params(query: Option<&str>) -> PatchParams {
        let mut params = PatchParams::default();

        if let Some(query_str) = query {
            for pair in query_str.split('&') {
                if let Some((key, value)) = pair.split_once('=') {
                    let decoded_value = Self::decode_query_value(value);

                    match key {
                        "fieldManager" => {
                            params.field_manager = Some(decoded_value);
                        }
                        "force" => {
                            params.force = decoded_value == "true";
                        }
                        _ => {} // Ignore unknown parameters
                    }
                } else if pair == "force" {
                    // Bare `force` without `=` means true
                    params.force = true;
                }
            }
        }

        params
    }

    /// Parse query parameters from URL and create ListParams
    fn parse_list_params(query: Option<&str>) -> ListParams {
        let mut params = ListParams::default();

        if let Some(query_str) = query {
            for pair in query_str.split('&') {
                if let Some((key, value)) = pair.split_once('=') {
                    let decoded_value = Self::decode_query_value(value);

                    match key {
                        "labelSelector" => params.label_selector = Some(decoded_value),
                        "fieldSelector" => params.field_selector = Some(decoded_value),
                        "limit" => {
                            if let Ok(limit_val) = decoded_value.parse::<u32>() {
                                params.limit = Some(limit_val);
                            }
                        }
                        "continue" => params.continue_token = Some(decoded_value),
                        "resourceVersion" => params.resource_version = Some(decoded_value),
                        _ => {} // Ignore unknown parameters
                    }
                }
            }
        }

        params
    }

    /// Parse delete-related query parameters from the URL query string.
    ///
    /// Extracts `propagationPolicy` and `orphanDependents`. All other
    /// parameters are ignored.
    pub(crate) fn parse_delete_params(query: Option<&str>) -> (Option<String>, Option<bool>) {
        let mut propagation_policy: Option<String> = None;
        let mut orphan_dependents: Option<bool> = None;

        if let Some(query_str) = query {
            for pair in query_str.split('&') {
                if let Some((key, value)) = pair.split_once('=') {
                    let decoded_value = Self::decode_query_value(value);

                    match key {
                        "propagationPolicy" => {
                            propagation_policy = Some(decoded_value);
                        }
                        "orphanDependents" => {
                            orphan_dependents = Some(decoded_value == "true");
                        }
                        _ => {}
                    }
                }
            }
        }

        (propagation_policy, orphan_dependents)
    }

    /// Check if object matches a pre-parsed label selector
    pub(crate) fn matches_parsed_label_selector(
        obj: &Value,
        selector: &kube::core::Selector,
    ) -> bool {
        let labels: BTreeMap<String, String> = obj
            .get("metadata")
            .and_then(|m| m.get("labels"))
            .and_then(|l| l.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        selector.matches(&labels)
    }

    /// Check if object matches label selector
    fn matches_label_selector(obj: &Value, selector: &str) -> bool {
        label_selector::parse_label_selector(selector)
            .is_ok_and(|parsed| Self::matches_parsed_label_selector(obj, &parsed))
    }

    /// Check if object matches field selector (uses pre-registered fields)
    pub(crate) fn matches_field_selector(obj: &Value, selector: &str) -> bool {
        let kind = obj.get("kind").and_then(|k| k.as_str()).unwrap_or("");

        for requirement in selector.split(',') {
            let requirement = requirement.trim();
            if requirement.is_empty() {
                continue;
            }
            let (field, expected_value, negated) =
                if let Some((f, v)) = requirement.split_once("!=") {
                    (f.trim(), v.trim(), true)
                } else if let Some((f, v)) = requirement.split_once("==") {
                    (f.trim(), v.trim(), false)
                } else if let Some((f, v)) = requirement.split_once('=') {
                    (f.trim(), v.trim(), false)
                } else {
                    continue;
                };

            let Some(values) = extract_preregistered_field_value(obj, field, kind) else {
                return false;
            };
            let matched = values.iter().any(|val| val == expected_value);
            if matched == negated {
                return false;
            }
        }
        true
    }

    /// Determine patch type from Content-Type header
    fn determine_patch_type(content_type: Option<&str>) -> PatchType {
        match content_type {
            Some(ct) if ct.contains(CONTENT_TYPE_JSON_PATCH) => PatchType::JsonPatch,
            Some(ct) if ct.contains(CONTENT_TYPE_MERGE_PATCH) => PatchType::MergePatch,
            Some(ct) if ct.contains(CONTENT_TYPE_STRATEGIC_MERGE) => PatchType::StrategicMergePatch,
            Some(ct) if ct.contains(CONTENT_TYPE_APPLY_PATCH) => PatchType::ApplyPatch,
            _ => PatchType::StrategicMergePatch, // Default for Kubernetes compatibility
        }
    }

    /// Apply patch to existing object based on patch type
    fn apply_patch(
        existing: &mut Value,
        patch: &Value,
        patch_type: PatchType,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        match patch_type {
            PatchType::JsonPatch => {
                let patch_doc: json_patch::Patch = serde_json::from_value(patch.clone())?;
                json_patch::patch(existing, &patch_doc)?;
            }
            PatchType::MergePatch | PatchType::StrategicMergePatch | PatchType::ApplyPatch => {
                // For now, treat all merge-style patches the same
                // Full strategic merge would require schema knowledge
                json_patch::merge(existing, patch);
            }
        }
        Ok(())
    }

    /// Apply a patch to a resource, creating it via SSA if it does not exist.
    ///
    /// For `ApplyPatch` (Server-Side Apply) on non-status subresources, if the
    /// resource does not exist the patch body is treated as a new resource and
    /// created via `tracker().create()`. All other patch types require the
    /// resource to already exist.
    #[allow(clippy::too_many_arguments)]
    fn apply_patch_or_create(
        &self,
        gvr: &GVR,
        namespace: &str,
        name: &str,
        patch: &Value,
        patch_type: PatchType,
        is_status: bool,
        api_version: &str,
        kind: &str,
        params: &PatchParams,
    ) -> Result<Value, Error> {
        match self.client.tracker().get(gvr, namespace, name) {
            Ok(mut existing) => {
                // Save managedFields before the merge so a patch body containing
                // metadata.managedFields cannot overwrite the real ownership state.
                let saved_managed_fields = existing
                    .get("metadata")
                    .and_then(|m| m.get("managedFields"))
                    .cloned();

                // Keep the stored object before the merge so the apply can see
                // which fields it changes.
                let live = if patch_type == PatchType::ApplyPatch {
                    existing.clone()
                } else {
                    Value::Null
                };

                Self::apply_patch(&mut existing, patch, patch_type).map_err(|e| {
                    match e.downcast::<json_patch::PatchError>() {
                        Ok(pe) => Error::PatchError(*pe),
                        Err(e) => Error::Internal(e.to_string()),
                    }
                })?;

                if patch_type == PatchType::ApplyPatch {
                    // Restore pre-merge managedFields for accurate conflict detection.
                    // If the object had no managedFields before, strip any that the
                    // patch body may have injected via the merge.
                    match saved_managed_fields {
                        Some(mf) => existing["metadata"]["managedFields"] = mf,
                        None => {
                            if let Some(meta) =
                                existing.get_mut("metadata").and_then(|m| m.as_object_mut())
                            {
                                meta.remove("managedFields");
                            }
                        }
                    }

                    let has_status = self.client.tracker().has_status_subresource(
                        &extract_gvk(&existing).map_err(|e| Error::Internal(e.to_string()))?,
                    );
                    let scoped_patch = scope_apply_patch(patch, is_status, has_status);

                    let subresource = if is_status { "status" } else { "" };
                    let field_manager = params.field_manager.as_deref().unwrap_or("");
                    apply_field_ownership(
                        &mut existing,
                        &live,
                        &scoped_patch,
                        field_manager,
                        params.force,
                        api_version,
                        subresource,
                    )?;
                }

                let gvk = extract_gvk(&existing).map_err(|e| Error::Internal(e.to_string()))?;
                let tracker = self.client.tracker();
                if is_status && patch_type == PatchType::ApplyPatch {
                    tracker.update_applied_status(gvr, &gvk, existing, namespace)
                } else {
                    tracker.update(gvr, &gvk, existing, namespace, is_status)
                }
            }
            Err(Error::NotFound { .. }) if patch_type == PatchType::ApplyPatch && !is_status => {
                let mut obj = patch.clone();
                if obj.get("apiVersion").is_none() {
                    obj["apiVersion"] = serde_json::json!(api_version);
                }
                if obj.get("kind").is_none() {
                    obj["kind"] = serde_json::json!(kind);
                }
                let metadata = obj
                    .as_object_mut()
                    .ok_or_else(|| Error::Internal("patch body is not a JSON object".into()))?
                    .entry("metadata")
                    .or_insert_with(|| serde_json::json!({}))
                    .as_object_mut()
                    .ok_or_else(|| Error::Internal("metadata is not a JSON object".into()))?;
                metadata.insert("name".to_string(), serde_json::json!(name));
                if !namespace.is_empty() {
                    metadata.insert("namespace".to_string(), serde_json::json!(namespace));
                }

                let has_status = self.client.tracker().has_status_subresource(
                    &extract_gvk(&obj).map_err(|e| Error::Internal(e.to_string()))?,
                );
                let scoped_patch = scope_apply_patch(patch, is_status, has_status);

                let subresource = if is_status { "status" } else { "" };
                let field_manager = params.field_manager.as_deref().unwrap_or("");
                apply_field_ownership(
                    &mut obj,
                    &Value::Null,
                    &scoped_patch,
                    field_manager,
                    params.force,
                    api_version,
                    subresource,
                )?;

                let gvk = extract_gvk(&obj).map_err(|e| Error::Internal(e.to_string()))?;
                self.client.tracker().create(gvr, &gvk, obj, namespace)
            }
            Err(e) => Err(e),
        }
    }

    /// Execute interceptor or default action for GET operations
    fn execute_get_with_interceptor(
        &self,
        gvr: &GVR,
        namespace: &str,
        name: &str,
        is_status: bool,
    ) -> std::result::Result<Value, Error> {
        if let Some(ref interceptors) = self.client.interceptors {
            if is_status {
                if let Some(ref get_status_interceptor) = interceptors.get_status {
                    let ctx = interceptor::GetStatusContext {
                        client: &self.client,
                        namespace,
                        name,
                    };
                    return match get_status_interceptor(ctx) {
                        Ok(Some(result)) => Ok(result),
                        Ok(None) => self.client.tracker().get(gvr, namespace, name),
                        Err(e) => Err(e),
                    };
                }
            } else if let Some(ref get_interceptor) = interceptors.get {
                let ctx = interceptor::GetContext {
                    client: &self.client,
                    namespace,
                    name,
                };
                return match get_interceptor(ctx) {
                    Ok(Some(result)) => Ok(result),
                    Ok(None) => self.client.tracker().get(gvr, namespace, name),
                    Err(e) => Err(e),
                };
            }
        }
        self.client.tracker().get(gvr, namespace, name)
    }

    /// Execute interceptor or default action for LIST operations
    fn execute_list_with_interceptor(
        &self,
        gvr: &GVR,
        namespace: Option<&str>,
        params: &ListParams,
    ) -> std::result::Result<(Vec<Value>, u64), Error> {
        if let Some(ref interceptors) = self.client.interceptors {
            if let Some(ref list_interceptor) = interceptors.list {
                let ctx = interceptor::ListContext {
                    client: &self.client,
                    namespace,
                    params,
                };
                return match list_interceptor(ctx) {
                    Ok(Some(result)) => {
                        Ok((result, self.client.tracker().current_resource_version()))
                    }
                    Ok(None) => self.client.tracker().list_with_version(gvr, namespace),
                    Err(e) => Err(e),
                };
            }
        }
        self.client.tracker().list_with_version(gvr, namespace)
    }

    async fn handle_request(
        &self,
        req: Request<KubeBody>,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        let query = req.uri().query().map(|s| s.to_string());
        let content_type = req
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        // Read the body
        let body_bytes = {
            use http_body_util::BodyExt;
            let body = req.into_body();
            let collected = body.collect().await?;
            collected.to_bytes()
        };

        let Some(parsed) = Self::parse_path(&path) else {
            return Self::path_not_found_response();
        };
        if let Some(sub) = parsed.subresource.as_deref() {
            if !matches!(sub, "status" | "scale") {
                return Self::subresource_not_found_response(&parsed, sub);
            }
            // A kind without the subresource has no path for it, and a kind with
            // it answers other methods with 405. An unknown kind has no path at
            // all: other methods get 404, and implemented ones fall through to the
            // handlers' own error.
            let implemented = Self::is_implemented_subresource(method.as_str(), sub);
            let group = parsed.group.clone().unwrap_or_default();
            match self.resource_to_kind(&group, &parsed.version, &parsed.resource) {
                Ok(kind) => {
                    let gvk = GVK::new(group, parsed.version.clone(), kind);
                    if sub == "scale" {
                        return self.handle_scale(
                            method.as_str(),
                            &parsed,
                            &gvk,
                            &body_bytes,
                            content_type.as_deref(),
                            query.as_deref(),
                        );
                    }
                    if !self.client.tracker().has_status_subresource(&gvk) {
                        return Self::subresource_not_found_response(&parsed, sub);
                    }
                    if !implemented {
                        return Self::method_not_allowed_response();
                    }
                }
                Err(_) if !implemented => {
                    return Self::subresource_not_found_response(&parsed, sub);
                }
                Err(_) => {}
            }
        }

        // Route based on HTTP method
        match method.as_str() {
            "GET" => self.handle_get(parsed, query.as_deref()).await,
            "POST" => self.handle_post(parsed, body_bytes).await,
            "PUT" => self.handle_put(parsed, body_bytes).await,
            "PATCH" => {
                self.handle_patch(
                    parsed,
                    body_bytes,
                    content_type.as_deref(),
                    query.as_deref(),
                )
                .await
            }
            "DELETE" => {
                self.handle_delete(parsed, query.as_deref(), body_bytes)
                    .await
            }
            _ => Self::error_response(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed"),
        }
    }

    /// GET, PUT and PATCH on `…/{name}/scale`, as kube-apiserver's scale storage
    /// serves them: the `Scale` is built from the parent, a PATCH applies to
    /// that `Scale`, and a write changes only the parent's replica count. The
    /// `Scale`'s `resourceVersion` is the parent's optimistic lock. A kind
    /// without a scale subresource returns 404, and other methods return 405.
    fn handle_scale(
        &self,
        method: &str,
        parsed: &ParsedPath,
        gvk: &GVK,
        body: &Bytes,
        content_type: Option<&str>,
        query: Option<&str>,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let tracker = self.client.tracker();
        let Some(scale) = tracker.scale_subresource(gvk) else {
            return Self::subresource_not_found_response(parsed, "scale");
        };
        if !Self::is_implemented_subresource(method, "scale") {
            return Self::method_not_allowed_response();
        }
        let namespace = Self::extract_namespace(parsed);
        let name = parsed.name.as_deref().ok_or("Name required for scale")?;
        let gvr = GVR::new(&gvk.group, &gvk.version, &parsed.resource);
        let patch_type = Self::determine_patch_type(content_type);
        if method == "PATCH" {
            handle_error!(Self::validate_patch_force(patch_type, query));
        }
        let input: Value = if method == "GET" {
            Value::Null
        } else {
            serde_json::from_slice(body)?
        };

        if let Some(ref interceptors) = self.client.interceptors {
            let intercepted = match method {
                "GET" => interceptors.get_scale.as_ref().map(|get_scale| {
                    get_scale(interceptor::GetScaleContext {
                        client: &self.client,
                        namespace: &namespace,
                        name,
                    })
                }),
                "PUT" => interceptors.replace_scale.as_ref().map(|replace_scale| {
                    replace_scale(interceptor::ReplaceScaleContext {
                        client: &self.client,
                        object: &input,
                        namespace: &namespace,
                        name,
                        params: &PostParams::default(),
                    })
                }),
                _ => interceptors.patch_scale.as_ref().map(|patch_scale| {
                    patch_scale(interceptor::PatchScaleContext {
                        client: &self.client,
                        patch: &input,
                        namespace: &namespace,
                        name,
                        params: &Self::parse_patch_params(query),
                        patch_type,
                    })
                }),
            };
            match intercepted {
                Some(Ok(Some(result))) => return Self::success_response(result),
                Some(Err(e)) => return Self::error_to_response(e),
                Some(Ok(None)) | None => {}
            }
        }

        let mut parent = handle_error!(tracker.get(&gvr, &namespace, name));
        let current = handle_error!(scale::to_scale(&parent, &scale));
        let requested = match method {
            "GET" => return Self::success_response(current),
            "PUT" => input,
            _ => {
                let mut patched = current;
                Self::apply_patch(&mut patched, &input, patch_type)?;
                patched
            }
        };

        let replicas = requested["spec"]["replicas"].as_i64().unwrap_or(0);
        if replicas < 0 {
            return Self::error_to_response(Error::InvalidRequest(format!(
                "Scale.autoscaling \"{name}\" is invalid: spec.replicas: Invalid value: {replicas}: must be greater than or equal to 0"
            )));
        }
        let parent_uid = parent["metadata"]["uid"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if let Some(uid) = requested["metadata"]["uid"]
            .as_str()
            .filter(|uid| !uid.is_empty() && *uid != parent_uid)
        {
            let resource = if gvk.group.is_empty() {
                format!("{}/scale", gvr.resource)
            } else {
                format!("{}/scale.{}", gvr.resource, gvk.group)
            };
            return Self::error_to_response(Error::Conflict(format!(
                "Operation cannot be fulfilled on {resource} \"{name}\": Precondition failed: UID in precondition: {uid}, UID in object meta: {parent_uid}"
            )));
        }

        scale::set_spec_replicas(&mut parent, &scale, replicas);
        match requested["metadata"]["resourceVersion"]
            .as_str()
            .filter(|rv| !rv.is_empty())
        {
            Some(rv) => parent["metadata"]["resourceVersion"] = Value::from(rv),
            None => {
                if let Some(metadata) = parent["metadata"].as_object_mut() {
                    metadata.remove("resourceVersion");
                }
            }
        }

        let updated = handle_error!(tracker.update(&gvr, gvk, parent, &namespace, false));
        Self::success_response(handle_error!(scale::to_scale(&updated, &scale)))
    }

    async fn handle_get(
        &self,
        parsed: ParsedPath,
        query: Option<&str>,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let is_status = parsed.subresource.as_deref() == Some("status");
        let namespace = Self::extract_namespace(&parsed);
        let kind = handle_error!(self.resource_to_kind(
            &parsed.group.clone().unwrap_or_default(),
            &parsed.version,
            &parsed.resource
        ));

        let gvr = GVR::new(
            parsed.group.clone().unwrap_or_default(),
            parsed.version.clone(),
            parsed.resource.clone(),
        );

        let gvk = crate::tracker::GVK::new(
            parsed.group.clone().unwrap_or_default(),
            parsed.version.clone(),
            &kind,
        );

        if let Some(name) = parsed.name {
            // GET single object
            handle_error!(self.client.validate_verb(&gvk, "get"));

            let obj = handle_error!(
                self.execute_get_with_interceptor(&gvr, &namespace, &name, is_status)
            );
            Self::success_response(obj)
        } else if watch::is_watch_request(query) {
            // WATCH objects
            handle_error!(self.client.validate_verb(&gvk, "watch"));

            let watch_query = match WatchQuery::parse(query) {
                Ok(q) => q,
                Err(msg) => return Self::bad_request_response(&msg),
            };

            if let Some(ref interceptors) = self.client.interceptors {
                if let Some(ref watch_interceptor) = interceptors.watch {
                    let wp = watch_query.to_watch_params();
                    let rv_str = watch_query.resource_version.map(|v| v.to_string());
                    let ctx = interceptor::WatchContext {
                        client: &self.client,
                        namespace: parsed.namespace.as_deref(),
                        params: &wp,
                        resource_version: rv_str.as_deref(),
                    };
                    match watch_interceptor(ctx) {
                        Ok(Some(events)) => {
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("Content-Type", CONTENT_TYPE_JSON)
                                .body(watch::build_static_watch_body(events))
                                .expect("Failed to build response"));
                        }
                        Ok(None) => {}
                        Err(e) => return Self::error_to_response(e),
                    }
                }
            }

            let api_version = Self::build_api_version(&parsed.group, &parsed.version);
            let body = handle_error!(watch::build_watch_body(WatchStreamConfig {
                tracker: self.client.tracker().clone(),
                gvr,
                api_version,
                kind,
                namespace: parsed.namespace,
                query: watch_query,
            }));

            Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", CONTENT_TYPE_JSON)
                .body(body)
                .expect("Failed to build response"))
        } else {
            // LIST objects
            handle_error!(self.client.validate_verb(&gvk, "list"));

            let list_params = Self::parse_list_params(query);
            let (mut objects, rv) = handle_error!(self.execute_list_with_interceptor(
                &gvr,
                parsed.namespace.as_deref(),
                &list_params
            ));

            // Apply selectors
            if let Some(label_selector) = &list_params.label_selector {
                objects.retain(|obj| Self::matches_label_selector(obj, label_selector));
            }

            if let Some(field_selector) = &list_params.field_selector {
                objects.retain(|obj| Self::matches_field_selector(obj, field_selector));
            }

            // Apply limit
            if let Some(limit) = list_params.limit {
                objects.truncate(limit as usize);
            }

            let list = serde_json::json!({
                "kind": format!("{kind}List"),
                "apiVersion": Self::build_api_version(&parsed.group, &parsed.version),
                "metadata": { "resourceVersion": rv.to_string() },
                "items": objects
            });

            Self::success_response(list)
        }
    }

    async fn handle_post(
        &self,
        parsed: ParsedPath,
        body: Bytes,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let namespace = Self::extract_namespace(&parsed);

        let mut obj: Value = serde_json::from_slice(&body)?;

        let kind = handle_error!(self.resource_to_kind(
            &parsed.group.clone().unwrap_or_default(),
            &parsed.version,
            &parsed.resource
        ));

        // Ensure apiVersion and kind are set
        let api_version = Self::build_api_version(&parsed.group, &parsed.version);
        if obj.get("apiVersion").is_none() {
            obj["apiVersion"] = serde_json::json!(api_version);
        }
        if obj.get("kind").is_none() {
            obj["kind"] = serde_json::json!(kind);
        }

        let gvr = GVR::new(
            parsed.group.clone().unwrap_or_default(),
            parsed.version.clone(),
            parsed.resource,
        );
        let gvk = extract_gvk(&obj)?;

        handle_error!(self.client.validate_verb(&gvk, "create"));

        let created = if let Some(ref interceptors) = self.client.interceptors {
            if let Some(ref create_interceptor) = interceptors.create {
                let ctx = interceptor::CreateContext {
                    client: &self.client,
                    object: &obj,
                    namespace: &namespace,
                    params: &PostParams::default(),
                };

                match create_interceptor(ctx) {
                    Ok(Some(result)) => result,
                    Ok(None) => {
                        handle_error!(self.client.tracker().create(&gvr, &gvk, obj, &namespace))
                    }
                    Err(e) => return Self::error_to_response(e),
                }
            } else {
                handle_error!(self.client.tracker().create(&gvr, &gvk, obj, &namespace))
            }
        } else {
            handle_error!(self.client.tracker().create(&gvr, &gvk, obj, &namespace))
        };

        Self::success_response_with_status(created, StatusCode::CREATED)
    }

    async fn handle_put(
        &self,
        parsed: ParsedPath,
        body: Bytes,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let is_status = parsed.subresource.as_deref() == Some("status");
        let namespace = Self::extract_namespace(&parsed);
        let name = parsed.name.as_ref().ok_or("Name required for PUT")?;

        let mut obj: Value = serde_json::from_slice(&body)?;

        let kind = handle_error!(self.resource_to_kind(
            &parsed.group.clone().unwrap_or_default(),
            &parsed.version,
            &parsed.resource
        ));

        let api_version = Self::build_api_version(&parsed.group, &parsed.version);
        if obj.get("apiVersion").is_none() {
            obj["apiVersion"] = serde_json::json!(api_version);
        }
        if obj.get("kind").is_none() {
            obj["kind"] = serde_json::json!(kind);
        }

        let gvr = GVR::new(
            parsed.group.clone().unwrap_or_default(),
            parsed.version.clone(),
            parsed.resource,
        );
        let gvk = extract_gvk(&obj)?;

        handle_error!(self.client.validate_verb(&gvk, "update"));

        let updated = if let Some(ref interceptors) = self.client.interceptors {
            if is_status {
                if let Some(ref replace_status_interceptor) = interceptors.replace_status {
                    let ctx = interceptor::ReplaceStatusContext {
                        client: &self.client,
                        object: &obj,
                        namespace: &namespace,
                        name,
                        params: &PostParams::default(),
                    };

                    match replace_status_interceptor(ctx) {
                        Ok(Some(result)) => result,
                        Ok(None) => handle_error!(self
                            .client
                            .tracker()
                            .update(&gvr, &gvk, obj, &namespace, true)),
                        Err(e) => return Self::error_to_response(e),
                    }
                } else {
                    handle_error!(self
                        .client
                        .tracker()
                        .update(&gvr, &gvk, obj, &namespace, true))
                }
            } else if let Some(ref replace_interceptor) = interceptors.replace {
                let ctx = interceptor::ReplaceContext {
                    client: &self.client,
                    object: &obj,
                    namespace: &namespace,
                    name,
                    params: &PostParams::default(),
                };

                match replace_interceptor(ctx) {
                    Ok(Some(result)) => result,
                    Ok(None) => handle_error!(self
                        .client
                        .tracker()
                        .update(&gvr, &gvk, obj, &namespace, false)),
                    Err(e) => return Self::error_to_response(e),
                }
            } else {
                handle_error!(self
                    .client
                    .tracker()
                    .update(&gvr, &gvk, obj, &namespace, false))
            }
        } else {
            handle_error!(self
                .client
                .tracker()
                .update(&gvr, &gvk, obj, &namespace, is_status))
        };

        Self::success_response(updated)
    }

    async fn handle_patch(
        &self,
        parsed: ParsedPath,
        body: Bytes,
        content_type: Option<&str>,
        query: Option<&str>,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let is_status = parsed.subresource.as_deref() == Some("status");
        let namespace = Self::extract_namespace(&parsed);
        let name = parsed.name.ok_or("Name required for PATCH")?;

        let patch_type = Self::determine_patch_type(content_type);
        handle_error!(Self::validate_patch_force(patch_type, query));
        let patch: Value = serde_json::from_slice(&body)?;
        let params = Self::parse_patch_params(query);

        // Server-side apply requires a non-empty fieldManager
        if patch_type == PatchType::ApplyPatch {
            let has_field_manager = params
                .field_manager
                .as_ref()
                .is_some_and(|fm| !fm.is_empty());
            if !has_field_manager {
                return Self::error_to_response(Error::InvalidRequest(
                    "fieldManager is required for server-side apply".to_string(),
                ));
            }
        }

        let gvr = GVR::new(
            parsed.group.clone().unwrap_or_default(),
            parsed.version.clone(),
            parsed.resource.clone(),
        );

        let group = parsed.group.clone().unwrap_or_default();
        let kind = handle_error!(self.resource_to_kind(&group, &parsed.version, &parsed.resource));
        let gvk = crate::tracker::GVK::new(group, parsed.version.clone(), &kind);
        let api_version = Self::build_api_version(&parsed.group, &parsed.version);

        handle_error!(self.client.validate_verb(&gvk, "patch"));

        let updated = if let Some(ref interceptors) = self.client.interceptors {
            if is_status {
                if let Some(ref patch_status_interceptor) = interceptors.patch_status {
                    let ctx = interceptor::PatchStatusContext {
                        client: &self.client,
                        patch: &patch,
                        namespace: &namespace,
                        name: &name,
                        params: &params,
                        patch_type,
                    };

                    match patch_status_interceptor(ctx) {
                        Ok(Some(result)) => result,
                        Ok(None) => {
                            handle_error!(self.apply_patch_or_create(
                                &gvr,
                                &namespace,
                                &name,
                                &patch,
                                patch_type,
                                true,
                                &api_version,
                                &kind,
                                &params,
                            ))
                        }
                        Err(e) => return Self::error_to_response(e),
                    }
                } else {
                    handle_error!(self.apply_patch_or_create(
                        &gvr,
                        &namespace,
                        &name,
                        &patch,
                        patch_type,
                        true,
                        &api_version,
                        &kind,
                        &params,
                    ))
                }
            } else if let Some(ref patch_interceptor) = interceptors.patch {
                let ctx = interceptor::PatchContext {
                    client: &self.client,
                    patch: &patch,
                    namespace: &namespace,
                    name: &name,
                    params: &params,
                    patch_type,
                };

                match patch_interceptor(ctx) {
                    Ok(Some(result)) => result,
                    Ok(None) => {
                        handle_error!(self.apply_patch_or_create(
                            &gvr,
                            &namespace,
                            &name,
                            &patch,
                            patch_type,
                            false,
                            &api_version,
                            &kind,
                            &params,
                        ))
                    }
                    Err(e) => return Self::error_to_response(e),
                }
            } else {
                handle_error!(self.apply_patch_or_create(
                    &gvr,
                    &namespace,
                    &name,
                    &patch,
                    patch_type,
                    false,
                    &api_version,
                    &kind,
                    &params,
                ))
            }
        } else {
            handle_error!(self.apply_patch_or_create(
                &gvr,
                &namespace,
                &name,
                &patch,
                patch_type,
                is_status,
                &api_version,
                &kind,
                &params,
            ))
        };

        Self::success_response(updated)
    }

    async fn handle_delete(
        &self,
        parsed: ParsedPath,
        query: Option<&str>,
        body: Bytes,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let namespace = Self::extract_namespace(&parsed);

        let gvr = GVR::new(
            parsed.group.clone().unwrap_or_default(),
            parsed.version.clone(),
            parsed.resource.clone(),
        );

        let kind = handle_error!(self.resource_to_kind(
            &parsed.group.clone().unwrap_or_default(),
            &parsed.version,
            &parsed.resource
        ));
        let gvk = crate::tracker::GVK::new(
            parsed.group.clone().unwrap_or_default(),
            parsed.version.clone(),
            &kind,
        );

        handle_error!(self.client.validate_verb(&gvk, "delete"));

        // Parse propagationPolicy and orphanDependents from both the request
        // body and query parameters. Query parameters take precedence.
        let (mut propagation_policy, mut orphan_dependents): (Option<String>, Option<bool>) =
            (None, None);

        if !body.is_empty() {
            let delete_opts: serde_json::Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => {
                    return Self::error_response(
                        StatusCode::BAD_REQUEST,
                        "failed to decode delete options body",
                    );
                }
            };
            propagation_policy = delete_opts
                .get("propagationPolicy")
                .and_then(|v| v.as_str())
                .map(String::from);
            orphan_dependents = delete_opts
                .get("orphanDependents")
                .and_then(|v| v.as_bool());
        }

        let (query_policy, query_orphan) = Self::parse_delete_params(query);
        propagation_policy = query_policy.or(propagation_policy);
        orphan_dependents = query_orphan.or(orphan_dependents);

        if let Some(ref policy) = propagation_policy {
            match policy.as_str() {
                "Orphan" | "Background" | "Foreground" => {}
                _ => {
                    return Self::error_response(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        &format!(
                            "Invalid value: \"{policy}\": supported values: \"Orphan\", \"Background\", \"Foreground\""
                        ),
                    );
                }
            }
        }

        if propagation_policy.is_some() && orphan_dependents.is_some() {
            return Self::error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "propagationPolicy and orphanDependents are mutually exclusive",
            );
        }

        let propagation = match (propagation_policy.as_deref(), orphan_dependents) {
            (Some("Orphan"), _) | (_, Some(true)) => DeletePropagation::Orphan,
            (Some(_), _) | (_, Some(false)) => DeletePropagation::Cascade,
            (None, None) => DeletePropagation::Unspecified,
        };
        let cascade = propagation != DeletePropagation::Orphan;

        if let Some(name) = parsed.name {
            // Single object deletion
            let deleted = if let Some(ref interceptors) = self.client.interceptors {
                if let Some(ref delete_interceptor) = interceptors.delete {
                    let ctx = interceptor::DeleteContext {
                        client: &self.client,
                        namespace: &namespace,
                        name: &name,
                        cascade,
                    };

                    match delete_interceptor(ctx) {
                        Ok(Some(result)) => result,
                        Ok(None) => {
                            handle_error!(self.client.tracker().delete(
                                &gvr,
                                &namespace,
                                &name,
                                propagation
                            ))
                        }
                        Err(e) => return Self::error_to_response(e),
                    }
                } else {
                    handle_error!(self.client.tracker().delete(
                        &gvr,
                        &namespace,
                        &name,
                        propagation
                    ))
                }
            } else {
                handle_error!(self
                    .client
                    .tracker()
                    .delete(&gvr, &namespace, &name, propagation))
            };

            Self::success_response(deleted)
        } else {
            // Collection deletion
            let list_params = Self::parse_list_params(query);
            let mut objects = handle_error!(self
                .client
                .tracker()
                .list(&gvr, parsed.namespace.as_deref()));

            // Apply selectors
            if let Some(label_selector) = &list_params.label_selector {
                objects.retain(|obj| Self::matches_label_selector(obj, label_selector));
            }

            if let Some(field_selector) = &list_params.field_selector {
                objects.retain(|obj| Self::matches_field_selector(obj, field_selector));
            }

            // Delete each matching object
            let deleted_count = objects
                .iter()
                .filter_map(Self::extract_object_name)
                .filter(|obj_name| {
                    self.client
                        .tracker()
                        .delete(&gvr, &namespace, obj_name, propagation)
                        .is_ok()
                })
                .count();

            let status_response = serde_json::json!({
                "kind": "Status",
                "apiVersion": "v1",
                "status": "Success",
                "details": {
                    "kind": kind,
                    "group": parsed.group.unwrap_or_default(),
                    "deleted": deleted_count
                }
            });

            Self::success_response(status_response)
        }
    }

    /// Convert crate::Error to proper HTTP response matching Kubernetes API format
    fn error_to_response(
        err: Error,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let kube_err = err.into_kube_err();

        if let kube::Error::Api(error_response) = kube_err {
            let status_code = StatusCode::from_u16(error_response.code)
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

            let status_str = match error_response.status {
                Some(kube::core::response::StatusSummary::Success) => "Success",
                Some(kube::core::response::StatusSummary::Failure) | None => "Failure",
            };

            let mut body = serde_json::json!({
                "kind": "Status",
                "apiVersion": "v1",
                "status": status_str,
                "message": error_response.message,
                "reason": error_response.reason,
                "code": error_response.code
            });
            if let Some(details) = &error_response.details {
                body["details"] =
                    serde_json::to_value(details).expect("StatusDetails serializes to JSON");
            }

            Ok(Response::builder()
                .status(status_code)
                .header("Content-Type", CONTENT_TYPE_JSON)
                .body(Self::full_body(Bytes::from(body.to_string())))
                .expect("Failed to build response"))
        } else {
            Self::error_response(StatusCode::INTERNAL_SERVER_ERROR, &kube_err.to_string())
        }
    }

    fn full_body(bytes: Bytes) -> ResponseBody {
        Full::new(bytes)
            .map_err(|never| match never {})
            .boxed_unsync()
    }

    fn bad_request_response(
        message: &str,
    ) -> std::result::Result<Response<ResponseBody>, BoxError> {
        let body = serde_json::json!({
            "kind": "Status",
            "apiVersion": "v1",
            "status": "Failure",
            "message": message,
            "reason": "BadRequest",
            "code": 400
        });

        Ok(Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header("Content-Type", CONTENT_TYPE_JSON)
            .body(Self::full_body(Bytes::from(body.to_string())))
            .expect("Failed to build response"))
    }

    fn error_response(
        status: StatusCode,
        message: &str,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let body = serde_json::json!({
            "kind": "Status",
            "apiVersion": "v1",
            "status": "Failure",
            "message": message,
            "code": status.as_u16()
        });

        Ok(Response::builder()
            .status(status)
            .header("Content-Type", CONTENT_TYPE_JSON)
            .body(Self::full_body(Bytes::from(body.to_string())))
            .expect("Failed to build response"))
    }

    /// 404 `Status` for a subresource the fake does not implement.
    fn subresource_not_found_response(
        parsed: &ParsedPath,
        subresource: &str,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let resource = &parsed.resource;
        let name = parsed.name.as_deref().unwrap_or_default();
        let body = serde_json::json!({
            "kind": "Status",
            "apiVersion": "v1",
            "status": "Failure",
            "message": format!(
                "the server could not find the requested resource ({resource}/{subresource} \"{name}\")"
            ),
            "reason": "NotFound",
            "code": 404
        });

        Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header("Content-Type", CONTENT_TYPE_JSON)
            .body(Self::full_body(Bytes::from(body.to_string())))
            .expect("Failed to build response"))
    }

    /// 405 `Status` for an unsupported method on a subresource the kind has.
    fn method_not_allowed_response(
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let body = serde_json::json!({
            "kind": "Status",
            "apiVersion": "v1",
            "status": "Failure",
            "message": "the server does not allow this method on the requested resource",
            "reason": "MethodNotAllowed",
            "code": 405
        });

        Ok(Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header("Content-Type", CONTENT_TYPE_JSON)
            .body(Self::full_body(Bytes::from(body.to_string())))
            .expect("Failed to build response"))
    }

    /// 404 `Status` for a path that is not an API resource path.
    fn path_not_found_response(
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        let body = serde_json::json!({
            "kind": "Status",
            "apiVersion": "v1",
            "status": "Failure",
            "message": "the server could not find the requested resource",
            "reason": "NotFound",
            "code": 404
        });

        Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header("Content-Type", CONTENT_TYPE_JSON)
            .body(Self::full_body(Bytes::from(body.to_string())))
            .expect("Failed to build response"))
    }

    fn success_response(
        data: Value,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        Self::success_response_with_status(data, StatusCode::OK)
    }

    fn success_response_with_status(
        data: Value,
        status: StatusCode,
    ) -> std::result::Result<Response<ResponseBody>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Response::builder()
            .status(status)
            .header("Content-Type", CONTENT_TYPE_JSON)
            .body(Self::full_body(Bytes::from(data.to_string())))
            .expect("Failed to build response"))
    }
}

impl Service<Request<KubeBody>> for MockService {
    type Response = Response<ResponseBody>;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future = BoxFuture<'static, std::result::Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<KubeBody>) -> Self::Future {
        let this = self.clone();
        async move { this.handle_request(req).await }.boxed()
    }
}
