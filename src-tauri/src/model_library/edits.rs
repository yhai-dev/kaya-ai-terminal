use super::*;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use uuid::Uuid;

const KEY: &str = "model_edits_v1";
const LEGACY_REVISION: &str = "legacy-v2";
const MAX_EXCLUSIONS: usize = 4096;
pub(super) const CONFLICT: &str = "model_provider_edit_conflict";
const INVALID: &str = "model_provider_edit_metadata_invalid";
const LIMIT: &str = "model_provider_exclusions_limit";

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelProviderEdit {
    Create,
    Update {
        expected_revision: String,
        restore_model_ids: Vec<String>,
    },
}

#[derive(Serialize)]
pub struct ModelProviderEditorSnapshot {
    pub provider: ModelProvider,
    pub revision: String,
    pub excluded_model_ids: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EditRecord {
    pub revision: String,
    pub excluded_model_ids: BTreeSet<String>,
}

pub(super) fn record(store: &Map<String, Value>, id: &str) -> Result<EditRecord, String> {
    let entry = match store.get(KEY) {
        None => None,
        Some(Value::Object(records)) => records.get(id),
        _ => return Err(INVALID.into()),
    };
    let Some(entry) = entry else {
        return Ok(EditRecord {
            revision: LEGACY_REVISION.into(),
            excluded_model_ids: BTreeSet::new(),
        });
    };
    let ids = entry
        .get("excluded_model_ids")
        .and_then(Value::as_array)
        .ok_or(INVALID)?;
    if ids.len() > MAX_EXCLUSIONS {
        return Err(LIMIT.into());
    }
    let record: EditRecord = serde_json::from_value(entry.clone()).map_err(|_| INVALID)?;
    if Uuid::parse_str(&record.revision)
        .ok()
        .is_none_or(|uuid| uuid.is_nil() || uuid.to_string() != record.revision)
        || ids.len() != record.excluded_model_ids.len()
        || record
            .excluded_model_ids
            .iter()
            .any(|id| id.is_empty() || id.trim() != id)
    {
        return Err(INVALID.into());
    }
    Ok(record)
}

pub(super) fn require_revision(
    store: &Map<String, Value>,
    provider: Option<&ModelProvider>,
    expected: &str,
) -> Result<EditRecord, String> {
    let provider = provider.ok_or(CONFLICT)?;
    let current = record(store, &provider.id)?;
    if current.revision != expected {
        return Err(CONFLICT.into());
    }
    Ok(current)
}

pub(super) fn plan(
    store: &Map<String, Value>,
    old: Option<&ModelProvider>,
    next: &ModelProvider,
    edit: &ModelProviderEdit,
) -> Result<EditRecord, String> {
    let (mut record, restore) = match edit {
        ModelProviderEdit::Create => {
            let record = record(store, &next.id)?;
            if old.is_some()
                || record.revision != LEGACY_REVISION
                || corrupt_provider_ids(store).contains(&next.id)
            {
                return Err(CONFLICT.into());
            }
            return Ok(record);
        }
        ModelProviderEdit::Update {
            expected_revision,
            restore_model_ids,
        } => (
            require_revision(store, old, expected_revision)?,
            restore_model_ids,
        ),
    };
    let new_ids: BTreeSet<&str> = next.models.iter().map(|m| m.id.as_str()).collect();
    let required: BTreeSet<&str> = record
        .excluded_model_ids
        .iter()
        .map(String::as_str)
        .filter(|id| new_ids.contains(id))
        .collect();
    let restore: BTreeSet<&str> = restore.iter().map(|id| id.trim()).collect();
    if !restore.is_subset(&required) {
        return Err("model_provider_restore_invalid".into());
    }
    if restore != required {
        return Err("model_provider_restore_required".into());
    }
    record
        .excluded_model_ids
        .retain(|id| !new_ids.contains(id.as_str()));
    for model in old.into_iter().flat_map(|p| &p.models) {
        let id = model.id.trim();
        if !id.is_empty() && !new_ids.contains(id) {
            record.excluded_model_ids.insert(id.to_owned());
            if record.excluded_model_ids.len() > MAX_EXCLUSIONS {
                return Err(LIMIT.into());
            }
        }
    }
    Ok(record)
}

pub(super) fn advance(store: &mut Map<String, Value>, id: &str, mut record: EditRecord) {
    record.revision = Uuid::new_v4().to_string();
    store
        .entry(KEY)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .expect("validated edit records")
        .insert(
            id.to_owned(),
            serde_json::to_value(record).expect("serializable edit record"),
        );
}

pub(super) fn advance_existing(store: &mut Map<String, Value>, id: &str) -> Result<(), String> {
    let current = record(store, id)?;
    if current.revision != LEGACY_REVISION {
        advance(store, id, current);
    }
    Ok(())
}

pub(super) fn remove(store: &mut Map<String, Value>, id: &str) {
    if let Some(records) = store.get_mut(KEY).and_then(Value::as_object_mut) {
        records.remove(id);
        if records.is_empty() {
            store.remove(KEY);
        }
    }
}
