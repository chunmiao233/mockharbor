use std::cmp::Ordering;
use std::collections::HashMap;

use serde_json::{Number, Value};

use crate::db::{Collection, DbSnapshot, Record, record_id};
use crate::error::ApiError;
use crate::id::ResourceId;
use crate::json;

const MAX_QUERY_BYTES: usize = 8 * 1024;
const MAX_SORT_FIELDS: usize = 8;
const MAX_RELATION_PARAMS: usize = 4;
const MAX_PAGE_OR_LIMIT: u64 = 1_000_000;

const QUERY_TOO_LONG_MESSAGE: &str = "Query string exceeds 8192 bytes";
const INVALID_QUERY_MESSAGE: &str = "Invalid query string";
const INVALID_SORT_MESSAGE: &str = "Invalid sort field list";
const INVALID_ORDER_MESSAGE: &str = "Invalid sort order";
const INVALID_PAGE_MESSAGE: &str = "Invalid page parameter";
const INVALID_LIMIT_MESSAGE: &str = "Invalid limit parameter";
const INVALID_START_MESSAGE: &str = "Invalid start parameter";
const INVALID_END_MESSAGE: &str = "Invalid end parameter";
const END_BEFORE_START_MESSAGE: &str = "End offset must not be less than start offset";
const PAGINATION_CONFLICT_MESSAGE: &str =
    "Page pagination cannot be combined with start or end";
const RELATION_LIMIT_MESSAGE: &str = "Too many relation parameters";
const RELATED_COLLECTION_NOT_FOUND_MESSAGE: &str = "Related collection not found";
const RELATION_NOT_ALLOWED_MESSAGE: &str =
    "Relation queries are not supported on item requests";
const COLLECTION_NOT_FOUND_MESSAGE: &str = "Collection not found";
const ARRAY_COLLECTION_REQUIRED_MESSAGE: &str = "Collection query requires an array collection";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Asc,
    Desc,
}

#[derive(Debug, Clone)]
struct Filter {
    field: String,
    values: Vec<Value>,
}

#[derive(Debug, Clone)]
pub struct Query {
    raw_query: String,
    filters: Vec<Filter>,
    sort_fields: Vec<String>,
    order: SortOrder,
    page: Option<u64>,
    limit: Option<u64>,
    start: Option<u64>,
    end: Option<u64>,
    embeds: Vec<String>,
    expands: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct QueryResponse {
    pub records: Vec<Record>,
    pub total_count: Option<usize>,
    pub link: Option<String>,
}

impl Query {
    pub fn parse(raw_query: &str) -> Result<Self, ApiError> {
        parse_query(raw_query)
    }

    pub fn has_relations(&self) -> bool {
        !self.embeds.is_empty() || !self.expands.is_empty()
    }

    pub fn validate_item_query(&self) -> Result<(), ApiError> {
        if self.has_relations() {
            Err(ApiError::bad_request(RELATION_NOT_ALLOWED_MESSAGE))
        } else {
            Ok(())
        }
    }

    pub fn execute_collection(
        &self,
        snapshot: &DbSnapshot,
        collection_name: &str,
        request_path: &str,
    ) -> Result<QueryResponse, ApiError> {
        let collection = snapshot
            .collection(collection_name)
            .ok_or_else(|| ApiError::not_found(COLLECTION_NOT_FOUND_MESSAGE))?;
        let source_records = match collection {
            Collection::Array(records) => records.as_slice(),
            Collection::Singleton(_) => {
                return Err(ApiError::bad_request(ARRAY_COLLECTION_REQUIRED_MESSAGE));
            }
        };

        self.validate_related_collections(snapshot)?;

        let sort_active = !self.sort_fields.is_empty();
        let mut candidates = Vec::new();

        for record in source_records {
            if !matches_all_filters(record, &self.filters) {
                continue;
            }

            let sort_keys = if sort_active {
                self.sort_fields
                    .iter()
                    .map(|field| make_sort_key(record, field))
                    .collect()
            } else {
                Vec::new()
            };

            candidates.push(Candidate {
                record,
                sort_keys,
            });
        }

        if sort_active {
            let order = self.order;
            candidates.sort_by(|left, right| compare_candidates(left, right, order));
        }

        let total = candidates.len();
        let slice_plan = self.plan_slice(total);
        let selected = &candidates[slice_plan.start..slice_plan.end];
        let mut records: Vec<Record> = selected
            .iter()
            .map(|candidate| candidate.record.clone())
            .collect();

        if !records.is_empty() && self.has_relations() {
            apply_relations(
                snapshot,
                collection_name,
                &mut records,
                &self.embeds,
                &self.expands,
            )?;
        }

        let link = match (self.page, slice_plan.page_count) {
            (Some(page), Some(page_count)) => {
                build_link_header(request_path, &self.raw_query, page, page_count)
            }
            _ => None,
        };

        Ok(QueryResponse {
            records,
            total_count: slice_plan.total_count,
            link,
        })
    }

    fn validate_related_collections(&self, snapshot: &DbSnapshot) -> Result<(), ApiError> {
        for collection_name in self.embeds.iter().chain(self.expands.iter()) {
            if !snapshot.contains_collection(collection_name) {
                return Err(ApiError::bad_request(
                    RELATED_COLLECTION_NOT_FOUND_MESSAGE,
                ));
            }
        }
        Ok(())
    }

    fn plan_slice(&self, total: usize) -> SlicePlan {
        if let Some(page) = self.page {
            let total64 = u64::try_from(total).unwrap_or(u64::MAX);
            let effective_limit = self.limit.unwrap_or(total64);
            let page_count = if total64 == 0 || effective_limit == 0 {
                0
            } else {
                let quotient = total64 / effective_limit;
                if total64 % effective_limit == 0 {
                    quotient
                } else {
                    quotient.saturating_add(1)
                }
            };

            let start64 = (page - 1)
                .checked_mul(effective_limit)
                .unwrap_or(u64::MAX);
            let end64 = start64.saturating_add(effective_limit);
            let (start, end) = clamp_range(start64, end64, total);

            return SlicePlan {
                start,
                end,
                total_count: Some(total),
                page_count: Some(page_count),
            };
        }

        if self.start.is_some() || self.end.is_some() {
            let start64 = self.start.unwrap_or(0);
            let end64 = match self.end {
                Some(end) => end,
                None => match self.limit {
                    Some(limit) => start64.saturating_add(limit),
                    None => u64::MAX,
                },
            };
            let (start, end) = clamp_range(start64, end64, total);

            return SlicePlan {
                start,
                end,
                total_count: Some(total),
                page_count: None,
            };
        }

        let end64 = self.limit.unwrap_or(u64::MAX);
        let (start, end) = clamp_range(0, end64, total);

        SlicePlan {
            start,
            end,
            total_count: None,
            page_count: None,
        }
    }
}

pub fn parse_query(raw_query: &str) -> Result<Query, ApiError> {
    if raw_query.len() > MAX_QUERY_BYTES {
        return Err(ApiError::bad_request(QUERY_TOO_LONG_MESSAGE));
    }

    let mut filters = Vec::new();
    let mut sort_fields = Vec::new();
    let mut order = None;
    let mut page = None;
    let mut limit = None;
    let mut start = None;
    let mut end = None;
    let mut embeds = Vec::new();
    let mut expands = Vec::new();

    if !raw_query.is_empty() {
        for segment in raw_query.split('&') {
            if segment.is_empty() {
                continue;
            }

            let (raw_name, raw_value) = match segment.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (segment, None),
            };

            let name = decode_query_component(raw_name)?;
            let value = match raw_value {
                Some(value) => Some(decode_query_component(value)?),
                None => None,
            };

            match name.as_str() {
                "_sort" => {
                    let sort_value = value.as_deref().unwrap_or("");
                    extend_sort_fields(sort_value, &mut sort_fields)?;
                    continue;
                }
                "_order" => {
                    let order_value = value.as_deref().unwrap_or("");
                    order = Some(parse_order(order_value)?);
                    continue;
                }
                "_page" => {
                    let page_value = value.as_deref().unwrap_or("");
                    page = Some(parse_page(page_value)?);
                    continue;
                }
                "_limit" => {
                    let limit_value = value.as_deref().unwrap_or("");
                    limit = Some(parse_limit(limit_value)?);
                    continue;
                }
                "_start" => {
                    let start_value = value.as_deref().unwrap_or("");
                    start = Some(parse_start(start_value)?);
                    continue;
                }
                "_end" => {
                    let end_value = value.as_deref().unwrap_or("");
                    end = Some(parse_end(end_value)?);
                    continue;
                }
                "_embed" => {
                    let collection_name = value.as_deref().unwrap_or("");
                    if collection_name.is_empty() {
                        return Err(ApiError::bad_request(
                            RELATED_COLLECTION_NOT_FOUND_MESSAGE,
                        ));
                    }
                    embeds.push(collection_name.to_owned());
                    if embeds.len() > MAX_RELATION_PARAMS {
                        return Err(ApiError::bad_request(RELATION_LIMIT_MESSAGE));
                    }
                    continue;
                }
                "_expand" => {
                    let collection_name = value.as_deref().unwrap_or("");
                    if collection_name.is_empty() {
                        return Err(ApiError::bad_request(
                            RELATED_COLLECTION_NOT_FOUND_MESSAGE,
                        ));
                    }
                    expands.push(collection_name.to_owned());
                    if expands.len() > MAX_RELATION_PARAMS {
                        return Err(ApiError::bad_request(RELATION_LIMIT_MESSAGE));
                    }
                    continue;
                }
                _ => {}
            }

            let Some(value) = value else {
                continue;
            };

            if name.is_empty() {
                continue;
            }

            let parsed_value = parse_filter_value(&value);
            add_filter(&mut filters, &name, parsed_value);
        }
    }

    if page.is_some() && (start.is_some() || end.is_some()) {
        return Err(ApiError::bad_request(PAGINATION_CONFLICT_MESSAGE));
    }

    if let Some(end_value) = end {
        let start_value = start.unwrap_or(0);
        if end_value < start_value {
            return Err(ApiError::bad_request(END_BEFORE_START_MESSAGE));
        }
    }

    Ok(Query {
        raw_query: raw_query.to_owned(),
        filters,
        sort_fields,
        order: order.unwrap_or(SortOrder::Asc),
        page,
        limit,
        start,
        end,
        embeds,
        expands,
    })
}

pub fn execute_collection_query(
    snapshot: &DbSnapshot,
    collection_name: &str,
    raw_query: &str,
    request_path: &str,
) -> Result<QueryResponse, ApiError> {
    let query = Query::parse(raw_query)?;
    query.execute_collection(snapshot, collection_name, request_path)
}

struct SlicePlan {
    start: usize,
    end: usize,
    total_count: Option<usize>,
    page_count: Option<u64>,
}

fn clamp_range(start64: u64, end64: u64, total: usize) -> (usize, usize) {
    let total64 = u64::try_from(total).unwrap_or(u64::MAX);
    let start_clamped = start64.min(total64);
    let end_clamped = end64.min(total64).max(start_clamped);
    let start = usize::try_from(start_clamped).unwrap_or(total);
    let end = usize::try_from(end_clamped).unwrap_or(total);
    (start, end)
}

fn decode_query_component(input: &str) -> Result<String, ApiError> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err(ApiError::bad_request(INVALID_QUERY_MESSAGE));
                }
                let high = hex_value(bytes[index + 1])
                    .ok_or_else(|| ApiError::bad_request(INVALID_QUERY_MESSAGE))?;
                let low = hex_value(bytes[index + 2])
                    .ok_or_else(|| ApiError::bad_request(INVALID_QUERY_MESSAGE))?;
                decoded.push((high << 4) | low);
                index += 3;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }

    String::from_utf8(decoded).map_err(|_| ApiError::bad_request(INVALID_QUERY_MESSAGE))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn extend_sort_fields(value: &str, fields: &mut Vec<String>) -> Result<(), ApiError> {
    if value.is_empty() {
        return Err(ApiError::bad_request(INVALID_SORT_MESSAGE));
    }

    for field in value.split(',') {
        if field.is_empty() || field.split('.').any(|segment| segment.is_empty()) {
            return Err(ApiError::bad_request(INVALID_SORT_MESSAGE));
        }

        fields.push(field.to_owned());
        if fields.len() > MAX_SORT_FIELDS {
            return Err(ApiError::bad_request(INVALID_SORT_MESSAGE));
        }
    }

    Ok(())
}

fn parse_order(value: &str) -> Result<SortOrder, ApiError> {
    if value.eq_ignore_ascii_case("asc") {
        Ok(SortOrder::Asc)
    } else if value.eq_ignore_ascii_case("desc") {
        Ok(SortOrder::Desc)
    } else {
        Err(ApiError::bad_request(INVALID_ORDER_MESSAGE))
    }
}

fn parse_page(value: &str) -> Result<u64, ApiError> {
    parse_decimal(value, false, Some(MAX_PAGE_OR_LIMIT))
        .ok_or_else(|| ApiError::bad_request(INVALID_PAGE_MESSAGE))
}

fn parse_limit(value: &str) -> Result<u64, ApiError> {
    parse_decimal(value, true, Some(MAX_PAGE_OR_LIMIT))
        .ok_or_else(|| ApiError::bad_request(INVALID_LIMIT_MESSAGE))
}

fn parse_start(value: &str) -> Result<u64, ApiError> {
    parse_decimal(value, true, None)
        .ok_or_else(|| ApiError::bad_request(INVALID_START_MESSAGE))
}

fn parse_end(value: &str) -> Result<u64, ApiError> {
    parse_decimal(value, true, None).ok_or_else(|| ApiError::bad_request(INVALID_END_MESSAGE))
}

fn parse_decimal(value: &str, allow_zero: bool, maximum: Option<u64>) -> Option<u64> {
    if value.is_empty() {
        return None;
    }

    if value == "0" {
        return if allow_zero { Some(0) } else { None };
    }

    let bytes = value.as_bytes();
    if bytes[0] == b'0' || !bytes.iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }

    let parsed = value.parse::<u64>().ok()?;
    if let Some(maximum) = maximum {
        if parsed > maximum {
            return None;
        }
    }
    Some(parsed)
}

fn parse_filter_value(value: &str) -> Value {
    match json::parse_slice(value.as_bytes()) {
        Ok(parsed) => parsed,
        Err(_) => Value::String(value.to_owned()),
    }
}

fn add_filter(filters: &mut Vec<Filter>, field: &str, value: Value) {
    if let Some(existing) = filters.iter_mut().find(|filter| filter.field == field) {
        existing.values.push(value);
    } else {
        filters.push(Filter {
            field: field.to_owned(),
            values: vec![value],
        });
    }
}

fn matches_all_filters(record: &Record, filters: &[Filter]) -> bool {
    filters.iter().all(|filter| {
        let Some(actual) = lookup_path(record, &filter.field) else {
            return false;
        };

        filter
            .values
            .iter()
            .any(|expected| json_values_equal(actual, expected))
    })
}

fn lookup_path<'a>(record: &'a Record, path: &str) -> Option<&'a Value> {
    let mut segments = path.split('.');
    let first = segments.next()?;
    let mut current = record.get(first)?;

    for segment in segments {
        let Value::Object(object) = current else {
            return None;
        };
        current = object.get(segment)?;
    }

    Some(current)
}

fn json_values_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(left), Value::Bool(right)) => left == right,
        (Value::Number(left), Value::Number(right)) => compare_numbers(left, right) == Ordering::Equal,
        (Value::String(left), Value::String(right)) => left == right,
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right.iter())
                    .all(|(left_item, right_item)| json_values_equal(left_item, right_item))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, left_value)| {
                    right
                        .get(key)
                        .is_some_and(|right_value| json_values_equal(left_value, right_value))
                })
        }
        _ => false,
    }
}

fn compare_numbers(left: &Number, right: &Number) -> Ordering {
    if let (Some(left), Some(right)) = (left.as_i64(), right.as_i64()) {
        return left.cmp(&right);
    }

    if let (Some(left), Some(right)) = (left.as_u64(), right.as_u64()) {
        return left.cmp(&right);
    }

    if let (Some(left), Some(right)) = (left.as_i64(), right.as_u64()) {
        if left < 0 {
            return Ordering::Less;
        }
        return (left as u64).cmp(&right);
    }

    if let (Some(left), Some(right)) = (left.as_u64(), right.as_i64()) {
        if right < 0 {
            return Ordering::Greater;
        }
        return left.cmp(&(right as u64));
    }

    match (left.as_f64(), right.as_f64()) {
        (Some(left), Some(right)) => left.partial_cmp(&right).unwrap_or(Ordering::Equal),
        _ => Ordering::Equal,
    }
}

struct Candidate<'a> {
    record: &'a Record,
    sort_keys: Vec<SortKey<'a>>,
}

enum SortKey<'a> {
    Missing,
    Null,
    Bool(bool),
    Number(&'a Number),
    String(&'a str),
    Array(Vec<u8>),
    Object(Vec<u8>),
}

fn make_sort_key<'a>(record: &'a Record, path: &str) -> SortKey<'a> {
    match lookup_path(record, path) {
        None => SortKey::Missing,
        Some(value) => match value {
            Value::Null => SortKey::Null,
            Value::Bool(flag) => SortKey::Bool(*flag),
            Value::Number(number) => SortKey::Number(number),
            Value::String(string) => SortKey::String(string.as_str()),
            Value::Array(_) => SortKey::Array(compact_json(value)),
            Value::Object(_) => SortKey::Object(compact_json(value)),
        },
    }
}

fn compact_json(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

fn compare_candidates(left: &Candidate<'_>, right: &Candidate<'_>, order: SortOrder) -> Ordering {
    for (left_key, right_key) in left.sort_keys.iter().zip(right.sort_keys.iter()) {
        let ordering = compare_sort_keys(left_key, right_key);
        if ordering != Ordering::Equal {
            return match order {
                SortOrder::Asc => ordering,
                SortOrder::Desc => ordering.reverse(),
            };
        }
    }
    Ordering::Equal
}

fn compare_sort_keys(left: &SortKey<'_>, right: &SortKey<'_>) -> Ordering {
    let left_rank = sort_key_rank(left);
    let right_rank = sort_key_rank(right);

    if left_rank != right_rank {
        return left_rank.cmp(&right_rank);
    }

    match (left, right) {
        (SortKey::Missing, SortKey::Missing) | (SortKey::Null, SortKey::Null) => Ordering::Equal,
        (SortKey::Bool(left), SortKey::Bool(right)) => left.cmp(right),
        (SortKey::Number(left), SortKey::Number(right)) => compare_numbers(left, right),
        (SortKey::String(left), SortKey::String(right)) => {
            left.as_bytes().cmp(right.as_bytes())
        }
        (SortKey::Array(left), SortKey::Array(right)) => left.cmp(right),
        (SortKey::Object(left), SortKey::Object(right)) => left.cmp(right),
        _ => Ordering::Equal,
    }
}

fn sort_key_rank(key: &SortKey<'_>) -> u8 {
    match key {
        SortKey::Missing => 0,
        SortKey::Null => 1,
        SortKey::Bool(_) => 2,
        SortKey::Number(_) => 3,
        SortKey::String(_) => 4,
        SortKey::Array(_) => 5,
        SortKey::Object(_) => 6,
    }
}

struct EmbedPlan<'a> {
    output_key: String,
    by_parent: HashMap<ResourceId, Vec<&'a Record>>,
}

struct ExpandPlan<'a> {
    output_key: String,
    foreign_key: String,
    by_id: HashMap<ResourceId, &'a Record>,
}

fn apply_relations(
    snapshot: &DbSnapshot,
    parent_collection: &str,
    records: &mut [Record],
    embeds: &[String],
    expands: &[String],
) -> Result<(), ApiError> {
    if embeds.is_empty() && expands.is_empty() {
        return Ok(());
    }

    let embed_foreign_key = format!("{}Id", singularize_collection(parent_collection));
    let mut embed_plans: Vec<EmbedPlan<'_>> = Vec::with_capacity(embeds.len());

    for target_collection in embeds {
        let collection = snapshot
            .collection(target_collection)
            .ok_or_else(|| ApiError::bad_request(RELATED_COLLECTION_NOT_FOUND_MESSAGE))?;
        let mut by_parent: HashMap<ResourceId, Vec<&Record>> = HashMap::new();

        match collection {
            Collection::Array(children) => {
                for child in children {
                    if let Some(id) = child
                        .get(&embed_foreign_key)
                        .and_then(resource_id_from_value)
                    {
                        by_parent.entry(id).or_default().push(child);
                    }
                }
            }
            Collection::Singleton(child) => {
                if let Some(id) = child
                    .get(&embed_foreign_key)
                    .and_then(resource_id_from_value)
                {
                    by_parent.entry(id).or_default().push(child);
                }
            }
        }

        embed_plans.push(EmbedPlan {
            output_key: target_collection.clone(),
            by_parent,
        });
    }

    let mut expand_plans: Vec<ExpandPlan<'_>> = Vec::with_capacity(expands.len());

    for target_collection in expands {
        let collection = snapshot
            .collection(target_collection)
            .ok_or_else(|| ApiError::bad_request(RELATED_COLLECTION_NOT_FOUND_MESSAGE))?;
        let foreign_key = format!("{}Id", singularize_collection(target_collection));
        let mut by_id: HashMap<ResourceId, &Record> = HashMap::new();

        match collection {
            Collection::Array(parent_records) => {
                for parent_record in parent_records {
                    if let Some(id) = record_id(parent_record) {
                        by_id.insert(id, parent_record);
                    }
                }
            }
            Collection::Singleton(parent_record) => {
                if let Some(id) = record_id(parent_record) {
                    by_id.insert(id, parent_record);
                }
            }
        }

        expand_plans.push(ExpandPlan {
            output_key: target_collection.clone(),
            foreign_key,
            by_id,
        });
    }

    for record in records {
        let parent_id = record_id(record);

        let mut embed_insertions = Vec::with_capacity(embed_plans.len());
        for plan in &embed_plans {
            let children = parent_id
                .as_ref()
                .and_then(|id| plan.by_parent.get(id));

            let values = match children {
                Some(children) => children
                    .iter()
                    .map(|&child| Value::Object(child.clone()))
                    .collect(),
                None => Vec::new(),
            };

            embed_insertions.push((plan.output_key.clone(), Value::Array(values)));
        }

        let mut expand_insertions = Vec::with_capacity(expand_plans.len());
        for plan in &expand_plans {
            let expanded = record
                .get(&plan.foreign_key)
                .and_then(resource_id_from_value)
                .and_then(|id| plan.by_id.get(&id).copied())
                .map(|target| Value::Object(target.clone()))
                .unwrap_or(Value::Null);

            expand_insertions.push((plan.output_key.clone(), expanded));
        }

        for (key, value) in embed_insertions {
            record.insert(key, value);
        }
        for (key, value) in expand_insertions {
            record.insert(key, value);
        }
    }

    Ok(())
}

fn singularize_collection(name: &str) -> &str {
    name.strip_suffix('s').unwrap_or(name)
}

fn resource_id_from_value(value: &Value) -> Option<ResourceId> {
    ResourceId::from_json(value).ok()
}

fn build_link_header(
    path: &str,
    raw_query: &str,
    current_page: u64,
    page_count: u64,
) -> Option<String> {
    if page_count == 0 {
        return None;
    }

    let mut links = Vec::new();
    push_page_link(&mut links, path, raw_query, 1, "first");

    if current_page > 1 {
        let previous = current_page - 1;
        if previous <= page_count {
            push_page_link(&mut links, path, raw_query, previous, "prev");
        }
    }

    if current_page < page_count {
        let next = current_page + 1;
        push_page_link(&mut links, path, raw_query, next, "next");
    }

    push_page_link(&mut links, path, raw_query, page_count, "last");
    Some(links.join(", "))
}

fn push_page_link(
    links: &mut Vec<String>,
    path: &str,
    raw_query: &str,
    page: u64,
    relation: &str,
) {
    let replaced_query = replace_page_parameter(raw_query, page);
    let target_path = if path.is_empty() { "/" } else { path };
    let url = format!("{target_path}?{replaced_query}");
    links.push(format!("<{url}>; rel=\"{relation}\""));
}

fn replace_page_parameter(raw_query: &str, page: u64) -> String {
    if raw_query.is_empty() {
        return format!("_page={page}");
    }

    let mut parts = Vec::new();
    let mut found = false;

    for segment in raw_query.split('&') {
        let raw_name = match segment.split_once('=') {
            Some((name, _)) => name,
            None => segment,
        };
        let is_page = matches!(
            decode_query_component(raw_name),
            Ok(ref decoded) if decoded == "_page"
        );

        if is_page {
            parts.push(format!("_page={page}"));
            found = true;
        } else {
            parts.push(segment.to_owned());
        }
    }

    if !found {
        parts.push(format!("_page={page}"));
    }

    parts.join("&")
}
