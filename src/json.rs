use std::cell::Cell;
use std::fmt;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

use crate::error::ApiError;

pub const MAX_JSON_DEPTH: usize = 64;

#[derive(Debug)]
pub enum JsonError {
    InvalidUtf8,
    DuplicateKey,
    DepthExceeded,
    Syntax(serde_json::Error),
}

impl JsonError {
    fn from_serde(error: serde_json::Error, failure: Option<Failure>) -> Self {
        match failure {
            Some(Failure::DuplicateKey) => Self::DuplicateKey,
            Some(Failure::DepthExceeded) => Self::DepthExceeded,
            None => Self::Syntax(error),
        }
    }
}

impl fmt::Display for JsonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUtf8 => formatter.write_str("input is not valid UTF-8"),
            Self::DuplicateKey => formatter.write_str("duplicate object key"),
            Self::DepthExceeded => {
                formatter.write_str("JSON nesting depth exceeds ")?;
                write!(formatter, "{MAX_JSON_DEPTH}")
            }
            Self::Syntax(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for JsonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Syntax(error) => Some(error),
            Self::InvalidUtf8 | Self::DuplicateKey | Self::DepthExceeded => None,
        }
    }
}

impl From<JsonError> for ApiError {
    fn from(_: JsonError) -> Self {
        ApiError::bad_request("Invalid JSON")
    }
}

pub fn parse_slice(input: &[u8]) -> Result<Value, JsonError> {
    let text = std::str::from_utf8(input).map_err(|_| JsonError::InvalidUtf8)?;
    parse_str(text)
}

pub fn parse_str(input: &str) -> Result<Value, JsonError> {
    let context = ParseContext::new();
    let mut deserializer = serde_json::Deserializer::from_str(input);
    let seed = ValueSeed::new(0, &context);
    let parsed = seed.deserialize(&mut deserializer);
    let value = match parsed {
        Ok(value) => value,
        Err(error) => return Err(JsonError::from_serde(error, context.failure.get())),
    };
    if let Err(error) = deserializer.end() {
        return Err(JsonError::Syntax(error));
    }
    Ok(value)
}

#[derive(Clone, Copy)]
enum Failure {
    DuplicateKey,
    DepthExceeded,
}

impl Failure {
    const fn message(self) -> &'static str {
        match self {
            Self::DuplicateKey => "duplicate object key",
            Self::DepthExceeded => "JSON nesting depth exceeded",
        }
    }
}

struct ParseContext {
    failure: Cell<Option<Failure>>,
}

impl ParseContext {
    fn new() -> Self {
        let failure = Cell::new(None);
        Self { failure }
    }

    fn record<E>(&self, failure: Failure) -> E
    where
        E: de::Error,
    {
        self.failure.set(Some(failure));
        <E as de::Error>::custom(failure.message())
    }
}

#[derive(Clone, Copy)]
struct ValueSeed<'a> {
    depth: usize,
    context: &'a ParseContext,
}

impl<'a> ValueSeed<'a> {
    fn new(depth: usize, context: &'a ParseContext) -> Self {
        Self { depth, context }
    }
}

impl<'de, 'a> DeserializeSeed<'de> for ValueSeed<'a> {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(ValueVisitor::new(self.depth, self.context))
    }
}

struct ValueVisitor<'a> {
    depth: usize,
    context: &'a ParseContext,
}

impl<'a> ValueVisitor<'a> {
    fn new(depth: usize, context: &'a ParseContext) -> Self {
        Self { depth, context }
    }
}

impl<'de, 'a> Visitor<'de> for ValueVisitor<'a> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        match Number::from_f64(value) {
            Some(number) => Ok(Value::Number(number)),
            None => Err(<E as de::Error>::custom("invalid JSON number")),
        }
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Value::String(value))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Value::Null)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(self.context.record(Failure::DepthExceeded));
        }

        let next_seed = ValueSeed::new(self.depth + 1, self.context);
        let mut values = Vec::new();
        while let Some(value) = sequence.next_element_seed(next_seed)? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(self.context.record(Failure::DepthExceeded));
        }

        let next_seed = ValueSeed::new(self.depth + 1, self.context);
        let mut object = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value_seed(next_seed)?;
            if object.insert(key, value).is_some() {
                return Err(self.context.record(Failure::DuplicateKey));
            }
        }
        Ok(Value::Object(object))
    }
}
