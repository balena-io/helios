use std::collections::BTreeSet;
use std::time::Duration;

use mahler::state::State;
use serde::{Deserialize, Serialize};

use crate::contracts::ServiceContract;
use crate::labels::LABEL_SERVICE_ID;

pub use crate::oci::Health;
use crate::oci::{
    self, BindPropagation, Cgroup, ContainerConfig, DateTime, DeviceMapping, Healthcheck, IpcMode,
    LocalContainer, Mount, NetworkMode, NetworkSettings, PidMode, PortMapping, PortProtocol,
    RestartPolicy, TmpfsOptions, Ulimit,
};
use crate::remote_model::{
    BindPropagation as RemoteBindPropagation, ByteSize, Cgroup as RemoteCgroup, DurationMicros,
    DurationNanos, DurationSecs, IpcMode as RemoteIpcMode, Mount as RemoteMount,
    NetworkMode as RemoteNetworkMode, PidMode as RemotePidMode, PortProtocol as RemotePortProtocol,
    RestartPolicy as RemoteRestartPolicy, Service as RemoteServiceTarget,
    TmpfsOptions as RemoteTmpfsOptions,
};

use super::image::ImageRef;

mod config;
mod depends_on;
mod update_strategy;

pub use config::*;
pub use depends_on::*;
pub use update_strategy::*;

use config::LABEL_DEPENDS_ON;

/// The container runtime status. This is a simplified state over what the container engine returns
///
/// `Stopped` carries the exit code of the main process, so it cannot be read for a
/// container that has not exited.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(tag = "status", content = "exit_code", rename_all = "lowercase")]
pub enum ContainerStatus {
    #[default]
    Created,
    Running,
    Stopping,
    Stopped(i64),
    Dead,
}

impl From<oci::ContainerStatus> for ContainerStatus {
    fn from(value: oci::ContainerStatus) -> Self {
        use oci::ContainerStatus::*;
        match value {
            Created => Self::Created,
            Running => Self::Running,
            Stopped(exit_code) => Self::Stopped(exit_code),
            // A user service that could not exec still reports as created;
            // only the overlay path reads the distinction so far.
            Failed(_) => Self::Created,
            Dead => Self::Dead,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct Container {
    pub name: String,
    pub created: DateTime,
    #[serde(flatten)]
    pub status: ContainerStatus,
    #[serde(default)]
    pub health: Health,
    /// How long the healthcheck can take to resolve. Read from the engine, as
    /// the healthcheck may come from the image. `None` without a healthcheck,
    /// where a health condition fails rather than waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_timeout: Option<Duration>,
}

impl Container {
    /// A mock container summary to use as part of planning tasks.
    pub fn mock() -> Self {
        Self {
            name: String::default(),
            created: DateTime::default(),
            status: ContainerStatus::Created,
            health: Health::None,
            health_timeout: None,
        }
    }
}

impl<N> From<&LocalContainer<N>> for Container {
    fn from(container: &LocalContainer<N>) -> Self {
        let oci::ContainerState {
            status,
            created,
            health,
            ..
        } = container.state.clone();

        Container {
            name: container.name.clone(),
            status: status.into(),
            created,
            health,
            // past the point the engine would declare the container
            // unhealthy, the healthcheck is not going to resolve
            health_timeout: container
                .config
                .healthcheck
                .as_ref()
                .map(Healthcheck::time_to_unhealthy),
        }
    }
}

#[derive(State, Debug, Clone)]
#[mahler(derive(PartialEq, Eq))]
pub struct Service {
    /// Service ID on the remote backend
    pub id: u32,

    /// Service container state
    #[mahler(internal)]
    pub oci: Option<Container>,

    /// Flag to indicate that the service container is being
    /// created
    #[mahler(internal, default)]
    pub installing: bool,

    /// Flag to indicate that the service has been started.
    ///
    /// A service is considered started once the restart policy of
    /// the engine takes place, i.e. after the service has successfully started
    /// at least once
    #[mahler(default)]
    pub started: bool,

    /// Service image URI
    pub image: ImageRef,

    /// Service configuration
    #[mahler(default)]
    pub config: ServiceConfig,

    /// Ordering dependencies on other services in the same release.
    #[mahler(default)]
    pub depends_on: DependsOn,

    /// How the service is replaced by its counterpart in a new release
    #[mahler(default)]
    pub update_strategy: UpdateStrategy,

    /// The contract the service requires of the device
    ///
    /// XXX: this only exists on the target and is removed on validation.
    /// It should not take part on planning.
    pub contract: Option<ServiceContract>,
}

impl From<Service> for ServiceTarget {
    fn from(svc: Service) -> Self {
        let Service {
            id,
            image,
            config,
            started,
            depends_on,
            update_strategy,
            ..
        } = svc;
        ServiceTarget {
            id,
            image,
            config,
            started,
            depends_on,
            update_strategy,
            contract: None,
        }
    }
}

impl From<RemoteServiceTarget> for ServiceTarget {
    fn from(service: RemoteServiceTarget) -> Self {
        let RemoteServiceTarget {
            id,
            image,
            labels,
            environment,
            composition,
            contract,
            update_strategy,
        } = service;

        // merge the composition labels with the top level service labels
        // giving priority to the latter
        let labels = composition.labels.into_iter().chain(labels).collect();

        let depends_on: DependsOn = composition.depends_on.into();

        // merge the composition environment with the top level service environment
        // giving priority to the latter
        let environment = composition
            .environment
            .into_iter()
            .chain(environment)
            .collect();

        // convert the composition command and entrypoint to a Vec
        let command = composition.command.map(|cmd| cmd.into_iter().collect());
        let entrypoint = composition.entrypoint.map(|e| e.into_iter().collect());

        // convert the restart policy
        let restart_policy = match composition.restart {
            RemoteRestartPolicy::No => RestartPolicy::No,
            RemoteRestartPolicy::Always => RestartPolicy::Always,
            RemoteRestartPolicy::OnFailure { max_retries } => RestartPolicy::OnFailure {
                max_retries: Some(max_retries),
            },
            RemoteRestartPolicy::UnlessStopped => RestartPolicy::UnlessStopped,
        };

        // convert the service networks (already priority-sorted from remote model)
        let networks = composition
            .networks
            .into_iter()
            .map(|(name, config)| {
                let endpoint = config
                    .map(|c| NetworkSettings {
                        aliases: c.aliases,
                        ipv4_address: c.ipv4_address,
                        ipv6_address: c.ipv6_address,
                        link_local_ips: c.link_local_ips,
                        mac_address: c.mac_address,
                        driver_opts: c.driver_opts,
                        gw_priority: c.gw_priority.map(|p| p as i64),
                    })
                    .unwrap_or_default();
                (name, endpoint)
            })
            .collect();

        let network_mode = composition.network_mode.map(|m| match m {
            RemoteNetworkMode::None => NetworkMode::None,
            RemoteNetworkMode::Host => NetworkMode::Host,
            RemoteNetworkMode::Bridge => NetworkMode::Bridge,
            // kept as the service name here, `into_oci_config` resolves it to the
            // container the release gave that service
            RemoteNetworkMode::Service(name) => NetworkMode::Service(name),
        });

        let ipc = composition.ipc.map(|m| match m {
            RemoteIpcMode::Shareable => IpcMode::Shareable,
            RemoteIpcMode::None => IpcMode::None,
            RemoteIpcMode::Host => IpcMode::Host,
            // kept as the service name here, `Container::create` resolves it to the
            // container the release gave that service
            RemoteIpcMode::Service(name) => IpcMode::Service(name),
        });

        let pid = composition.pid.map(|m| match m {
            RemotePidMode::Host => PidMode::Host,
            // kept as the service name here, `Container::create` resolves it to the
            // container the release gave that service
            RemotePidMode::Service(name) => PidMode::Service(name),
        });

        // Convert the service mounts. Collecting into a `BTreeSet` canonicalizes
        // the order, so reorderings in the remote composition don't propagate.
        let volumes: BTreeSet<Mount> = composition
            .volumes
            .into_iter()
            .map(|m| match m {
                RemoteMount::Volume(v) => Mount::Volume {
                    target: v.target,
                    source: v.source,
                    read_only: v.read_only,
                    nocopy: v.nocopy,
                    subpath: v.subpath,
                },
                RemoteMount::Bind(b) => Mount::Bind {
                    target: b.target,
                    source: b.source,
                    read_only: b.read_only,
                    propagation: b
                        .propagation
                        .map(|p| match p {
                            RemoteBindPropagation::Private => BindPropagation::Private,
                            RemoteBindPropagation::Rprivate => BindPropagation::Rprivate,
                            RemoteBindPropagation::Shared => BindPropagation::Shared,
                            RemoteBindPropagation::Rshared => BindPropagation::Rshared,
                            RemoteBindPropagation::Slave => BindPropagation::Slave,
                            RemoteBindPropagation::Rslave => BindPropagation::Rslave,
                        })
                        .unwrap_or_default(),
                    create_host_path: b.create_host_path,
                },
                RemoteMount::Tmpfs(t) => Mount::Tmpfs {
                    target: t.target,
                    size: t.size,
                    mode: t.mode,
                },
            })
            .collect();

        // Convert the published ports.
        let ports = composition
            .ports
            .into_iter()
            .map(|p| PortMapping {
                target: p.target,
                published: p.published,
                host_ip: p.host_ip,
                protocol: match p.protocol {
                    RemotePortProtocol::Tcp => PortProtocol::Tcp,
                    RemotePortProtocol::Udp => PortProtocol::Udp,
                },
            })
            .collect();

        ServiceTarget {
            id,
            image: image.into(),
            started: true,
            depends_on,
            update_strategy: update_strategy.into(),
            contract: contract.map(ServiceContract::from),
            config: ServiceConfig(ContainerConfig {
                annotations: composition.annotations.into(),
                cgroup: composition.cgroup.map(|c| match c {
                    RemoteCgroup::Host => Cgroup::Host,
                    RemoteCgroup::Private => Cgroup::Private,
                }),
                cgroup_parent: composition.cgroup_parent,
                command,
                cpuset: composition.cpuset,
                cpu_rt_period: composition
                    .cpu_rt_period
                    .map(DurationMicros::to_i64)
                    .unwrap_or(0),
                cpu_rt_runtime: composition
                    .cpu_rt_runtime
                    .map(DurationMicros::to_i64)
                    .unwrap_or(0),
                cpu_shares: composition.cpu_shares.unwrap_or(0),
                cap_add: composition.cap_add.unwrap_or_default(),
                cap_drop: composition.cap_drop.unwrap_or_default(),
                group_add: composition.group_add.unwrap_or_default(),
                security_opt: composition.security_opt.unwrap_or_default(),
                device_cgroup_rules: composition.device_cgroup_rules.unwrap_or_default(),
                devices: composition
                    .devices
                    .unwrap_or_default()
                    .into_iter()
                    .map(|d| DeviceMapping {
                        source: d.source,
                        target: d.target,
                        permissions: d.permissions,
                    })
                    .collect(),
                dns: composition.dns.unwrap_or_default(),
                dns_opt: composition.dns_opt.unwrap_or_default(),
                dns_search: composition.dns_search.unwrap_or_default(),
                domainname: composition.domainname,
                entrypoint,
                environment,
                extra_hosts: composition.extra_hosts.unwrap_or_default(),
                sysctls: composition.sysctls.unwrap_or_default(),
                tmpfs: composition
                    .tmpfs
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(path, RemoteTmpfsOptions { mode, uid, gid })| {
                        (path, TmpfsOptions { mode, uid, gid })
                    })
                    .collect(),
                hostname: composition.hostname,
                init: composition.init,
                ipc,
                labels,
                mem_limit: composition.mem_limit.map(ByteSize::to_bytes).unwrap_or(0),
                mem_reservation: composition
                    .mem_reservation
                    .map(ByteSize::to_bytes)
                    .unwrap_or(0),
                // Compose ships fractional CPU; engine takes nano-CPUs. The
                // value is validated at deserialization time, so a plain cast
                // is safe here. Round to nearest to avoid drift on values like
                // `0.3` whose binary f64 representation is slightly below the
                // rational.
                nano_cpus: composition
                    .cpus
                    .map(|c| (c * 1_000_000_000.0).round() as i64)
                    .unwrap_or(0),
                oom_score_adj: composition.oom_score_adj,
                pid,
                pids_limit: composition.pids_limit,
                ulimits: composition
                    .ulimits
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(name, u)| {
                        (
                            name,
                            Ulimit {
                                soft: u.soft,
                                hard: u.hard,
                            },
                        )
                    })
                    .collect(),
                privileged: composition.privileged,
                read_only: composition.read_only,
                restart_policy,
                runtime: composition.runtime,
                shm_size: composition.shm_size.map(ByteSize::to_bytes),
                stop_grace_period: composition.stop_grace_period.map(DurationSecs::to_i64),
                stop_signal: composition.stop_signal,
                tty: composition.tty,
                user: composition.user,
                userns_mode: composition.userns_mode,
                uts: composition.uts,
                working_dir: composition.working_dir,
                networks,
                network_mode,
                volumes,
                ports,
                healthcheck: composition.healthcheck.and_then(|h| {
                    // If healthcheck: {}, collapse to None to allow
                    // the service to inherit the image's HEALTHCHECK
                    let hc = Healthcheck {
                        test: h.test,
                        interval: h.interval.map(DurationNanos::to_i64),
                        timeout: h.timeout.map(DurationNanos::to_i64),
                        start_period: h.start_period.map(DurationNanos::to_i64),
                        start_interval: h.start_interval.map(DurationNanos::to_i64),
                        retries: h.retries,
                    };
                    (!hc.is_empty()).then_some(hc)
                }),
            }),
        }
    }
}

impl<N> From<LocalContainer<N>> for Service {
    fn from(mut container: LocalContainer<N>) -> Self {
        // Parse the service id from the container labels, assume 0 if no id exists
        let id: u32 = container
            .config
            .labels
            .remove(LABEL_SERVICE_ID)
            .and_then(|id| id.parse().ok())
            .unwrap_or(0);

        // Reconstruct depends_on from label. A malformed value
        // is treated as absent.
        let depends_on: DependsOn = container
            .config
            .labels
            .remove(LABEL_DEPENDS_ON)
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        // the user labels stay on the container, so the strategy is read
        // from them as for the target
        let update_strategy = UpdateStrategy::from_labels(&container.config.labels);

        let image = ImageRef::Id(container.image.clone());
        let container_summary = Container::from(&container);

        // the service is considered started after the engine policy takes over
        // for now this just means that the container status is different than `Created`
        // FIXME: we probably want to handle the host/network manager race condition
        // like we do in https://github.com/balena-os/balena-supervisor/blob/5aa64126ab059505b6456cd9b170a3d609db4b75/src/compose/app.ts#L763-L776
        let started = container_summary.status != ContainerStatus::Created;
        let config = ServiceConfig::from(container.config);

        Self {
            id,
            oci: Some(container_summary),
            image,
            installing: false,
            started,
            config,
            depends_on,
            update_strategy,
            contract: None,
        }
    }
}
