//! The device contract, describing what the device provides to the services it runs

use std::sync::LazyLock;

use contrato::{Contract, Universe};
use mahler::state::{Map, State};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::warn;

use crate::common_types::{OperatingSystem, Uuid};
use crate::models::AppTarget;
use crate::oci;
use crate::remote_model::ServiceContract as RemoteServiceContract;
use crate::util::contract::{BALENA_API_SLUG, CONTAINER_RUNTIME, DOCKER_API, REMOTE_API, slugify};
use crate::util::types::DeviceArch;

/// A service contract, wrapped to make it usable on a state model
///
/// An optional service that does not satisfy the contract is removed from the target instead
/// of causing its release to be rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceContract {
    #[serde(default)]
    pub optional: bool,
    pub contract: Contract,
}

impl From<RemoteServiceContract> for ServiceContract {
    fn from(RemoteServiceContract { optional, contract }: RemoteServiceContract) -> Self {
        Self { optional, contract }
    }
}

impl State for ServiceContract {
    type Target = Self;
}

/// Reject the app releases with services the device contract does not satisfy, returning a reason
/// for every unmet requirement.
///
/// An invalid release is removed from the app and the `rejected_release` property is set, same as a
/// target that fails to parse. Removes the service contract from the target on read.
///
/// Optional services that do not meet the contract are removed from the release
/// with a warning, and do not cause a rejection, unless another service of the release depends
/// on them.
pub(crate) fn reject_unsatisfied_releases(
    apps: &mut Map<Uuid, AppTarget>,
    contract: &Universe,
) -> Vec<String> {
    let mut reasons = Vec::new();

    for (app_uuid, app) in apps.iter_mut() {
        let mut rejected = None;

        for (rel_uuid, rel) in app.releases.iter_mut() {
            let mut removed: Vec<(String, Vec<String>)> = Vec::new();
            for (svc_name, svc) in rel.services.iter_mut() {
                let Some(ServiceContract {
                    optional,
                    contract: svc_contract,
                }) = svc.contract.take()
                else {
                    continue;
                };
                let unmet = contract.get_not_satisfied_child_requirements(&svc_contract, None);
                if unmet.is_empty() {
                    continue;
                }
                let unmet = unmet.iter().map(|req| {
                    format!(
                        "unmet requirement for service {svc_name} of app {app_uuid}: {}",
                        serde_json::to_string(req).unwrap_or_default()
                    )
                });
                if optional {
                    removed.push((svc_name.clone(), unmet.collect()));
                } else {
                    reasons.extend(unmet);
                    rejected.get_or_insert_with(|| rel_uuid.clone());
                }
            }

            // a service that is removed too does not need what it depends on
            for (svc_name, unmet) in &removed {
                let dependants: Vec<_> = rel
                    .services
                    .iter()
                    .filter(|(name, svc)| {
                        svc.depends_on.contains_key(svc_name)
                            && !removed.iter().any(|(r, _)| r == *name)
                    })
                    .map(|(name, _)| name.as_str())
                    .collect();
                if dependants.is_empty() {
                    for reason in unmet {
                        warn!("removing optional service: {reason}");
                    }
                } else {
                    // NOTE: we considered rejecting the release only for `required: true` dependencies,
                    // but we would also need to remove the dependency when removing the service to
                    // allow for planning to succeed. However, dependencies are stored as labels on the
                    // container, which means a failing contract could end up with a container
                    // re-creation, which is not really something we want.
                    reasons.extend(unmet.iter().cloned());
                    reasons.push(format!(
                        "optional service {svc_name} of app {app_uuid} has unmet requirements but is required by: {}",
                        dependants.join(", ")
                    ));
                    rejected.get_or_insert_with(|| rel_uuid.clone());
                }
            }
            for (svc_name, _) in removed {
                rel.services.remove(&svc_name);
            }
        }

        if let Some(rel_uuid) = rejected {
            app.releases.clear();
            app.rejected_release = Some(rel_uuid);
        }
    }

    reasons
}

/// Build the device contract from what is known about the device
///
/// Supports `sw.os`, `sw.kernel`, `sw.l4t`, `sw.kernel-bsp`, `arch.sw`,
/// `sw.supervisor`, `sw.application`, `hw.device-type`, `sw.oci-runtime`, `sw.docker-api`,
/// `sw.spec` and `sw.remote-api` contract types.
///
/// `sw.remote-api` is only described if `remote_api` is set, i.e. if the device has
/// credentials to give services access to the remote API.
pub(crate) fn device_contract(
    os: Option<&OperatingSystem>,
    system: (&str, &str, &str),
    supervisor_version: Option<&str>,
    device_type: &str,
    engine: &oci::Version,
    remote_api: bool,
) -> Universe {
    let mut universe = Universe::new();

    if let Some(os) = os
        && let Err(e) = os_contract(os).and_then(|contract| universe.add_child(contract).map(drop))
    {
        // the device then fails to satisfy any `sw.os` requirement
        warn!("could not build the `sw.os` contract for '{os}': {e}");
    }

    let (sysname, release, machine) = system;
    let Ok(arch) = machine.parse::<DeviceArch>();
    for contract in kernel_contracts(sysname, release)
        .into_iter()
        .chain([arch_contract(&arch)])
    {
        if let Err(e) = contract.and_then(|contract| universe.add_child(contract).map(drop)) {
            warn!("could not build a system contract for '{sysname} {release} {arch}': {e}");
        }
    }

    if let Some(version) = supervisor_version
        && let Err(e) = supervisor_contracts(version).and_then(|contracts| {
            contracts
                .into_iter()
                .try_for_each(|contract| universe.add_child(contract).map(drop))
        })
    {
        warn!("could not build the supervisor contracts for '{version}': {e}");
    }

    if let Err(e) = Contract::try_from(json!({ "type": "hw.device-type", "slug": device_type }))
        .and_then(|contract| universe.add_child(contract).map(drop))
    {
        warn!("could not build the `hw.device-type` contract for '{device_type}': {e}");
    }

    for runtime in &engine.runtimes {
        if let Err(e) =
            runtime_contract(runtime).and_then(|contract| universe.add_child(contract).map(drop))
        {
            // services that require the runtime are then rejected as unmet
            warn!("could not build the `{CONTAINER_RUNTIME}` contract for '{runtime}': {e}");
        }
    }

    let api_version = &engine.api_version;
    if let Err(e) =
        docker_api_contract(api_version).and_then(|contract| universe.add_child(contract).map(drop))
    {
        // the device then fails to satisfy any `sw.docker-api` requirement
        warn!("could not build the `{DOCKER_API}` contract for '{api_version}': {e}");
    }

    // hardcode the compose spec version supported by this service
    if let Err(e) =
        Contract::try_from(json!({ "type": "sw.spec", "slug": "compose", "version": "2" }))
            .and_then(|contract| universe.add_child(contract).map(drop))
    {
        warn!("could not build the `sw.spec` contract for `compose`: {e}");
    }

    if remote_api
        && let Err(e) = Contract::try_from(json!({ "type": REMOTE_API, "slug": BALENA_API_SLUG }))
            .and_then(|contract| universe.add_child(contract).map(drop))
    {
        // services that require the remote API are then rejected as unmet
        warn!("could not build the `{REMOTE_API}` contract: {e}");
    }

    universe
}

static KERNEL_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d+\.\d+\.\d+)").expect("valid regex"));

static L4T_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-l4t-r(\d+\.\d+(\.?\d+)?)").expect("valid regex"));

/// The contracts describing the kernel
///
/// `sw.kernel` has the slugified kernel name as the slug and the `major.minor.patch` part of
/// the release as the version.
///
/// For a Jetson kernel, the `-l4t-rX.Y[.Z]` suffix of the release gives the L4T version, which
/// is described by `sw.kernel-bsp` with the slug `l4t`. `sw.l4t` is kept for contracts
/// written against the legacy supervisor, which require it by version only. A child contract
/// needs a slug, so it gets `l4t` as well.
fn kernel_contracts(sysname: &str, release: &str) -> Vec<Result<Contract, contrato::Error>> {
    let mut raw = Vec::new();

    if let Some(version) = KERNEL_VERSION.captures(release).map(|c| c[1].to_string()) {
        raw.push(json!({ "type": "sw.kernel", "slug": slugify(sysname), "version": version }));
    }

    if let Some(captures) = L4T_VERSION.captures(release) {
        let mut version = captures[1].to_string();
        // a missing patch number is taken as `0`, so versions can always be compared as semver
        if captures.get(2).is_none() {
            version.push_str(".0");
        }
        raw.push(json!({ "type": "sw.l4t", "slug": "l4t", "version": version }));
        raw.push(json!({ "type": "sw.kernel-bsp", "slug": "l4t", "version": version }));
    }

    raw.into_iter().map(Contract::try_from).collect()
}

/// The contracts describing the supervisor, from the version it reports (e.g. `v7.21.0`)
///
/// The supervisor is described by `sw.supervisor` and by `sw.application`, both with the slug
/// `balena-supervisor`, as contracts may require either.
fn supervisor_contracts(version: &str) -> Result<Vec<Contract>, contrato::Error> {
    let version = version.strip_prefix('v').unwrap_or(version);
    ["sw.supervisor", "sw.application"]
        .into_iter()
        .map(|ty| {
            Contract::try_from(
                json!({ "type": ty, "slug": "balena-supervisor", "version": version }),
            )
        })
        .collect()
}

/// The contract describing the device architecture, with the balena architecture as the slug
fn arch_contract(arch: &DeviceArch) -> Result<Contract, contrato::Error> {
    Contract::try_from(json!({ "type": "arch.sw", "slug": arch.as_str() }))
}

/// The contract describing an OCI runtime configured on the engine, with the slugified
/// runtime name as the slug
fn runtime_contract(runtime: &str) -> Result<Contract, contrato::Error> {
    Contract::try_from(json!({ "type": CONTAINER_RUNTIME, "slug": slugify(runtime) }))
}

/// The contract describing the Docker API served by the engine, with the API version
/// (e.g. `1.41`) as the version
fn docker_api_contract(api_version: &str) -> Result<Contract, contrato::Error> {
    Contract::try_from(json!({ "type": DOCKER_API, "slug": "docker", "version": api_version }))
}

fn os_contract(os: &OperatingSystem) -> Result<Contract, contrato::Error> {
    let mut raw = json!({
        "type": "sw.os",
        "slug": slugify(&os.name),
    });
    if let Some(version) = &os.version {
        raw["version"] = json!(version);
    }
    Contract::try_from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use contrato::Matcher;
    use pretty_assertions::assert_eq;

    fn os(name: &str, version: Option<&str>) -> OperatingSystem {
        OperatingSystem {
            name: name.to_string(),
            version: version.map(str::to_string),
            build: None,
        }
    }

    fn has_os(universe: &Universe) -> bool {
        !universe.find_children(&Matcher::new("sw.os")).is_empty()
    }

    fn service(requires: serde_json::Value) -> Contract {
        Contract::try_from(json!({
            "type": "sw.container",
            "slug": "svc",
            "requires": requires,
        }))
        .unwrap()
    }

    #[test]
    fn builds_the_os_contract() {
        let universe = device_contract(
            Some(&os("balenaOS", Some("6.5.6+rev1"))),
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        let found = universe.find_children(&Matcher::new("sw.os"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].get_slug(), Some("balena-os"));
        assert_eq!(found[0].get_version().as_deref(), Some("6.5.6+rev1"));
    }

    #[test]
    fn builds_the_os_contract_without_version() {
        let universe = device_contract(
            Some(&os("balenaOS", None)),
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        let found = universe.find_children(&Matcher::new("sw.os"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].get_version(), None);
    }

    #[test]
    fn leaves_the_contract_empty_without_os() {
        let universe = device_contract(None, linux(), None, DEVICE_TYPE, &engine(&[]), false);
        assert!(universe.find_children(&Matcher::new("sw.os")).is_empty());
    }

    #[test]
    fn omits_the_os_if_the_name_is_empty() {
        assert!(!has_os(&device_contract(
            Some(&os("", Some("1.0.0"))),
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false
        )));
        assert!(!has_os(&device_contract(
            Some(&os("  ", Some("1.0.0"))),
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false
        )));
    }

    #[test]
    fn omits_the_os_if_the_name_does_not_start_with_a_letter_or_number() {
        assert!(!has_os(&device_contract(
            Some(&os("+os", Some("1.0.0"))),
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false
        )));
        assert!(!has_os(&device_contract(
            Some(&os("!!!", Some("1.0.0"))),
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false
        )));
    }

    #[test]
    fn slugifies_the_os_name() {
        let universe = device_contract(
            Some(&os("Debian GNU/Linux", Some("12"))),
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        let found = universe.find_children(&Matcher::new("sw.os"));
        assert_eq!(found[0].get_slug(), Some("debian-gnu-linux"));
    }

    #[test]
    fn accepts_dots_and_plus_in_the_name() {
        let universe = device_contract(
            Some(&os("os.v2+x", Some("1.0.0"))),
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        let found = universe.find_children(&Matcher::new("sw.os"));
        assert_eq!(found[0].get_slug(), Some("os.v2+x"));
    }

    #[test]
    fn a_version_that_is_not_semver_does_not_fail() {
        let universe = device_contract(
            Some(&os("balenaOS", Some("wheezy"))),
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        let found = universe.find_children(&Matcher::new("sw.os"));
        assert_eq!(found[0].get_version().as_deref(), Some("wheezy"));
    }

    #[test]
    fn the_contract_satisfies_os_requirements() {
        let universe = device_contract(
            Some(&os("balenaOS", Some("6.5.6"))),
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        let svc = service(json!([{ "type": "sw.os", "slug": "balena-os", "version": ">=6" }]));
        assert!(universe.satisfies_child_contract(&svc, Some(&["sw.os"])));

        let svc = service(json!([{ "type": "sw.os", "slug": "balena-os", "version": ">=7" }]));
        assert!(!universe.satisfies_child_contract(&svc, Some(&["sw.os"])));
    }

    const DEVICE_TYPE: &str = "generic-aarch64";

    fn linux() -> (&'static str, &'static str, &'static str) {
        ("Linux", "5.15.148", "x86_64")
    }

    fn kernel<'a>(name: &'a str, release: &'a str) -> (&'a str, &'a str, &'static str) {
        (name, release, "x86_64")
    }

    #[test]
    fn the_contract_satisfies_architecture_requirements() {
        let universe = device_contract(
            None,
            kernel("Linux", "5.15.148"),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        let svc = service(json!([{ "type": "arch.sw", "slug": "amd64" }]));
        assert!(universe.satisfies_child_contract(&svc, Some(&["arch.sw"])));

        let svc = service(json!([{ "type": "arch.sw", "slug": "rpi" }]));
        assert!(!universe.satisfies_child_contract(&svc, Some(&["arch.sw"])));
    }

    #[test]
    fn builds_the_kernel_contract() {
        let universe = device_contract(
            None,
            kernel("Linux", "5.15.148-yocto-standard"),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        let found = universe.find_children(&Matcher::new("sw.kernel"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].get_slug(), Some("linux"));
        assert_eq!(found[0].get_version().as_deref(), Some("5.15.148"));
        assert!(universe.find_children(&Matcher::new("sw.l4t")).is_empty());
    }

    #[test]
    fn slugifies_the_kernel_name() {
        let universe = device_contract(
            None,
            kernel("Foo Kernel", "1.2.3"),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        let found = universe.find_children(&Matcher::new("sw.kernel"));
        assert_eq!(found[0].get_slug(), Some("foo-kernel"));
    }

    #[test]
    fn omits_the_kernel_if_the_version_is_not_recognized() {
        let universe = device_contract(
            None,
            kernel("Linux", "6.1"),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        assert!(
            universe
                .find_children(&Matcher::new("sw.kernel"))
                .is_empty()
        );
    }

    #[test]
    fn the_contract_satisfies_kernel_requirements() {
        let universe = device_contract(
            None,
            kernel("Linux", "5.15.148-yocto"),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        let svc = service(json!([{ "type": "sw.kernel", "slug": "linux", "version": ">=5.10" }]));
        assert!(universe.satisfies_child_contract(&svc, Some(&["sw.kernel"])));

        let svc = service(json!([{ "type": "sw.kernel", "slug": "linux", "version": ">=6" }]));
        assert!(!universe.satisfies_child_contract(&svc, Some(&["sw.kernel"])));
    }

    #[test]
    fn builds_the_l4t_contracts() {
        let universe = device_contract(
            None,
            kernel("Linux", "5.15.136-l4t-r36.4.3-tegra"),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        let found = universe.find_children(&Matcher::new("sw.l4t"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].get_slug(), Some("l4t"));
        assert_eq!(found[0].get_version().as_deref(), Some("36.4.3"));

        let found = universe.find_children(&Matcher::new("sw.kernel-bsp"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].get_slug(), Some("l4t"));
        assert_eq!(found[0].get_version().as_deref(), Some("36.4.3"));
    }

    #[test]
    fn adds_a_patch_number_to_a_two_part_l4t_version() {
        let universe = device_contract(
            None,
            kernel("Linux", "4.9.140-l4t-r32.5-tegra"),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        for ty in ["sw.l4t", "sw.kernel-bsp"] {
            let found = universe.find_children(&Matcher::new(ty));
            assert_eq!(found[0].get_version().as_deref(), Some("32.5.0"));
        }
    }

    #[test]
    fn the_contract_satisfies_l4t_requirements() {
        let universe = device_contract(
            None,
            kernel("Linux", "5.15.136-l4t-r36.4.3"),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        // `sw.l4t` requirements have no slug
        for (ty, slug) in [("sw.l4t", None), ("sw.kernel-bsp", Some("l4t"))] {
            let req = |version: &str| {
                let mut req = json!({ "type": ty, "version": version });
                if let Some(slug) = slug {
                    req["slug"] = json!(slug);
                }
                service(json!([req]))
            };
            assert!(universe.satisfies_child_contract(&req(">=36"), Some(&[ty])));
            assert!(!universe.satisfies_child_contract(&req(">=37"), Some(&[ty])));
        }
    }

    #[test]
    fn the_contract_satisfies_an_either_l4t_requirement() {
        let either = |version: &str| {
            service(json!([{ "or": [
                { "type": "sw.l4t", "version": version },
                { "type": "sw.kernel-bsp", "slug": "l4t", "version": version },
            ]}]))
        };
        let types = Some(&["sw.l4t", "sw.kernel-bsp"][..]);

        let l4t = device_contract(
            None,
            kernel("Linux", "5.15.136-l4t-r36.4.3"),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        assert!(l4t.satisfies_child_contract(&either(">=36"), types));
        assert!(!l4t.satisfies_child_contract(&either(">=37"), types));

        let other = device_contract(
            None,
            kernel("Linux", "5.15.148-yocto"),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        assert!(!other.satisfies_child_contract(&either(">=36"), types));
    }

    #[test]
    fn builds_the_supervisor_contracts() {
        let universe = device_contract(
            None,
            linux(),
            Some("v7.21.0"),
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        for ty in ["sw.supervisor", "sw.application"] {
            let found = universe.find_children(&Matcher::new(ty));
            assert_eq!(found.len(), 1, "{ty}");
            assert_eq!(found[0].get_slug(), Some("balena-supervisor"));
            assert_eq!(
                found[0].get_version().map(|v| v.to_string()),
                Some("7.21.0".to_string())
            );
        }
    }

    #[test]
    fn omits_the_supervisor_contracts_without_a_supervisor() {
        let universe = device_contract(None, linux(), None, DEVICE_TYPE, &engine(&[]), false);
        assert!(
            universe
                .find_children(&Matcher::new("sw.supervisor"))
                .is_empty()
        );
        assert!(
            universe
                .find_children(&Matcher::new("sw.application"))
                .is_empty()
        );
    }

    #[test]
    fn the_contract_satisfies_supervisor_requirements() {
        let universe = device_contract(
            None,
            linux(),
            Some("v7.21.0"),
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        for ty in ["sw.supervisor", "sw.application"] {
            let svc = |version: &str| {
                service(json!([{ "type": ty, "slug": "balena-supervisor", "version": version }]))
            };
            assert!(universe.satisfies_child_contract(&svc(">=7.0.0"), None));
            assert!(!universe.satisfies_child_contract(&svc(">=8.0.0"), None));
        }
    }

    #[test]
    fn builds_the_device_type_contract() {
        let universe = device_contract(None, linux(), None, "raspberrypi4-64", &engine(&[]), false);
        let found = universe.find_children(&Matcher::new("hw.device-type"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].get_slug(), Some("raspberrypi4-64"));
    }

    #[test]
    fn omits_the_device_type_contract_if_the_slug_is_invalid() {
        let universe = device_contract(None, linux(), None, "Not A Slug", &engine(&[]), false);
        assert!(
            universe
                .find_children(&Matcher::new("hw.device-type"))
                .is_empty()
        );
    }

    #[test]
    fn the_contract_satisfies_device_type_requirements() {
        let universe = device_contract(None, linux(), None, "raspberrypi4-64", &engine(&[]), false);
        let svc = |slug: &str| service(json!([{ "type": "hw.device-type", "slug": slug }]));
        assert!(universe.satisfies_child_contract(&svc("raspberrypi4-64"), None));
        assert!(!universe.satisfies_child_contract(&svc("intel-nuc"), None));
    }

    /// An engine serving API 1.41 with the given runtimes
    fn engine(runtimes: &[&str]) -> oci::Version {
        engine_with_api("1.41", runtimes)
    }

    fn engine_with_api(api_version: &str, runtimes: &[&str]) -> oci::Version {
        oci::Version {
            kind: oci::EngineKind::Docker,
            version: "20.10.0".to_string(),
            api_version: api_version.to_string(),
            runtimes: runtimes.iter().map(|name| name.to_string()).collect(),
        }
    }

    #[test]
    fn builds_a_contract_for_every_runtime() {
        let universe = device_contract(
            None,
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&["runc", "io.containerd.runc.v2", "nvidia"]),
            false,
        );
        let mut found: Vec<_> = universe
            .find_children(&Matcher::new(CONTAINER_RUNTIME))
            .into_iter()
            .filter_map(|c| c.get_slug())
            .collect();
        found.sort();
        assert_eq!(found, ["io.containerd.runc.v2", "nvidia", "runc"]);
    }

    #[test]
    fn omits_a_runtime_that_is_not_a_valid_slug() {
        let universe = device_contract(
            None,
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&["+runtime", "runc"]),
            false,
        );
        let found = universe.find_children(&Matcher::new(CONTAINER_RUNTIME));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].get_slug(), Some("runc"));
    }

    #[test]
    fn slugifies_the_runtime_name() {
        let universe = device_contract(
            None,
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&["my_runtime"]),
            false,
        );
        let found = universe.find_children(&Matcher::new(CONTAINER_RUNTIME));
        assert_eq!(found[0].get_slug(), Some("my-runtime"));
    }

    #[test]
    fn the_contract_satisfies_runtime_requirements() {
        let universe = device_contract(
            None,
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&["runc", "nvidia"]),
            false,
        );
        let svc = |runtime: &str| service(json!([{ "type": CONTAINER_RUNTIME, "slug": runtime }]));
        assert!(universe.satisfies_child_contract(&svc("nvidia"), None));
        assert!(!universe.satisfies_child_contract(&svc("kata"), None));
    }

    #[test]
    fn builds_the_docker_api_contract() {
        let universe = device_contract(
            None,
            linux(),
            None,
            DEVICE_TYPE,
            &engine_with_api("1.44", &[]),
            false,
        );
        let found = universe.find_children(&Matcher::new(DOCKER_API));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].get_version().as_deref(), Some("1.44"));
    }

    #[test]
    fn the_contract_satisfies_docker_api_requirements() {
        let svc = service(json!([{ "type": DOCKER_API, "version": ">=1.44" }]));
        for (api_version, satisfied) in [
            ("1.44", true),
            ("1.47", true),
            ("1.43", false),
            ("1.9", false),
        ] {
            let universe = device_contract(
                None,
                linux(),
                None,
                DEVICE_TYPE,
                &engine_with_api(api_version, &[]),
                false,
            );
            assert_eq!(
                universe.satisfies_child_contract(&svc, None),
                satisfied,
                "API {api_version}"
            );
        }
    }

    #[test]
    fn the_contract_satisfies_compose_spec_requirements() {
        let universe = device_contract(None, linux(), None, DEVICE_TYPE, &engine(&[]), false);
        let svc = |version| {
            service(json!([{ "type": "sw.spec", "slug": "compose", "version": version }]))
        };
        assert!(universe.satisfies_child_contract(&svc("2"), None));
        assert!(universe.satisfies_child_contract(&svc(">=2"), None));
        assert!(!universe.satisfies_child_contract(&svc(">=3"), None));
    }

    #[test]
    fn describes_the_balena_api_only_with_credentials() {
        let svc = service(json!([{ "type": "sw.remote-api", "slug": "balena-api" }]));

        let universe = device_contract(None, linux(), None, DEVICE_TYPE, &engine(&[]), true);
        assert!(universe.satisfies_child_contract(&svc, None));

        let universe = device_contract(None, linux(), None, DEVICE_TYPE, &engine(&[]), false);
        assert!(!universe.satisfies_child_contract(&svc, None));
    }

    #[test]
    fn omits_the_l4t_contracts_for_other_kernels() {
        let universe = device_contract(
            None,
            kernel("Linux", "5.15.148-yocto"),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        assert!(universe.find_children(&Matcher::new("sw.l4t")).is_empty());
        assert!(
            universe
                .find_children(&Matcher::new("sw.kernel-bsp"))
                .is_empty()
        );
    }

    fn target_with_services(services: serde_json::Value) -> crate::models::DeviceTarget {
        serde_json::from_value(json!({
            "apps": {
                "my-app": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "my-release": { "installed": true, "services": services }
                    }
                }
            }
        }))
        .unwrap()
    }

    fn target_with_contract(contract: Option<serde_json::Value>) -> crate::models::DeviceTarget {
        let mut service = json!({ "id": 1, "image": "alpine:latest" });
        if let Some(contract) = contract {
            service["contract"] = json!({ "contract": contract });
        }
        target_with_services(json!({ "main": service }))
    }

    /// A contract that a `6.x` device does not satisfy
    fn unmet_contract() -> serde_json::Value {
        json!({
            "type": "sw.container",
            "requires": [{ "type": "sw.os", "slug": "balena-os", "version": ">=7" }]
        })
    }

    fn reject(target: &mut crate::models::DeviceTarget, device_version: &str) -> Vec<String> {
        let universe = device_contract(
            Some(&os("balenaOS", Some(device_version))),
            linux(),
            None,
            DEVICE_TYPE,
            &engine(&[]),
            false,
        );
        reject_unsatisfied_releases(&mut target.apps, &universe)
    }

    fn app(target: &crate::models::DeviceTarget) -> &AppTarget {
        target.apps.get(&Uuid::from("my-app")).unwrap()
    }

    #[test]
    fn rejects_a_release_whose_service_requires_a_newer_os() {
        let mut target = target_with_contract(Some(json!({
            "type": "sw.container",
            "requires": [{ "type": "sw.os", "slug": "balena-os", "version": ">=7" }]
        })));

        let reasons = reject(&mut target, "6.5.6");

        assert_eq!(reasons.len(), 1);
        assert!(reasons[0].starts_with("unmet requirement for service main of app my-app: "));
        assert!(app(&target).releases.is_empty());
        assert_eq!(
            app(&target).rejected_release,
            Some(Uuid::from("my-release"))
        );
    }

    #[test]
    fn accepts_a_release_whose_service_requirements_are_met() {
        let mut target = target_with_contract(Some(json!({
            "type": "sw.container",
            "requires": [{ "type": "sw.os", "slug": "balena-os", "version": ">=6" }]
        })));

        assert!(reject(&mut target, "6.5.6").is_empty());
        assert_eq!(app(&target).releases.len(), 1);
        assert_eq!(app(&target).rejected_release, None);
    }

    #[test]
    fn rejects_a_release_whose_service_requires_an_unsupported_type() {
        let mut target = target_with_contract(Some(json!({
            "type": "sw.container",
            "requires": [
                { "type": "sw.os", "slug": "balena-os", "version": ">=6" },
                { "type": "sw.supervisor", "version": ">=14.0.0" }
            ]
        })));

        let reasons = reject(&mut target, "6.5.6");
        println!("reasons: [{}]", reasons.join(", "));

        assert_eq!(reasons.len(), 1);
        assert!(reasons[0].contains("sw.supervisor") && !reasons[0].contains("sw.os"));
        assert!(app(&target).releases.is_empty());
        assert_eq!(
            app(&target).rejected_release,
            Some(Uuid::from("my-release"))
        );
    }

    #[test]
    fn leaves_services_without_a_contract_alone() {
        let mut target = target_with_contract(None);

        assert!(reject(&mut target, "6.5.6").is_empty());
        assert_eq!(app(&target).releases.len(), 1);
    }

    #[test]
    fn removes_the_contracts_from_the_target() {
        let mut target = target_with_contract(Some(json!({
            "type": "sw.container",
            "requires": [{ "type": "sw.os", "slug": "balena-os", "version": ">=6" }]
        })));
        let before = serde_json::to_value(&target).unwrap();
        assert!(before.to_string().contains("\"contract\""));

        reject(&mut target, "6.5.6");

        // a contract left on the target would never be on the current state, so
        // the planner would not be able to close the difference
        let after = serde_json::to_value(&target).unwrap();
        assert!(!after.to_string().contains("\"contract\""));
        assert_eq!(
            after,
            serde_json::to_value(target_with_contract(None)).unwrap()
        );
    }

    #[test]
    fn reports_every_service_that_does_not_satisfy_the_contract() {
        let unmet = unmet_contract();
        let mut target = target_with_services(json!({
            "one": { "id": 1, "image": "alpine:latest", "contract": { "contract": unmet } },
            "two": { "id": 2, "image": "alpine:latest", "contract": { "contract": unmet } },
            "three": { "id": 3, "image": "alpine:latest" }
        }));

        let reasons = reject(&mut target, "6.5.6");

        assert_eq!(reasons.len(), 2);
        assert!(reasons.iter().any(|r| r.contains("service one ")));
        assert!(reasons.iter().any(|r| r.contains("service two ")));
        assert!(app(&target).releases.is_empty());
        assert_eq!(
            app(&target).rejected_release,
            Some(Uuid::from("my-release"))
        );
    }

    #[test]
    fn removes_optional_services_that_do_not_satisfy_the_contract() {
        let unmet = unmet_contract();
        let mut target = target_with_services(json!({
            "opt": {
                "id": 1,
                "image": "alpine:latest",
                "contract": { "optional": true, "contract": unmet }
            },
            "main": { "id": 2, "image": "alpine:latest" }
        }));

        let reasons = reject(&mut target, "6.5.6");

        assert!(reasons.is_empty());
        let rel = app(&target)
            .releases
            .get(&Uuid::from("my-release"))
            .unwrap();
        assert!(rel.services.get("opt").is_none());
        assert!(rel.services.get("main").is_some());
        assert_eq!(app(&target).rejected_release, None);
    }

    #[test]
    fn rejects_the_release_if_a_required_service_is_unmet_next_to_an_optional_one() {
        let unmet = unmet_contract();
        let mut target = target_with_services(json!({
            "opt": {
                "id": 1,
                "image": "alpine:latest",
                "contract": { "optional": true, "contract": unmet }
            },
            "req": {
                "id": 2,
                "image": "alpine:latest",
                "contract": { "contract": unmet }
            }
        }));

        let reasons = reject(&mut target, "6.5.6");

        assert_eq!(reasons.len(), 1);
        assert!(reasons[0].contains("service req "));
        assert!(app(&target).releases.is_empty());
    }

    #[test]
    fn rejects_the_release_if_a_service_depends_on_an_unmet_optional_one() {
        let unmet = unmet_contract();
        let mut target = target_with_services(json!({
            "opt": {
                "id": 1,
                "image": "alpine:latest",
                "contract": { "optional": true, "contract": unmet }
            },
            "main": {
                "id": 2,
                "image": "alpine:latest",
                "depends_on": { "opt": { "condition": "service_started", "restart": false, "required": true } }
            }
        }));

        let reasons = reject(&mut target, "6.5.6");

        assert!(reasons.iter().any(|r| r.contains("required by: main")));
        assert!(app(&target).releases.is_empty());
        assert_eq!(
            app(&target).rejected_release,
            Some(Uuid::from("my-release"))
        );
    }

    #[test]
    fn rejects_the_release_if_a_non_required_dependant_remains() {
        let mut target = target_with_services(json!({
            "opt": {
                "id": 1,
                "image": "alpine:latest",
                "contract": { "optional": true, "contract": unmet_contract() }
            },
            "main": {
                "id": 2,
                "image": "alpine:latest",
                "depends_on": { "opt": { "condition": "service_started", "restart": false, "required": false } }
            }
        }));

        let reasons = reject(&mut target, "6.5.6");

        assert!(reasons.iter().any(|r| r.contains("required by: main")));
        assert!(app(&target).releases.is_empty());
    }

    #[test]
    fn removes_optional_services_that_depend_on_each_other() {
        let dep = json!({ "opt-a": { "condition": "service_started", "restart": false, "required": true } });
        let optional = |extra: serde_json::Value| {
            let mut svc = json!({
                "id": 1,
                "image": "alpine:latest",
                "contract": { "optional": true, "contract": unmet_contract() }
            });
            svc.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            svc
        };
        let mut target = target_with_services(json!({
            "opt-a": optional(json!({})),
            "opt-b": optional(json!({ "depends_on": dep })),
            "main": { "id": 3, "image": "alpine:latest" }
        }));

        assert!(reject(&mut target, "6.5.6").is_empty());
        let rel = app(&target)
            .releases
            .get(&Uuid::from("my-release"))
            .unwrap();
        assert_eq!(rel.services.len(), 1);
    }
}
