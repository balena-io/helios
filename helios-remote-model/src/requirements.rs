//! Requirements implied by the service composition
//!
//! Some compose properties can only be honored if the device provides a matching
//! capability. These are added as requirements to the service contract, so the release
//! can be checked against the device before it is applied.

use contrato::{Contract, Matcher, Requirement};
use helios_util::contract::{CONTAINER_RUNTIME, slugify};
use serde_json::json;

use crate::service::{Service, ServiceComposition, ServiceContract};

/// Contract type given to a service that declares no contract
const SERVICE_CONTRACT: &str = "sw.container";

/// The requirements implied by the composition
fn composition_requirements(composition: &ServiceComposition) -> Vec<Requirement> {
    let mut requirements = Vec::new();
    if let Some(runtime) = &composition.runtime {
        requirements.push(Requirement::Match(
            Matcher::new(CONTAINER_RUNTIME).with_slug(slugify(runtime)),
        ));
    }
    requirements
}

/// Add the requirements implied by the composition to the service contract
///
/// A service that needs a requirement and declares no contract gets one.
pub(crate) fn add_composition_requirements(svc: &mut Service) {
    let requirements = composition_requirements(&svc.composition);
    if requirements.is_empty() {
        return;
    }

    let svc_contract = svc.contract.get_or_insert_with(|| ServiceContract {
        optional: false,
        contract: Contract::try_from(json!({ "type": SERVICE_CONTRACT }))
            .expect("service contract type should be valid"),
    });
    for requirement in requirements {
        svc_contract.contract.add_requirement(requirement);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::Release;

    use super::*;

    fn release_with(service: Value) -> Result<Release, serde_json::Error> {
        let mut svc = json!({ "id": 1, "image": "alpine:latest" });
        svc.as_object_mut()
            .unwrap()
            .extend(service.as_object().unwrap().clone());
        serde_json::from_value(json!({ "services": { "my-service": svc } }))
    }

    fn contract(release: &Release) -> Option<&ServiceContract> {
        release.services["my-service"].contract.as_ref()
    }

    fn runtime_requirements(contract: &Contract) -> Vec<&Matcher> {
        contract
            .requirement_matchers_for_type(CONTAINER_RUNTIME)
            .collect()
    }

    #[test]
    fn leaves_the_contract_alone_without_a_runtime() {
        let release = release_with(json!({})).unwrap();
        assert!(contract(&release).is_none());

        let release = release_with(json!({
            "contract": { "type": "sw.container", "slug": "my-service" }
        }))
        .unwrap();
        let contract = &contract(&release).unwrap().contract;
        assert_eq!(contract.requirement_types().count(), 0);
    }

    #[test]
    fn creates_a_contract_requiring_the_runtime() {
        let release = release_with(json!({ "composition": { "runtime": "nvidia" } })).unwrap();

        let svc_contract = contract(&release).expect("contract is created");
        assert!(!svc_contract.optional);
        assert_eq!(svc_contract.contract.get_type(), "sw.container");
        assert_eq!(
            runtime_requirements(&svc_contract.contract),
            [&Matcher::new(CONTAINER_RUNTIME).with_slug("nvidia")]
        );
        // the runtime is still needed to create the container
        assert_eq!(
            release.services["my-service"]
                .composition
                .runtime
                .as_deref(),
            Some("nvidia")
        );
    }

    #[test]
    fn adds_the_runtime_to_the_declared_requirements() {
        let release = release_with(json!({
            "composition": { "runtime": "nvidia" },
            "contract": {
                "type": "sw.container",
                "slug": "my-service",
                "version": "1.2.3",
                "requires": [{ "type": "sw.os", "slug": "balena-os", "version": ">=6" }]
            }
        }))
        .unwrap();

        let contract = &contract(&release).unwrap().contract;
        assert_eq!(contract.get_slug(), Some("my-service"));
        assert_eq!(contract.get_version().as_deref(), Some("1.2.3"));
        assert_eq!(contract.requirement_matchers_for_type("sw.os").count(), 1);
        assert_eq!(
            runtime_requirements(contract),
            [&Matcher::new(CONTAINER_RUNTIME).with_slug("nvidia")]
        );
    }

    #[test]
    fn the_runtime_requirement_follows_the_optional_label() {
        let release = release_with(json!({
            "labels": { "io.balena.features.optional": "1" },
            "composition": { "runtime": "nvidia" }
        }))
        .unwrap();

        assert!(contract(&release).unwrap().optional);
    }

    #[test]
    fn a_device_providing_the_runtime_satisfies_the_contract() {
        let release = release_with(json!({ "composition": { "runtime": "nvidia" } })).unwrap();
        let contract = &contract(&release).unwrap().contract;

        let mut universe = contrato::Universe::new();
        universe
            .add_child(
                Contract::try_from(json!({ "type": CONTAINER_RUNTIME, "slug": "runc" })).unwrap(),
            )
            .unwrap();
        assert!(!universe.satisfies_child_contract(contract, None));

        universe
            .add_child(
                Contract::try_from(json!({ "type": CONTAINER_RUNTIME, "slug": "nvidia" })).unwrap(),
            )
            .unwrap();
        assert!(universe.satisfies_child_contract(contract, None));
    }

    #[test]
    fn the_runtime_requirement_uses_the_slugified_name() {
        let release = release_with(json!({ "composition": { "runtime": "my_runtime" } })).unwrap();
        let contract = &contract(&release).unwrap().contract;
        assert_eq!(
            runtime_requirements(contract),
            [&Matcher::new(CONTAINER_RUNTIME).with_slug("my-runtime")]
        );

        let mut universe = contrato::Universe::new();
        universe
            .add_child(
                Contract::try_from(
                    json!({ "type": CONTAINER_RUNTIME, "slug": slugify("my_runtime") }),
                )
                .unwrap(),
            )
            .unwrap();
        assert!(universe.satisfies_child_contract(contract, None));
    }
}
