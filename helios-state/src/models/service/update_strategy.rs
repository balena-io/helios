use std::collections::HashMap;
use std::time::Duration;

use mahler::state::State;
use serde::{Deserialize, Serialize};

use crate::remote_model::{
    LABEL_HANDOVER_TIMEOUT, LABEL_UPDATE_STRATEGY, UpdateStrategy as RemoteUpdateStrategy,
};

/// The file a new service creates in `/tmp/balena` to signal the handover is
/// complete
pub const HANDOVER_SIGNAL_FILE: &str = "handover-complete";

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
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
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
    HandOver {
        #[serde(with = "millis")]
        timeout: Duration,
    },
}

impl State for UpdateStrategy {
    type Target = Self;
}

impl UpdateStrategy {
    /// True for the strategies that stop the old service before pulling
    pub fn kills_before_download(self) -> bool {
        matches!(self, Self::KillThenDownload | Self::DeleteThenDownload)
    }

    pub fn is_hand_over(self) -> bool {
        matches!(self, Self::HandOver { .. })
    }

    /// The strategy set by the labels of an existing container. Target labels
    /// are validated by helios-remote-model, so an invalid value can only come
    /// from a container helios did not create: an unknown strategy gives the
    /// default, and an invalid handover timeout the default timeout.
    pub fn from_labels(labels: &HashMap<String, String>) -> Self {
        let strategy = labels.get(LABEL_UPDATE_STRATEGY).map(String::as_str);
        let timeout = labels.get(LABEL_HANDOVER_TIMEOUT).map(String::as_str);
        RemoteUpdateStrategy::parse(strategy, timeout)
            .or_else(|_| RemoteUpdateStrategy::parse(strategy, None))
            .map(Self::from)
            .unwrap_or_default()
    }
}

impl From<RemoteUpdateStrategy> for UpdateStrategy {
    fn from(value: RemoteUpdateStrategy) -> Self {
        match value {
            RemoteUpdateStrategy::DownloadThenKill => Self::DownloadThenKill,
            RemoteUpdateStrategy::KillThenDownload => Self::KillThenDownload,
            RemoteUpdateStrategy::DeleteThenDownload => Self::DeleteThenDownload,
            RemoteUpdateStrategy::HandOver { timeout } => Self::HandOver { timeout },
        }
    }
}

mod millis {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(value.as_millis() as u64)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
        u64::deserialize(deserializer).map(Duration::from_millis)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn labels_with(labels: &[(&str, &str)]) -> HashMap<String, String> {
        labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn reads_the_strategy_from_container_labels() {
        let labels = labels_with(&[
            (LABEL_UPDATE_STRATEGY, "hand-over"),
            (LABEL_HANDOVER_TIMEOUT, "1500"),
        ]);
        assert_eq!(
            UpdateStrategy::from_labels(&labels),
            UpdateStrategy::HandOver {
                timeout: Duration::from_millis(1500)
            }
        );
    }

    #[test]
    fn an_unknown_container_strategy_gives_the_default() {
        for labels in [
            labels_with(&[]),
            labels_with(&[(LABEL_UPDATE_STRATEGY, "invalid")]),
        ] {
            assert_eq!(
                UpdateStrategy::from_labels(&labels),
                UpdateStrategy::DownloadThenKill,
                "labels {labels:?}"
            );
        }
    }

    #[test]
    fn an_invalid_container_timeout_gives_the_default_timeout() {
        for value in ["0", "-1", "soon"] {
            let labels = labels_with(&[
                (LABEL_UPDATE_STRATEGY, "hand-over"),
                (LABEL_HANDOVER_TIMEOUT, value),
            ]);
            assert_eq!(
                UpdateStrategy::from_labels(&labels),
                UpdateStrategy::HandOver {
                    timeout: Duration::from_secs(60)
                },
                "label value {value}"
            );
        }
    }

    #[test]
    fn serializes_the_handover_timeout_in_milliseconds() {
        let strategy = UpdateStrategy::HandOver {
            timeout: Duration::from_millis(1500),
        };
        let value = json!({"hand-over": {"timeout": 1500}});
        assert_eq!(serde_json::to_value(strategy).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<UpdateStrategy>(value).unwrap(),
            strategy
        );
        assert_eq!(
            serde_json::to_value(UpdateStrategy::KillThenDownload).unwrap(),
            json!("kill-then-download")
        );
    }
}
