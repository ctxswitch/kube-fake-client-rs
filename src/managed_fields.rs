use k8s_openapi::apimachinery::pkg::apis::meta::v1::ManagedFieldsEntry;
use k8s_openapi::jiff::Timestamp;
use serde_json::{Map, Value};

use crate::error::Error;
use crate::fields_v1::{build_fields_v1, fields_overlap, subtract_fields};

/// Apply field ownership tracking for server-side apply operations.
///
/// Updates `obj`'s `metadata.managedFields` to reflect ownership of fields
/// declared in `patch` by `field_manager`. Detects conflicts with other
/// managers and optionally forces ownership transfer when `force` is true.
///
/// `live` is the object as stored before the apply (`Value::Null` if it did
/// not exist). As in kube-apiserver, only fields whose value the apply changes
/// count for conflicts and ownership transfer; re-applying another manager's
/// value is not a conflict and leaves both managers as owners.
pub(crate) fn apply_field_ownership(
    obj: &mut Value,
    live: &Value,
    patch: &Value,
    field_manager: &str,
    force: bool,
    api_version: &str,
    subresource: &str,
) -> Result<(), Error> {
    let patch_trie = build_fields_v1(patch);
    let changed_trie = build_fields_v1(&changed_fields(patch, live));

    let existing_entries = read_managed_fields(obj);

    let mut updated_entries: Vec<Value> = Vec::with_capacity(existing_entries.len() + 1);

    for entry in &existing_entries {
        let entry_manager = entry.get("manager").and_then(Value::as_str).unwrap_or("");
        let entry_subresource = entry
            .get("subresource")
            .and_then(Value::as_str)
            .unwrap_or("");

        if entry_manager == field_manager && entry_subresource == subresource {
            // Our own entry — will be replaced by the new one below.
            continue;
        }

        // A manager never conflicts with its own entries for other subresources.
        if entry_manager == field_manager {
            updated_entries.push(entry.clone());
            continue;
        }

        let empty = Value::Object(Map::new());
        let entry_fields = entry.get("fieldsV1").unwrap_or(&empty);

        if fields_overlap(entry_fields, &changed_trie) {
            if !force {
                return Err(Error::Conflict(format!(
                    "Apply failed with 1 conflict: conflict with \"{entry_manager}\" using {api_version}"
                )));
            }

            let subtracted = subtract_fields(entry_fields, &changed_trie);
            let is_empty = subtracted.as_object().is_some_and(Map::is_empty);

            if is_empty {
                // Other manager loses all fields — drop entry entirely.
                continue;
            }

            let mut pruned_entry = entry.clone();
            pruned_entry
                .as_object_mut()
                .ok_or_else(|| Error::Internal("managedFields entry is not a JSON object".into()))?
                .insert("fieldsV1".to_string(), subtracted);
            updated_entries.push(pruned_entry);
        } else {
            updated_entries.push(entry.clone());
        }
    }

    let now = Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();

    let mut new_entry = serde_json::json!({
        "manager": field_manager,
        "operation": "Apply",
        "apiVersion": api_version,
        "fieldsType": "FieldsV1",
        "fieldsV1": patch_trie,
        "time": now,
    });
    if !subresource.is_empty() {
        new_entry["subresource"] = Value::String(subresource.to_string());
    }

    updated_entries.push(new_entry);

    ensure_metadata(obj)?;
    obj["metadata"]["managedFields"] = Value::Array(updated_entries);

    Ok(())
}

/// Returns the part of an apply `patch` that the target stores, so that fields
/// the server discards take no part in conflicts or ownership. A status apply
/// keeps only `status`. A main-resource apply drops `status` when the kind has a
/// status subresource, as the tracker copies the stored status over it.
pub(crate) fn scope_apply_patch(
    patch: &Value,
    is_status: bool,
    has_status_subresource: bool,
) -> Value {
    let Some(obj) = patch.as_object() else {
        return patch.clone();
    };
    let mut scoped = obj.clone();
    if is_status {
        scoped.retain(|key, _| key == "status");
    } else if has_status_subresource {
        scoped.remove("status");
    }
    Value::Object(scoped)
}

/// Returns the part of `patch` whose values differ from `live`: leaves that are
/// new or changed, and whole subtrees that `live` does not have as objects.
fn changed_fields(patch: &Value, live: &Value) -> Value {
    match patch.as_object() {
        Some(obj) => Value::Object(changed_map(obj, live)),
        None => Value::Object(Map::new()),
    }
}

fn changed_map(patch: &Map<String, Value>, live: &Value) -> Map<String, Value> {
    let mut changed = Map::new();
    for (key, patch_value) in patch {
        let live_value = live.get(key);
        match (patch_value, live_value) {
            (Value::Object(patch_child), Some(live_child @ Value::Object(_))) => {
                let sub = changed_map(patch_child, live_child);
                if !sub.is_empty() {
                    changed.insert(key.clone(), Value::Object(sub));
                }
            }
            _ => {
                // A missing key reads as null, so merging null onto it changes nothing.
                if live_value.unwrap_or(&Value::Null) != patch_value {
                    changed.insert(key.clone(), patch_value.clone());
                }
            }
        }
    }
    changed
}

/// Returns whether an update's `entries` ask to clear the stored ones, which
/// kube-apiserver's field manager accepts as an empty list or one empty entry.
pub(crate) fn is_reset(entries: &[ManagedFieldsEntry]) -> bool {
    match entries {
        [] => true,
        [entry] => *entry == ManagedFieldsEntry::default(),
        _ => false,
    }
}

/// Returns whether `new` is `stored` apart from the time and order of its
/// managed fields. `apply_field_ownership` stamps the time and moves the
/// applier's entry last on every apply, so neither shows that anything changed.
pub(crate) fn unchanged(new: &Value, stored: &Value) -> bool {
    comparable_entries(new) == comparable_entries(stored)
        && without_managed_fields(new) == without_managed_fields(stored)
}

fn comparable_entries(obj: &Value) -> Vec<Value> {
    let mut entries = read_managed_fields(obj);
    for entry in &mut entries {
        if let Some(fields) = entry.as_object_mut() {
            fields.remove("time");
        }
    }
    entries.sort_by_key(Value::to_string);
    entries
}

fn without_managed_fields(obj: &Value) -> Value {
    let mut obj = obj.clone();
    if let Some(metadata) = obj.get_mut("metadata").and_then(Value::as_object_mut) {
        metadata.remove("managedFields");
    }
    obj
}

/// Read the existing `metadata.managedFields` array from an object.
/// Returns an empty vec if not present or not an array.
fn read_managed_fields(obj: &Value) -> Vec<Value> {
    obj.get("metadata")
        .and_then(|m| m.get("managedFields"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Ensure `obj["metadata"]` exists as an object.
fn ensure_metadata(obj: &mut Value) -> Result<(), Error> {
    if !obj.get("metadata").is_some_and(Value::is_object) {
        obj.as_object_mut()
            .ok_or_else(|| Error::Internal("resource is not a JSON object".into()))?
            .insert("metadata".to_string(), Value::Object(Map::new()));
    }
    Ok(())
}
