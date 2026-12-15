//! Supported CLI versions (docs/provider-engine.md §14): from the oldest version Orkivo has been
//! checked with. Newer versions are allowed; features they reject are hidden per chat.
use crate::provider::ProviderKind;
use crate::{Error, Result};

pub type Version = (u32, u32, u32);

pub fn floor(kind: ProviderKind) -> Version {
    match kind {
        ProviderKind::ClaudeCode => (2, 1, 332),
        ProviderKind::Codex => (0, 174, 0),
    }
}

/// The version in what a CLI reports, as `x.y.z`: `codex-cli 0.177.4`, Codex's `initialize`
/// user agent `orkivo/0.177.4 (Mac OS 26.3.0; arm64)`, or Claude's `2.1.332`. Only the first
/// dotted number counts: when it is not `x.y.z`, the version is unreadable, never one found
/// further on (the OS version in a user agent).
pub fn parse(text: &str) -> Option<Version> {
    let word = text
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|w| w.trim_matches('.'))
        .find(|w| w.contains('.'))?;
    let mut parts = word.split('.').map(|p| p.parse().ok());
    let v = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(v)
}

/// Refuses a CLI older than the floor. A version that cannot be read is allowed, as detection
/// treats it (ADR 0003).
pub fn check(kind: ProviderKind, reported: &str) -> Result<()> {
    match parse(reported) {
        Some(v) if v < floor(kind) => {
            let (a, b, c) = v;
            let (x, y, z) = floor(kind);
            Err(Error::Unsupported(format!(
                "{} {a}.{b}.{c} is older than {x}.{y}.{z}, the oldest version Orkivo supports. Update it, then try again.",
                kind.label()
            )))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_first_version_in_what_each_cli_reports() {
        assert_eq!(parse("codex-cli 0.177.4"), Some((0, 177, 4)));
        assert_eq!(
            parse("orkivo/0.177.4 (Mac OS 26.3.0; arm64)"),
            Some((0, 177, 4))
        );
        assert_eq!(parse("2.1.332 (Claude Code)"), Some((2, 1, 332)));
        assert_eq!(parse("0.180.0-alpha.1"), Some((0, 180, 0)));
        assert_eq!(parse("no version"), None);
        assert_eq!(parse("v2.1"), None);
        // A short CLI version is unreadable, not the OS version after it; four parts are no CLI's.
        assert_eq!(parse("orkivo/0.173 (Mac OS 26.3.0; arm64)"), None);
        assert_eq!(parse("10.0.22631.1"), None);
    }

    #[test]
    fn refuses_only_versions_below_the_floor() {
        assert!(check(ProviderKind::Codex, "codex-cli 0.174.0").is_ok());
        assert!(check(ProviderKind::Codex, "codex-cli 0.200.1").is_ok());
        assert!(check(ProviderKind::ClaudeCode, "unknown").is_ok());
        let err = check(ProviderKind::Codex, "codex-cli 0.173.9").unwrap_err();
        assert_eq!(err.code(), "UNSUPPORTED");
        assert!(err.to_string().contains("0.173.9 is older than 0.174.0"));
        assert!(check(ProviderKind::ClaudeCode, "2.1.331").is_err());
    }
}
