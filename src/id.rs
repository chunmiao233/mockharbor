use std::collections::HashSet;
use std::fmt;

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use serde_json::{Map, Value};

pub const ID_FIELD: &str = "id";

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdError {
    InvalidIdType,
    InvalidPercentEncoding,
    InvalidPathUtf8,
    NulInPathSegment,
    DotPathSegment,
    DuplicateId,
}

impl fmt::Display for IdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidIdType => "resource id must be a string or signed 64-bit integer",
            Self::InvalidPercentEncoding => "invalid percent encoding in path segment",
            Self::InvalidPathUtf8 => "path segment is not valid UTF-8",
            Self::NulInPathSegment => "path segment contains a NUL byte",
            Self::DotPathSegment => "path segment must not be '.' or '..'",
            Self::DuplicateId => "duplicate resource id",
        })
    }
}

impl std::error::Error for IdError {}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ResourceId {
    String(String),
    Integer(i64),
}

impl ResourceId {
    pub fn from_json(value: &Value) -> Result<Self, IdError> {
        match value {
            Value::String(value) => Ok(Self::String(value.clone())),
            Value::Number(value) => value
                .as_i64()
                .map(Self::Integer)
                .ok_or(IdError::InvalidIdType),
            _ => Err(IdError::InvalidIdType),
        }
    }

    pub fn from_object(object: &Map<String, Value>) -> Result<Option<Self>, IdError> {
        match object.get(ID_FIELD) {
            Some(value) => Self::from_json(value).map(Some),
            None => Ok(None),
        }
    }

    pub fn to_json_value(&self) -> Value {
        match self {
            Self::String(value) => Value::String(value.clone()),
            Self::Integer(value) => Value::from(*value),
        }
    }

    pub fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            Self::String(_) => None,
        }
    }

    pub fn to_path_segment(&self) -> String {
        match self {
            Self::Integer(value) => value.to_string(),
            Self::String(value) => encode_path_segment(value),
        }
    }
}

pub fn insert_unique_id(
    seen: &mut HashSet<ResourceId>,
    id: ResourceId,
) -> Result<(), IdError> {
    if seen.insert(id) {
        Ok(())
    } else {
        Err(IdError::DuplicateId)
    }
}

/// Returns the smallest unused integer id starting from 1.
pub fn smallest_unused_integer<'a>(
    ids: impl IntoIterator<Item = &'a ResourceId>,
) -> Option<i64> {
    let used: HashSet<i64> = ids.into_iter().filter_map(ResourceId::as_integer).collect();
    let mut candidate: i64 = 1;

    loop {
        if !used.contains(&candidate) {
            return Some(candidate);
        }
        candidate = candidate.checked_add(1)?;
    }
}

pub fn decode_path_segment(raw: &str) -> Result<String, IdError> {
    validate_percent_encoding(raw)?;

    let decoded = percent_decode_str(raw)
        .decode_utf8()
        .map_err(|_| IdError::InvalidPathUtf8)?;

    validate_decoded_segment(decoded.as_ref())?;
    Ok(decoded.into_owned())
}

pub fn parse_decoded_path_segment(segment: &str) -> Result<Option<ResourceId>, IdError> {
    validate_decoded_segment(segment)?;
    Ok(parse_path_id_candidate(segment))
}

pub fn encode_path_segment(value: &str) -> String {
    utf8_percent_encode(value, PATH_SEGMENT_ENCODE_SET).to_string()
}

fn validate_percent_encoding(raw: &str) -> Result<(), IdError> {
    let bytes = raw.as_bytes();
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return Err(IdError::InvalidPercentEncoding);
            }
            index += 3;
        } else {
            index += 1;
        }
    }

    Ok(())
}

fn validate_decoded_segment(segment: &str) -> Result<(), IdError> {
    if segment.as_bytes().contains(&0) {
        return Err(IdError::NulInPathSegment);
    }

    if segment == "." || segment == ".." {
        return Err(IdError::DotPathSegment);
    }

    Ok(())
}

fn parse_path_id_candidate(segment: &str) -> Option<ResourceId> {
    if is_integer_path_literal(segment) {
        segment.parse::<i64>().ok().map(ResourceId::Integer)
    } else {
        Some(ResourceId::String(segment.to_owned()))
    }
}

fn is_integer_path_literal(segment: &str) -> bool {
    if segment == "0" {
        return true;
    }

    let mut bytes = segment.bytes();
    match bytes.next() {
        Some(b'1'..=b'9') => bytes.all(|byte| byte.is_ascii_digit()),
        _ => false,
    }
}
