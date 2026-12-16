use std::fmt;
use std::path::Path;

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use serde_json::Value;

use crate::db::DbSnapshot;
use crate::json::{self, JsonError};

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

#[derive(Debug)]
pub enum RoutesError {
    InvalidJson(JsonError),
    TopLevelNotObject,
    InvalidPattern,
    InvalidTarget,
    UnknownCollection,
    UnboundPlaceholder,
    Io(std::io::Error),
}

impl fmt::Display for RoutesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson(error) => write!(f, "invalid routes JSON: {error}"),
            Self::TopLevelNotObject => f.write_str("routes file top level must be an object"),
            Self::InvalidPattern => f.write_str("invalid route pattern"),
            Self::InvalidTarget => f.write_str("invalid route target"),
            Self::UnknownCollection => f.write_str("route target collection does not exist"),
            Self::UnboundPlaceholder => f.write_str("route target has an unbound placeholder"),
            Self::Io(_) => f.write_str("failed to read routes file"),
        }
    }
}

impl std::error::Error for RoutesError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidJson(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<JsonError> for RoutesError {
    fn from(error: JsonError) -> Self {
        Self::InvalidJson(error)
    }
}

impl Default for RouteTable {
    fn default() -> Self {
        Self { routes: Vec::new() }
    }
}

#[derive(Debug, Clone)]
pub struct RouteTable {
    routes: Vec<Route>,
}

impl RouteTable {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_file(
        path: impl AsRef<Path>,
        db: &DbSnapshot,
    ) -> Result<Self, RoutesError> {
        let input = std::fs::read(path).map_err(RoutesError::Io)?;
        Self::from_bytes(&input, db)
    }

    pub fn from_bytes(input: &[u8], db: &DbSnapshot) -> Result<Self, RoutesError> {
        let value = json::parse_slice(input)?;
        Self::from_value(value, db)
    }

    pub fn len(&self) -> usize {
        self.routes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    pub fn resolve_raw_path(&self, raw_path: &str) -> Option<String> {
        let path = raw_path
            .split_once('?')
            .map_or(raw_path, |(path, _query)| path);

        if !path.starts_with('/') {
            return None;
        }

        let mut segments = Vec::new();
        for raw_segment in path[1..].split('/') {
            if raw_segment.is_empty() {
                continue;
            }

            let decoded = decode_path_segment(raw_segment)?;
            segments.push(decoded);
        }

        self.resolve_segments(&segments)
    }

    pub fn resolve_segments<S: AsRef<str>>(&self, segments: &[S]) -> Option<String> {
        let normalized: Vec<&str> = segments
            .iter()
            .map(AsRef::as_ref)
            .filter(|segment| !segment.is_empty())
            .collect();

        if normalized
            .iter()
            .any(|segment| !is_valid_decoded_segment(segment))
        {
            return None;
        }

        for route in &self.routes {
            if let Some(target) = route.resolve(&normalized) {
                return Some(target);
            }
        }

        None
    }

    fn from_value(value: Value, db: &DbSnapshot) -> Result<Self, RoutesError> {
        let Value::Object(entries) = value else {
            return Err(RoutesError::TopLevelNotObject);
        };

        let mut routes = Vec::with_capacity(entries.len());
        for (pattern, target_value) in entries {
            let Value::String(target) = target_value else {
                return Err(RoutesError::InvalidTarget);
            };

            let segments = parse_pattern(&pattern)?;
            let fixed_count = segments
                .iter()
                .filter(|segment| matches!(segment, PatternSegment::Literal(_)))
                .count();
            let target = parse_target(&target, &segments, db)?;

            routes.push(Route {
                pattern,
                segments,
                fixed_count,
                target,
            });
        }

        routes.sort_by(|left, right| {
            right
                .fixed_count
                .cmp(&left.fixed_count)
                .then_with(|| right.segments.len().cmp(&left.segments.len()))
                .then_with(|| left.pattern.as_bytes().cmp(right.pattern.as_bytes()))
        });

        Ok(Self { routes })
    }
}

#[derive(Debug, Clone)]
struct Route {
    pattern: String,
    segments: Vec<PatternSegment>,
    fixed_count: usize,
    target: Vec<TargetSegment>,
}

impl Route {
    fn resolve(&self, request_segments: &[&str]) -> Option<String> {
        if self.segments.len() != request_segments.len() {
            return None;
        }

        let mut bindings: Vec<(&str, &str)> = Vec::new();
        for (pattern_segment, request_segment) in
            self.segments.iter().zip(request_segments.iter())
        {
            let actual = *request_segment;
            match pattern_segment {
                PatternSegment::Literal(literal) => {
                    if literal.as_str() != actual {
                        return None;
                    }
                }
                PatternSegment::Parameter(name) => {
                    bindings.push((name.as_str(), actual));
                }
            }
        }

        let mut path = String::new();
        for target_segment in &self.target {
            path.push('/');
            match target_segment {
                TargetSegment::Literal(literal) => path.push_str(literal),
                TargetSegment::Parameter(name) => {
                    let value = bindings.iter().rev().find_map(|(key, value)| {
                        if *key == name.as_str() {
                            Some(*value)
                        } else {
                            None
                        }
                    })?;
                    let encoded: String =
                        utf8_percent_encode(value, PATH_SEGMENT_ENCODE_SET).collect();
                    path.push_str(&encoded);
                }
            }
        }

        Some(path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PatternSegment {
    Literal(String),
    Parameter(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetSegment {
    Literal(String),
    Parameter(String),
}

fn parse_pattern(pattern: &str) -> Result<Vec<PatternSegment>, RoutesError> {
    if !pattern.starts_with('/') || pattern.contains('?') || pattern.contains('#') {
        return Err(RoutesError::InvalidPattern);
    }

    let body = &pattern[1..];
    if body.is_empty() {
        return Ok(Vec::new());
    }

    let mut segments = Vec::new();
    for raw_segment in body.split('/') {
        if raw_segment.is_empty() || raw_segment == "." || raw_segment == ".." {
            return Err(RoutesError::InvalidPattern);
        }

        if let Some(name) = raw_segment.strip_prefix(':') {
            if name.is_empty() {
                return Err(RoutesError::InvalidPattern);
            }
            segments.push(PatternSegment::Parameter(name.to_owned()));
        } else {
            segments.push(PatternSegment::Literal(raw_segment.to_owned()));
        }
    }

    Ok(segments)
}

fn parse_target(
    target: &str,
    pattern: &[PatternSegment],
    db: &DbSnapshot,
) -> Result<Vec<TargetSegment>, RoutesError> {
    if !target.starts_with('/') || target.contains('?') || target.contains('#') {
        return Err(RoutesError::InvalidTarget);
    }

    let raw_segments: Vec<&str> = target[1..]
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();

    if raw_segments.is_empty() || raw_segments.len() > 2 {
        return Err(RoutesError::InvalidTarget);
    }

    let mut target_segments = Vec::with_capacity(raw_segments.len());
    let mut collection_name = None;

    for (index, raw_segment) in raw_segments.into_iter().enumerate() {
        if let Some(name) = raw_segment.strip_prefix(':') {
            if name.is_empty() {
                return Err(RoutesError::InvalidTarget);
            }
            if !pattern_has_parameter(pattern, name) {
                return Err(RoutesError::UnboundPlaceholder);
            }
            if index == 0 {
                return Err(RoutesError::InvalidTarget);
            }
            target_segments.push(TargetSegment::Parameter(name.to_owned()));
        } else {
            let decoded =
                decode_path_segment(raw_segment).ok_or(RoutesError::InvalidTarget)?;
            if decoded.is_empty() || !is_valid_decoded_segment(&decoded) {
                return Err(RoutesError::InvalidTarget);
            }
            if index == 0 {
                collection_name = Some(decoded);
            }
            target_segments.push(TargetSegment::Literal(raw_segment.to_owned()));
        }
    }

    let collection_name = collection_name.ok_or(RoutesError::InvalidTarget)?;
    let collection = db
        .collection(&collection_name)
        .ok_or(RoutesError::UnknownCollection)?;

    if target_segments.len() == 2 && collection.as_array().is_none() {
        return Err(RoutesError::InvalidTarget);
    }

    Ok(target_segments)
}

fn pattern_has_parameter(pattern: &[PatternSegment], name: &str) -> bool {
    pattern
        .iter()
        .any(|segment| matches!(segment, PatternSegment::Parameter(value) if value == name))
}

fn is_valid_decoded_segment(segment: &str) -> bool {
    !segment.contains('\0') && segment != "." && segment != ".."
}

fn decode_path_segment(raw_segment: &str) -> Option<String> {
    let bytes = raw_segment.as_bytes();
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return None;
            }
            index += 3;
        } else {
            index += 1;
        }
    }

    let decoded: Vec<u8> = percent_decode_str(raw_segment).collect();
    String::from_utf8(decoded).ok()
}
