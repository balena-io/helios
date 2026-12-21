//! Target types received from the remote backend
//!
//! All input validations should happen in this module
//!
//! the types are based on https://github.com/balena-io/open-balena-api/blob/master/src/features/device-state/routes/state-get-v3.ts#L48

use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    ops::{Deref, DerefMut},
};

mod byte_size;
mod duration;
mod features;
mod labels;
mod network;
mod requirements;
mod service;
mod service_name;
mod update_strategy;
mod volume;

pub use byte_size::ByteSize;
pub use duration::{DurationMicros, DurationNanos, DurationSecs};
pub use labels::*;
pub use network::*;
pub use service::*;
pub use service_name::{InvalidServiceName, ServiceName};
pub use update_strategy::{LABEL_HANDOVER_TIMEOUT, LABEL_UPDATE_STRATEGY, UpdateStrategy};
pub use volume::*;

use helios_util::types as common_types;

use common_types::{ImageUri, Uuid};

/// Target device as defined by the remote backend
#[derive(Debug)]
pub struct Device {
    pub name: String,
    pub apps: AppMap,
}

/// Internal struct for deriving Deserialize
#[derive(Deserialize)]
struct DeviceRaw {
    name: String,
    #[serde(default)]
    apps: AppMap,
}

impl<'de> Deserialize<'de> for Device {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        serde_path_to_error::deserialize(deserializer)
            .map(|raw: DeviceRaw| Device {
                name: raw.name,
                apps: raw.apps,
            })
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Default)]
pub struct AppMap(HashMap<Uuid, App>);

impl Deref for AppMap {
    type Target = HashMap<Uuid, App>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for AppMap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl IntoIterator for AppMap {
    type Item = (Uuid, App);
    type IntoIter = std::collections::hash_map::IntoIter<Uuid, App>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'de> Deserialize<'de> for AppMap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Parse each app's JSON lazily so a per-app deserialization error
        // (bad service composition, bad release map, missing hostapp labels)
        // can be captured as a rejection rather than aborting the whole device.
        let raw: HashMap<Uuid, Value> = HashMap::deserialize(deserializer)?;

        // Duplicate hostapps are a device-level configuration problem. Peek
        // at the raw `is_host` flags before per-app parsing so the check
        // still fires if the apps would otherwise fail validation.
        if raw
            .values()
            .filter(|v| v.get("is_host").and_then(Value::as_bool).unwrap_or(false))
            .count()
            > 1
        {
            return Err(serde::de::Error::custom(
                "only one target hostapp is allowed",
            ));
        }

        let mut apps: HashMap<Uuid, App> = HashMap::new();
        for (app_uuid, value) in raw {
            match parse_app(value) {
                Ok(app) => {
                    apps.insert(app_uuid, app);
                }
                Err(ParseAppError::Reject(rejection)) => {
                    apps.insert(app_uuid, App::Rejected(rejection));
                }
                Err(ParseAppError::Fatal(msg)) => {
                    return Err(serde::de::Error::custom(msg));
                }
            }
        }

        Ok(AppMap(apps))
    }
}

/// An app with an invalid target release
#[derive(Debug)]
pub struct RejectedApp {
    pub id: u32,
    pub name: String,
    pub is_host: bool,
    pub release: Uuid,
    pub reason: String,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum App {
    User(UserApp),
    Host(HostRelease),
    Rejected(RejectedApp),
}

/// Outcome of `parse_app` — either an accepted `App`, a per-app rejection
/// keyed by a specific release uuid, or a fatal device-level error that
/// should abort the whole `AppMap` deserialization.
#[derive(Debug)]
enum ParseAppError {
    Reject(RejectedApp),
    Fatal(String),
}

fn parse_app(value: Value) -> Result<App, ParseAppError> {
    #[derive(Deserialize, Debug)]
    struct AppRaw {
        id: u32,
        name: String,
        #[serde(default)]
        is_host: bool,
        #[serde(default)]
        releases: HashMap<Uuid, Value>,
    }

    // Stage 1: parse the app's top-level shape, leaving releases as raw JSON.
    // A failure here is an input error from the backend, not a per-release
    // content problem — abort the whole device deserialization.
    let app = AppRaw::deserialize(value).map_err(|e| ParseAppError::Fatal(e.to_string()))?;

    // Stage 2: enforce the single-release constraint and parse each release
    // independently so a per-release failure carries its uuid.
    if app.releases.len() > 1 {
        return Err(ParseAppError::Fatal(
            "target releases should only contain one release".to_string(),
        ));
    }

    let mut releases: HashMap<Uuid, Release> = HashMap::new();
    for (rel_uuid, rel_value) in app.releases {
        match serde_path_to_error::deserialize::<_, Release>(rel_value) {
            Ok(rel) => {
                releases.insert(rel_uuid, rel);
            }
            Err(e) => {
                // Invalid release content, the app is rejected
                return Err(ParseAppError::Reject(RejectedApp {
                    id: app.id,
                    name: app.name,
                    is_host: app.is_host,
                    release: rel_uuid,
                    reason: e.to_string(),
                }));
            }
        }
    }
    let releases = ReleaseMap(releases);

    if !app.is_host {
        return Ok(App::User(UserApp {
            id: app.id,
            name: app.name,
            releases,
        }));
    }

    // Stage 3: hostapp metadata validation. An empty release map at this
    // point is a shape problem (the backend sent a hostapp with no release).
    // Everything else is content of a specific release and
    // produces a per-app rejection tagged with that release's uuid.
    let Some((release_uuid, release)) = releases.into_iter().next() else {
        return Err(ParseAppError::Fatal(
            "hostapp should have at least one target release".to_string(),
        ));
    };

    let mut hostapp_svc: Option<(ServiceName, Service)> = None;
    let mut overlays: Vec<HostAppOverlay> = Vec::new();
    for (svc_name, svc) in release.services.into_iter() {
        match svc
            .composition
            .labels
            .get("io.balena.image.class")
            .map(String::as_str)
        {
            Some("hostapp") => hostapp_svc = Some((svc_name, svc)),
            // The `io.balena.update.requires-reboot` label is reserved in the
            // extension contract for future runtime-activated extensions. No
            // such mechanism exists (mobynit applies overlays at boot only),
            // so every overlay is treated as reboot-activated and the label
            // is not read.
            Some("overlay") => {
                // The activation image's command is inert only under the
                // extension runtime, so a composition naming none would fail
                // at every deploy. Refuse it here, where the reason is legible.
                let Some(runtime) = svc.composition.runtime else {
                    return Err(ParseAppError::Reject(RejectedApp {
                        id: app.id,
                        name: app.name,
                        is_host: app.is_host,
                        release: release_uuid,
                        reason: format!(
                            "overlay service '{svc_name}' should name the runtime it runs under"
                        ),
                    }));
                };
                overlays.push(HostAppOverlay {
                    name: svc_name.into(),
                    image: svc.image,
                    runtime,
                });
            }
            _ => {}
        }
    }

    let Some((_, svc)) = hostapp_svc else {
        return Err(ParseAppError::Reject(RejectedApp {
            id: app.id,
            name: app.name,
            is_host: app.is_host,
            release: release_uuid,
            reason: "hostapp should have a service with `io.balena.image.class=hostapp` label"
                .to_string(),
        }));
    };

    let mut labels: HashMap<String, String> = svc
        .composition
        .labels
        .into_iter()
        .chain(svc.labels)
        .collect();

    let updater = match labels.remove("io.balena.private.updater") {
        Some(updater) => match updater.parse::<ImageUri>() {
            Ok(u) => u,
            Err(e) => {
                return Err(ParseAppError::Reject(RejectedApp {
                    id: app.id,
                    name: app.name,
                    is_host: app.is_host,
                    release: release_uuid,
                    reason: format!("invalid hostapp updater: {e}"),
                }));
            }
        },
        None => {
            return Err(ParseAppError::Reject(RejectedApp {
                id: app.id,
                name: app.name,
                is_host: app.is_host,
                release: release_uuid,
                reason: "hostapp missing `updater` label".to_string(),
            }));
        }
    };

    let Some(board_rev) = labels.remove("io.balena.private.hostapp.board-rev") else {
        return Err(ParseAppError::Reject(RejectedApp {
            id: app.id,
            name: app.name,
            is_host: app.is_host,
            release: release_uuid,
            reason: "hostapp missing `board_rev` label".to_string(),
        }));
    };

    Ok(App::Host(HostRelease {
        release_uuid,
        hostapp: HostApp {
            image: svc.image,
            board_rev,
            updater,
        },
        overlays,
    }))
}

/// Target host OS release as defined by the remote backend
#[derive(Debug)]
pub struct HostRelease {
    pub release_uuid: Uuid,
    pub hostapp: HostApp,
    pub overlays: Vec<HostAppOverlay>,
}

/// The rootfs component of a host OS release
#[derive(Debug)]
pub struct HostApp {
    pub image: ImageUri,
    pub board_rev: String,
    pub updater: ImageUri,
}

#[derive(Debug)]
pub struct HostAppOverlay {
    pub name: String,
    pub image: ImageUri,
    pub runtime: String,
}

/// Target app as defined by the remote backend
#[derive(Deserialize, Debug)]
pub struct UserApp {
    pub id: u32,
    pub name: String,
    #[serde(default)]
    pub releases: ReleaseMap,
}

#[derive(Debug, Default)]
pub struct ReleaseMap(HashMap<Uuid, Release>);

impl Deref for ReleaseMap {
    type Target = HashMap<Uuid, Release>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for ReleaseMap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl IntoIterator for ReleaseMap {
    type Item = (Uuid, Release);
    type IntoIter = std::collections::hash_map::IntoIter<Uuid, Release>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'de> Deserialize<'de> for ReleaseMap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let releases: HashMap<Uuid, Release> = HashMap::deserialize(deserializer)?;

        if releases.len() > 1 {
            return Err(serde::de::Error::custom(
                "target releases should only contain one release",
            ));
        }

        Ok(Self(releases))
    }
}

#[derive(Debug)]
pub struct Release {
    pub services: HashMap<ServiceName, Service>,
    pub volumes: HashMap<String, Volume>,
    pub networks: HashMap<String, Network>,
}

/// Turn every `network_mode: service:{name}`, `ipc: service:{name}` and
/// `pid: service:{name}` into a `depends_on` entry on that service, as the engine refuses to start a container
/// whose namespace target is not running. An explicit entry keeps its condition,
/// but is made `required` and `restart`.
fn inject_namespace_depends_on(services: &mut HashMap<ServiceName, Service>) -> Result<(), String> {
    let referenced: Vec<(String, String, &str)> = services
        .iter()
        .flat_map(|(svc_name, svc)| {
            let network = match &svc.composition.network_mode {
                Some(NetworkMode::Service(dep_name)) => {
                    Some((svc_name.to_string(), dep_name.clone(), "network"))
                }
                _ => None,
            };
            let ipc = match &svc.composition.ipc {
                Some(IpcMode::Service(dep_name)) => {
                    Some((svc_name.to_string(), dep_name.clone(), "IPC"))
                }
                _ => None,
            };
            let pid = match &svc.composition.pid {
                Some(PidMode::Service(dep_name)) => {
                    Some((svc_name.to_string(), dep_name.clone(), "PID"))
                }
                _ => None,
            };
            network.into_iter().chain(ipc).chain(pid)
        })
        .collect();

    for (svc_name, dep_name, namespace) in referenced {
        if dep_name == svc_name {
            return Err(format!(
                "service '{svc_name}' cannot join its own {namespace} namespace"
            ));
        }
        // a cycle through `depends_on` is reported by the check that follows,
        // but a service that is not in the release has no container to join
        let Some(dep) = services.get(dep_name.as_str()) else {
            return Err(format!(
                "service '{svc_name}' joins the {namespace} namespace of undefined service '{dep_name}'"
            ));
        };
        // the engine only lets a container join an IPC namespace its owner made shareable
        if namespace == "IPC" && dep.composition.ipc != Some(IpcMode::Shareable) {
            return Err(format!(
                "service '{svc_name}' joins the IPC namespace of service '{dep_name}', which is not `shareable`"
            ));
        }
        if let Some(svc) = services.get_mut(svc_name.as_str()) {
            // unlike compose, an explicit entry is made `required` and `restart`: the
            // engine cannot start the service without the container and the service
            // holds a reference to it, so their lifecycles are tied regardless of what
            // is declared
            svc.composition
                .depends_on
                .entry(dep_name)
                .and_modify(|dep| {
                    dep.required = true;
                    dep.restart = true;
                })
                .or_insert(LongFormDependsOn {
                    condition: DependsOnCondition::ServiceStarted,
                    restart: true,
                    required: true,
                });
        }
    }

    Ok(())
}

/// Validate the cross-service `depends_on` graph of a release.
/// Every referenced service must exist and the graph must be acyclic.
fn validate_depends_on(services: &HashMap<ServiceName, Service>) -> Result<(), String> {
    for (svc_name, svc) in services {
        for dep_name in svc.composition.depends_on.keys() {
            if !services.contains_key(dep_name.as_str()) {
                return Err(format!(
                    "service '{svc_name}' depends on undefined service '{dep_name}'"
                ));
            }
        }
    }

    // `Visiting` marks a node on the current path
    // `Done` marks a fully explored node.
    enum Mark {
        Visiting,
        Done,
    }

    fn visit<'a>(
        name: &'a str,
        services: &'a HashMap<ServiceName, Service>,
        marks: &mut HashMap<&'a str, Mark>,
    ) -> Result<(), String> {
        match marks.get(name) {
            Some(Mark::Done) => return Ok(()),
            Some(Mark::Visiting) => {
                return Err(format!("circular dependency detected for service '{name}'"));
            }
            None => {}
        }

        marks.insert(name, Mark::Visiting);
        for dep_name in services[name].composition.depends_on.keys() {
            visit(dep_name, services, marks)?;
        }
        marks.insert(name, Mark::Done);
        Ok(())
    }

    let mut marks: HashMap<&str, Mark> = HashMap::new();
    for svc_name in services.keys() {
        visit(svc_name, services, &mut marks)?;
    }
    Ok(())
}

/// Move the service level `mac_address` onto the highest priority network, which
/// is the first entry of the service networks. A value already set on that
/// network must match.
fn apply_service_mac_address(
    svc_name: &str,
    composition: &mut ServiceComposition,
) -> Result<(), String> {
    let Some(mac_address) = composition.mac_address.take() else {
        return Ok(());
    };

    if composition.network_mode.is_some() {
        return Err(format!(
            "service {svc_name} declares mutually exclusive `network_mode` and `mac_address`"
        ));
    }

    // The service has at least one network at this point, either declared
    // or the injected default
    let (net_name, settings) = composition
        .networks
        .get_index_mut(0)
        .expect("service without network_mode has networks");
    let settings = settings.get_or_insert_with(Default::default);

    if let Some(existing) = &settings.mac_address
        && !existing.eq_ignore_ascii_case(&mac_address)
    {
        return Err(format!(
            "service {svc_name}: the service-level mac_address should have the same value as network {net_name}"
        ));
    }
    settings.mac_address.get_or_insert(mac_address);
    Ok(())
}

impl<'de> Deserialize<'de> for Release {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct ReleaseRaw {
            #[serde(default)]
            services: HashMap<ServiceName, Service>,
            #[serde(default)]
            volumes: HashMap<String, Volume>,
            #[serde(default)]
            networks: HashMap<String, Network>,
        }

        let mut raw: ReleaseRaw = ReleaseRaw::deserialize(deserializer)?;
        let mut needs_default_net = false;

        for (svc_name, svc) in raw.services.iter_mut() {
            // network_mode and networks are mutually exclusive per the Compose spec
            if svc.composition.network_mode.is_some() && !svc.composition.networks.is_empty() {
                return Err(serde::de::Error::custom(format!(
                    "service {svc_name} declares mutually exclusive `network_mode` and `networks`"
                )));
            }

            for net_name in svc.composition.networks.keys() {
                if !raw.networks.contains_key(net_name) {
                    return Err(serde::de::Error::custom(format!(
                        "service '{svc_name}' refers to undefined network {net_name}"
                    )));
                }
            }

            features::add_feature_mounts(svc_name, svc).map_err(serde::de::Error::custom)?;
            update_strategy::parse_update_strategy(svc_name, svc)
                .map_err(serde::de::Error::custom)?;

            // Verify each volume-type mount references a volume declared at the release level.
            for mount in svc.composition.volumes.iter() {
                if let Mount::Volume(v) = mount
                    && !raw.volumes.contains_key(&v.source)
                {
                    return Err(serde::de::Error::custom(format!(
                        "service '{svc_name}' refers to undefined volume {}",
                        v.source
                    )));
                }
            }

            // Skip default-network injection when network_mode is set (host/none don't
            // participate in user-defined networks).
            if svc.composition.networks.is_empty() && svc.composition.network_mode.is_none() {
                needs_default_net = true;
                svc.composition
                    .networks
                    .entry("default".to_string())
                    .or_insert(None);
            }

            // move service level mac address to service.networks
            apply_service_mac_address(svc_name, &mut svc.composition)
                .map_err(serde::de::Error::custom)?;

            // add composition requirements after applying the mac address
            // note that this means that mac address configuration requires API 1.44.
            // This is unavoidable since bollard doesn't allow service level mac address
            requirements::add_composition_requirements(svc);
            features::take_optional(svc);
        }

        // Injected before the checks below, so the implicit entries are validated too
        inject_namespace_depends_on(&mut raw.services).map_err(serde::de::Error::custom)?;

        // Verify service dependencies are valid at the release level.
        validate_depends_on(&raw.services).map_err(serde::de::Error::custom)?;

        // Add a default network to isolate app services
        if needs_default_net {
            raw.networks.entry("default".to_string()).or_default();
        }

        Ok(Release {
            services: raw.services,
            volumes: raw.volumes,
            networks: raw.networks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn release_with(composition: Value, networks: Value) -> Result<Release, serde_json::Error> {
        serde_json::from_value(json!({
            "services": {"web": {"id": 1, "image": "alpine:latest", "composition": composition}},
            "networks": networks
        }))
    }

    #[test]
    fn service_mac_address_moves_to_default_network() {
        let release = release_with(json!({"mac_address": "02:42:ac:11:65:43"}), json!({})).unwrap();
        let comp = &release.services["web"].composition;
        assert_eq!(comp.mac_address, None);
        assert_eq!(
            comp.networks["default"].as_ref().unwrap().mac_address,
            Some("02:42:ac:11:65:43".to_string())
        );
    }

    #[test]
    fn service_mac_address_moves_to_highest_priority_network() {
        let release = release_with(
            json!({
                "mac_address": "02:42:ac:11:65:43",
                "networks": {"low": {"priority": 1}, "high": {"priority": 10}}
            }),
            json!({"low": {}, "high": {}}),
        )
        .unwrap();
        let nets = &release.services["web"].composition.networks;
        assert_eq!(
            nets["high"].as_ref().unwrap().mac_address,
            Some("02:42:ac:11:65:43".to_string())
        );
        assert_eq!(nets["low"].as_ref().unwrap().mac_address, None);
    }

    #[test]
    fn service_mac_address_accepts_same_value_on_network() {
        release_with(
            json!({
                "mac_address": "02:42:AC:11:65:43",
                "networks": {"net": {"mac_address": "02:42:ac:11:65:43"}}
            }),
            json!({"net": {}}),
        )
        .unwrap();
    }

    #[test]
    fn rejects_service_mac_address_differing_from_network() {
        let err = release_with(
            json!({
                "mac_address": "02:42:ac:11:65:43",
                "networks": {"net": {"mac_address": "02:42:ac:11:65:44"}}
            }),
            json!({"net": {}}),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains(
                "the service-level mac_address should have the same value as network net"
            ),
            "got: {err}"
        );
    }

    #[test]
    fn rejects_service_mac_address_with_network_mode() {
        let err = release_with(
            json!({"mac_address": "02:42:ac:11:65:43", "network_mode": "bridge"}),
            json!({}),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("mutually exclusive `network_mode` and `mac_address`"),
            "got: {err}"
        );
    }

    #[test]
    fn rejects_depends_on_undefined_service() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest", "composition": {"depends_on": ["ghost"]}}
            }
        }))
        .unwrap_err();
        assert!(
            err.to_string().contains("undefined service"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn network_mode_service_implies_a_started_dependency() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {"network_mode": "service:db"}},
                "db": {"id": 2, "image": "alpine:latest"}
            }
        }))
        .unwrap();

        let dep = release.services["web"]
            .composition
            .depends_on
            .get("db")
            .expect("an implicit dependency on 'db'");
        assert_eq!(dep.condition, DependsOnCondition::ServiceStarted);
        assert!(dep.required);
        assert!(dep.restart);
    }

    #[test]
    fn network_mode_service_makes_an_explicit_dependency_required_and_restart() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {
                            "network_mode": "service:db",
                            "depends_on": {"db": {
                                "condition": "service_healthy",
                                "required": false,
                                "restart": false
                            }}
                        }},
                "db": {"id": 2, "image": "alpine:latest"}
            }
        }))
        .unwrap();

        // the explicit condition is kept
        let dep = &release.services["web"].composition.depends_on["db"];
        assert_eq!(dep.condition, DependsOnCondition::ServiceHealthy);
        assert!(dep.required);
        assert!(dep.restart);
    }

    #[test]
    fn rejects_network_mode_of_undefined_service() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {"network_mode": "service:ghost"}}
            }
        }))
        .unwrap_err();
        assert!(err.to_string().contains("undefined service 'ghost'"));
    }

    #[test]
    fn rejects_network_mode_of_itself() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {"network_mode": "service:web"}}
            }
        }))
        .unwrap_err();
        assert!(err.to_string().contains("its own network namespace"));
    }

    #[test]
    fn rejects_cycle_through_network_mode() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "a": {"id": 1, "image": "alpine:latest",
                      "composition": {"network_mode": "service:b"}},
                "b": {"id": 2, "image": "alpine:latest",
                      "composition": {"depends_on": ["a"]}}
            }
        }))
        .unwrap_err();
        assert!(
            err.to_string().contains("circular dependency"),
            "got: {err}"
        );
    }

    #[test]
    fn ipc_service_implies_a_started_dependency() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {"ipc": "service:db"}},
                "db": {"id": 2, "image": "alpine:latest",
                       "composition": {"ipc": "shareable"}}
            }
        }))
        .unwrap();

        let dep = release.services["web"]
            .composition
            .depends_on
            .get("db")
            .expect("an implicit dependency on 'db'");
        assert_eq!(dep.condition, DependsOnCondition::ServiceStarted);
        assert!(dep.required);
        assert!(dep.restart);
    }

    #[test]
    fn ipc_service_makes_an_explicit_dependency_required_and_restart() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {
                            "ipc": "service:db",
                            "depends_on": {"db": {
                                "condition": "service_healthy",
                                "required": false,
                                "restart": false
                            }}
                        }},
                "db": {"id": 2, "image": "alpine:latest",
                       "composition": {"ipc": "shareable"}}
            }
        }))
        .unwrap();

        // the explicit condition is kept
        let dep = &release.services["web"].composition.depends_on["db"];
        assert_eq!(dep.condition, DependsOnCondition::ServiceHealthy);
        assert!(dep.required);
        assert!(dep.restart);
    }

    #[test]
    fn network_mode_and_ipc_can_join_the_same_service() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {"network_mode": "service:db", "ipc": "service:db"}},
                "db": {"id": 2, "image": "alpine:latest",
                       "composition": {"ipc": "shareable"}}
            }
        }))
        .unwrap();

        let depends_on = &release.services["web"].composition.depends_on;
        assert_eq!(depends_on.len(), 1);
        assert!(depends_on["db"].required);
        assert!(depends_on["db"].restart);
    }

    #[test]
    fn rejects_ipc_of_a_service_that_is_not_shareable() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {"ipc": "service:db"}},
                "db": {"id": 2, "image": "alpine:latest"}
            }
        }))
        .unwrap_err();
        assert!(err.to_string().contains("not `shareable`"), "got: {err}");
    }

    #[test]
    fn rejects_ipc_of_undefined_service() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {"ipc": "service:ghost"}}
            }
        }))
        .unwrap_err();
        assert!(err.to_string().contains("undefined service 'ghost'"));
    }

    #[test]
    fn rejects_ipc_of_itself() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {"ipc": "service:web"}}
            }
        }))
        .unwrap_err();
        assert!(err.to_string().contains("its own IPC namespace"));
    }

    #[test]
    fn rejects_cycle_through_ipc() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "a": {"id": 1, "image": "alpine:latest",
                      "composition": {"ipc": "service:b"}},
                "b": {"id": 2, "image": "alpine:latest",
                      "composition": {"ipc": "shareable", "depends_on": ["a"]}}
            }
        }))
        .unwrap_err();
        assert!(
            err.to_string().contains("circular dependency"),
            "got: {err}"
        );
    }

    #[test]
    fn pid_service_implies_a_started_dependency() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {"pid": "service:db"}},
                "db": {"id": 2, "image": "alpine:latest"}
            }
        }))
        .unwrap();

        let dep = release.services["web"]
            .composition
            .depends_on
            .get("db")
            .expect("an implicit dependency on 'db'");
        assert_eq!(dep.condition, DependsOnCondition::ServiceStarted);
        assert!(dep.required);
        assert!(dep.restart);
    }

    #[test]
    fn pid_service_makes_an_explicit_dependency_required_and_restart() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {
                            "pid": "service:db",
                            "depends_on": {"db": {
                                "condition": "service_healthy",
                                "required": false,
                                "restart": false
                            }}
                        }},
                "db": {"id": 2, "image": "alpine:latest"}
            }
        }))
        .unwrap();

        // the explicit condition is kept
        let dep = &release.services["web"].composition.depends_on["db"];
        assert_eq!(dep.condition, DependsOnCondition::ServiceHealthy);
        assert!(dep.required);
        assert!(dep.restart);
    }

    #[test]
    fn rejects_pid_of_undefined_service() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {"pid": "service:ghost"}}
            }
        }))
        .unwrap_err();
        assert!(err.to_string().contains("undefined service 'ghost'"));
    }

    #[test]
    fn rejects_pid_of_itself() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest",
                        "composition": {"pid": "service:web"}}
            }
        }))
        .unwrap_err();
        assert!(err.to_string().contains("its own PID namespace"));
    }

    #[test]
    fn rejects_cycle_through_pid() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "a": {"id": 1, "image": "alpine:latest",
                      "composition": {"pid": "service:b"}},
                "b": {"id": 2, "image": "alpine:latest",
                      "composition": {"depends_on": ["a"]}}
            }
        }))
        .unwrap_err();
        assert!(
            err.to_string().contains("circular dependency"),
            "got: {err}"
        );
    }

    #[test]
    fn rejects_depends_on_cycle() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "a": {"id": 1, "image": "alpine:latest", "composition": {"depends_on": ["b"]}},
                "b": {"id": 2, "image": "alpine:latest", "composition": {"depends_on": ["a"]}}
            }
        }))
        .unwrap_err();
        assert!(
            err.to_string().contains("circular"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_depends_on_self_cycle() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "a": {"id": 1, "image": "alpine:latest", "composition": {"depends_on": ["a"]}}
            }
        }))
        .unwrap_err();
        assert!(
            err.to_string().contains("circular"),
            "unexpected error: {err}"
        );
    }

    /// `required` does not exempt a cycle, matching compose, which reports
    /// `dependency cycle detected` regardless of the flag.
    #[test]
    fn rejects_depends_on_cycle_when_not_required() {
        let not_required = json!({"condition": "service_started", "required": false});
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "a": {"id": 1, "image": "alpine:latest",
                      "composition": {"depends_on": {"b": not_required}}},
                "b": {"id": 2, "image": "alpine:latest",
                      "composition": {"depends_on": {"a": not_required}}}
            }
        }))
        .unwrap_err();
        assert!(
            err.to_string().contains("circular"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn accepts_acyclic_depends_on_graph() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "web": {"id": 1, "image": "alpine:latest", "composition": {"depends_on": ["db", "cache"]}},
                "db": {"id": 2, "image": "alpine:latest", "composition": {"depends_on": ["migrate"]}},
                "cache": {"id": 3, "image": "alpine:latest", "composition": {"depends_on": ["migrate"]}},
                "migrate": {"id": 4, "image": "alpine:latest"}
            }
        }))
        .unwrap();
        assert_eq!(release.services.len(), 4);
    }

    #[test]
    fn test_accepts_empty_releases() {
        let json = json!({});

        let releases: ReleaseMap = serde_json::from_value(json).unwrap();
        assert_eq!(releases.len(), 0)
    }

    #[test]
    fn test_accepts_single_release() {
        let json = json!({
            "release-one": {}
        });

        let releases: ReleaseMap = serde_json::from_value(json).unwrap();
        assert_eq!(releases.len(), 1);
        assert!(releases.contains_key(&"release-one".into()));
    }

    #[test]
    fn test_rejects_target_releases_with_more_than_one_release() {
        let json = json!({
                "relase-one": {
                },
                "release-two": {
                },
        });

        let release = serde_json::from_value::<ReleaseMap>(json);
        assert!(release.is_err());
    }

    #[test]
    fn test_rejects_target_apps_with_more_than_one_hostapp() {
        let json = json!({
            "app-one": {
                "id": 1,
                "name": "ubuntu",
                "is_host": true,
            },
            "app-two": {
                "id": 2,
                "name": "fedora",
                "is_host": true,
            }
        });

        let apps = serde_json::from_value::<AppMap>(json);
        assert!(apps.is_err_and(|e| e.to_string() == "only one target hostapp is allowed"));
    }

    #[test]
    fn test_rejects_target_apps_with_no_releases() {
        let json = json!({
            "app-one": {
                "id": 1,
                "name": "ubuntu",
                "is_host": true,
                "releases": {}
            },

        });

        let err = serde_json::from_value::<AppMap>(json).unwrap_err();
        assert_eq!(
            err.to_string(),
            "hostapp should have at least one target release",
        );
    }

    #[test]
    fn test_rejects_target_service_with_invalid_command() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "app-one": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "c8b48659434e80a8b3adc0c5ad1e347a": {
                            "id": 7,
                            "services": {
                                "main": {
                                    "id": 3,
                                    "image_id": 4,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "command": "echo 'hello world",
                                    }
                                }
                            }
                        }
                    }
                },
            }

        });

        let device: Device = serde_json::from_value(json).unwrap();
        let rejection = match device.apps.get(&Uuid::from("app-one")) {
            Some(App::Rejected(r)) => r,
            other => panic!("app-one should be rejected, got {other:?}"),
        };
        assert_eq!(
            rejection.release,
            Uuid::from("c8b48659434e80a8b3adc0c5ad1e347a"),
        );
        assert_eq!(
            rejection.reason,
            "services.main.composition.command: missing closing quote",
        );
    }

    #[test]
    fn test_rejects_target_service_with_invalid_entrypoint() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "app-one": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "c8b48659434e80a8b3adc0c5ad1e347a": {
                            "id": 7,
                            "services": {
                                "main": {
                                    "id": 3,
                                    "image_id": 4,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "entrypoint": "/bin/sh -c 'echo hello",
                                    }
                                }
                            }
                        }
                    }
                },
            }

        });

        let device: Device = serde_json::from_value(json).unwrap();
        let rejection = match device.apps.get(&Uuid::from("app-one")) {
            Some(App::Rejected(r)) => r,
            other => panic!("app-one should be rejected, got {other:?}"),
        };
        assert_eq!(
            rejection.release,
            Uuid::from("c8b48659434e80a8b3adc0c5ad1e347a"),
        );
        assert_eq!(
            rejection.reason,
            "services.main.composition.entrypoint: missing closing quote",
        );
    }

    #[test]
    fn test_rejects_target_service_with_invalid_security_opt() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "app-one": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "c8b48659434e80a8b3adc0c5ad1e347a": {
                            "id": 7,
                            "services": {
                                "main": {
                                    "id": 3,
                                    "image_id": 4,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "security_opt": ["label:user:USER"]
                                    }
                                }
                            }
                        }
                    }
                },
            }

        });

        let device: Device = serde_json::from_value(json).unwrap();
        let rejection = match device.apps.get(&Uuid::from("app-one")) {
            Some(App::Rejected(r)) => r,
            other => panic!("app-one should be rejected, got {other:?}"),
        };
        assert_eq!(
            rejection.release,
            Uuid::from("c8b48659434e80a8b3adc0c5ad1e347a"),
        );
        assert_eq!(
            rejection.reason,
            "services.main.composition.security_opt: only `no-new-privileges`, `apparmor=unconfined` and `seccomp=unconfined` are allowed, got `label:user:USER`",
        );
    }

    #[test]
    fn test_rejects_target_service_with_non_namespaced_sysctl() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "app-one": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "c8b48659434e80a8b3adc0c5ad1e347a": {
                            "id": 7,
                            "services": {
                                "main": {
                                    "id": 3,
                                    "image_id": 4,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "sysctls": ["kernel.hostname=evil"]
                                    }
                                }
                            }
                        }
                    }
                },
            }

        });

        let device: Device = serde_json::from_value(json).unwrap();
        let rejection = match device.apps.get(&Uuid::from("app-one")) {
            Some(App::Rejected(r)) => r,
            other => panic!("app-one should be rejected, got {other:?}"),
        };
        assert_eq!(
            rejection.release,
            Uuid::from("c8b48659434e80a8b3adc0c5ad1e347a"),
        );
        assert_eq!(
            rejection.reason,
            "services.main.composition.sysctls: only kernel-namespaced sysctls (`net.*`, `fs.mqueue.*`, `kernel.shm*`, `kernel.msg*`, `kernel.sem`) are allowed, got `kernel.hostname`",
        );
    }

    #[test]
    fn test_rejects_target_service_with_invalid_networks() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "app-one": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "c8b48659434e80a8b3adc0c5ad1e347a": {
                            "id": 7,
                            "services": {
                                "main": {
                                    "id": 3,
                                    "image_id": 4,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "networks": {
                                            "my-net": {
                                                "aliases": "my-alias"
                                            }

                                        },
                                    }
                                }
                            },
                            "networks": {
                                "my-net": {}
                            }
                        }
                    }
                },
            }

        });

        let device: Device = serde_json::from_value(json).unwrap();
        let rejection = match device.apps.get(&Uuid::from("app-one")) {
            Some(App::Rejected(r)) => r,
            other => panic!("app-one should be rejected, got {other:?}"),
        };
        assert_eq!(
            rejection.release,
            Uuid::from("c8b48659434e80a8b3adc0c5ad1e347a"),
        );
        assert_eq!(
            rejection.reason,
            "services.main.composition.networks.my-net.aliases: invalid type: string \"my-alias\", expected a sequence",
        );
    }

    #[test]
    fn test_rejects_target_service_with_invalid_volumes() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "app-one": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "c8b48659434e80a8b3adc0c5ad1e347a": {
                            "id": 7,
                            "services": {
                                "main": {
                                    "id": 3,
                                    "image_id": 4,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "volumes": [
                                            {
                                                "type": "volume",
                                                "source": "data",
                                                "target": "/data",
                                                "read_only": "yes"
                                            }
                                        ]
                                    }
                                }
                            },
                            "volumes": {
                                "data": {}
                            }
                        }
                    }
                },
            }
        });

        let device: Device = serde_json::from_value(json).unwrap();
        let rejection = match device.apps.get(&Uuid::from("app-one")) {
            Some(App::Rejected(r)) => r,
            other => panic!("app-one should be rejected, got {other:?}"),
        };
        assert_eq!(
            rejection.release,
            Uuid::from("c8b48659434e80a8b3adc0c5ad1e347a"),
        );
        assert_eq!(
            rejection.reason,
            "services.main.composition.volumes[0].read_only: invalid type: string \"yes\", expected a boolean",
        );
    }

    #[test]
    fn test_rejects_target_service_with_invalid_environment() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "app-one": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "c8b48659434e80a8b3adc0c5ad1e347a": {
                            "id": 7,
                            "services": {
                                "main": {
                                    "id": 3,
                                    "image_id": 4,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "environment": {
                                            "MY_VAR": ["value"]
                                        },
                                    }
                                }
                            }
                        }
                    }
                },
            }

        });

        let device: Device = serde_json::from_value(json).unwrap();
        let rejection = match device.apps.get(&Uuid::from("app-one")) {
            Some(App::Rejected(r)) => r,
            other => panic!("app-one should be rejected, got {other:?}"),
        };
        assert_eq!(
            rejection.release,
            Uuid::from("c8b48659434e80a8b3adc0c5ad1e347a"),
        );
        assert_eq!(
            rejection.reason,
            "services.main.composition.environment.MY_VAR: invalid type: sequence, expected a boolean, number, or string",
        );
    }

    #[test]
    fn test_rejects_target_service_with_invalid_extra_hosts() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "app-one": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "c8b48659434e80a8b3adc0c5ad1e347a": {
                            "id": 7,
                            "services": {
                                "main": {
                                    "id": 3,
                                    "image_id": 4,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "extra_hosts": ["noseparator"]
                                    }
                                }
                            }
                        }
                    }
                },
            }
        });

        let device: Device = serde_json::from_value(json).unwrap();
        let rejection = match device.apps.get(&Uuid::from("app-one")) {
            Some(App::Rejected(r)) => r,
            other => panic!("app-one should be rejected, got {other:?}"),
        };
        assert_eq!(
            rejection.release,
            Uuid::from("c8b48659434e80a8b3adc0c5ad1e347a"),
        );
        assert_eq!(
            rejection.reason,
            "services.main.composition.extra_hosts: entry `noseparator` must be in `host:ip` or `host=ip` form",
        );
    }

    #[test]
    fn test_rejects_target_service_with_invalid_labels() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "app-one": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "c8b48659434e80a8b3adc0c5ad1e347a": {
                            "id": 7,
                            "services": {
                                "main": {
                                    "id": 3,
                                    "image_id": 4,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "labels": {
                                            "my-label": 123
                                        },
                                    }
                                }
                            }
                        }
                    }
                },
            }

        });

        let device: Device = serde_json::from_value(json).unwrap();
        let rejection = match device.apps.get(&Uuid::from("app-one")) {
            Some(App::Rejected(r)) => r,
            other => panic!("app-one should be rejected, got {other:?}"),
        };
        assert_eq!(
            rejection.release,
            Uuid::from("c8b48659434e80a8b3adc0c5ad1e347a"),
        );
        assert_eq!(
            rejection.reason,
            "services.main.composition.labels.my-label: invalid type: integer `123`, expected a string",
        );
    }

    #[test]
    fn test_rejects_target_service_with_invalid_ports() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "app-one": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "c8b48659434e80a8b3adc0c5ad1e347a": {
                            "id": 7,
                            "services": {
                                "main": {
                                    "id": 3,
                                    "image_id": 4,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "ports": [
                                            "abc",
                                        ]
                                    }
                                }
                            }
                        }
                    }
                },
            }

        });

        let device: Device = serde_json::from_value(json).unwrap();
        let rejection = match device.apps.get(&Uuid::from("app-one")) {
            Some(App::Rejected(r)) => r,
            other => panic!("app-one should be rejected, got {other:?}"),
        };
        assert_eq!(
            rejection.release,
            Uuid::from("c8b48659434e80a8b3adc0c5ad1e347a"),
        );
        assert_eq!(
            rejection.reason,
            "services.main.composition.ports: invalid port number `abc`",
        );
    }

    #[test]
    fn test_rejects_target_service_with_device_missing_container_path() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "app-one": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "c8b48659434e80a8b3adc0c5ad1e347a": {
                            "id": 7,
                            "services": {
                                "main": {
                                    "id": 3,
                                    "image_id": 4,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "devices": ["/dev/ttyUSB0"]
                                    }
                                }
                            }
                        }
                    }
                },
            }
        });

        let device: Device = serde_json::from_value(json).unwrap();
        let rejection = match device.apps.get(&Uuid::from("app-one")) {
            Some(App::Rejected(r)) => r,
            other => panic!("app-one should be rejected, got {other:?}"),
        };
        assert_eq!(
            rejection.release,
            Uuid::from("c8b48659434e80a8b3adc0c5ad1e347a"),
        );
        assert_eq!(
            rejection.reason,
            "services.main.composition.devices[0]: expected `HOST_PATH:CONTAINER_PATH[:CGROUP_PERMISSIONS]` got `/dev/ttyUSB0`",
        );
    }

    #[test]
    fn test_rejects_only_invalid_app_keeping_valid_ones() {
        let json = json!({
            "name": "my-device",
            "apps": {
                "good-app": {
                    "id": 1,
                    "name": "good",
                    "releases": {
                        "rel-good": {
                            "id": 10,
                            "services": {
                                "main": {
                                    "id": 100,
                                    "image_id": 200,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                }
                            }
                        }
                    }
                },
                "bad-app": {
                    "id": 2,
                    "name": "bad",
                    "releases": {
                        "rel-bad": {
                            "id": 11,
                            "services": {
                                "main": {
                                    "id": 101,
                                    "image_id": 201,
                                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                    "composition": {
                                        "command": "echo 'unterminated"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });

        let device: Device = serde_json::from_value(json).unwrap();
        assert_eq!(device.apps.len(), 2);
        assert!(matches!(
            device.apps.get(&Uuid::from("good-app")),
            Some(App::User(_)),
        ));
        let rejection = match device.apps.get(&Uuid::from("bad-app")) {
            Some(App::Rejected(r)) => r,
            other => panic!("bad-app should be rejected, got {other:?}"),
        };
        assert_eq!(rejection.release, Uuid::from("rel-bad"));
        assert!(
            rejection.reason.contains("missing closing quote"),
            "unexpected reason: {}",
            rejection.reason,
        );
    }

    #[test]
    fn test_accepts_single_release_with_volumes_and_networks() {
        let json = json!({
            "release-one": {
                "services": {},
                "networks": {
                    "my-net": {},
                },
                "volumes": {
                    "cache": {},
                    "runtime": {
                        "driver": "local",
                        "driver_opts": {
                            "o": "bind",
                            "type": "none",
                            "device": "/tmp/helios"
                        }
                    }
                }

            }
        });

        let releases: ReleaseMap = serde_json::from_value(json).unwrap();
        assert_eq!(releases.len(), 1);
        assert!(releases.contains_key(&"release-one".into()));
    }

    #[test]
    fn test_rejects_host_os_without_a_hostapp() {
        // use a target from a real hostapp to test
        let json = json!({
            "ea8013b1a82540b59bc8b109b45739ab": {
                "id": 3,
                "name": "generic-aarch64",
                "is_host": true,
                "class": "app",
                "releases": {
                    "c8b48659434e80a8b3adc0c5ad1e347a": {
                        "id": 7,
                        "services": {
                            "kernel-modules-raspberrypi4-64": {
                                "id": 161253,
                                "image_id": 272022,
                                "image": "registry2.balena-staging.com/v2/c247ccd6279ed8f95186da0cf9adea3b@sha256:15ba8034fbffcd3fcbc1e1122a4c5d7cd28e4b99d72cfe5a1a44b0f9d9e2ff90",
                                "environment": {
                                    "RUST_LOG": "helios=trace,helios_store=warn"
                                },
                                "labels": {
                                    "io.balena.image.store": "data",
                                    "io.balena.image.class": "overlay",
                                    "io.balena.image.requires-reboot": "1",
                                    "io.balena.private.updater": "registry2.balena-staging.com/v2/68ff092bda139454aabb0ee7a35b5b77@sha256:bf179e26ac91ed7b6723473a1bf239726225def236e9bdbac20350a3e8fe4778"
                                },
                                "composition": {
                                    "runtime": "extension",
                                    "image": "registry2.balena-staging.com/v2/4e43af0b349df81da7fd9bbd0a44b4b7@sha256:15ba8034fbffcd3fcbc1e1122a4c5d7cd28e4b99d72cfe5a1a44b0f9d9e2ff90",
                                    "labels": {
                                        "io.balena.image.class": "overlay",
                                        "io.balena.image.store": "data",
                                        "io.balena.image.requires-reboot": "1"
                                    },
                                    "profiles": [
                                        "kernel-modules-raspberrypi4-64"
                                    ]
                                }
                            },
                        }
                    }
                }
            }
        });

        let apps: AppMap = serde_json::from_value(json).unwrap();
        assert_eq!(apps.len(), 1);

        let app = apps
            .get(&"ea8013b1a82540b59bc8b109b45739ab".into())
            .unwrap();

        if let App::Rejected(rejected_app) = app {
            assert_eq!(
                rejected_app.reason,
                "hostapp should have a service with `io.balena.image.class=hostapp` label",
            );
        } else {
            panic!("expected hostapp to be rejected");
        }
    }

    #[test]
    fn test_accepts_hostapp_target() {
        // use a target from a real hostapp to test
        let json = json!({
            "ea8013b1a82540b59bc8b109b45739ab": {
                "id": 3,
                "name": "generic-aarch64",
                "is_host": true,
                "class": "app",
                "releases": {
                    "c8b48659434e80a8b3adc0c5ad1e347a": {
                        "id": 7,
                        "services": {
                            "kernel-modules-raspberrypi4-64": {
                                "id": 161253,
                                "image_id": 272022,
                                "image": "registry2.balena-staging.com/v2/c247ccd6279ed8f95186da0cf9adea3b@sha256:15ba8034fbffcd3fcbc1e1122a4c5d7cd28e4b99d72cfe5a1a44b0f9d9e2ff90",
                                "environment": {
                                    "RUST_LOG": "helios=trace,helios_store=warn"
                                },
                                "labels": {
                                    "io.balena.image.store": "data",
                                    "io.balena.image.class": "overlay",
                                    "io.balena.image.requires-reboot": "1",
                                    "io.balena.private.updater": "registry2.balena-staging.com/v2/68ff092bda139454aabb0ee7a35b5b77@sha256:bf179e26ac91ed7b6723473a1bf239726225def236e9bdbac20350a3e8fe4778"
                                },
                                "composition": {
                                    "runtime": "extension",
                                    "image": "registry2.balena-staging.com/v2/4e43af0b349df81da7fd9bbd0a44b4b7@sha256:15ba8034fbffcd3fcbc1e1122a4c5d7cd28e4b99d72cfe5a1a44b0f9d9e2ff90",
                                    "labels": {
                                        "io.balena.image.class": "overlay",
                                        "io.balena.image.store": "data",
                                        "io.balena.image.requires-reboot": "1"
                                    },
                                    "profiles": [
                                        "kernel-modules-raspberrypi4-64"
                                    ]
                                }
                            },
                            "hostapp": {
                                "id": 3,
                                "image_id": 4,
                                "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                                "environment": {},
                                "labels": {
                                    "io.balena.image.store": "root",
                                    "io.balena.private.updater": "registry2.balena-cloud.com/v2/1ccec8773ae44f99ffd90e037820cb3f@sha256:18ed4befff5fe0267bfa7cce5823b80fb00f6ab6a1f476c899ed32b1ac40f110"
                                },
                                "composition": {
                                    "image": "sha256:f7746a3c289a1ba5818ec6dab298ea7a399f15f9459fac9a89b371bec46ad2ac",
                                    "labels": {
                                        "io.balena.image.class": "hostapp",
                                        "io.balena.image.store": "root",
                                        "io.balena.update.requires-reboot": "1",
                                        "io.balena.private.hostapp.board-rev": "7de0f0f"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });

        let apps: AppMap = serde_json::from_value(json).unwrap();
        assert_eq!(apps.len(), 1);

        let app = apps
            .get(&"ea8013b1a82540b59bc8b109b45739ab".into())
            .unwrap();

        if let App::Host(release) = app {
            assert_eq!(
                release.release_uuid,
                "c8b48659434e80a8b3adc0c5ad1e347a".into()
            );
        } else if let App::Rejected(rejected_app) = app {
            panic!("expected hostapp got rejection {}", rejected_app.reason);
        } else {
            panic!("expected hostapp");
        }
    }

    #[test]
    fn test_release_injects_default_network_for_services_without_net_config() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "my-service": {
                    "id": 1,
                    "image": "ubuntu:latest",
                },
                "my-other-service": {
                    "id": 2,
                    "image": "ubuntu:latest",
                    "composition": {
                        "networks": {"my-net": {}}
                    }
                }
            },
            "volumes": {},
            "networks": {
                "my-net": {}
            }
        }))
        .unwrap();

        assert!(release.networks.contains_key("default"));
        assert!(
            release
                .services
                .get("my-service")
                .is_some_and(|svc| svc.composition.networks.contains_key("default"))
        );
        assert!(
            release
                .services
                .get("my-other-service")
                .is_some_and(|svc| !svc.composition.networks.contains_key("default"))
        );
        let default_net = &release.networks["default"];
        assert_eq!(default_net.driver, None);
        assert!(default_net.ipam.is_none());
    }

    #[test]
    fn test_release_rejects_invalid_service_names() {
        for name in ["..", ".", "a/b", "/abs", "", "a b", "-x"] {
            let err = serde_json::from_value::<Release>(json!({
                "services": {
                    name: { "id": 1, "image": "ubuntu:latest", "composition": {} }
                }
            }))
            .unwrap_err();
            assert!(
                err.to_string().contains("invalid service name"),
                "{name:?}: {err}"
            );
        }
    }

    #[test]
    fn rejects_an_app_with_an_invalid_service_name() {
        for (is_host, name) in [(false, "../web"), (true, "a/b")] {
            let value = json!({
                "id": 100, "name": "my-app", "is_host": is_host,
                "releases": { "rel-1": { "services": {
                    name: { "id": 101, "image": "ubuntu:latest", "composition": {} }
                }}}
            });
            let Err(ParseAppError::Reject(rejected)) = parse_app(value) else {
                panic!("expected a rejection for {name:?}")
            };
            assert_eq!(rejected.release, Uuid::from("rel-1"));
            assert!(
                rejected.reason.contains("invalid service name"),
                "{name:?}: {}",
                rejected.reason
            );
        }
    }

    #[test]
    fn test_release_rejects_network_mode_and_networks_together() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "my-service": {
                    "id": 1,
                    "image": "ubuntu:latest",
                    "composition": {
                        "network_mode": "host",
                        "networks": {"my-net": {}}
                    }
                }
            },
            "volumes": {},
            "networks": {"my-net": {}}
        }))
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "service my-service declares mutually exclusive `network_mode` and `networks`"
        );
    }

    #[test]
    fn test_release_network_mode_skips_default_network() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "host-svc": {
                    "id": 1,
                    "image": "ubuntu:latest",
                    "composition": {"network_mode": "host"}
                }
            },
            "volumes": {},
            "networks": {}
        }))
        .unwrap();

        assert!(!release.networks.contains_key("default"));
        let svc = release.services.get("host-svc").unwrap();
        assert!(svc.composition.networks.is_empty());
        assert_eq!(svc.composition.network_mode, Some(NetworkMode::Host));
    }

    #[test]
    fn test_release_preserves_explicit_default_network() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "my-service": {
                    "id": 1,
                    "image": "ubuntu:latest",
                },
            },
            "volumes": {},
            "networks": {
                "default": {
                    "driver": "overlay",
                    "internal": true
                }
            }
        }))
        .unwrap();

        let default_net = &release.networks["default"];
        assert_eq!(default_net.driver, Some("overlay".to_string()));
        assert!(default_net.internal);
    }

    #[test]
    fn test_release_accepts_service_with_volume_mount() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "my-service": {
                    "id": 1,
                    "image": "ubuntu:latest",
                    "composition": {
                        "volumes": ["data:/var/data"]
                    }
                }
            },
            "volumes": {"data": {}},
            "networks": {}
        }))
        .unwrap();

        let svc = release.services.get("my-service").unwrap();
        assert_eq!(svc.composition.volumes.iter().count(), 1);
    }

    #[test]
    fn test_release_rejects_undefined_volume_reference() {
        let err = serde_json::from_value::<Release>(json!({
            "services": {
                "my-service": {
                    "id": 1,
                    "image": "ubuntu:latest",
                    "composition": {
                        "volumes": ["missing:/data"]
                    }
                }
            },
            "volumes": {},
            "networks": {}
        }))
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "service 'my-service' refers to undefined volume missing"
        );
    }

    #[test]
    fn parses_and_sorts_hostapp_overlay_services() {
        let value = json!({
            "id": 200, "name": "generic-aarch64", "is_host": true,
            "releases": { "rel-1": { "services": {
                "hostapp": {
                    "id": 201,
                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                    "labels": { "io.balena.private.updater": "registry2.balena-cloud.com/v2/1ccec8773ae44f99ffd90e037820cb3f@sha256:18ed4befff5fe0267bfa7cce5823b80fb00f6ab6a1f476c899ed32b1ac40f110" },
                    "composition": { "labels": {
                        "io.balena.image.class": "hostapp",
                        "io.balena.private.hostapp.board-rev": "rev-1"
                    }}
                },
                "kernel-modules": {
                    "id": 202,
                    "image": "registry2.balena-cloud.com/v2/aabbccddeeff00112233445566778899@sha256:abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
                    "labels": {},
                    "composition": { "runtime": "extension", "labels": {
                        "io.balena.image.class": "overlay",
                        "io.balena.update.requires-reboot": "1"
                    }}
                },
                "a-modules": {
                    "id": 203,
                    "image": "registry2.balena-cloud.com/v2/00112233445566778899aabbccddeeff@sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
                    "labels": {},
                    "composition": { "runtime": "extension", "labels": {
                        "io.balena.image.class": "overlay"
                    }}
                }
            }}}
        });
        let app = parse_app(value).unwrap();
        let App::Host(release) = app else {
            panic!("expected hostapp")
        };
        // Order is not part of the contract: the state model keys overlays by
        // name, so only the set matters.
        let mut names: Vec<&str> = release.overlays.iter().map(|o| o.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["a-modules", "kernel-modules"]);
    }

    #[test]
    fn parses_the_runtime_an_overlay_service_asks_for() {
        let value = json!({
            "id": 200, "name": "generic-aarch64", "is_host": true,
            "releases": { "rel-1": { "services": {
                "hostapp": {
                    "id": 201,
                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                    "labels": { "io.balena.private.updater": "registry2.balena-cloud.com/v2/1ccec8773ae44f99ffd90e037820cb3f@sha256:18ed4befff5fe0267bfa7cce5823b80fb00f6ab6a1f476c899ed32b1ac40f110" },
                    "composition": { "labels": {
                        "io.balena.image.class": "hostapp",
                        "io.balena.private.hostapp.board-rev": "rev-1"
                    }}
                },
                "kernel-modules": {
                    "id": 202,
                    "image": "registry2.balena-cloud.com/v2/aabbccddeeff00112233445566778899@sha256:abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
                    "labels": {},
                    "composition": {
                        "runtime": "foo",
                        "labels": { "io.balena.image.class": "overlay" }
                    }
                }
            }}}
        });
        let App::Host(release) = parse_app(value).unwrap() else {
            panic!("expected hostapp")
        };
        assert_eq!(release.overlays[0].runtime, "foo");
    }

    #[test]
    fn rejects_an_overlay_service_that_names_no_runtime() {
        // The activation container only runs under the extension runtime, so
        // a release that leaves it out can never deploy. Rejecting it here
        // reports the omission instead of an activation failure on the device.
        let value = json!({
            "id": 200, "name": "generic-aarch64", "is_host": true,
            "releases": { "rel-1": { "services": {
                "hostapp": {
                    "id": 201,
                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                    "labels": { "io.balena.private.updater": "registry2.balena-cloud.com/v2/1ccec8773ae44f99ffd90e037820cb3f@sha256:18ed4befff5fe0267bfa7cce5823b80fb00f6ab6a1f476c899ed32b1ac40f110" },
                    "composition": { "labels": {
                        "io.balena.image.class": "hostapp",
                        "io.balena.private.hostapp.board-rev": "rev-1"
                    }}
                },
                "a-modules": {
                    "id": 203,
                    "image": "registry2.balena-cloud.com/v2/00112233445566778899aabbccddeeff@sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
                    "labels": {},
                    "composition": { "labels": {
                        "io.balena.image.class": "overlay"
                    }}
                }
            }}}
        });
        let Err(ParseAppError::Reject(rejected)) = parse_app(value) else {
            panic!("expected a rejection")
        };
        assert_eq!(rejected.release, Uuid::from("rel-1"));
        assert_eq!(
            rejected.reason,
            "overlay service 'a-modules' should name the runtime it runs under"
        );
    }

    #[test]
    fn parses_a_hostapp_release_without_overlays() {
        // Every hostapp release built before overlays existed carries the
        // hostapp service alone. That payload stays valid: it parses to a
        // release with no overlays, never a rejection.
        let value = json!({
            "id": 200, "name": "generic-aarch64", "is_host": true,
            "releases": { "rel-1": { "services": {
                "hostapp": {
                    "id": 201,
                    "image": "registry2.balena-cloud.com/v2/8a961e0325a37441f33091743fa40a4c@sha256:0f3169ee8672222eb775b032cb3b2d06ef8eafa23a970643052bb67ac1fc5cd9",
                    "labels": { "io.balena.private.updater": "registry2.balena-cloud.com/v2/1ccec8773ae44f99ffd90e037820cb3f@sha256:18ed4befff5fe0267bfa7cce5823b80fb00f6ab6a1f476c899ed32b1ac40f110" },
                    "composition": { "labels": {
                        "io.balena.image.class": "hostapp",
                        "io.balena.private.hostapp.board-rev": "rev-1"
                    }}
                }
            }}}
        });
        let app = parse_app(value).unwrap();
        let App::Host(release) = app else {
            panic!("expected hostapp")
        };
        assert_eq!(release.hostapp.board_rev, "rev-1");
        assert!(release.overlays.is_empty());
    }

    #[test]
    fn test_release_accepts_service_with_bind_and_tmpfs_mounts() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "my-service": {
                    "id": 1,
                    "image": "ubuntu:latest",
                    "composition": {
                        "volumes": [
                            "/etc/machine-id:/etc/machine-id",
                            {"type": "tmpfs", "target": "/tmp"}
                        ]
                    }
                }
            },
            "volumes": {},
            "networks": {}
        }))
        .unwrap();

        let svc = release.services.get("my-service").unwrap();
        assert_eq!(svc.composition.volumes.iter().count(), 2);
    }

    #[test]
    fn test_release_accepts_depends_on_short_and_long_form() {
        let release: Release = serde_json::from_value(json!({
            "services": {
                "web": {
                    "id": 1, "image": "ubuntu:latest",
                    "composition": {"depends_on": {"db": {"condition": "service_healthy"}}}
                },
                "db": {
                    "id": 2, "image": "ubuntu:latest",
                    "composition": {"depends_on": ["migrate"]}
                },
                "migrate": {"id": 3, "image": "ubuntu:latest"}
            },
            "volumes": {}, "networks": {}
        }))
        .unwrap();
        assert_eq!(release.services.len(), 3);
        assert_eq!(
            release.services["web"]
                .composition
                .depends_on
                .get("db")
                .unwrap()
                .condition,
            DependsOnCondition::ServiceHealthy
        );
        assert_eq!(
            release.services["db"]
                .composition
                .depends_on
                .get("migrate")
                .unwrap()
                .condition,
            DependsOnCondition::ServiceStarted
        );
    }
}
