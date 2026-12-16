use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock, RwLockWriteGuard};

use serde_json::{Map, Value};

use crate::error::ApiError;
use crate::id::{ID_FIELD, ResourceId, insert_unique_id, smallest_unused_integer};
use crate::json::{self, JsonError};

pub type Record = Map<String, Value>;

const COLLECTION_NOT_FOUND_MESSAGE: &str = "Collection not found";
const RESOURCE_NOT_FOUND_MESSAGE: &str = "Resource not found";
const SINGLETON_WRITE_MESSAGE: &str = "Singleton resources do not support writes";
const INVALID_ID_MESSAGE: &str = "Invalid resource id";
const MISSING_ID_MESSAGE: &str = "Resource id is required";
const ID_CONFLICT_MESSAGE: &str = "Resource id already exists";
const ID_MISMATCH_MESSAGE: &str = "Resource id does not match path id";
const ID_EXHAUSTED_MESSAGE: &str = "No available integer id";

#[derive(Debug, Clone, PartialEq)]
pub enum Collection {
    Array(Vec<Record>),
    Singleton(Record),
}

impl Collection {
    pub fn as_array(&self) -> Option<&[Record]> {
        match self {
            Self::Array(records) => Some(records.as_slice()),
            Self::Singleton(_) => None,
        }
    }

    pub fn as_singleton(&self) -> Option<&Record> {
        match self {
            Self::Array(_) => None,
            Self::Singleton(record) => Some(record),
        }
    }

    pub fn get_by_id(&self, id: &ResourceId) -> Option<&Record> {
        let records = self.as_array()?;
        records
            .iter()
            .find(|record| record_matches_id(*record, id))
    }
}

#[derive(Debug)]
pub enum DbError {
    InvalidJson(JsonError),
    TopLevelNotObject,
    InvalidCollectionName,
    InvalidCollectionValue,
    ArrayElementNotObject,
    InvalidResourceId,
    DuplicateResourceId,
    IdSpaceExhausted,
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson(error) => write!(f, "invalid database JSON: {error}"),
            Self::TopLevelNotObject => f.write_str("database top level must be an object"),
            Self::InvalidCollectionName => f.write_str("invalid collection name"),
            Self::InvalidCollectionValue => f.write_str("collection must be an array or object"),
            Self::ArrayElementNotObject => f.write_str("array elements must be objects"),
            Self::InvalidResourceId => f.write_str("record id is invalid"),
            Self::DuplicateResourceId => f.write_str("duplicate record id"),
            Self::IdSpaceExhausted => f.write_str("integer id space is exhausted"),
        }
    }
}

impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidJson(error) => Some(error),
            _ => None,
        }
    }
}

impl From<JsonError> for DbError {
    fn from(error: JsonError) -> Self {
        Self::InvalidJson(error)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DbSnapshot {
    collections: BTreeMap<String, Arc<Collection>>,
}

impl DbSnapshot {
    pub fn from_bytes(input: &[u8]) -> Result<Self, DbError> {
        let value = json::parse_slice(input)?;
        Self::from_value(value)
    }

    fn from_value(value: Value) -> Result<Self, DbError> {
        let Value::Object(top_level) = value else {
            return Err(DbError::TopLevelNotObject);
        };

        let mut collections = BTreeMap::new();
        for (name, value) in top_level {
            if !is_valid_collection_name(&name) {
                return Err(DbError::InvalidCollectionName);
            }

            let collection = match value {
                Value::Array(items) => {
                    let mut records = Vec::with_capacity(items.len());
                    for item in items {
                        match item {
                            Value::Object(record) => records.push(record),
                            _ => return Err(DbError::ArrayElementNotObject),
                        }
                    }
                    assign_loaded_ids(&mut records)?;
                    Collection::Array(records)
                }
                Value::Object(record) => Collection::Singleton(record),
                _ => return Err(DbError::InvalidCollectionValue),
            };

            collections.insert(name, Arc::new(collection));
        }

        Ok(Self { collections })
    }

    pub fn collection(&self, name: &str) -> Option<&Collection> {
        self.collections.get(name).map(|collection| collection.as_ref())
    }

    pub fn contains_collection(&self, name: &str) -> bool {
        self.collections.contains_key(name)
    }

    pub fn get_record(&self, collection_name: &str, id: &ResourceId) -> Option<&Record> {
        self.collection(collection_name)?.get_by_id(id)
    }

    fn with_collection(&self, name: &str, collection: Collection) -> Self {
        let mut collections = self.collections.clone();
        collections.insert(name.to_owned(), Arc::new(collection));
        Self { collections }
    }
}

#[derive(Debug)]
pub struct DbState {
    current: RwLock<Arc<DbSnapshot>>,
}

impl DbState {
    pub fn new(snapshot: DbSnapshot) -> Self {
        Self {
            current: RwLock::new(Arc::new(snapshot)),
        }
    }

    pub fn from_bytes(input: &[u8]) -> Result<Self, DbError> {
        let snapshot = DbSnapshot::from_bytes(input)?;
        Ok(Self::new(snapshot))
    }

    pub fn snapshot(&self) -> Arc<DbSnapshot> {
        let guard = self.current.read().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&guard)
    }

    pub fn replace_snapshot(&self, snapshot: DbSnapshot) {
        let mut guard = self.write_guard();
        *guard = Arc::new(snapshot);
    }

    pub fn try_replace_from_bytes(&self, input: &[u8]) -> Result<(), DbError> {
        let snapshot = DbSnapshot::from_bytes(input)?;
        self.replace_snapshot(snapshot);
        Ok(())
    }

    pub fn create_record(
        &self,
        collection_name: &str,
        new_record: Record,
    ) -> Result<Record, ApiError> {
        self.write_atomically(move |snapshot| {
            let mut record = new_record;
            let records = writable_records(snapshot, collection_name)?;

            match ResourceId::from_object(&record) {
                Ok(Some(id)) => {
                    if records
                        .iter()
                        .any(|existing| record_matches_id(existing, &id))
                    {
                        return Err(ApiError::conflict(ID_CONFLICT_MESSAGE));
                    }
                }
                Ok(None) => {
                    let id = next_new_integer_id(records)
                        .ok_or_else(|| ApiError::conflict(ID_EXHAUSTED_MESSAGE))?;
                    record.insert(ID_FIELD.to_owned(), Value::from(id));
                }
                Err(_) => return Err(ApiError::bad_request(INVALID_ID_MESSAGE)),
            }

            let response = record.clone();
            let mut updated = records.to_vec();
            updated.push(record);
            let next = snapshot.with_collection(collection_name, Collection::Array(updated));
            Ok((next, response))
        })
    }

    pub fn replace_record(
        &self,
        collection_name: &str,
        path_id: &ResourceId,
        replacement: Record,
    ) -> Result<Record, ApiError> {
        self.write_atomically(move |snapshot| {
            let records = writable_records(snapshot, collection_name)?;
            let body_id = ResourceId::from_object(&replacement)
                .map_err(|_| ApiError::bad_request(INVALID_ID_MESSAGE))?
                .ok_or_else(|| ApiError::bad_request(MISSING_ID_MESSAGE))?;

            if &body_id != path_id {
                return Err(ApiError::conflict(ID_MISMATCH_MESSAGE));
            }

            let position = records
                .iter()
                .position(|record| record_matches_id(record, path_id))
                .ok_or_else(|| ApiError::not_found(RESOURCE_NOT_FOUND_MESSAGE))?;

            let response = replacement.clone();
            let mut updated = records.to_vec();
            updated[position] = replacement;
            let next = snapshot.with_collection(collection_name, Collection::Array(updated));
            Ok((next, response))
        })
    }

    pub fn patch_record(
        &self,
        collection_name: &str,
        path_id: &ResourceId,
        patch: Record,
    ) -> Result<Record, ApiError> {
        self.write_atomically(move |snapshot| {
            let records = writable_records(snapshot, collection_name)?;

            if let Some(value) = patch.get(ID_FIELD) {
                let body_id = ResourceId::from_json(value)
                    .map_err(|_| ApiError::conflict(ID_MISMATCH_MESSAGE))?;
                if &body_id != path_id {
                    return Err(ApiError::conflict(ID_MISMATCH_MESSAGE));
                }
            }

            let position = records
                .iter()
                .position(|record| record_matches_id(record, path_id))
                .ok_or_else(|| ApiError::not_found(RESOURCE_NOT_FOUND_MESSAGE))?;

            let mut merged = records[position].clone();
            for (key, value) in patch {
                merged.insert(key, value);
            }

            let response = merged.clone();
            let mut updated = records.to_vec();
            updated[position] = merged;
            let next = snapshot.with_collection(collection_name, Collection::Array(updated));
            Ok((next, response))
        })
    }

    pub fn delete_record(
        &self,
        collection_name: &str,
        path_id: &ResourceId,
    ) -> Result<Record, ApiError> {
        self.write_atomically(move |snapshot| {
            let records = writable_records(snapshot, collection_name)?;
            let position = records
                .iter()
                .position(|record| record_matches_id(record, path_id))
                .ok_or_else(|| ApiError::not_found(RESOURCE_NOT_FOUND_MESSAGE))?;

            let mut updated = records.to_vec();
            let deleted = updated.remove(position);
            let next = snapshot.with_collection(collection_name, Collection::Array(updated));
            Ok((next, deleted))
        })
    }

    fn write_atomically<T>(
        &self,
        operation: impl FnOnce(&DbSnapshot) -> Result<(DbSnapshot, T), ApiError>,
    ) -> Result<T, ApiError> {
        let mut guard = self.write_guard();
        let current = Arc::clone(&guard);
        let (next, value) = operation(current.as_ref())?;
        *guard = Arc::new(next);
        Ok(value)
    }

    fn write_guard(&self) -> RwLockWriteGuard<'_, Arc<DbSnapshot>> {
        self.current
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn is_valid_collection_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn writable_records<'a>(
    snapshot: &'a DbSnapshot,
    collection_name: &str,
) -> Result<&'a [Record], ApiError> {
    let collection = snapshot
        .collection(collection_name)
        .ok_or_else(|| ApiError::not_found(COLLECTION_NOT_FOUND_MESSAGE))?;

    match collection {
        Collection::Array(records) => Ok(records.as_slice()),
        Collection::Singleton(_) => Err(ApiError::method_not_allowed(SINGLETON_WRITE_MESSAGE)),
    }
}

fn assign_loaded_ids(records: &mut [Record]) -> Result<(), DbError> {
    let mut seen = HashSet::new();
    let mut used_integers = HashSet::new();
    let mut missing = Vec::new();

    for (index, record) in records.iter().enumerate() {
        match ResourceId::from_object(record) {
            Ok(Some(id)) => {
                let integer_id = match &id {
                    ResourceId::Integer(value) => Some(*value),
                    ResourceId::String(_) => None,
                };
                insert_unique_id(&mut seen, id).map_err(|_| DbError::DuplicateResourceId)?;
                if let Some(value) = integer_id {
                    used_integers.insert(value);
                }
            }
            Ok(None) => missing.push(index),
            Err(_) => return Err(DbError::InvalidResourceId),
        }
    }

    let mut candidate = Some(1_i64);
    for index in missing {
        let start = candidate.ok_or(DbError::IdSpaceExhausted)?;
        let id = first_unused_integer_from(start, &used_integers)
            .ok_or(DbError::IdSpaceExhausted)?;
        records[index].insert(ID_FIELD.to_owned(), Value::from(id));
        used_integers.insert(id);
        candidate = id.checked_add(1);
    }

    Ok(())
}

fn first_unused_integer_from(mut candidate: i64, used: &HashSet<i64>) -> Option<i64> {
    while used.contains(&candidate) {
        candidate = candidate.checked_add(1)?;
    }
    Some(candidate)
}

fn next_new_integer_id(records: &[Record]) -> Option<i64> {
    let existing_ids: Vec<ResourceId> = records
        .iter()
        .filter_map(record_integer_id)
        .map(ResourceId::Integer)
        .collect();
    smallest_unused_integer(existing_ids.iter())
}

pub fn record_id(record: &Record) -> Option<ResourceId> {
    ResourceId::from_object(record).ok().flatten()
}

fn record_integer_id(record: &Record) -> Option<i64> {
    match record.get(ID_FIELD) {
        Some(Value::Number(number)) => number.as_i64(),
        _ => None,
    }
}

fn record_matches_id(record: &Record, id: &ResourceId) -> bool {
    match (record.get(ID_FIELD), id) {
        (Some(Value::String(record_id)), ResourceId::String(expected)) => record_id == expected,
        (Some(Value::Number(number)), ResourceId::Integer(expected)) => {
            number.as_i64() == Some(*expected)
        }
        _ => false,
    }
}
