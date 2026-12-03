//! Requirements implied by the service composition
//!
//! Some compose properties can only be honored if the device provides a matching
//! capability. These are added as requirements to the service contract, so the release
//! can be checked against the device before it is applied.

use contrato::{Contract, Matcher, Requirement, VersionReq};
use helios_util::contract::{BALENA_API_SLUG, CONTAINER_RUNTIME, DOCKER_API, REMOTE_API, slugify};
use serde_json::json;

use crate::features::has_feature;
use crate::service::{Service, ServiceContract};

/// Contract type given to a service that declares no contract
const SERVICE_CONTRACT: &str = "sw.container";

// Minimum Docker API versions for compose properties, from the API version history
// (https://docs.docker.com/reference/api/engine/version-history/). The Docker Engine release
// that first serves each API version is from the API version matrix
// (https://docs.docker.com/reference/api/engine/#api-version-matrix).

/// Minimum Docker API version for `annotations` (`HostConfig.Annotations`), served since
/// Docker Engine 24.0
const ANNOTATIONS_API: &str = "1.43";

/// Minimum Docker API version for `cgroup` (`HostConfig.CgroupnsMode`), served since
/// Docker Engine 20.10
const CGROUP_API: &str = "1.41";

/// Minimum Docker API version for `healthcheck.start_interval`
/// (`HealthConfig.StartInterval`), served since Docker Engine 25.0
const HEALTHCHECK_START_INTERVAL_API: &str = "1.44";

/// Minimum Docker API version for a per network `mac_address` (`EndpointSettings.MacAddress`),
/// served since Docker Engine 25.0
const NETWORK_MAC_ADDRESS_API: &str = "1.44";

/// Requirement on a minimum Docker API version
fn docker_api(min_version: &str) -> Requirement {
    let version = VersionReq::semver(format!(">={min_version}"))
        .expect("minimum API version should be a valid semver range");
    Requirement::Match(Matcher::new(DOCKER_API).with_version(version))
}

/// The requirements implied by the service composition and feature labels
fn service_requirements(svc: &Service) -> Vec<Requirement> {
    let composition = &svc.composition;
    let mut requirements = Vec::new();
    // the label is kept, as it is needed to give the service the API credentials
    if has_feature(svc, "io.balena.features.balena-api") {
        requirements.push(Requirement::Match(
            Matcher::new(REMOTE_API).with_slug(BALENA_API_SLUG),
        ));
    }
    if let Some(runtime) = &composition.runtime {
        requirements.push(Requirement::Match(
            Matcher::new(CONTAINER_RUNTIME).with_slug(slugify(runtime)),
        ));
    }
    if !composition.annotations.is_empty() {
        requirements.push(docker_api(ANNOTATIONS_API));
    }
    if composition.cgroup.is_some() {
        requirements.push(docker_api(CGROUP_API));
    }
    if composition
        .healthcheck
        .as_ref()
        .is_some_and(|hc| hc.start_interval.is_some())
    {
        requirements.push(docker_api(HEALTHCHECK_START_INTERVAL_API));
    }
    if composition
        .networks
        .values()
        .flatten()
        .any(|net| net.mac_address.is_some())
    {
        requirements.push(docker_api(NETWORK_MAC_ADDRESS_API));
    }
    requirements
}

/// Add the requirements implied by the service to its contract
///
/// A service that needs a requirement and declares no contract gets one.
pub(crate) fn add_composition_requirements(svc: &mut Service) {
    let requirements = service_requirements(svc);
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
    fn the_balena_api_feature_requires_the_remote_api() {
        for (labels, composition) in [
            (json!({"io.balena.features.balena-api": "1"}), json!({})),
            (
                json!({}),
                json!({"labels": {"io.balena.features.balena-api": "true"}}),
            ),
        ] {
            let release =
                release_with(json!({ "labels": labels, "composition": composition })).unwrap();
            let svc_contract = contract(&release).expect("contract is created");
            assert_eq!(
                svc_contract
                    .contract
                    .requirement_matchers_for_type(REMOTE_API)
                    .collect::<Vec<_>>(),
                [&Matcher::new(REMOTE_API).with_slug(BALENA_API_SLUG)]
            );
            // the label is needed to inject the credentials
            assert!(
                release.services["my-service"]
                    .labels
                    .contains_key("io.balena.features.balena-api")
                    || release.services["my-service"]
                        .composition
                        .labels
                        .contains_key("io.balena.features.balena-api")
            );
        }
    }

    #[test]
    fn a_disabled_balena_api_feature_adds_no_requirement() {
        let release =
            release_with(json!({ "labels": {"io.balena.features.balena-api": "0"} })).unwrap();
        assert!(contract(&release).is_none());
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

    fn api_requirements(release: &Release) -> Vec<&Matcher> {
        contract(release)
            .map(|c| {
                c.contract
                    .requirement_matchers_for_type(DOCKER_API)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn api(min_version: &str) -> Matcher {
        Matcher::new(DOCKER_API)
            .with_version(VersionReq::semver(format!(">={min_version}")).unwrap())
    }

    #[test]
    fn composition_properties_require_a_docker_api_version() {
        for (composition, version) in [
            (json!({ "annotations": { "com.example": "a" } }), "1.43"),
            (json!({ "cgroup": "host" }), "1.41"),
            (
                json!({ "healthcheck": { "test": ["CMD", "true"], "start_interval": "1s" } }),
                "1.44",
            ),
            (
                json!({ "networks": { "my-net": { "mac_address": "02:42:ac:11:65:43" } } }),
                "1.44",
            ),
            (json!({ "mac_address": "02:42:ac:11:65:43" }), "1.44"),
        ] {
            let release: Release = serde_json::from_value(json!({
                "services": {
                    "my-service": { "id": 1, "image": "alpine:latest", "composition": composition }
                },
                "networks": { "my-net": {} }
            }))
            .unwrap();
            assert_eq!(
                api_requirements(&release),
                [&api(version)],
                "requirements for {composition}"
            );
        }
    }

    #[test]
    fn unset_composition_properties_require_no_docker_api_version() {
        for composition in [
            json!({}),
            json!({ "annotations": {} }),
            json!({ "healthcheck": { "test": ["CMD", "true"], "interval": "1s" } }),
            json!({ "networks": { "my-net": { "aliases": ["a"] } } }),
        ] {
            let release: Release = serde_json::from_value(json!({
                "services": {
                    "my-service": { "id": 1, "image": "alpine:latest", "composition": composition }
                },
                "networks": { "my-net": {} }
            }))
            .unwrap();
            assert!(contract(&release).is_none(), "contract for {composition}");
        }
    }

    #[test]
    fn requires_every_docker_api_version_the_composition_needs() {
        let release = release_with(json!({
            "composition": {
                "cgroup": "host",
                "annotations": { "com.example": "a" },
                "mac_address": "02:42:ac:11:65:43",
                "healthcheck": { "test": ["CMD", "true"], "start_interval": "1s" }
            }
        }))
        .unwrap();
        // the two 1.44 requirements collapse into one
        assert_eq!(
            api_requirements(&release),
            [&api("1.43"), &api("1.41"), &api("1.44")]
        );
    }

    #[test]
    fn the_docker_api_requirement_is_checked_as_a_version() {
        let release = release_with(json!({
            "composition": { "annotations": { "com.example": "a" } }
        }))
        .unwrap();
        let contract = &contract(&release).unwrap().contract;
        let device = |api_version: &str| {
            let mut universe = contrato::Universe::new();
            universe
                .add_child(
                    Contract::try_from(
                        json!({ "type": DOCKER_API, "slug": "docker", "version": api_version }),
                    )
                    .unwrap(),
                )
                .unwrap();
            universe
        };
        assert!(device("1.43").satisfies_child_contract(contract, None));
        assert!(device("1.47").satisfies_child_contract(contract, None));
        assert!(!device("1.41").satisfies_child_contract(contract, None));
        // compared as versions, not as strings
        assert!(!device("1.9").satisfies_child_contract(contract, None));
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
