//! Plugin-defined settings and browser layouts composed from console controls.
//! The host binds declarations to the registered plugin's identity and keeps
//! writes behind its administration boundary. Plugins receive a reader for the
//! committed values in their own scope.
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

#[cfg(all(feature = "worker", any(target_os = "linux", windows)))]
pub mod worker;

const MAX_FIELDS: usize = 64;
const MAX_COMPONENTS: usize = 128;
const MAX_COMPONENT_LEVELS: usize = 8;
const MAX_TEXT_LENGTH: usize = 2048;
pub(crate) const MAX_SCHEMA_BYTES: usize = 64 * 1024;
/// Highest exact integer representable by the browser's number type.
pub const MAX_SAFE_INTEGER: i64 = (1_i64 << 53) - 1;

pub type Values = BTreeMap<String, Value>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "worker", derive(Serialize, Deserialize))]
pub enum Error {
    InvalidSchema,
    InvalidValue,
    AlreadyRegistered,
    UnknownPlugin,
    Conflict,
    LimitExceeded,
    Unavailable,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "plugin settings: {self:?}")
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schema {
    pub title: String,
    pub fields: Vec<Field>,
    pub components: Vec<Component>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub key: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(flatten)]
    pub kind: FieldKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum FieldKind {
    Boolean {
        default: bool,
    },
    Integer {
        default: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<i64>,
        /// A positive editor increment. Bounds govern accepted values.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<i64>,
    },
    Number {
        default: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<f64>,
        /// A positive editor increment. Bounds govern accepted values.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<f64>,
    },
    Text {
        default: String,
        /// Maximum Unicode scalar count for a single-line string.
        max_length: usize,
    },
    Choice {
        default: String,
        options: Vec<Choice>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    pub value: String,
    pub label: String,
}

/// Console-owned components. All strings are literal text. Each field binds to
/// one key declared by the same schema, with no expressions or script hooks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Component {
    Group {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        children: Vec<Component>,
    },
    Text {
        text: String,
    },
    Field {
        key: String,
    },
}

impl Field {
    /// Define one setting. The schema checks the key, label and constraints.
    pub fn new(key: impl Into<String>, label: impl Into<String>, kind: FieldKind) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            description: None,
            kind,
        }
    }

    /// An integer editor constrained to an inclusive range.
    pub fn integer(
        key: impl Into<String>,
        label: impl Into<String>,
        default: i64,
        range: std::ops::RangeInclusive<i64>,
    ) -> Self {
        Self::new(
            key,
            label,
            FieldKind::Integer {
                default,
                min: Some(*range.start()),
                max: Some(*range.end()),
                step: None,
            },
        )
    }

    pub fn with_description(mut self, text: impl Into<String>) -> Self {
        self.description = Some(text.into());
        self
    }
}

impl Schema {
    /// Build and validate a simple console form with one editor per field,
    /// in declaration order. Use explicit components for custom groups.
    pub fn from_fields(
        title: impl Into<String>,
        fields: impl IntoIterator<Item = Field>,
    ) -> Result<Self, Error> {
        let fields: Vec<_> = fields.into_iter().take(MAX_FIELDS + 1).collect();
        let components = fields
            .iter()
            .map(|field| Component::Field {
                key: field.key.clone(),
            })
            .collect();
        let schema = Self {
            title: title.into(),
            fields,
            components,
        };
        schema.validate()?;
        Ok(schema)
    }

    /// Check the field types, defaults, layout bindings and declaration size.
    pub fn validate(&self) -> Result<(), Error> {
        if !text(&self.title, 128, false) || !(1..=MAX_FIELDS).contains(&self.fields.len()) {
            return Err(Error::InvalidSchema);
        }
        let mut keys = BTreeSet::new();
        for field in &self.fields {
            if !(valid_key(&field.key)
                && keys.insert(field.key.as_str())
                && text(&field.label, 128, false)
                && field
                    .description
                    .as_deref()
                    .is_none_or(|v| text(v, 512, true))
                && field.kind.valid())
            {
                return Err(Error::InvalidSchema);
            }
        }
        let mut remaining = MAX_COMPONENTS;
        validate_components(&self.components, &mut keys, 1, &mut remaining)?;
        if !keys.is_empty()
            || serde_json::to_vec(self)
                .map_err(|_| Error::InvalidSchema)?
                .len()
                > MAX_SCHEMA_BYTES
        {
            return Err(Error::InvalidSchema);
        }
        Ok(())
    }

    /// Validate a sparse edits object against the registered fields.
    pub fn validate_edits(&self, edits: &Values) -> Result<(), Error> {
        if edits.len() > self.fields.len()
            || edits.iter().any(|(key, value)| {
                !self
                    .fields
                    .iter()
                    .any(|field| &field.key == key && field.kind.accepts_value(value))
            })
        {
            return Err(Error::InvalidValue);
        }
        Ok(())
    }

    /// Use defaults only for absent fields. An explicitly stored value outside
    /// the current constraints requires an operator edit before runtime use.
    pub fn effective_values(&self, stored: &Values) -> Result<Values, Error> {
        self.fields
            .iter()
            .map(|field| {
                let value = match stored.get(&field.key) {
                    Some(value) if field.kind.accepts_value(value) => value.clone(),
                    Some(_) => return Err(Error::InvalidValue),
                    None => field.kind.default_value(),
                };
                Ok((field.key.clone(), value))
            })
            .collect()
    }
}

impl FieldKind {
    fn valid(&self) -> bool {
        let constraints_valid = match self {
            Self::Integer { min, max, step, .. } => {
                min.is_none_or(safe_integer)
                    && max.is_none_or(safe_integer)
                    && step.is_none_or(|v| safe_integer(v) && v > 0)
            }
            Self::Number { min, max, step, .. } => {
                min.is_none_or(f64::is_finite)
                    && max.is_none_or(f64::is_finite)
                    && step.is_none_or(|v| v.is_finite() && v > 0.0)
            }
            Self::Text { max_length, .. } => (1..=MAX_TEXT_LENGTH).contains(max_length),
            Self::Choice { options, .. } => {
                let mut seen = BTreeSet::new();
                (1..=64).contains(&options.len())
                    && options.iter().all(|option| {
                        text(&option.value, 128, false)
                            && text(&option.label, 128, false)
                            && seen.insert(&option.value)
                    })
            }
            Self::Boolean { .. } => true,
        };
        constraints_valid && self.accepts_value(&self.default_value())
    }

    pub fn default_value(&self) -> Value {
        match self {
            Self::Boolean { default } => (*default).into(),
            Self::Integer { default, .. } => (*default).into(),
            Self::Number { default, .. } => (*default).into(),
            Self::Text { default, .. } | Self::Choice { default, .. } => default.clone().into(),
        }
    }

    pub fn accepts_value(&self, value: &Value) -> bool {
        match self {
            Self::Boolean { .. } => value.is_boolean(),
            Self::Integer { min, max, .. } => value.as_i64().is_some_and(|v| {
                safe_integer(v) && min.is_none_or(|min| v >= min) && max.is_none_or(|max| v <= max)
            }),
            Self::Number { min, max, .. } => value.as_f64().is_some_and(|v| {
                v.is_finite() && min.is_none_or(|min| v >= min) && max.is_none_or(|max| v <= max)
            }),
            Self::Text { max_length, .. } => value.as_str().is_some_and(|v| {
                v.chars().count() <= *max_length && !v.chars().any(char::is_control)
            }),
            Self::Choice { options, .. } => value
                .as_str()
                .is_some_and(|v| options.iter().any(|option| option.value == v)),
        }
    }
}

fn safe_integer(value: i64) -> bool {
    (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value)
}

fn valid_key(key: &str) -> bool {
    (1..=64).contains(&key.len())
        && key.as_bytes()[0].is_ascii_lowercase()
        && key
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        && !matches!(key, "constructor" | "prototype")
}

fn text(value: &str, max_chars: usize, multiline: bool) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= max_chars
        && value
            .chars()
            .all(|c| !c.is_control() || (multiline && matches!(c, '\n' | '\t')))
}

fn validate_components<'a>(
    components: &'a [Component],
    keys: &mut BTreeSet<&'a str>,
    level: usize,
    remaining: &mut usize,
) -> Result<(), Error> {
    if components.is_empty() || level > MAX_COMPONENT_LEVELS {
        return Err(Error::InvalidSchema);
    }
    *remaining = remaining
        .checked_sub(components.len())
        .ok_or(Error::InvalidSchema)?;
    for component in components {
        match component {
            Component::Group { title, children } => {
                if title.as_deref().is_some_and(|v| !text(v, 128, false)) {
                    return Err(Error::InvalidSchema);
                }
                validate_components(children, keys, level + 1, remaining)?;
            }
            Component::Text { text: value } if text(value, 1024, true) => (),
            Component::Field { key } if keys.remove(key.as_str()) => (),
            _ => return Err(Error::InvalidSchema),
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub revision: u64,
    pub values: Values,
}

impl Snapshot {
    /// Decode all settings into the plugin's settings type using its field keys.
    pub fn decode<T: DeserializeOwned>(&self) -> Result<T, Error> {
        let object = Value::Object(self.values.clone().into_iter().collect());
        serde_json::from_value(object).map_err(|_| Error::InvalidValue)
    }

    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Result<T, Error> {
        let value = self.values.get(key).ok_or(Error::InvalidValue)?;
        T::deserialize(value).map_err(|_| Error::InvalidValue)
    }
}

/// Read-only access to one registration. A runtime can read a fresh snapshot
/// when it starts an operation and retain that snapshot for its lifetime.
#[derive(Clone)]
pub struct Reader {
    read: Arc<dyn Fn() -> Result<Snapshot, Error> + Send + Sync>,
}

impl Reader {
    /// Used by the host to associate a reader with one registered plugin.
    pub fn new(read: impl Fn() -> Result<Snapshot, Error> + Send + Sync + 'static) -> Self {
        Self {
            read: Arc::new(read),
        }
    }

    pub fn snapshot(&self) -> Result<Snapshot, Error> {
        (self.read)()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_form_validates_types_bounds_keys_and_binding_order() {
        let level = Field::integer("level", "Level", 30, 0..=100).with_description("Volume");
        let enabled = Field::new("enabled", "Enabled", FieldKind::Boolean { default: true });
        let schema = Schema::from_fields("Audio", [level.clone(), enabled]).unwrap();
        assert_eq!(
            schema.components,
            [
                Component::Field {
                    key: "level".into()
                },
                Component::Field {
                    key: "enabled".into()
                },
            ]
        );
        assert_eq!(
            schema.effective_values(&Values::new()).unwrap()["level"],
            30
        );
        assert_eq!(
            Schema::from_fields("Audio", [level.clone(), level]),
            Err(Error::InvalidSchema)
        );
        let invalid = Field::integer("level", "Level", 101, 0..=100);
        assert_eq!(
            Schema::from_fields("Audio", [invalid]),
            Err(Error::InvalidSchema)
        );
    }
}
