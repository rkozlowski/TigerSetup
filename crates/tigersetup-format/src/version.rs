//! The version of a package: three or four numeric parts and an optional
//! pre-release suffix (`TigerSetup-Design.md` §9.5).
//!
//! The text is the product's: it is what the installer's name, Add/Remove
//! Programs, WinGet, `%VERSION%` and the recorded state carry, exactly as it
//! was declared. [`ProductVersion`] is what the text means — how two versions
//! compare, and the four numbers a Windows version resource holds.
//!
//! The version of a *dependency* is somebody else's text under somebody
//! else's scheme, and is judged by `identity::version_satisfies` instead.

use std::cmp::Ordering;

use crate::FormatError;

/// The longest version text: what WinGet accepts as a `PackageVersion`.
pub const MAX_LENGTH: usize = 128;

/// One dot-separated identifier of a pre-release suffix, under the SemVer
/// 2.0.0 precedence rules: numbers compare as numbers and sort below text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Identifier {
    Numeric(u64),
    Text(String),
}

/// A parsed package version. Equality and order are those of the version,
/// not of its text: `1.2.3` and `1.2.3.0` are the same version.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProductVersion {
    numbers: [u32; 4],
    /// Empty for a release.
    pre_release: Vec<Identifier>,
}

impl ProductVersion {
    /// Parses `major.minor.patch[.revision][-pre.release]`.
    pub fn parse(text: &str) -> Result<ProductVersion, FormatError> {
        let invalid = |why: &str| {
            FormatError::new(
                "package_version_invalid",
                format!(
                    "version {text:?} {why}; a version is major.minor.patch or \
                     major.minor.patch.revision, optionally followed by a pre-release \
                     suffix such as -beta.1"
                ),
            )
        };
        if text.len() > MAX_LENGTH {
            return Err(invalid("is too long"));
        }
        let (core, suffix) = match text.split_once('-') {
            Some((core, suffix)) => (core, Some(suffix)),
            None => (text, None),
        };

        let parts: Vec<&str> = core.split('.').collect();
        if !(3..=4).contains(&parts.len()) {
            return Err(invalid("does not have three or four numeric parts"));
        }
        let mut numbers = [0u32; 4];
        for (number, part) in numbers.iter_mut().zip(&parts) {
            if !is_number(part) || part.len() > 9 {
                return Err(invalid(
                    "has a part that is not a decimal number without leading zeros",
                ));
            }
            *number = part.parse().expect("at most nine digits");
        }

        let mut pre_release = Vec::new();
        for identifier in suffix.into_iter().flat_map(|suffix| suffix.split('.')) {
            if identifier.is_empty()
                || !identifier
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(invalid("has a malformed pre-release suffix"));
            }
            pre_release.push(if !identifier.bytes().all(|b| b.is_ascii_digit()) {
                Identifier::Text(identifier.to_string())
            } else if is_number(identifier) && identifier.len() <= 18 {
                Identifier::Numeric(identifier.parse().expect("at most eighteen digits"))
            } else {
                return Err(invalid(
                    "has a pre-release number that is too long or has leading zeros",
                ));
            });
        }
        Ok(ProductVersion {
            numbers,
            pre_release,
        })
    }

    pub fn is_pre_release(&self) -> bool {
        !self.pre_release.is_empty()
    }

    /// The four numbers of a Windows version resource, a missing fourth part
    /// zero. A part above the resource's 16-bit field is written as its
    /// maximum: a visible loss where wrapping would be a silent one.
    pub fn windows_parts(&self) -> [u16; 4] {
        self.numbers
            .map(|number| u16::try_from(number).unwrap_or(u16::MAX))
    }
}

/// A decimal number without leading zeros.
fn is_number(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'))
}

impl Ord for ProductVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        self.numbers.cmp(&other.numbers).then_with(|| {
            match (self.is_pre_release(), other.is_pre_release()) {
                // A pre-release comes before the release it leads to.
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                _ => self.pre_release.cmp(&other.pre_release),
            }
        })
    }
}

impl PartialOrd for ProductVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Whether two version texts name the same version. A text that is not a
/// package version equals only itself.
pub fn same_version(a: &str, b: &str) -> bool {
    a == b
        || matches!(
            (ProductVersion::parse(a), ProductVersion::parse(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(text: &str) -> ProductVersion {
        ProductVersion::parse(text).unwrap()
    }

    #[test]
    fn three_and_four_parts_with_an_optional_suffix_are_versions() {
        for good in [
            "0.0.0",
            "1.2.3",
            "1.2.3.0",
            "1.2.3.4",
            "1.2.3-beta",
            "1.2.3-beta.1",
            "1.2.3.4-rc.10",
            "1.2.3-0.x-y.7",
            "1.2.3--",
            "2026.12.999999999",
        ] {
            assert!(ProductVersion::parse(good).is_ok(), "{good}");
        }
        let long = format!("1.2.3-{}", "a".repeat(MAX_LENGTH));
        for bad in [
            "",
            "1",
            "1.0",
            "1.2.3.4.5",
            "01.0.0",
            "1.2.03",
            "1.2.3.",
            "1..3",
            "v1.2.3",
            "1.2.x",
            "1.2.-3",
            "1.2.3-",
            "1.2.3-beta..1",
            "1.2.3-beta.01",
            "1.2.3-beta_1",
            "1.2.3-bêta",
            "1.2.3+abc",
            "1.2.3-beta+abc",
            " 1.2.3",
            "1.2.3 ",
            "1.2.1234567890",
            "1.2.3-1234567890123456789",
            "1.2.3-a/b",
            &long,
        ] {
            assert_eq!(
                ProductVersion::parse(bad).unwrap_err().code,
                "package_version_invalid",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn versions_order_by_number_and_then_by_pre_release_precedence() {
        let ascending = [
            "1.2.2",
            "1.2.3-0",
            "1.2.3-2",
            "1.2.3-10",
            "1.2.3-alpha",
            "1.2.3-alpha.1",
            "1.2.3-alpha.beta",
            "1.2.3-beta",
            "1.2.3-beta.2",
            "1.2.3-beta.11",
            "1.2.3-rc.1",
            "1.2.3",
            "1.2.3.1-rc.1",
            "1.2.3.1",
            "1.2.3.10",
            "1.2.4-alpha",
            "1.10.0",
        ];
        for (i, a) in ascending.iter().enumerate() {
            for (j, b) in ascending.iter().enumerate() {
                assert_eq!(version(a).cmp(&version(b)), i.cmp(&j), "{a} against {b}");
            }
        }
    }

    #[test]
    fn a_missing_fourth_part_is_zero() {
        for (a, b) in [("1.2.3", "1.2.3.0"), ("1.2.3-rc.1", "1.2.3.0-rc.1")] {
            assert_eq!(version(a), version(b));
            assert_eq!(version(a).cmp(&version(b)), Ordering::Equal);
            assert!(same_version(a, b));
        }
        assert!(!same_version("1.2.3", "1.2.3.1"));
        assert!(!same_version("1.2.3", "1.2.3-rc.1"));
        // Text that is no package version is compared as text.
        assert!(same_version("2.0", "2.0"));
        assert!(!same_version("2.0", "2.0.0"));
    }

    #[test]
    fn the_windows_parts_are_the_numbers_alone() {
        for (text, parts) in [
            ("0.5.0", [0, 5, 0, 0]),
            ("1.2.3.4", [1, 2, 3, 4]),
            ("1.2.3-beta.7", [1, 2, 3, 0]),
            ("1.2.3.4-5", [1, 2, 3, 4]),
            ("70000.1.65535", [u16::MAX, 1, u16::MAX, 0]),
        ] {
            assert_eq!(version(text).windows_parts(), parts, "{text}");
        }
    }
}
