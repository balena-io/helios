//! The update strategy service labels

use std::time::Duration;

use super::Service;

pub const LABEL_UPDATE_STRATEGY: &str = "io.balena.update.strategy";
pub const LABEL_HANDOVER_TIMEOUT: &str = "io.balena.update.handover-timeout";

const UPDATE_STRATEGIES: [&str; 4] = [
    "download-then-kill",
    "kill-then-download",
    "delete-then-download",
    "hand-over",
];

/// Used when the handover timeout label is missing, as in the legacy supervisor
const DEFAULT_HANDOVER_TIMEOUT: Duration = Duration::from_secs(60);

/// How a service is replaced by its counterpart in a new release, set by the
/// `io.balena.update.strategy` label
///
/// See <https://docs.balena.io/learn/deploy/release-strategy/update-strategies>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateStrategy {
    #[default]
    DownloadThenKill,
    KillThenDownload,
    DeleteThenDownload,
    /// `timeout` is set by `io.balena.update.handover-timeout`, in ms
    HandOver {
        timeout: Duration,
    },
}

impl UpdateStrategy {
    /// Parse the strategy and handover timeout label values, rejecting an
    /// unknown strategy or an invalid timeout. Missing labels give the defaults.
    pub fn parse(strategy: Option<&str>, timeout: Option<&str>) -> Result<Self, String> {
        let timeout = match timeout {
            Some(ms) => match ms.parse::<u64>() {
                Ok(ms) if ms > 0 => Duration::from_millis(ms),
                _ => {
                    return Err(format!(
                        "invalid handover timeout '{ms}', expected a positive number of milliseconds"
                    ));
                }
            },
            None => DEFAULT_HANDOVER_TIMEOUT,
        };
        match strategy {
            None | Some("download-then-kill") => Ok(Self::DownloadThenKill),
            Some("kill-then-download") => Ok(Self::KillThenDownload),
            Some("delete-then-download") => Ok(Self::DeleteThenDownload),
            Some("hand-over") => Ok(Self::HandOver { timeout }),
            Some(other) => Err(format!(
                "unknown update strategy '{other}', expected one of {}",
                UPDATE_STRATEGIES.join(", ")
            )),
        }
    }
}

/// The value of a service label. Top level service labels take priority over
/// the composition labels.
fn label<'a>(svc: &'a Service, name: &str) -> Option<&'a str> {
    svc.labels
        .get(name)
        .or_else(|| svc.composition.labels.get(name))
        .map(String::as_str)
}

/// Set the update strategy of the service from its labels, rejecting an unknown
/// strategy or an invalid handover timeout rather than falling back to the
/// default
pub(crate) fn parse_update_strategy(svc_name: &str, svc: &mut Service) -> Result<(), String> {
    svc.update_strategy = UpdateStrategy::parse(
        label(svc, LABEL_UPDATE_STRATEGY),
        label(svc, LABEL_HANDOVER_TIMEOUT),
    )
    .map_err(|e| format!("service '{svc_name}' has {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::Release;

    fn release_with(
        labels: Value,
        composition_labels: Value,
    ) -> Result<Release, serde_json::Error> {
        serde_json::from_value(json!({
            "services": {
                "main": {
                    "id": 1,
                    "image": "alpine:latest",
                    "labels": labels,
                    "composition": {"labels": composition_labels}
                }
            }
        }))
    }

    fn strategy_of(release: Release) -> UpdateStrategy {
        release.services["main"].update_strategy
    }

    #[test]
    fn parses_known_strategies() {
        for (value, expected) in [
            ("download-then-kill", UpdateStrategy::DownloadThenKill),
            ("kill-then-download", UpdateStrategy::KillThenDownload),
            ("delete-then-download", UpdateStrategy::DeleteThenDownload),
            (
                "hand-over",
                UpdateStrategy::HandOver {
                    timeout: DEFAULT_HANDOVER_TIMEOUT,
                },
            ),
        ] {
            let labels = json!({"io.balena.update.strategy": value});
            let release = release_with(labels.clone(), json!({})).unwrap();
            assert_eq!(strategy_of(release), expected, "label value {value}");
            let release = release_with(json!({}), labels).unwrap();
            assert_eq!(strategy_of(release), expected, "label value {value}");
        }
    }

    #[test]
    fn defaults_to_download_then_kill() {
        let release = release_with(json!({}), json!({})).unwrap();
        assert_eq!(strategy_of(release), UpdateStrategy::DownloadThenKill);
    }

    #[test]
    fn rejects_an_unknown_strategy() {
        let labels = json!({"io.balena.update.strategy": "invalid"});
        for (labels, composition_labels) in [(labels.clone(), json!({})), (json!({}), labels)] {
            let err = release_with(labels, composition_labels).unwrap_err();
            assert!(
                err.to_string()
                    .contains("service 'main' has unknown update strategy 'invalid'"),
                "{err}"
            );
        }
    }

    #[test]
    fn parses_the_handover_timeout_in_milliseconds() {
        let labels = json!({
            "io.balena.update.strategy": "hand-over",
            "io.balena.update.handover-timeout": "1500",
        });
        let expected = UpdateStrategy::HandOver {
            timeout: Duration::from_millis(1500),
        };
        let release = release_with(labels.clone(), json!({})).unwrap();
        assert_eq!(strategy_of(release), expected);
        let release = release_with(json!({}), labels).unwrap();
        assert_eq!(strategy_of(release), expected);
    }

    #[test]
    fn rejects_an_invalid_handover_timeout() {
        for value in ["0", "-1", "1.5", "invalid"] {
            let labels = json!({
                "io.balena.update.strategy": "hand-over",
                "io.balena.update.handover-timeout": value,
            });
            let err = release_with(labels, json!({})).unwrap_err();
            assert!(
                err.to_string().contains(&format!(
                    "service 'main' has invalid handover timeout '{value}'"
                )),
                "{err}"
            );
        }
    }

    #[test]
    fn top_level_label_takes_priority() {
        let release = release_with(
            json!({"io.balena.update.strategy": "kill-then-download"}),
            json!({"io.balena.update.strategy": "bogus"}),
        )
        .unwrap();
        assert_eq!(strategy_of(release), UpdateStrategy::KillThenDownload);
        release_with(
            json!({"io.balena.update.strategy": "bogus"}),
            json!({"io.balena.update.strategy": "kill-then-download"}),
        )
        .unwrap_err();
    }
}
