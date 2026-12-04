use std::time::Duration;

use super::ServiceConfig;

const LABEL_UPDATE_STRATEGY: &str = "io.balena.update.strategy";
const LABEL_HANDOVER_TIMEOUT: &str = "io.balena.update.handover-timeout";

/// The file a new service creates in `/tmp/balena` to signal the handover is
/// complete
pub const HANDOVER_SIGNAL_FILE: &str = "handover-complete";

/// Used when the handover timeout label is missing, as in the legacy supervisor
const DEFAULT_HANDOVER_TIMEOUT: Duration = Duration::from_secs(60);

/// How a service is replaced by its counterpart in a new release.
///
/// When a service is replaced, the strategy of the target service applies: the
/// strategies only change when helios pulls, stops and deletes, which the
/// running service takes no part in. A service with no target follows its own
/// strategy, which only decides whether its image is deleted.
///
/// `hand-over` is the exception, as the running service has to signal the
/// handover is complete: it applies only when both services have it, and
/// otherwise the replacement falls back to download-then-kill.
///
/// See <https://docs.balena.io/learn/deploy/release-strategy/update-strategies>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateStrategy {
    /// Pull the new image, then stop the old service
    #[default]
    DownloadThenKill,
    /// Stop the old service before pulling the new image
    KillThenDownload,
    /// As `KillThenDownload`, also deleting the old image before the pull
    DeleteThenDownload,
    /// Start the new service alongside the old one, and stop the old one once
    /// the new one signals the handover is complete or the timeout passes
    HandOver { timeout: Duration },
}

impl UpdateStrategy {
    /// True for the strategies that stop the old service before pulling
    pub fn kills_before_download(self) -> bool {
        matches!(self, Self::KillThenDownload | Self::DeleteThenDownload)
    }

    pub fn is_hand_over(self) -> bool {
        matches!(self, Self::HandOver { .. })
    }
}

impl ServiceConfig {
    /// The update strategy set by the service labels. Target values are
    /// validated by helios-remote-model; unknown values on existing containers
    /// fall back to the default, and an invalid handover timeout to its default.
    pub fn update_strategy(&self) -> UpdateStrategy {
        match self.labels.get(LABEL_UPDATE_STRATEGY).map(String::as_str) {
            Some("kill-then-download") => UpdateStrategy::KillThenDownload,
            Some("delete-then-download") => UpdateStrategy::DeleteThenDownload,
            Some("hand-over") => UpdateStrategy::HandOver {
                timeout: self
                    .labels
                    .get(LABEL_HANDOVER_TIMEOUT)
                    .and_then(|ms| ms.parse::<u64>().ok())
                    .filter(|ms| *ms > 0)
                    .map(Duration::from_millis)
                    .unwrap_or(DEFAULT_HANDOVER_TIMEOUT),
            },
            _ => UpdateStrategy::DownloadThenKill,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oci::ContainerConfig;

    fn config_with(labels: &[(&str, &str)]) -> ServiceConfig {
        ServiceConfig(ContainerConfig {
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        })
    }

    #[test]
    fn reads_the_strategy_from_the_labels() {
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
            let config = config_with(&[(LABEL_UPDATE_STRATEGY, value)]);
            assert_eq!(config.update_strategy(), expected, "label value {value}");
        }
    }

    #[test]
    fn falls_back_to_download_then_kill() {
        assert_eq!(
            config_with(&[]).update_strategy(),
            UpdateStrategy::DownloadThenKill
        );
        assert_eq!(
            config_with(&[(LABEL_UPDATE_STRATEGY, "invalid")]).update_strategy(),
            UpdateStrategy::DownloadThenKill
        );
    }

    #[test]
    fn reads_the_handover_timeout_in_milliseconds() {
        let config = config_with(&[
            (LABEL_UPDATE_STRATEGY, "hand-over"),
            (LABEL_HANDOVER_TIMEOUT, "1500"),
        ]);
        assert_eq!(
            config.update_strategy(),
            UpdateStrategy::HandOver {
                timeout: Duration::from_millis(1500)
            }
        );
    }

    #[test]
    fn uses_the_default_handover_timeout_for_invalid_values() {
        for value in ["0", "-1", "soon"] {
            let config = config_with(&[
                (LABEL_UPDATE_STRATEGY, "hand-over"),
                (LABEL_HANDOVER_TIMEOUT, value),
            ]);
            assert_eq!(
                config.update_strategy(),
                UpdateStrategy::HandOver {
                    timeout: DEFAULT_HANDOVER_TIMEOUT
                },
                "label value {value}"
            );
        }
    }
}
