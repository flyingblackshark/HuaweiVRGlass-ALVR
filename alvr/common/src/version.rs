use once_cell::sync::Lazy;
use semver::Version;
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
};

pub static ALVR_VERSION: Lazy<Version> =
    Lazy::new(|| Version::parse(env!("CARGO_PKG_VERSION")).unwrap());

// Consistent across architectures, might not be consistent across different compiler versions.
pub fn hash_string(string: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    string.hash(&mut hasher);
    hasher.finish()
}

pub fn is_nightly() -> bool {
    ALVR_VERSION.build.contains("nightly")
}

pub fn is_stable() -> bool {
    ALVR_VERSION.pre.is_empty() && !is_nightly()
}

// Semver compatible versions will produce the same protocol ID. Protocol IDs are not ordered
// As a convention, encode/decode the protocol ID bytes as little endian.
// Only makor and
pub fn protocol_id() -> String {
    if ALVR_VERSION.pre.is_empty() {
        ALVR_VERSION.major.to_string()
    } else {
        format!("{}-{}", ALVR_VERSION.major, ALVR_VERSION.pre)
    }
}

pub fn protocol_id_u64() -> u64 {
    hash_string(&protocol_id())
}

// deprecated
pub fn is_version_compatible(other_version: &Version) -> bool {
    let protocol_string = if other_version.pre.is_empty() {
        other_version.major.to_string()
    } else {
        format!("{}-{}", other_version.major, other_version.pre)
    };

    protocol_id_u64() == hash_string(&protocol_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_v20_minor_and_patch_versions_are_compatible() {
        assert_eq!(ALVR_VERSION.major, 20);
        assert!(ALVR_VERSION.pre.is_empty());

        for version in ["20.0.0", "20.14.0", "20.14.1", "20.99.5"] {
            let parsed = Version::parse(version).unwrap();
            assert!(
                is_version_compatible(&parsed),
                "expected {version} to be compatible with {}",
                *ALVR_VERSION
            );
        }
    }

    #[test]
    fn mismatched_major_versions_are_incompatible() {
        for version in ["19.14.1", "21.0.0", "22.1.0"] {
            let parsed = Version::parse(version).unwrap();
            assert!(
                !is_version_compatible(&parsed),
                "expected {version} to be incompatible with {}",
                *ALVR_VERSION
            );
        }
    }

    #[test]
    fn prerelease_tags_are_incompatible_with_stable_version() {
        for version in ["20.14.1-dev01", "20.14.1-rc1", "21.0.0-dev17"] {
            let parsed = Version::parse(version).unwrap();
            assert!(
                !is_version_compatible(&parsed),
                "expected {version} to be incompatible with {}",
                *ALVR_VERSION
            );
        }
    }
}
