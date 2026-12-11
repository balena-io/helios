use serde::{Deserialize, Serialize};
use std::{borrow::Borrow, fmt, ops::Deref, str::FromStr};

/// A service name, restricted to `^[a-zA-Z0-9][a-zA-Z0-9_.-]*$`.
///
/// This is the Compose spec service key pattern, narrowed to the characters the
/// container engine allows in a container name, as the name prefixes the
/// container name (`<service>_<release>`). A valid name is always safe to use
/// as a single path component: it cannot be empty, `.`, `..` or contain a
/// separator.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct ServiceName(String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidServiceName(String);

impl fmt::Display for InvalidServiceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid service name '{}': must match ^[a-zA-Z0-9][a-zA-Z0-9_.-]*$",
            self.0
        )
    }
}

impl std::error::Error for InvalidServiceName {}

impl FromStr for ServiceName {
    type Err = InvalidServiceName;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut bytes = s.bytes();
        let valid = bytes.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && bytes.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'));
        if valid {
            Ok(Self(s.to_owned()))
        } else {
            Err(InvalidServiceName(s.to_owned()))
        }
    }
}

impl<'de> Deserialize<'de> for ServiceName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl Deref for ServiceName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

// Hash and Eq of the inner String match those of str, so map lookups by &str work.
impl Borrow<str> for ServiceName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ServiceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<ServiceName> for String {
    fn from(name: ServiceName) -> Self {
        name.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_compose_names() {
        for name in [
            "main",
            "my-service",
            "my_service",
            "svc.1",
            "A-b_9.c",
            "x",
            "0day",
        ] {
            assert!(
                name.parse::<ServiceName>().is_ok(),
                "{name} should be accepted"
            );
        }
    }

    #[test]
    fn rejects_names_outside_compose_pattern_and_path_components() {
        for name in [
            "",
            ".",
            "..",
            "../x",
            "a/b",
            "/abs",
            "a b",
            "a:b",
            "a\\b",
            "svc\u{e9}",
            "a\0b",
            "a\n",
            "-x",
            "_x",
            ".x",
        ] {
            assert!(
                name.parse::<ServiceName>().is_err(),
                "{name:?} should be rejected"
            );
        }
    }

    #[test]
    fn deserialize_validates() {
        assert!(serde_json::from_str::<ServiceName>("\"web\"").is_ok());
        assert!(serde_json::from_str::<ServiceName>("\"../web\"").is_err());
    }
}
