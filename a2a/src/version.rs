// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use std::fmt;

/// An A2A protocol version, as carried by the `A2A-Version` service
/// parameter (§3.6.1).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum A2AVersion {
    V1_0,
    V1_1,
}

impl A2AVersion {
    /// Every version this build knows, oldest first.
    pub const ALL: &'static [A2AVersion] = &[A2AVersion::V1_0, A2AVersion::V1_1];

    /// The `Major.Minor` form of this version.
    pub const fn as_str(self) -> &'static str {
        match self {
            A2AVersion::V1_0 => "1.0",
            A2AVersion::V1_1 => "1.1",
        }
    }

    /// Parses an `A2A-Version` value. Like a2acli, it ignores surrounding
    /// whitespace and anything after the minor, and reads a bare major as
    /// minor 0. A version this build does not know gives `None`.
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.trim().split('.');
        let major: u32 = parts.next()?.parse().ok()?;
        let minor: u32 = match parts.next() {
            Some(minor) => minor.parse().ok()?,
            None => 0,
        };
        match (major, minor) {
            (1, 0) => Some(A2AVersion::V1_0),
            (1, 1) => Some(A2AVersion::V1_1),
            _ => None,
        }
    }
}

impl fmt::Display for A2AVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_versions() {
        assert_eq!(A2AVersion::parse("1.0"), Some(A2AVersion::V1_0));
        assert_eq!(A2AVersion::parse(" 1.1 "), Some(A2AVersion::V1_1));
        assert_eq!(A2AVersion::parse("1"), Some(A2AVersion::V1_0));
        assert_eq!(A2AVersion::parse("1.0.1"), Some(A2AVersion::V1_0));
    }

    #[test]
    fn rejects_unknown_versions() {
        for value in ["", "0.3", "1.2", "2.0", "1.x", "v1.0", "1."] {
            assert_eq!(A2AVersion::parse(value), None, "{value:?}");
        }
    }

    #[test]
    fn round_trips_through_its_string_form() {
        for version in A2AVersion::ALL {
            assert_eq!(A2AVersion::parse(version.as_str()), Some(*version));
            assert_eq!(version.to_string(), version.as_str());
        }
    }
}
