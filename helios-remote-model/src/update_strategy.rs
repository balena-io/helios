//! Validation of the update strategy service labels

use super::Service;

const LABEL_UPDATE_STRATEGY: &str = "io.balena.update.strategy";
const LABEL_HANDOVER_TIMEOUT: &str = "io.balena.update.handover-timeout";

const UPDATE_STRATEGIES: [&str; 4] = [
    "download-then-kill",
    "kill-then-download",
    "delete-then-download",
    "hand-over",
];

/// The value of a service label. Top level service labels take priority over
/// the composition labels.
fn label<'a>(svc: &'a Service, name: &str) -> Option<&'a String> {
    svc.labels
        .get(name)
        .or_else(|| svc.composition.labels.get(name))
}

/// Reject an unknown update strategy or an invalid handover timeout, rather than
/// silently falling back to the default
pub(crate) fn validate_update_strategy(svc_name: &str, svc: &Service) -> Result<(), String> {
    if let Some(strategy) = label(svc, LABEL_UPDATE_STRATEGY)
        && !UPDATE_STRATEGIES.contains(&strategy.as_str())
    {
        return Err(format!(
            "service '{svc_name}' has unknown update strategy '{strategy}', expected one of {}",
            UPDATE_STRATEGIES.join(", ")
        ));
    }
    if let Some(timeout) = label(svc, LABEL_HANDOVER_TIMEOUT)
        && !timeout.parse::<u64>().is_ok_and(|ms| ms > 0)
    {
        return Err(format!(
            "service '{svc_name}' has invalid handover timeout '{timeout}', expected a positive number of milliseconds"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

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

    #[test]
    fn accepts_known_strategies() {
        for strategy in super::UPDATE_STRATEGIES {
            let labels = json!({"io.balena.update.strategy": strategy});
            release_with(labels.clone(), json!({})).unwrap();
            release_with(json!({}), labels).unwrap();
        }
        release_with(json!({}), json!({})).unwrap();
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
    fn accepts_a_handover_timeout_in_milliseconds() {
        let labels = json!({
            "io.balena.update.strategy": "hand-over",
            "io.balena.update.handover-timeout": "1500",
        });
        release_with(labels.clone(), json!({})).unwrap();
        release_with(json!({}), labels).unwrap();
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
        release_with(
            json!({"io.balena.update.strategy": "kill-then-download"}),
            json!({"io.balena.update.strategy": "bogus"}),
        )
        .unwrap();
        release_with(
            json!({"io.balena.update.strategy": "bogus"}),
            json!({"io.balena.update.strategy": "kill-then-download"}),
        )
        .unwrap_err();
    }
}
