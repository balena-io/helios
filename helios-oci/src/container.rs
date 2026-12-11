use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use bollard::{
    config::{
        ContainerInspectResponse, ContainerStateStatusEnum, EndpointIpamConfig, EndpointSettings,
        HealthStatusEnum, NetworkingConfig, RestartPolicyNameEnum,
    },
    container::LogOutput,
    exec::{CreateExecOptions, StartExecResults},
    models::{
        ContainerCreateBody, ContainerUpdateBody, MountBindOptions,
        MountBindOptionsPropagationEnum, MountTmpfsOptions, MountType, MountVolumeOptions,
    },
    query_parameters::{
        CreateContainerOptions, DownloadFromContainerOptions, EventsOptions, ListContainersOptions,
        RemoveContainerOptions, RenameContainerOptions,
    },
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tokio_stream::{Stream, StreamExt};

use super::datetime::DateTime;
use super::ports::{PortMapping, from_oci_port_map, to_oci_port_maps};
use super::util::types::{Environment, ImageUri};
use super::{Client, Error, LocalNamespace, Namespace, NoNamespace, Result, WithContext};

#[derive(Debug, Clone)]
pub struct Container<'a, N> {
    client: &'a Client,
    __: std::marker::PhantomData<N>,
}

impl<'a, N> Container<'a, N> {
    pub fn new(client: &'a Client) -> Self {
        Self {
            client,
            __: std::marker::PhantomData::<N>,
        }
    }
}

/// Engine actions that may change the observable state of a container.
///
/// Exec actions are deliberately left out: healthcheck probes run as execs, so
/// including them would report a change on every probe.
///
/// See: https://docs.docker.com/reference/cli/docker/system/events/#object-types
const STATE_ACTIONS: [&str; 10] = [
    "create",
    "start",
    "restart",
    "die",
    "kill",
    "stop",
    "destroy",
    "pause",
    "unpause",
    "health_status",
];

impl Container<'_, NoNamespace> {
    /// Create a temporary container from the given image
    ///
    /// This is only meant to get access to the container files and not to be started
    pub async fn create_tmp(&self, name: &str, image: &ImageUri) -> Result<String> {
        self.create(
            name,
            NoNamespace,
            image,
            ContainerConfig {
                command: Some(vec!["/bin/false".to_string()]),
                ..Default::default()
            },
        )
        .await
    }
}

impl<N: Namespace> Container<'_, N> {
    /// Returns the list of container ids on the server
    /// matching the given labels
    ///
    /// Use in combination with [`Container::inspect`] to get the container
    /// information
    pub async fn list_with_labels(&self, labels: Vec<&str>) -> Result<Vec<String>> {
        let mut filters = HashMap::new();
        filters.insert(
            "label".to_string(),
            labels.into_iter().map(|s| s.to_owned()).collect(),
        );

        let opts = ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..Default::default()
        };

        let res = self.client.inner().list_containers(Some(opts)).await;

        let container_list = res.map_err(Error::with_context("failed to list containers"))?;

        // find all
        Ok(container_list
            .into_iter()
            .flat_map(|c| c.names.into_iter().flatten())
            .map(|n| n.trim_start_matches('/').to_string())
            .collect())
    }

    /// Returns low-level information about a container.
    pub async fn inspect(&self, id: &str) -> Result<LocalContainer<N>> {
        let container_info = self
            .client
            .inner()
            .inspect_container(id, None)
            .await
            .map_err(|e| Error::from(e).context(format!("failed to inspect container '{id}'")))?;

        let container = container_info
            .try_into()
            .with_context(|| format!("failed to inspect container '{id}'"))?;

        Ok(container)
    }

    /// Stream the state changes the engine reports for the given container.
    ///
    /// Only the action name is yielded: the engine reports the resulting state
    /// on inspect, so the stream serves as a signal to re-read it. The stream
    /// ends when the connection to the engine closes.
    pub fn watch(&self, id: &str) -> impl Stream<Item = Result<String>> + use<N> {
        let filters = HashMap::from([
            ("type".to_owned(), vec!["container".to_owned()]),
            ("container".to_owned(), vec![id.to_owned()]),
            (
                "event".to_owned(),
                STATE_ACTIONS.map(str::to_owned).to_vec(),
            ),
        ]);

        let id = id.to_owned();
        self.client
            .inner()
            .events(Some(EventsOptions {
                filters: Some(filters),
                ..Default::default()
            }))
            .map(move |res| {
                res.map(|event| event.action.unwrap_or_default())
                    .map_err(|e| {
                        Error::from(e).context(format!("failed to watch container '{id}'"))
                    })
            })
    }

    /// Create the container with the passed options
    ///
    /// Returns the identifier (name) of the newly created container
    pub async fn create(
        &self,
        service: &str,
        namespace: impl Into<N>,
        image: &str,
        mut config: ContainerConfig,
    ) -> Result<String> {
        let namespace = namespace.into();
        let id = namespace.to_identifier(service);
        let options = Some(CreateContainerOptions {
            name: Some(id.clone()),
            platform: String::from(""),
        });

        resolve_service_references(&mut config, &namespace);

        let mut config: ContainerCreateBody = config.into();
        config.image = Some(image.to_string());

        // TODO: add networking and host config which should be passed as arguments to this
        // function

        match self.client.inner().create_container(options, config).await {
            Ok(_) => Ok(id),
            // container already exists, ignore
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 409, ..
            }) => Ok(id),
            Err(e) => Err(Error::from(e).context(format!("failed to create container {service}"))),
        }
    }

    /// Start the container with the given name
    pub async fn start(&self, name: &str) -> Result<()> {
        match self.client.inner().start_container(name, None).await {
            Ok(_) => Ok(()),
            // service already running, ignore
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 304, ..
            }) => Ok(()),
            Err(e) => Err(Error::from(e).context(format!("failed to start container {name}"))),
        }
    }

    /// Block until the container exits and return its exit code.
    ///
    /// bollard reports a non-zero exit as `DockerContainerWaitError` rather than
    /// a normal stream item, so both encodings are normalized back to the exit
    /// code here and the caller decides what a non-zero code means.
    pub async fn wait(&self, id: &str) -> Result<i64> {
        let mut stream = self
            .client
            .inner()
            .wait_container(id, None::<bollard::query_parameters::WaitContainerOptions>);
        match stream.next().await {
            Some(Ok(resp)) => Ok(resp.status_code),
            Some(Err(bollard::errors::Error::DockerContainerWaitError { code, .. })) => Ok(code),
            Some(Err(e)) => {
                Err(Error::from(e).context(format!("failed to wait for container '{id}'")))
            }
            None => Err(Error::from(format!(
                "container '{id}' exited without a wait status"
            ))),
        }
    }

    /// Stop the container with the given name
    pub async fn stop(&self, name: &str) -> Result<()> {
        match self.client.inner().stop_container(name, None).await {
            Ok(_) => Ok(()),
            // service already stopped, ignore
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 304, ..
            }) => Ok(()),
            Err(e) => Err(Error::from(e).context(format!("failed to stop container {name}"))),
        }
    }

    /// Clear the restart policy of the container, so the engine does not bring it
    /// back after a reboot
    pub async fn clear_restart_policy(&self, id: &str) -> Result<()> {
        let config = ContainerUpdateBody {
            restart_policy: Some(bollard::models::RestartPolicy {
                name: Some(RestartPolicyNameEnum::NO),
                maximum_retry_count: None,
            }),
            ..Default::default()
        };
        self.client
            .inner()
            .update_container(id, config)
            .await
            .map_err(Error::from)
            .with_context(|| format!("failed to clear restart policy of container {id}"))
    }

    /// Rename the container with the given name
    async fn rename(&self, id: &str, new_name: &str) -> Result<()> {
        self.client
            .inner()
            .rename_container(
                id,
                RenameContainerOptions {
                    name: new_name.to_owned(),
                },
            )
            .await
            .map_err(Error::from)
            .with_context(|| format!("failed to rename container {id}"))?;

        Ok(())
    }

    /// Migrate a container to a new namespace
    pub async fn migrate(
        &self,
        id: &str,
        service: &str,
        namespace: impl Into<N>,
    ) -> Result<String> {
        let new_name = namespace.into().to_identifier(service);
        self.rename(id, &new_name).await?;
        Ok(new_name)
    }

    /// Remove a stopped container
    pub async fn remove(&self, id: &str) -> Result<()> {
        match self
            .client
            .inner()
            .remove_container(
                id,
                Some(RemoveContainerOptions {
                    v: true,
                    ..Default::default()
                }),
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(()),
            Err(e) => Err(Error::from(e).context(format!("failed to remove container {id}"))),
        }
    }

    /// Reads a container directory contents into an array of bytes using tar representation
    pub async fn read_from(&self, id: &str, container_path: &str) -> Result<Vec<u8>> {
        let mut stream = self.client.inner().download_from_container(
            id,
            Some(DownloadFromContainerOptions {
                path: container_path.to_owned(),
            }),
        );

        let mut archive = Vec::new();
        while let Some(res) = stream.next().await {
            match res {
                Ok(chunk) => archive.extend_from_slice(&chunk),
                Err(e) => {
                    return Err(Error::from(e).context(format!(
                        "failed to read {container_path} from container {id}"
                    )));
                }
            }
        }

        Ok(archive)
    }

    /// Run a command inside an existing container, returning its captured
    /// output and exit code.
    pub async fn exec(&self, id: &str, cmd: &[&str], env: &[&str]) -> Result<ExecOutput> {
        let exec = self
            .client
            .inner()
            .create_exec(
                id,
                CreateExecOptions {
                    cmd: Some(cmd.iter().map(|s| s.to_string()).collect()),
                    env: Some(env.iter().map(|s| s.to_string()).collect()),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                Error::from(e).context(format!("failed to create exec in container {id}"))
            })?;

        let mut stdout = String::new();
        let mut stderr = String::new();

        if let StartExecResults::Attached { mut output, .. } = self
            .client
            .inner()
            .start_exec(&exec.id, None)
            .await
            .map_err(|e| {
                Error::from(e).context(format!("failed to start exec in container {id}"))
            })?
        {
            while let Some(res) = output.next().await {
                let chunk = res.map_err(|e| {
                    Error::from(e)
                        .context(format!("failed to read exec output from container {id}"))
                })?;
                match chunk {
                    LogOutput::StdOut { message } => {
                        stdout.push_str(&String::from_utf8_lossy(&message))
                    }
                    LogOutput::StdErr { message } => {
                        stderr.push_str(&String::from_utf8_lossy(&message))
                    }
                    _ => {}
                }
            }
        }

        let exit_code = self
            .client
            .inner()
            .inspect_exec(&exec.id)
            .await
            .map_err(|e| {
                Error::from(e).context(format!("failed to inspect exec in container {id}"))
            })?
            .exit_code
            .ok_or_else(|| format!("failed to get exit code for exec in container {id}"))?;

        Ok(ExecOutput {
            stdout,
            stderr,
            exit_code,
        })
    }
}

/// Captured output of a command run via [`Container::exec`].
#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i64,
}

// by ref in order to clone only what's necessary to build LocalImage.
impl<N> TryFrom<ContainerInspectResponse> for LocalContainer<N> {
    type Error = Error;

    fn try_from(value: ContainerInspectResponse) -> Result<Self> {
        let image = value.image.ok_or("container image ID should not be nil")?;
        let name = value
            .name
            .ok_or("container name should not be nil")?
            .trim_start_matches('/')
            .to_owned();

        // Gather the host config fields from the engine
        // while filtering out the default values such as "" / 0.
        let mut host_config = value.host_config;
        let annotations = host_config
            .as_mut()
            .and_then(|hc| hc.annotations.take())
            .unwrap_or_default();
        let cgroup = host_config
            .as_mut()
            .and_then(|hc| hc.cgroupns_mode.take())
            .filter(|mode| *mode != bollard::models::HostConfigCgroupnsModeEnum::EMPTY)
            .map(Cgroup::from);
        let cgroup_parent = host_config
            .as_mut()
            .and_then(|hc| hc.cgroup_parent.take())
            .filter(|s| !s.is_empty());
        let cpuset = host_config
            .as_mut()
            .and_then(|hc| hc.cpuset_cpus.take())
            .filter(|s| !s.is_empty());
        let cpu_rt_period = host_config
            .as_mut()
            .and_then(|hc| hc.cpu_realtime_period.take())
            .unwrap_or(0);
        let cpu_rt_runtime = host_config
            .as_mut()
            .and_then(|hc| hc.cpu_realtime_runtime.take())
            .unwrap_or(0);
        let cpu_shares = host_config
            .as_mut()
            .and_then(|hc| hc.cpu_shares.take())
            .unwrap_or(0);
        let cap_add = host_config
            .as_mut()
            .and_then(|hc| hc.cap_add.take())
            .unwrap_or_default();
        let cap_drop = host_config
            .as_mut()
            .and_then(|hc| hc.cap_drop.take())
            .unwrap_or_default();
        let group_add = host_config
            .as_mut()
            .and_then(|hc| hc.group_add.take())
            .unwrap_or_default();
        let security_opt = host_config
            .as_mut()
            .and_then(|hc| hc.security_opt.take())
            .unwrap_or_default();
        let device_cgroup_rules = host_config
            .as_mut()
            .and_then(|hc| hc.device_cgroup_rules.take())
            .unwrap_or_default();
        let mut devices: Vec<DeviceMapping> = host_config
            .as_mut()
            .and_then(|hc| hc.devices.take())
            .unwrap_or_default()
            .into_iter()
            .map(DeviceMapping::from)
            .collect();
        // Sort by target so the serialized form is stable regardless of the
        // order of the devices reported by the engine
        devices.sort_by(|a, b| a.target.cmp(&b.target));
        let dns = host_config
            .as_mut()
            .and_then(|hc| hc.dns.take())
            .unwrap_or_default();
        let dns_opt = host_config
            .as_mut()
            .and_then(|hc| hc.dns_options.take())
            .unwrap_or_default();
        let dns_search = host_config
            .as_mut()
            .and_then(|hc| hc.dns_search.take())
            .unwrap_or_default();
        // Engine reports each entry as `host:ip`; split on the first `:` so
        // IPv6 addresses remain untouched.
        let extra_hosts = host_config
            .as_mut()
            .and_then(|hc| hc.extra_hosts.take())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|entry| {
                entry
                    .split_once(':')
                    .map(|(host, ip)| (host.to_string(), ip.to_string()))
            })
            .collect::<HashMap<_, _>>();
        let sysctls = host_config
            .as_mut()
            .and_then(|hc| hc.sysctls.take())
            .unwrap_or_default();
        let init = host_config.as_mut().and_then(|hc| hc.init.take());
        let ipc = host_config
            .as_mut()
            .and_then(|hc| hc.ipc_mode.take())
            .filter(|m| !m.is_empty())
            .map(IpcMode::from);
        let pid = host_config
            .as_mut()
            .and_then(|hc| hc.pid_mode.take())
            .filter(|m| !m.is_empty())
            .map(PidMode::from);
        // Only the modes that displace user networks. Docker reports the network
        // name here for a user network, which cannot hold a colon.
        let network_mode = host_config
            .as_mut()
            .and_then(|hc| hc.network_mode.take())
            .and_then(|m| match NetworkMode::from(m) {
                mode @ (NetworkMode::None
                | NetworkMode::Host
                | NetworkMode::Bridge
                | NetworkMode::Container(_)) => Some(mode),
                _ => None,
            });
        let privileged = host_config
            .as_mut()
            .and_then(|hc| hc.privileged.take())
            .unwrap_or_default();
        let read_only = host_config
            .as_mut()
            .and_then(|hc| hc.readonly_rootfs.take())
            .unwrap_or_default();
        let restart_policy = host_config
            .as_mut()
            .and_then(|hc| hc.restart_policy.take())
            .and_then(|rp| {
                use RestartPolicyNameEnum;
                rp.name.as_ref().map(|name| match name {
                    RestartPolicyNameEnum::NO | RestartPolicyNameEnum::EMPTY => RestartPolicy::No,
                    RestartPolicyNameEnum::ALWAYS => RestartPolicy::Always,
                    RestartPolicyNameEnum::ON_FAILURE => RestartPolicy::OnFailure {
                        max_retries: rp.maximum_retry_count.map(|n| n as u32),
                    },
                    RestartPolicyNameEnum::UNLESS_STOPPED => RestartPolicy::UnlessStopped,
                })
            })
            .unwrap_or_default();
        let mut volumes = host_config
            .as_mut()
            .and_then(|hc| hc.mounts.take())
            .unwrap_or_default()
            .into_iter()
            .map(Mount::try_from)
            .collect::<Result<BTreeSet<_>>>()?;
        let mem_limit = host_config
            .as_mut()
            .and_then(|hc| hc.memory.take())
            .unwrap_or(0);
        let mem_reservation = host_config
            .as_mut()
            .and_then(|hc| hc.memory_reservation.take())
            .unwrap_or(0);
        let nano_cpus = host_config
            .as_mut()
            .and_then(|hc| hc.nano_cpus.take())
            .unwrap_or(0);
        let oom_score_adj = host_config
            .as_mut()
            .and_then(|hc| hc.oom_score_adj.take())
            .filter(|n| *n != 0);
        let pids_limit = host_config.as_mut().and_then(|hc| hc.pids_limit.take());
        let ulimits = host_config
            .as_mut()
            .and_then(|hc| hc.ulimits.take())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|u| {
                let name = u.name?;
                Some((
                    name,
                    Ulimit {
                        soft: u.soft.unwrap_or_default(),
                        hard: u.hard.unwrap_or_default(),
                    },
                ))
            })
            .collect();
        let runtime = host_config.as_mut().and_then(|hc| hc.runtime.take());
        let shm_size = host_config.as_mut().and_then(|hc| hc.shm_size.take());
        let userns_mode = host_config
            .as_mut()
            .and_then(|hc| hc.userns_mode.take())
            .filter(|s| !s.is_empty());
        let uts = host_config
            .as_mut()
            .and_then(|hc| hc.uts_mode.take())
            .filter(|s| !s.is_empty());
        let tmpfs: HashMap<String, TmpfsOptions> = host_config
            .as_mut()
            .and_then(|hc| hc.tmpfs.take())
            .unwrap_or_default()
            .into_iter()
            .map(|(path, raw_options)| (path, TmpfsOptions::from_engine(&raw_options)))
            .collect();

        // The legacy supervisor uses `HostConfig.Binds` for bind mounts, and Podman uses the field
        // to report both binds and volume mounts.
        // We parse them to make sure the container config covers different creation paths
        // and engines.
        let binds = host_config
            .as_mut()
            .and_then(|hc| hc.binds.take())
            .unwrap_or_default();
        for spec in binds {
            volumes.insert(Mount::try_from_bind_spec(&spec)?);
        }

        // Published ports round-trip through `HostConfig.PortBindings`, which
        // holds exactly what the create request asked for. `Config.ExposedPorts`
        // is deliberately ignored (it includes image EXPOSE entries), as is
        // `NetworkSettings.Ports` (only populated while the container runs).
        let ports = host_config
            .as_mut()
            .and_then(|hc| hc.port_bindings.take())
            .map(from_oci_port_map)
            .transpose()?
            .unwrap_or_default();

        let mut config = value.config;
        let labels = config
            .as_mut()
            .and_then(|c| c.labels.take())
            .unwrap_or_default();
        let environment = config
            .as_mut()
            .and_then(|c| c.env.take())
            .map(Environment::from)
            .unwrap_or_default();
        let cmd = config.as_mut().and_then(|c| c.cmd.take());
        let domainname = config
            .as_mut()
            .and_then(|c| c.domainname.take())
            .filter(|s| !s.is_empty());
        let entrypoint = config.as_mut().and_then(|c| c.entrypoint.take());
        let healthcheck = config
            .as_mut()
            .and_then(|c| c.healthcheck.take())
            .map(Healthcheck::from);
        let hostname = config.as_mut().and_then(|c| c.hostname.take());
        let stop_grace_period = config.as_mut().and_then(|c| c.stop_timeout.take());
        let stop_signal = config.as_mut().and_then(|c| c.stop_signal.take());
        let tty = config
            .as_mut()
            .and_then(|c| c.tty.take())
            .unwrap_or_default();
        let user = config.as_mut().and_then(|c| c.user.take());
        let working_dir = config.as_mut().and_then(|c| c.working_dir.take());

        // Read network endpoint configurations from the container's network settings.
        // When a network mode is set, networks are not user-managed — leave empty.
        // `bridge` is the exception: Podman reports it for containers on user
        // networks too, so the networks are kept to let the caller tell the two apart.
        let networks = if matches!(&network_mode, Some(m) if *m != NetworkMode::Bridge) {
            IndexMap::new()
        } else {
            value
                .network_settings
                .and_then(|ns| ns.networks)
                .unwrap_or_default()
                .into_iter()
                .map(|(name, endpoint)| {
                    let ipam = endpoint.ipam_config.unwrap_or_default();
                    let config = NetworkSettings {
                        aliases: endpoint.aliases.unwrap_or_default(),
                        ipv4_address: ipam.ipv4_address,
                        ipv6_address: ipam.ipv6_address,
                        link_local_ips: ipam.link_local_ips.unwrap_or_default(),
                        mac_address: endpoint.mac_address.filter(|a| !a.is_empty()),
                        driver_opts: endpoint.driver_opts.unwrap_or_default(),
                        gw_priority: endpoint.gw_priority.filter(|a| a != &0),
                    };
                    (name, config)
                })
                .collect()
        };

        let config = ContainerConfig {
            annotations,
            cgroup,
            cgroup_parent,
            command: cmd,
            entrypoint,
            cpuset,
            cpu_rt_period,
            cpu_rt_runtime,
            cpu_shares,
            cap_add,
            cap_drop,
            group_add,
            security_opt,
            device_cgroup_rules,
            devices,
            dns,
            dns_opt,
            dns_search,
            domainname,
            environment,
            extra_hosts,
            sysctls,
            tmpfs,
            healthcheck,
            hostname,
            init,
            ipc,
            labels,
            mem_limit,
            mem_reservation,
            nano_cpus,
            oom_score_adj,
            pid,
            pids_limit,
            ulimits,
            privileged,
            read_only,
            restart_policy,
            runtime,
            shm_size,
            stop_grace_period,
            stop_signal,
            tty,
            user,
            userns_mode,
            uts,
            working_dir,
            networks,
            network_mode,
            volumes,
            ports,
        };

        let created: DateTime = value
            .created
            .ok_or("container creation date should not be nil")?
            .parse()
            .map_err(Error::from)
            .context("container creation date should be a valid date")?;

        let state = value.state.ok_or("container state should not be nil")?;
        let health = state
            .health
            .and_then(|health| health.status)
            .map(Health::from)
            .unwrap_or_default();
        // A missing exit code reads as 0, which is never `Failed`.
        let status = (
            state.status.ok_or("container status should not be nil")?,
            state.exit_code.unwrap_or_default(),
        )
            .into();

        let state = ContainerState {
            created,
            error: state.error,
            health,
            status,
        };

        Ok(Self {
            name,
            image,
            config,
            state,
            __: std::marker::PhantomData::<N>,
        })
    }
}

/// The container runtime status. This is a simplified state over what the container engine returns
///
/// `Stopped` carries the exit code of the main process, which the engine only reports
/// meaningfully once the container has exited.
///
/// `Failed` is a container the engine left `Created` while recording an exit
/// code, which is how a runtime that cannot exec the command reports it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ContainerStatus {
    #[default]
    Created,
    Running,
    Stopped(i64),
    Failed(i64),
    Dead,
}

impl From<(ContainerStateStatusEnum, i64)> for ContainerStatus {
    fn from((value, exit_code): (ContainerStateStatusEnum, i64)) -> Self {
        use ContainerStateStatusEnum::*;
        match value {
            EMPTY | CREATED if exit_code != 0 => ContainerStatus::Failed(exit_code),
            EMPTY => ContainerStatus::Created,
            CREATED => ContainerStatus::Created,
            RUNNING => ContainerStatus::Running,
            PAUSED => ContainerStatus::Stopped(exit_code),
            RESTARTING => ContainerStatus::Running,
            STOPPING => ContainerStatus::Stopped(exit_code),
            REMOVING => ContainerStatus::Stopped(exit_code),
            STOPPED => ContainerStatus::Stopped(exit_code),
            EXITED => ContainerStatus::Stopped(exit_code),
            DEAD => ContainerStatus::Dead,
        }
    }
}

/// Container health as reported by the engine's healthcheck.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Health {
    #[default]
    None,
    Starting,
    Healthy,
    Unhealthy,
}

impl From<HealthStatusEnum> for Health {
    fn from(value: HealthStatusEnum) -> Self {
        use HealthStatusEnum::*;
        match value {
            EMPTY | NONE => Health::None,
            STARTING => Health::Starting,
            HEALTHY => Health::Healthy,
            UNHEALTHY => Health::Unhealthy,
        }
    }
}

/// Container state summary
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerState {
    /// The container runtime status
    pub status: ContainerStatus,
    /// Container health as reported by the engine's healthcheck
    pub health: Health,
    /// Container creation date
    pub created: DateTime,
    /// Last error message from the container
    pub error: Option<String>,
}

/// Cgroup namespace mode for a container.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Cgroup {
    Host,
    Private,
}

impl From<Cgroup> for bollard::models::HostConfigCgroupnsModeEnum {
    fn from(value: Cgroup) -> Self {
        match value {
            Cgroup::Host => Self::HOST,
            Cgroup::Private => Self::PRIVATE,
        }
    }
}

impl From<bollard::models::HostConfigCgroupnsModeEnum> for Cgroup {
    fn from(value: bollard::models::HostConfigCgroupnsModeEnum) -> Self {
        use bollard::models::HostConfigCgroupnsModeEnum::*;
        match value {
            HOST => Cgroup::Host,
            PRIVATE | EMPTY => Cgroup::Private,
        }
    }
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

fn non_zero(n: i64) -> Option<i64> {
    (n != 0).then_some(n)
}

/// Container healthcheck configuration. Durations are in nanoseconds to match
/// the engine API.
/// `start_interval` requires Docker Engine 25.0+ (API 1.44) or
/// Podman 4.8+. Older daemons ignore unknown fields.
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Healthcheck {
    /// Test command. `["NONE"]` disables an inherited healthcheck. With
    /// `["CMD", args...]` the args are exec'd directly. With
    /// `["CMD-SHELL", command]` the command runs through the default shell.
    /// An empty/`None` value means inherit from the image.
    pub test: Option<Vec<String>>,

    /// Interval between checks
    pub interval: Option<i64>,

    /// Time to wait for a probe to complete
    pub timeout: Option<i64>,

    /// Grace period after start before failures count
    pub start_period: Option<i64>,

    /// Interval between checks during the start period
    pub start_interval: Option<i64>,

    /// Consecutive failures needed to mark the container unhealthy
    pub retries: Option<i64>,
}

impl Healthcheck {
    /// True when every sub-field is unset — semantically equivalent to
    /// "no healthcheck specified" at this layer.
    pub fn is_empty(&self) -> bool {
        matches!(
            self,
            Self {
                test: None,
                interval: None,
                timeout: None,
                start_period: None,
                start_interval: None,
                retries: None,
            }
        )
    }

    /// The longest the engine may leave a container `starting`: the grace
    /// period, then a probe and its interval for every retry it takes to
    /// declare the container unhealthy.
    ///
    /// Unset and zeroed fields fall back to the engine defaults.
    pub fn time_to_unhealthy(&self) -> Duration {
        const DEFAULT_INTERVAL: Duration = Duration::from_secs(30);
        const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
        const DEFAULT_RETRIES: u32 = 3;

        let duration = |nanos: Option<i64>| {
            nanos
                .and_then(non_zero)
                .and_then(|n| u64::try_from(n).ok())
                .map(Duration::from_nanos)
        };
        let interval = duration(self.interval).unwrap_or(DEFAULT_INTERVAL);
        let timeout = duration(self.timeout).unwrap_or(DEFAULT_TIMEOUT);
        let start_period = duration(self.start_period).unwrap_or_default();
        let retries = match self.retries.and_then(non_zero) {
            // a negative count is not meaningful, so it falls back to the default
            Some(retries) if retries > 0 => u32::try_from(retries).unwrap_or(u32::MAX),
            _ => DEFAULT_RETRIES,
        };

        start_period.saturating_add(interval.saturating_add(timeout).saturating_mul(retries))
    }
}

impl From<Healthcheck> for bollard::models::HealthConfig {
    fn from(value: Healthcheck) -> Self {
        let Healthcheck {
            test,
            interval,
            timeout,
            start_period,
            start_interval,
            retries,
        } = value;
        Self {
            test,
            interval,
            timeout,
            start_period,
            start_interval,
            retries,
        }
    }
}

impl From<bollard::models::HealthConfig> for Healthcheck {
    fn from(value: bollard::models::HealthConfig) -> Self {
        let bollard::models::HealthConfig {
            test,
            interval,
            timeout,
            start_period,
            start_interval,
            retries,
        } = value;
        Self {
            test,
            interval,
            timeout,
            start_period,
            start_interval,
            retries,
        }
    }
}

/// Docker compose restart policy for a container.
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(tag = "name", rename_all = "snake_case")]
pub enum RestartPolicy {
    // this is the OCI default, and should work for both reading and creating containers
    #[default]
    No,
    Always,
    OnFailure {
        max_retries: Option<u32>,
    },
    UnlessStopped,
}

/// Per-network endpoint configuration for a container
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(default)]
pub struct NetworkSettings {
    /// Alternative hostnames for the container on this network
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,

    /// Static IPv4 address for the container on this network
    pub ipv4_address: Option<String>,

    /// Static IPv6 address for the container on this network
    pub ipv6_address: Option<String>,

    /// Link-local IP addresses
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub link_local_ips: Vec<String>,

    /// MAC address for the container on this network
    pub mac_address: Option<String>,

    /// Driver-specific options
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub driver_opts: HashMap<String, String>,

    /// Gateway priority (highest wins default gateway)
    pub gw_priority: Option<i64>,
}

impl From<NetworkSettings> for EndpointSettings {
    fn from(config: NetworkSettings) -> Self {
        let ipam_config = if config.ipv4_address.is_some()
            || config.ipv6_address.is_some()
            || !config.link_local_ips.is_empty()
        {
            Some(EndpointIpamConfig {
                ipv4_address: config.ipv4_address,
                ipv6_address: config.ipv6_address,
                link_local_ips: if config.link_local_ips.is_empty() {
                    None
                } else {
                    Some(config.link_local_ips)
                },
            })
        } else {
            None
        };

        EndpointSettings {
            ipam_config,
            aliases: if config.aliases.is_empty() {
                None
            } else {
                Some(config.aliases)
            },
            mac_address: config.mac_address,
            driver_opts: if config.driver_opts.is_empty() {
                None
            } else {
                Some(config.driver_opts)
            },
            gw_priority: config.gw_priority,
            ..Default::default()
        }
    }
}

/// Container-level network mode. Mirrors the compose `network_mode` setting.
///
/// `None`, `Host` and `Bridge` are recognized explicitly and `Container` joins another
/// container's network namespace by name or id. `Service` names a service, which
/// is resolved to a `Container` before the config reaches the engine. `Other`
/// passes platform specific modes through untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkMode {
    None,
    Host,
    Bridge,
    Container(String),
    Service(String),
    Other(String),
}

impl std::fmt::Display for NetworkMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetworkMode::None => f.write_str("none"),
            NetworkMode::Host => f.write_str("host"),
            NetworkMode::Bridge => f.write_str("bridge"),
            NetworkMode::Container(id) => write!(f, "container:{id}"),
            NetworkMode::Service(name) => write!(f, "service:{name}"),
            NetworkMode::Other(s) => f.write_str(s),
        }
    }
}

impl From<String> for NetworkMode {
    fn from(value: String) -> Self {
        match value.as_str() {
            "none" => NetworkMode::None,
            "host" => NetworkMode::Host,
            "bridge" => NetworkMode::Bridge,
            _ => match value.split_once(':') {
                Some(("container", id)) if !id.is_empty() => NetworkMode::Container(id.to_owned()),
                Some(("service", name)) if !name.is_empty() => {
                    NetworkMode::Service(name.to_owned())
                }
                _ => NetworkMode::Other(value),
            },
        }
    }
}

// serialized as the compose string form, so a mode reads the same wherever it appears
impl Serialize for NetworkMode {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for NetworkMode {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer).map(NetworkMode::from)
    }
}

/// Container-level IPC mode. Mirrors the compose `ipc` setting.
///
/// The engine modes are recognized explicitly and `Container` joins another
/// container's IPC namespace by name or id. `Service` names a service, which is
/// resolved to a `Container` before the config reaches the engine. `Other` passes
/// platform specific modes through untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcMode {
    None,
    Host,
    Shareable,
    Container(String),
    Service(String),
    Other(String),
}

impl std::fmt::Display for IpcMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IpcMode::None => f.write_str("none"),
            IpcMode::Host => f.write_str("host"),
            IpcMode::Shareable => f.write_str("shareable"),
            IpcMode::Container(id) => write!(f, "container:{id}"),
            IpcMode::Service(name) => write!(f, "service:{name}"),
            IpcMode::Other(s) => f.write_str(s),
        }
    }
}

impl From<String> for IpcMode {
    fn from(value: String) -> Self {
        match value.as_str() {
            "none" => IpcMode::None,
            "host" => IpcMode::Host,
            "shareable" => IpcMode::Shareable,
            _ => match value.split_once(':') {
                Some(("container", id)) if !id.is_empty() => IpcMode::Container(id.to_owned()),
                Some(("service", name)) if !name.is_empty() => IpcMode::Service(name.to_owned()),
                _ => IpcMode::Other(value),
            },
        }
    }
}

// serialized as the compose string form, so a mode reads the same wherever it appears
impl Serialize for IpcMode {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for IpcMode {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer).map(IpcMode::from)
    }
}

/// Container-level PID mode. Mirrors the compose `pid` setting.
///
/// `Host` shares the host PID namespace and `Container` joins another container's
/// PID namespace by name or id. `Service` names a service, which is resolved to a
/// `Container` before the config reaches the engine. `Other` passes platform
/// specific modes through untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PidMode {
    Host,
    Container(String),
    Service(String),
    Other(String),
}

impl std::fmt::Display for PidMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PidMode::Host => f.write_str("host"),
            PidMode::Container(id) => write!(f, "container:{id}"),
            PidMode::Service(name) => write!(f, "service:{name}"),
            PidMode::Other(s) => f.write_str(s),
        }
    }
}

impl From<String> for PidMode {
    fn from(value: String) -> Self {
        match value.as_str() {
            "host" => PidMode::Host,
            _ => match value.split_once(':') {
                Some(("container", id)) if !id.is_empty() => PidMode::Container(id.to_owned()),
                Some(("service", name)) if !name.is_empty() => PidMode::Service(name.to_owned()),
                _ => PidMode::Other(value),
            },
        }
    }
}

// serialized as the compose string form, so a mode reads the same wherever it appears
impl Serialize for PidMode {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PidMode {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer).map(PidMode::from)
    }
}

/// Bind mount propagation mode. Mirrors the compose `bind.propagation` setting.
///
/// Defaults to `rprivate` for Moby and Podman compatibility
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
#[serde(rename_all = "snake_case")]
pub enum BindPropagation {
    Private,
    #[default]
    Rprivate,
    Shared,
    Rshared,
    Slave,
    Rslave,
}

impl From<BindPropagation> for MountBindOptionsPropagationEnum {
    fn from(value: BindPropagation) -> Self {
        match value {
            BindPropagation::Private => Self::PRIVATE,
            BindPropagation::Rprivate => Self::RPRIVATE,
            BindPropagation::Shared => Self::SHARED,
            BindPropagation::Rshared => Self::RSHARED,
            BindPropagation::Slave => Self::SLAVE,
            BindPropagation::Rslave => Self::RSLAVE,
        }
    }
}

impl TryFrom<MountBindOptionsPropagationEnum> for BindPropagation {
    type Error = ();
    fn try_from(value: MountBindOptionsPropagationEnum) -> std::result::Result<Self, Self::Error> {
        Ok(match value {
            MountBindOptionsPropagationEnum::PRIVATE => Self::Private,
            MountBindOptionsPropagationEnum::RPRIVATE => Self::Rprivate,
            MountBindOptionsPropagationEnum::SHARED => Self::Shared,
            MountBindOptionsPropagationEnum::RSHARED => Self::Rshared,
            MountBindOptionsPropagationEnum::SLAVE => Self::Slave,
            MountBindOptionsPropagationEnum::RSLAVE => Self::Rslave,
            MountBindOptionsPropagationEnum::EMPTY => return Err(()),
        })
    }
}

/// A container mount declared by the composition.
///
/// Three mount types are supported at the composition level: named volumes,
/// host bind mounts, and tmpfs. A fourth variant, [`Mount::Other`], exists
/// only for round-tripping container state: if the engine reports a mount
/// type helios doesn't support (e.g. `image`, `npipe`, `cluster`), we
/// preserve the target so that inspecting the container doesn't fail.
/// Target-state flows never produce `Other`.
///
/// The `target` path inside the container is the unique identity of each
/// mount within a `ContainerConfig`.
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Mount {
    Volume {
        /// Path inside the container where the volume is mounted
        target: String,
        /// Name of the volume (may be namespaced by the caller)
        source: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        read_only: bool,
        /// Disable copying of data from the target path when the volume is created
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        nocopy: bool,
        /// Subpath inside the volume to mount
        subpath: Option<String>,
    },
    Bind {
        target: String,
        /// Host path to mount into the container
        source: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        read_only: bool,
        #[serde(default)]
        propagation: BindPropagation,
        /// Create the host source path if it does not exist
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        create_host_path: bool,
    },
    Tmpfs {
        target: String,
        /// Size of the tmpfs in bytes
        size: Option<i64>,
        /// File mode for the tmpfs mount, encoded as Unix permission bits
        mode: Option<u32>,
    },
    /// Placeholder for a mount type helios doesn't model (image, npipe, cluster).
    /// Only produced when reading existing container state back from the engine.
    Other {
        target: String,
        /// Raw mount type string as reported by the engine, retained for
        /// diagnostics and so round-tripped state is stable.
        kind: String,
    },
}

impl Mount {
    /// Container path this mount is bound to. Unique within a `ContainerConfig`.
    pub fn target(&self) -> &str {
        match self {
            Self::Volume { target, .. } => target,
            Self::Bind { target, .. } => target,
            Self::Tmpfs { target, .. } => target,
            Self::Other { target, .. } => target,
        }
    }

    /// Parse a volume bind spec (`source:target[:options]`) into a `Mount::Bind`.
    ///
    /// Used to read the legacy `HostConfig.Binds` list back from the engine.
    /// Unknown options (SELinux labels, `nocopy`, …) are ignored: the engine
    /// applies them at create time and they don't round-trip through this model.
    fn try_from_bind_spec(spec: &str) -> Result<Self> {
        let mut parts = spec.splitn(3, ':');
        let source = parts.next().unwrap_or_default();
        let target = parts
            .next()
            .ok_or_else(|| Error::from(format!("bind spec '{spec}' is missing a target")))?;
        if source.is_empty() || target.is_empty() {
            return Err(format!("bind spec '{spec}' has an empty source or target").into());
        }

        let mut read_only = false;
        let mut propagation = None;
        let mut nocopy = false;
        if let Some(opts) = parts.next() {
            for opt in opts.split(',').filter(|o| !o.is_empty()) {
                match opt {
                    "ro" => read_only = true,
                    "rw" => read_only = false,
                    "nocopy" => nocopy = true,
                    "private" => propagation = Some(BindPropagation::Private),
                    "rprivate" => propagation = Some(BindPropagation::Rprivate),
                    "shared" => propagation = Some(BindPropagation::Shared),
                    "rshared" => propagation = Some(BindPropagation::Rshared),
                    "slave" => propagation = Some(BindPropagation::Slave),
                    "rslave" => propagation = Some(BindPropagation::Rslave),
                    _ => {}
                }
            }
        }

        // Bind source cannot be a relative path so a missing `/`
        // means the bind is treated as a volume
        if !source.starts_with('/') {
            return Ok(Mount::Volume {
                target: target.to_owned(),
                source: source.to_owned(),
                read_only,
                nocopy,
                // Not expressible in a volume spec.
                subpath: None,
            });
        }

        Ok(Mount::Bind {
            target: target.to_owned(),
            source: source.to_owned(),
            read_only,
            propagation: propagation.unwrap_or_default(),
            // The engine always creates a missing source for `HostConfig.Binds`. Podman
            // reports every mount in this field, so `create_host_path: false` cannot be
            // recovered there.
            create_host_path: true,
        })
    }

    /// Encode a bind mount that creates its host path as a `HostConfig.Binds`
    /// spec (`source:target[:options]`).
    ///
    /// `BindOptions.CreateMountpoint` only exists since Engine API v1.42 and
    /// is dropped by older engines, while `HostConfig.Binds` makes the engine
    /// create a missing source on every API version. Returns `None` for any
    /// other mount, which must go through `HostConfig.Mounts`.
    fn to_bind_spec(&self) -> Option<String> {
        let Self::Bind {
            target,
            source,
            read_only,
            propagation,
            create_host_path: true,
        } = self
        else {
            return None;
        };

        let ro = if *read_only { "ro," } else { "" };
        // Make the propagation explicit to make sure the value is correctly read from the engine
        let propagation = MountBindOptionsPropagationEnum::from(*propagation);
        Some(format!("{source}:{target}:{ro}{propagation}"))
    }
}

impl From<Mount> for bollard::models::Mount {
    fn from(value: Mount) -> Self {
        match value {
            Mount::Volume {
                target,
                source,
                read_only,
                nocopy,
                subpath,
            } => {
                let volume_options = if nocopy || subpath.is_some() {
                    Some(MountVolumeOptions {
                        no_copy: nocopy.then_some(true),
                        subpath,
                        ..Default::default()
                    })
                } else {
                    None
                };
                bollard::models::Mount {
                    typ: Some(MountType::VOLUME),
                    target: Some(target),
                    source: Some(source),
                    read_only: Some(read_only),
                    volume_options,
                    ..Default::default()
                }
            }
            Mount::Bind {
                target,
                source,
                read_only,
                propagation,
                create_host_path: false,
            } => bollard::models::Mount {
                typ: Some(MountType::BIND),
                target: Some(target),
                source: Some(source),
                read_only: Some(read_only),
                bind_options: Some(MountBindOptions {
                    propagation: Some(propagation.into()),
                    // Engines before API v1.44 ignore this option
                    read_only_non_recursive: Some(false),
                    // The engine rejects this option on mounts that are not read-only
                    read_only_force_recursive: read_only.then_some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Mount::Tmpfs { target, size, mode } => {
                let tmpfs_options = if size.is_some() || mode.is_some() {
                    Some(MountTmpfsOptions {
                        size_bytes: size,
                        mode: mode.map(|m| m as i64),
                        ..Default::default()
                    })
                } else {
                    None
                };
                bollard::models::Mount {
                    typ: Some(MountType::TMPFS),
                    target: Some(target),
                    tmpfs_options,
                    ..Default::default()
                }
            }
            // Binds that create their host path are encoded with `Mount::to_bind_spec`,
            // since engines before API v1.42 ignore `BindOptions.CreateMountpoint`.
            Mount::Bind {
                target,
                create_host_path: true,
                ..
            } => {
                unreachable!(
                    "Mount::Bind (target='{target}') creating its host path must be written as a bind spec"
                )
            }
            // `Other` only comes from reading an existing container; it must
            // never reach a create request. Panic to surface the programmer
            // bug rather than silently sending a malformed Mount to the engine.
            Mount::Other { target, kind } => {
                unreachable!(
                    "Mount::Other (kind='{kind}', target='{target}') cannot be written to the engine"
                )
            }
        }
    }
}

impl TryFrom<bollard::models::Mount> for Mount {
    type Error = Error;

    fn try_from(value: bollard::models::Mount) -> Result<Self> {
        let target = value.target.ok_or("mount target is required")?;
        let read_only = value.read_only.unwrap_or_default();
        match value.typ {
            Some(MountType::VOLUME) => {
                let source = value.source.unwrap_or_default();
                let (nocopy, subpath) = value
                    .volume_options
                    .map(|o| (o.no_copy.unwrap_or_default(), o.subpath))
                    .unwrap_or((false, None));
                Ok(Mount::Volume {
                    target,
                    source,
                    read_only,
                    nocopy,
                    subpath,
                })
            }
            Some(MountType::BIND) => {
                let source = value.source.unwrap_or_default();
                let (propagation, create_host_path) = value
                    .bind_options
                    .map(|o| {
                        (
                            o.propagation
                                .and_then(|p| BindPropagation::try_from(p).ok())
                                .unwrap_or_default(),
                            o.create_mountpoint.unwrap_or_default(),
                        )
                    })
                    .unwrap_or((BindPropagation::default(), false));
                Ok(Mount::Bind {
                    target,
                    source,
                    read_only,
                    propagation,
                    create_host_path,
                })
            }
            Some(MountType::TMPFS) => {
                let (size, mode) = value
                    .tmpfs_options
                    .map(|o| (o.size_bytes, o.mode.map(|m| m as u32)))
                    .unwrap_or((None, None));
                Ok(Mount::Tmpfs { target, size, mode })
            }
            // Preserve unsupported mount types so that inspecting an existing
            // container doesn't fail. Target-state flows never produce these.
            other => Ok(Mount::Other {
                target,
                kind: other.map(|t| t.to_string()).unwrap_or_default(),
            }),
        }
    }
}

/// A host device mapped into the container
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DeviceMapping {
    /// Path of the device on the host
    pub source: String,
    /// Path of the device inside the container
    pub target: String,
    /// Cgroup permissions for the device (combination of `r`, `w` and `m`)
    pub permissions: String,
}

impl From<DeviceMapping> for bollard::models::DeviceMapping {
    fn from(value: DeviceMapping) -> Self {
        Self {
            path_on_host: Some(value.source),
            path_in_container: Some(value.target),
            cgroup_permissions: Some(value.permissions),
        }
    }
}

impl From<bollard::models::DeviceMapping> for DeviceMapping {
    fn from(value: bollard::models::DeviceMapping) -> Self {
        let source = value.path_on_host.unwrap_or_default();
        // Normalize the engine defaults for containers created by other
        // tooling: an unset container path means the host path and unset
        // permissions mean `rwm`.
        let target = value
            .path_in_container
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| source.clone());
        let permissions = value
            .cgroup_permissions
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "rwm".to_string());
        Self {
            source,
            target,
            permissions,
        }
    }
}

/// Recognized tmpfs mount options. Any other option reported by the engine
/// (e.g. from a tmpfs set up by another tool) is ignored rather than
/// rejected when reading container state back.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct TmpfsOptions {
    /// File system permissions, as octal digits (e.g. `755`)
    pub mode: Option<String>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

impl TmpfsOptions {
    fn from_engine(raw: &str) -> Self {
        let mut opts = TmpfsOptions::default();
        for token in raw.split(',') {
            let Some((key, value)) = token.split_once('=') else {
                continue;
            };
            match key {
                "mode" => opts.mode = Some(value.to_string()),
                "uid" => opts.uid = value.parse().ok(),
                "gid" => opts.gid = value.parse().ok(),
                _ => {}
            }
        }
        opts
    }
}

impl From<TmpfsOptions> for String {
    /// Render as the engine's raw comma-separated mount options string.
    fn from(value: TmpfsOptions) -> Self {
        [
            value.mode.map(|m| format!("mode={m}")),
            value.uid.map(|u| format!("uid={u}")),
            value.gid.map(|g| format!("gid={g}")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(",")
    }
}

/// A single resource limit override for a container. The limit name (e.g.
/// `nofile`) is the key of the enclosing `ulimits` map.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(default)]
pub struct Ulimit {
    /// Soft limit, enforced by the kernel for the container's processes
    pub soft: i64,
    /// Hard limit, the ceiling the soft limit can be raised to
    pub hard: i64,
}

/// Container configuration that is portable between hosts
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(default)]
pub struct ContainerConfig {
    /// Arbitrary non-identifying metadata attached to the container and
    /// provided to the runtime when the container is started, as a
    /// key -> value map.
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub annotations: HashMap<String, String>,

    /// Cgroup namespace mode (`host` or `private`)
    pub cgroup: Option<Cgroup>,

    /// Path to cgroups under which the container's cgroup is created
    pub cgroup_parent: Option<String>,

    /// Command to run specified as an array of strings
    pub command: Option<Vec<String>>,

    /// CPUs the container is allowed to run on (`0-3`, `1,3`, etc)
    pub cpuset: Option<String>,

    /// Real-time CPU period in microseconds.
    #[serde(skip_serializing_if = "is_zero")]
    pub cpu_rt_period: i64,

    /// Real-time CPU runtime in microseconds (must be <= `cpu_rt_period`).
    #[serde(skip_serializing_if = "is_zero")]
    pub cpu_rt_runtime: i64,

    /// CPU shares (relative weight vs other containers; default 1024)
    #[serde(skip_serializing_if = "is_zero")]
    pub cpu_shares: i64,

    /// Linux capabilities to add to the container.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cap_add: Vec<String>,

    /// Linux capabilities to drop from the container.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cap_drop: Vec<String>,

    /// Additional groups (by name or GID) the container user is a member of.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub group_add: Vec<String>,

    /// Security options applied to the container.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub security_opt: Vec<String>,

    /// Cgroup device whitelist rules added for the container.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub device_cgroup_rules: Vec<String>,

    /// Host devices mapped into the container.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<DeviceMapping>,

    /// Custom DNS servers for the container.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dns: Vec<String>,

    /// Custom DNS resolver options (`/etc/resolv.conf` options).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dns_opt: Vec<String>,

    /// Custom DNS search domains.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dns_search: Vec<String>,

    /// NIS domain name to use for the container.
    pub domainname: Option<String>,

    /// Entrypoint to run specified as an array of strings, overrides the
    /// image ENTRYPOINT
    pub entrypoint: Option<Vec<String>>,

    /// Environment variables
    #[serde(skip_serializing_if = "Environment::is_empty")]
    pub environment: Environment,

    /// Hostname to use for the container, as a valid RFC 1123 hostname
    pub hostname: Option<String>,

    /// Run an init process inside the container. `None` defers to the daemon
    /// default, `Some(_)` overrides it.
    pub init: Option<bool>,

    /// IPC namespace mode
    pub ipc: Option<IpcMode>,

    /// User-defined key/value metadata
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub labels: HashMap<String, String>,

    /// Memory limit in bytes
    #[serde(skip_serializing_if = "is_zero")]
    pub mem_limit: i64,

    /// Memory reservation in bytes
    #[serde(skip_serializing_if = "is_zero")]
    pub mem_reservation: i64,

    /// CPU quota in nanoseconds-of-CPU-per-second (1 CPU = 1_000_000_000),
    /// Compose's fractional `cpus` is stored here after the `* 1e9` conversion
    #[serde(skip_serializing_if = "is_zero")]
    pub nano_cpus: i64,

    /// Run container with extended privileges.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub privileged: bool,

    /// Mount container's root filesystem as read-only.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,

    /// Allocate a pseudo-TTY for the container
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub tty: bool,

    /// Restart policy for the container
    pub restart_policy: RestartPolicy,

    /// Runtime to use with this container, such as `runc` or `nvidia`
    pub runtime: Option<String>,

    /// Size of `/dev/shm` in bytes
    pub shm_size: Option<i64>,

    /// Time in seconds the engine waits for a stopping container before
    /// killing it
    pub stop_grace_period: Option<i64>,

    /// Signal sent to stop the container
    pub stop_signal: Option<String>,

    /// User the container runs commands as, format `<name|uid>[:<group|gid>]`
    pub user: Option<String>,

    /// User namespace mode, only `host` is supported
    pub userns_mode: Option<String>,

    /// UTS namespace mode (`host` or empty)
    pub uts: Option<String>,

    /// Working directory for commands run inside the container
    pub working_dir: Option<String>,

    /// Tune the host's OOM-killer score adjustment for the container
    /// process (-1000..=1000)
    pub oom_score_adj: Option<i64>,

    /// PID namespace mode
    pub pid: Option<PidMode>,

    /// Maximum number of process IDs allowed in the container
    pub pids_limit: Option<i64>,

    /// Ulimit overrides for the container, keyed by limit name (e.g. `nofile`).
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub ulimits: HashMap<String, Ulimit>,

    /// Extra entries added to the container's `/etc/hosts`, each in the
    /// engine's `host:ip` form.
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub extra_hosts: HashMap<String, String>,

    /// Kernel parameters (sysctls) to set in the container, as a
    /// parameter -> value map.
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub sysctls: HashMap<String, String>,

    /// tmpfs mounts, keyed by container path.
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub tmpfs: HashMap<String, TmpfsOptions>,

    /// Network endpoint configurations, ordered by connection priority.
    ///
    /// Mutually exclusive with `network_mode`.
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub networks: IndexMap<String, NetworkSettings>,

    /// Container network mode. When set, `networks` must be empty.
    pub network_mode: Option<NetworkMode>,

    /// Filesystem mounts (volume, bind, tmpfs), sorted so the
    /// serizalied form is stable.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub volumes: BTreeSet<Mount>,

    /// Published container ports.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<PortMapping>,

    /// Container healthcheck. `None` means defer to the image's HEALTHCHECK
    pub healthcheck: Option<Healthcheck>,
}

impl From<ContainerConfig> for ContainerCreateBody {
    fn from(value: ContainerConfig) -> Self {
        let ContainerConfig {
            annotations,
            cgroup,
            cgroup_parent,
            command: cmd,
            entrypoint,
            cpuset,
            cpu_rt_period,
            cpu_rt_runtime,
            cpu_shares,
            cap_add,
            cap_drop,
            group_add,
            security_opt,
            device_cgroup_rules,
            devices,
            dns,
            dns_opt,
            dns_search,
            domainname,
            environment,
            extra_hosts,
            sysctls,
            tmpfs,
            healthcheck,
            hostname,
            init,
            ipc,
            labels,
            mem_limit,
            mem_reservation,
            nano_cpus,
            oom_score_adj,
            pid,
            pids_limit,
            ulimits,
            privileged,
            read_only,
            restart_policy,
            runtime,
            shm_size,
            stop_grace_period,
            stop_signal,
            tty,
            user,
            userns_mode,
            uts,
            working_dir,
            networks,
            network_mode,
            volumes,
            ports,
        } = value;

        let env = if environment.is_empty() {
            None
        } else {
            Some(
                environment
                    .into_iter()
                    .map(|(k, v)| match v {
                        Some(val) => format!("{k}={val}"),
                        // a null value unsets an existing env var
                        None => k,
                    })
                    .collect(),
            )
        };

        let restart_policy = {
            let (name, maximum_retry_count) = match restart_policy {
                RestartPolicy::No => (RestartPolicyNameEnum::NO, None),
                RestartPolicy::Always => (RestartPolicyNameEnum::ALWAYS, None),
                RestartPolicy::OnFailure { max_retries } => (
                    RestartPolicyNameEnum::ON_FAILURE,
                    max_retries.map(|n| n as i64),
                ),
                RestartPolicy::UnlessStopped => (RestartPolicyNameEnum::UNLESS_STOPPED, None),
            };

            bollard::config::RestartPolicy {
                name: Some(name),
                maximum_retry_count,
            }
        };

        // When network_mode is set, `networks` must be empty (enforced upstream by the
        // remote-model validation). Use the explicit mode directly and skip endpoint
        // configuration.
        let (host_network_mode, networking_config) = if let Some(mode) = network_mode {
            (Some(mode.to_string()), None)
        } else {
            let host_network_mode = networks.first().map(|(net_name, _)| net_name.clone());
            let endpoints_config = networks
                .into_iter()
                .map(|(net_name, net)| {
                    let config: EndpointSettings = net.into();
                    (net_name, config)
                })
                .collect();
            let networking_config = NetworkingConfig {
                endpoints_config: Some(endpoints_config),
            };
            (host_network_mode, Some(networking_config))
        };

        let mut binds = Vec::new();
        let mut mounts = Vec::new();
        for mount in volumes {
            match mount.to_bind_spec() {
                Some(spec) => binds.push(spec),
                None => mounts.push(mount.into()),
            }
        }

        let (exposed_ports, port_bindings) = if ports.is_empty() {
            (None, None)
        } else {
            let (exposed, bindings) = to_oci_port_maps(ports);
            (Some(exposed), Some(bindings))
        };

        let host_config = bollard::config::HostConfig {
            annotations: (!annotations.is_empty()).then_some(annotations),
            cgroup_parent,
            cgroupns_mode: cgroup.map(Into::into),
            cpuset_cpus: cpuset,
            cpu_realtime_period: non_zero(cpu_rt_period),
            cpu_realtime_runtime: non_zero(cpu_rt_runtime),
            cpu_shares: non_zero(cpu_shares),
            cap_add: (!cap_add.is_empty()).then_some(cap_add),
            cap_drop: (!cap_drop.is_empty()).then_some(cap_drop),
            group_add: (!group_add.is_empty()).then_some(group_add),
            security_opt: (!security_opt.is_empty()).then_some(security_opt),
            device_cgroup_rules: (!device_cgroup_rules.is_empty()).then_some(device_cgroup_rules),
            devices: (!devices.is_empty()).then(|| devices.into_iter().map(Into::into).collect()),
            dns: (!dns.is_empty()).then_some(dns),
            dns_options: (!dns_opt.is_empty()).then_some(dns_opt),
            dns_search: (!dns_search.is_empty()).then_some(dns_search),
            extra_hosts: (!extra_hosts.is_empty()).then(|| {
                extra_hosts
                    .into_iter()
                    .map(|(host, ip)| format!("{host}:{ip}"))
                    .collect()
            }),
            sysctls: (!sysctls.is_empty()).then_some(sysctls),
            tmpfs: (!tmpfs.is_empty()).then(|| {
                tmpfs
                    .into_iter()
                    .map(|(path, options)| (path, options.into()))
                    .collect()
            }),
            init,
            ipc_mode: ipc.map(|m| m.to_string()),
            memory: non_zero(mem_limit),
            memory_reservation: non_zero(mem_reservation),
            binds: (!binds.is_empty()).then_some(binds),
            mounts: (!mounts.is_empty()).then_some(mounts),
            nano_cpus: non_zero(nano_cpus),
            network_mode: host_network_mode,
            oom_score_adj,
            pid_mode: pid.map(|m| m.to_string()),
            pids_limit,
            ulimits: (!ulimits.is_empty()).then(|| {
                ulimits
                    .into_iter()
                    .map(
                        |(name, Ulimit { soft, hard })| bollard::models::ResourcesUlimits {
                            name: Some(name),
                            soft: Some(soft),
                            hard: Some(hard),
                        },
                    )
                    .collect()
            }),
            port_bindings,
            privileged: Some(privileged),
            readonly_rootfs: Some(read_only),
            restart_policy: Some(restart_policy),
            runtime,
            shm_size,
            userns_mode,
            uts_mode: uts,
            ..Default::default()
        };

        ContainerCreateBody {
            cmd,
            domainname,
            entrypoint,
            env,
            exposed_ports,
            healthcheck: healthcheck.map(Into::into),
            hostname,
            labels: Some(labels),
            networking_config,
            host_config: Some(host_config),
            stop_signal,
            stop_timeout: stop_grace_period,
            tty: Some(tty),
            user,
            working_dir,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocalContainer<N = LocalNamespace> {
    /// The name of the container
    pub name: String,

    /// The content-addressable image id
    pub image: String,

    /// User-defined portable configuration
    pub config: ContainerConfig,

    /// The container runtime state
    pub state: ContainerState,

    __: std::marker::PhantomData<N>,
}

impl<N: Namespace> LocalContainer<N> {
    /// Get the namepace from the local container metadata
    pub fn namespace(&self, service: &str) -> Option<N> {
        N::from_identifier(&self.name, service)
    }
}

/// Point a `service:` reference at the container the namespace gave that service,
/// as the engine has no notion of services. Every other mode is left alone.
fn resolve_service_references(config: &mut ContainerConfig, namespace: &impl Namespace) {
    if let Some(NetworkMode::Service(name)) = config.network_mode.as_ref() {
        let id = namespace.to_identifier(name);
        config.network_mode = Some(NetworkMode::Container(id));
    }
    if let Some(IpcMode::Service(name)) = config.ipc.as_ref() {
        let id = namespace.to_identifier(name);
        config.ipc = Some(IpcMode::Container(id));
    }
    if let Some(PidMode::Service(name)) = config.pid.as_ref() {
        let id = namespace.to_identifier(name);
        config.pid = Some(PidMode::Container(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolving_leaves_every_other_mode_alone() {
        let ns = LocalNamespace::from("rel-uuid");
        for mode in [
            NetworkMode::Host,
            NetworkMode::None,
            NetworkMode::Bridge,
            NetworkMode::Container("db_other".to_string()),
        ] {
            let mut config = ContainerConfig {
                network_mode: Some(mode.clone()),
                ..Default::default()
            };
            resolve_service_references(&mut config, &ns);
            assert_eq!(config.network_mode, Some(mode));
        }
        for mode in [
            IpcMode::Shareable,
            IpcMode::None,
            IpcMode::Host,
            IpcMode::Container("db_other".to_string()),
        ] {
            let mut config = ContainerConfig {
                ipc: Some(mode.clone()),
                ..Default::default()
            };
            resolve_service_references(&mut config, &ns);
            assert_eq!(config.ipc, Some(mode));
        }
        for mode in [PidMode::Host, PidMode::Container("db_other".to_string())] {
            let mut config = ContainerConfig {
                pid: Some(mode.clone()),
                ..Default::default()
            };
            resolve_service_references(&mut config, &ns);
            assert_eq!(config.pid, Some(mode));
        }

        let mut config = ContainerConfig::default();
        resolve_service_references(&mut config, &ns);
        assert_eq!(config.network_mode, None);
        assert_eq!(config.ipc, None);
        assert_eq!(config.pid, None);
    }

    #[test]
    fn resolving_points_a_service_at_its_container() {
        let mut config = ContainerConfig {
            network_mode: Some(NetworkMode::Service("db".to_string())),
            ..Default::default()
        };
        resolve_service_references(&mut config, &LocalNamespace::from("rel-uuid"));
        assert_eq!(
            config.network_mode,
            Some(NetworkMode::Container("db_rel-uuid".to_string()))
        );

        let mut config = ContainerConfig {
            ipc: Some(IpcMode::Service("db".to_string())),
            ..Default::default()
        };
        resolve_service_references(&mut config, &LocalNamespace::from("rel-uuid"));
        assert_eq!(
            config.ipc,
            Some(IpcMode::Container("db_rel-uuid".to_string()))
        );

        let mut config = ContainerConfig {
            pid: Some(PidMode::Service("db".to_string())),
            ..Default::default()
        };
        resolve_service_references(&mut config, &LocalNamespace::from("rel-uuid"));
        assert_eq!(
            config.pid,
            Some(PidMode::Container("db_rel-uuid".to_string()))
        );
    }

    #[test]
    fn an_empty_identifier_is_not_a_namespace_mode() {
        assert_eq!(
            NetworkMode::from("container:".to_string()),
            NetworkMode::Other("container:".to_string())
        );
        assert_eq!(
            NetworkMode::from("service:".to_string()),
            NetworkMode::Other("service:".to_string())
        );
        assert_eq!(
            IpcMode::from("container:".to_string()),
            IpcMode::Other("container:".to_string())
        );
        assert_eq!(
            IpcMode::from("service:".to_string()),
            IpcMode::Other("service:".to_string())
        );
        assert_eq!(
            PidMode::from("container:".to_string()),
            PidMode::Other("container:".to_string())
        );
        assert_eq!(
            PidMode::from("service:".to_string()),
            PidMode::Other("service:".to_string())
        );
    }

    #[test]
    fn parses_the_namespace_modes() {
        assert_eq!(
            NetworkMode::from("container:abc".to_string()),
            NetworkMode::Container("abc".to_string())
        );
        assert_eq!(
            NetworkMode::from("service:db".to_string()),
            NetworkMode::Service("db".to_string())
        );
        assert_eq!(NetworkMode::from("host".to_string()), NetworkMode::Host);
        assert_eq!(NetworkMode::from("bridge".to_string()), NetworkMode::Bridge);

        assert_eq!(
            IpcMode::from("container:abc".to_string()),
            IpcMode::Container("abc".to_string())
        );
        assert_eq!(
            IpcMode::from("service:db".to_string()),
            IpcMode::Service("db".to_string())
        );
        assert_eq!(
            IpcMode::from("private".to_string()),
            IpcMode::Other("private".to_string())
        );
        assert_eq!(IpcMode::from("shareable".to_string()), IpcMode::Shareable);
        assert_eq!(IpcMode::from("none".to_string()), IpcMode::None);
        assert_eq!(IpcMode::from("host".to_string()), IpcMode::Host);

        assert_eq!(
            PidMode::from("container:abc".to_string()),
            PidMode::Container("abc".to_string())
        );
        assert_eq!(
            PidMode::from("service:db".to_string()),
            PidMode::Service("db".to_string())
        );
        assert_eq!(
            PidMode::from("private".to_string()),
            PidMode::Other("private".to_string())
        );
        assert_eq!(PidMode::from("host".to_string()), PidMode::Host);
    }
    use bollard::models::{HostConfig, Mount as EngineMount};
    use pretty_assertions::assert_eq;

    #[test]
    fn healthcheck_time_to_unhealthy() {
        let secs = |n: u64| Some((n * 1_000_000_000) as i64);

        // start_period + retries × (interval + probe timeout)
        let hc = Healthcheck {
            interval: secs(5),
            timeout: secs(2),
            start_period: secs(10),
            retries: Some(4),
            ..Default::default()
        };
        assert_eq!(hc.time_to_unhealthy(), Duration::from_secs(10 + 4 * 7));

        // engine defaults: no grace period, 3 retries of a 30s probe every 30s
        let hc = Healthcheck::default();
        assert_eq!(hc.time_to_unhealthy(), Duration::from_secs(3 * 60));

        // a zeroed or negative field reads as unset
        let hc = Healthcheck {
            interval: Some(0),
            timeout: Some(0),
            start_period: Some(0),
            retries: Some(0),
            ..Default::default()
        };
        assert_eq!(hc.time_to_unhealthy(), Duration::from_secs(3 * 60));

        let hc = Healthcheck {
            interval: Some(-1),
            start_period: Some(-1),
            retries: Some(-1),
            ..Default::default()
        };
        assert_eq!(hc.time_to_unhealthy(), Duration::from_secs(3 * 60));

        // a config that would overflow the arithmetic saturates
        let hc = Healthcheck {
            interval: Some(i64::MAX),
            timeout: Some(i64::MAX),
            retries: Some(i64::MAX),
            ..Default::default()
        };
        assert_eq!(hc.time_to_unhealthy(), Duration::MAX);
    }

    fn vol_mount(target: &str, source: &str) -> EngineMount {
        EngineMount {
            typ: Some(MountType::VOLUME),
            target: Some(target.to_string()),
            source: Some(source.to_string()),
            read_only: Some(false),
            ..Default::default()
        }
    }

    fn inspect_with_mounts(mounts: Vec<EngineMount>) -> ContainerInspectResponse {
        inspect_with(Some(mounts), None)
    }

    fn inspect_with_binds(binds: Vec<&str>) -> ContainerInspectResponse {
        inspect_with(None, Some(binds.into_iter().map(String::from).collect()))
    }

    fn inspect_with(
        mounts: Option<Vec<EngineMount>>,
        binds: Option<Vec<String>>,
    ) -> ContainerInspectResponse {
        ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                mounts,
                binds,
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn inspect_canonicalizes_mount_order() {
        let c: LocalContainer = inspect_with_mounts(vec![
            vol_mount("/c", "vol-c"),
            vol_mount("/a", "vol-a"),
            vol_mount("/b", "vol-b"),
        ])
        .try_into()
        .unwrap();
        let targets: Vec<&str> = c.config.volumes.iter().map(|m| m.target()).collect();
        assert_eq!(targets, vec!["/a", "/b", "/c"]);
    }

    #[test]
    fn inspect_preserves_unsupported_mount_types_as_other() {
        // An `image` mount on an existing container must not cause the inspect
        // conversion to fail — it round-trips as `Mount::Other`.
        let image_mount = EngineMount {
            typ: Some(MountType::IMAGE),
            target: Some("/data".to_string()),
            source: Some("some/image".to_string()),
            ..Default::default()
        };
        let c: LocalContainer = inspect_with_mounts(vec![image_mount]).try_into().unwrap();
        assert_eq!(c.config.volumes.len(), 1);
        match c.config.volumes.first().unwrap() {
            Mount::Other { target, kind } => {
                assert_eq!(target, "/data");
                assert_eq!(kind, "image");
            }
            other => panic!("expected Mount::Other, got {other:?}"),
        }
    }

    #[test]
    fn inspect_reads_bool_host_flags() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                init: Some(true),
                privileged: Some(true),
                readonly_rootfs: Some(true),
                ..Default::default()
            }),
            config: Some(bollard::models::ContainerConfig {
                tty: Some(true),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(c.config.init, Some(true));
        assert!(c.config.privileged);
        assert!(c.config.read_only);
        assert!(c.config.tty);
    }

    #[test]
    fn inspect_defaults_missing_bool_flags_to_false_and_init_to_none() {
        let c: LocalContainer = inspect_with_mounts(vec![]).try_into().unwrap();
        assert_eq!(c.config.init, None);
        assert!(!c.config.privileged);
        assert!(!c.config.read_only);
        assert!(!c.config.tty);
    }

    fn inspect_exited_with(exit_code: Option<i64>) -> ContainerInspectResponse {
        ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig::default()),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::EXITED),
                exit_code,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn inspect_captures_exit_code() {
        let c: LocalContainer = inspect_exited_with(Some(0)).try_into().unwrap();
        assert_eq!(c.state.status, ContainerStatus::Stopped(0));

        let c: LocalContainer = inspect_exited_with(Some(137)).try_into().unwrap();
        assert_eq!(c.state.status, ContainerStatus::Stopped(137));
    }

    #[test]
    fn inspect_defaults_a_missing_exit_code_to_zero() {
        let c: LocalContainer = inspect_exited_with(None).try_into().unwrap();
        assert_eq!(c.state.status, ContainerStatus::Stopped(0));
    }

    #[test]
    fn inspect_reports_no_exit_code_for_a_running_container() {
        let c: LocalContainer = inspect_with_mounts(vec![]).try_into().unwrap();
        assert_eq!(c.state.status, ContainerStatus::Running);
    }

    fn inspect_created_with(exit_code: Option<i64>) -> ContainerInspectResponse {
        ContainerInspectResponse {
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::CREATED),
                exit_code,
                ..Default::default()
            }),
            ..inspect_exited_with(exit_code)
        }
    }

    #[test]
    fn inspect_reads_a_created_container_with_an_exit_code_as_failed() {
        // The runtime could not exec the command, so the engine never ran it.
        let c: LocalContainer = inspect_created_with(Some(127)).try_into().unwrap();
        assert_eq!(c.state.status, ContainerStatus::Failed(127));
    }

    #[test]
    fn inspect_reads_a_created_container_without_an_exit_code_as_created() {
        let c: LocalContainer = inspect_created_with(None).try_into().unwrap();
        assert_eq!(c.state.status, ContainerStatus::Created);

        let c: LocalContainer = inspect_created_with(Some(0)).try_into().unwrap();
        assert_eq!(c.state.status, ContainerStatus::Created);
    }

    #[test]
    fn inspect_maps_health_status() {
        let with_status = |status: HealthStatusEnum| ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig::default()),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                health: Some(bollard::models::Health {
                    status: Some(status),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        for (status, expected) in [
            (HealthStatusEnum::HEALTHY, Health::Healthy),
            (HealthStatusEnum::UNHEALTHY, Health::Unhealthy),
            (HealthStatusEnum::STARTING, Health::Starting),
            (HealthStatusEnum::NONE, Health::None),
        ] {
            let c: LocalContainer = with_status(status).try_into().unwrap();
            assert_eq!(c.state.health, expected);
        }
    }

    #[test]
    fn inspect_health_is_none_when_absent() {
        let c: LocalContainer = inspect_with_mounts(vec![]).try_into().unwrap();
        assert_eq!(c.state.health, Health::None);
    }

    #[test]
    fn container_create_body_emits_bool_host_flags() {
        let cfg = ContainerConfig {
            init: Some(false),
            privileged: true,
            read_only: true,
            tty: true,
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        assert_eq!(body.tty, Some(true));
        let hc = body.host_config.unwrap();
        assert_eq!(hc.init, Some(false));
        assert_eq!(hc.privileged, Some(true));
        assert_eq!(hc.readonly_rootfs, Some(true));
    }

    #[test]
    fn container_create_body_preserves_init_none() {
        let cfg = ContainerConfig::default();
        let body: ContainerCreateBody = cfg.into();
        assert_eq!(body.tty, Some(false));
        let hc = body.host_config.unwrap();
        assert_eq!(hc.init, None);
        assert_eq!(hc.privileged, Some(false));
        assert_eq!(hc.readonly_rootfs, Some(false));
    }

    #[test]
    fn container_create_body_emits_ports() {
        let cfg = ContainerConfig {
            ports: Vec::from([
                "8080:80".parse().unwrap(),
                "127.0.0.1:8081:80".parse().unwrap(),
                "53:53/udp".parse().unwrap(),
            ]),
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        assert_eq!(
            body.exposed_ports,
            Some(vec!["53/udp".into(), "80/tcp".into()])
        );
        let bindings = body.host_config.unwrap().port_bindings.unwrap();
        assert_eq!(
            bindings["80/tcp"],
            Some(vec![
                bollard::models::PortBinding {
                    host_ip: None,
                    host_port: Some("8080".to_string()),
                },
                bollard::models::PortBinding {
                    host_ip: Some("127.0.0.1".to_string()),
                    host_port: Some("8081".to_string()),
                },
            ])
        );
        assert_eq!(
            bindings["53/udp"],
            Some(vec![bollard::models::PortBinding {
                host_ip: None,
                host_port: Some("53".to_string()),
            }])
        );
    }

    #[test]
    fn container_create_body_omits_empty_ports() {
        let body: ContainerCreateBody = ContainerConfig::default().into();
        assert_eq!(body.exposed_ports, None);
        assert_eq!(body.host_config.unwrap().port_bindings, None);
    }

    #[test]
    fn inspect_reads_port_bindings() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                port_bindings: Some(bollard::models::PortMap::from([(
                    "80/tcp".to_string(),
                    Some(vec![bollard::models::PortBinding {
                        // the engine reports unset values as empty strings
                        host_ip: Some("".to_string()),
                        host_port: Some("8080".to_string()),
                    }]),
                )])),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(c.config.ports, Vec::from(["8080:80".parse().unwrap()]));
    }

    #[test]
    fn ports_round_trip_through_create_and_inspect() {
        // In canonical order (sorted by container port then protocol), so the
        // round trip through create and inspect is the identity.
        let ports = Vec::from([
            "53:53/udp".parse().unwrap(),
            "8080:80".parse().unwrap(),
            "127.0.0.1:8081:80".parse().unwrap(),
            "443".parse().unwrap(),
            "8000:3000".parse().unwrap(),
        ]);
        let cfg = ContainerConfig {
            ports: ports.clone(),
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();

        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                port_bindings: body.host_config.unwrap().port_bindings,
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(c.config.ports, ports);
    }

    #[test]
    fn inspect_reads_only_the_network_modes_that_displace_user_networks() {
        let inspect = |mode: &str| -> Option<NetworkMode> {
            let resp = ContainerInspectResponse {
                id: Some("cid".to_string()),
                name: Some("/svc".to_string()),
                image: Some("img".to_string()),
                created: Some("2026-01-01T00:00:00Z".to_string()),
                host_config: Some(HostConfig {
                    network_mode: Some(mode.to_string()),
                    ..Default::default()
                }),
                state: Some(bollard::models::ContainerState {
                    status: Some(ContainerStateStatusEnum::RUNNING),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let c: LocalContainer = resp.try_into().unwrap();
            c.config.network_mode
        };

        assert_eq!(inspect("host"), Some(NetworkMode::Host));
        assert_eq!(inspect("none"), Some(NetworkMode::None));
        assert_eq!(
            inspect("container:0123abcd"),
            Some(NetworkMode::Container("0123abcd".to_string()))
        );
        assert_eq!(inspect("bridge"), Some(NetworkMode::Bridge));
        // for a user network the engine reports the network name
        assert_eq!(inspect("default_app-uuid"), None);
    }

    #[test]
    fn inspect_keeps_the_networks_reported_with_a_bridge_mode() {
        let inspect = |networks: &[&str]| -> LocalContainer {
            let resp = ContainerInspectResponse {
                id: Some("cid".to_string()),
                name: Some("/svc".to_string()),
                image: Some("img".to_string()),
                created: Some("2026-01-01T00:00:00Z".to_string()),
                host_config: Some(HostConfig {
                    network_mode: Some("bridge".to_string()),
                    ..Default::default()
                }),
                network_settings: Some(bollard::models::NetworkSettings {
                    networks: Some(
                        networks
                            .iter()
                            .map(|n| (n.to_string(), Default::default()))
                            .collect(),
                    ),
                    ..Default::default()
                }),
                state: Some(bollard::models::ContainerState {
                    status: Some(ContainerStateStatusEnum::RUNNING),
                    ..Default::default()
                }),
                ..Default::default()
            };
            resp.try_into().unwrap()
        };

        // Podman reports `bridge` for a container on a user network
        let c = inspect(&["default_app-uuid"]);
        assert_eq!(c.config.network_mode, Some(NetworkMode::Bridge));
        assert!(c.config.networks.contains_key("default_app-uuid"));
    }

    #[test]
    fn inspect_reads_string_fields() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                cgroup_parent: Some("/custom".to_string()),
                cgroupns_mode: Some(bollard::models::HostConfigCgroupnsModeEnum::HOST),
                cpuset_cpus: Some("0-3".to_string()),
                ipc_mode: Some("shareable".to_string()),
                pid_mode: Some("host".to_string()),
                runtime: Some("runc".to_string()),
                userns_mode: Some("host".to_string()),
                uts_mode: Some("host".to_string()),
                ..Default::default()
            }),
            config: Some(bollard::models::ContainerConfig {
                hostname: Some("my-host".to_string()),
                domainname: Some("example.com".to_string()),
                user: Some("1000:1000".to_string()),
                stop_signal: Some("SIGTERM".to_string()),
                working_dir: Some("/app".to_string()),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(c.config.cgroup, Some(Cgroup::Host));
        assert_eq!(c.config.cgroup_parent.as_deref(), Some("/custom"));
        assert_eq!(c.config.cpuset.as_deref(), Some("0-3"));
        assert_eq!(c.config.ipc, Some(IpcMode::Shareable));
        assert_eq!(c.config.pid, Some(PidMode::Host));
        assert_eq!(c.config.runtime.as_deref(), Some("runc"));
        assert_eq!(c.config.userns_mode.as_deref(), Some("host"));
        assert_eq!(c.config.uts.as_deref(), Some("host"));
        assert_eq!(c.config.hostname.as_deref(), Some("my-host"));
        assert_eq!(c.config.domainname.as_deref(), Some("example.com"));
        assert_eq!(c.config.user.as_deref(), Some("1000:1000"));
        assert_eq!(c.config.stop_signal.as_deref(), Some("SIGTERM"));
        assert_eq!(c.config.working_dir.as_deref(), Some("/app"));
    }

    #[test]
    fn container_create_body_emits_string_fields() {
        let cfg = ContainerConfig {
            cgroup: Some(Cgroup::Host),
            cgroup_parent: Some("/custom".to_string()),
            cpuset: Some("0-3".to_string()),
            domainname: Some("example.com".to_string()),
            hostname: Some("my-host".to_string()),
            ipc: Some(IpcMode::Container("db_rel-uuid".to_string())),
            pid: Some(PidMode::Container("db_rel-uuid".to_string())),
            runtime: Some("runc".to_string()),
            stop_signal: Some("SIGTERM".to_string()),
            user: Some("1000:1000".to_string()),
            userns_mode: Some("host".to_string()),
            uts: Some("host".to_string()),
            working_dir: Some("/app".to_string()),
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        assert_eq!(body.hostname.as_deref(), Some("my-host"));
        assert_eq!(body.domainname.as_deref(), Some("example.com"));
        assert_eq!(body.user.as_deref(), Some("1000:1000"));
        assert_eq!(body.stop_signal.as_deref(), Some("SIGTERM"));
        assert_eq!(body.working_dir.as_deref(), Some("/app"));
        let hc = body.host_config.unwrap();
        assert_eq!(
            hc.cgroupns_mode,
            Some(bollard::models::HostConfigCgroupnsModeEnum::HOST)
        );
        assert_eq!(hc.cgroup_parent.as_deref(), Some("/custom"));
        assert_eq!(hc.cpuset_cpus.as_deref(), Some("0-3"));
        assert_eq!(hc.ipc_mode.as_deref(), Some("container:db_rel-uuid"));
        assert_eq!(hc.pid_mode.as_deref(), Some("container:db_rel-uuid"));
        assert_eq!(hc.runtime.as_deref(), Some("runc"));
        assert_eq!(hc.userns_mode.as_deref(), Some("host"));
        assert_eq!(hc.uts_mode.as_deref(), Some("host"));
    }

    #[test]
    fn inspect_reads_number_host_fields() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                cpu_realtime_period: Some(1_000_000),
                cpu_realtime_runtime: Some(950_000),
                cpu_shares: Some(2048),
                memory: Some(1073741824),
                memory_reservation: Some(536870912),
                nano_cpus: Some(1_500_000_000),
                oom_score_adj: Some(-500),
                pids_limit: Some(100),
                shm_size: Some(67108864),
                ..Default::default()
            }),
            config: Some(bollard::models::ContainerConfig {
                stop_timeout: Some(30),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(c.config.cpu_rt_period, 1_000_000);
        assert_eq!(c.config.cpu_rt_runtime, 950_000);
        assert_eq!(c.config.cpu_shares, 2048);
        assert_eq!(c.config.mem_limit, 1073741824);
        assert_eq!(c.config.mem_reservation, 536870912);
        assert_eq!(c.config.nano_cpus, 1_500_000_000);
        assert_eq!(c.config.oom_score_adj, Some(-500));
        assert_eq!(c.config.pids_limit, Some(100));
        assert_eq!(c.config.shm_size, Some(67108864));
        assert_eq!(c.config.stop_grace_period, Some(30));
    }

    #[test]
    fn container_create_body_emits_number_host_fields() {
        let cfg = ContainerConfig {
            cpu_rt_period: 1_000_000,
            cpu_rt_runtime: 950_000,
            cpu_shares: 2048,
            mem_limit: 1073741824,
            mem_reservation: 536870912,
            nano_cpus: 1_500_000_000,
            oom_score_adj: Some(-500),
            pids_limit: Some(100),
            shm_size: Some(67108864),
            stop_grace_period: Some(30),
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        assert_eq!(body.stop_timeout, Some(30));
        let hc = body.host_config.unwrap();
        assert_eq!(hc.cpu_realtime_period, Some(1_000_000));
        assert_eq!(hc.cpu_realtime_runtime, Some(950_000));
        assert_eq!(hc.cpu_shares, Some(2048));
        assert_eq!(hc.memory, Some(1073741824));
        assert_eq!(hc.memory_reservation, Some(536870912));
        assert_eq!(hc.nano_cpus, Some(1_500_000_000));
        assert_eq!(hc.oom_score_adj, Some(-500));
        assert_eq!(hc.pids_limit, Some(100));
        assert_eq!(hc.shm_size, Some(67108864));
    }

    #[test]
    fn inspect_reads_extra_hosts() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                extra_hosts: Some(vec![
                    "foo:127.0.0.1".to_string(),
                    "bar:8.8.8.8".to_string(),
                    "v6:2001:db8::1".to_string(),
                    "other-v6:::1".to_string(),
                ]),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(
            c.config.extra_hosts,
            HashMap::from([
                ("foo".to_string(), "127.0.0.1".to_string()),
                ("bar".to_string(), "8.8.8.8".to_string()),
                ("v6".to_string(), "2001:db8::1".to_string()),
                ("other-v6".to_string(), "::1".to_string()),
            ])
        );
    }

    #[test]
    fn container_create_body_emits_extra_hosts() {
        let cfg = ContainerConfig {
            extra_hosts: HashMap::from([
                ("foo".to_string(), "127.0.0.1".to_string()),
                ("bar".to_string(), "8.8.8.8".to_string()),
            ]),
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();
        let mut hosts = hc.extra_hosts.unwrap();
        hosts.sort();
        assert_eq!(
            hosts,
            vec!["bar:8.8.8.8".to_string(), "foo:127.0.0.1".to_string()]
        );

        // An empty map should not emit an ExtraHosts entry on the engine request
        let empty: ContainerCreateBody = ContainerConfig::default().into();
        assert_eq!(empty.host_config.unwrap().extra_hosts, None);
    }

    #[test]
    fn inspect_reads_sysctls() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                sysctls: Some(HashMap::from([
                    ("net.core.somaxconn".to_string(), "1024".to_string()),
                    ("net.ipv4.tcp_syncookies".to_string(), "0".to_string()),
                ])),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(
            c.config.sysctls,
            HashMap::from([
                ("net.core.somaxconn".to_string(), "1024".to_string()),
                ("net.ipv4.tcp_syncookies".to_string(), "0".to_string()),
            ])
        );
    }

    #[test]
    fn container_create_body_emits_sysctls() {
        let cfg = ContainerConfig {
            sysctls: HashMap::from([("net.core.somaxconn".to_string(), "1024".to_string())]),
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();
        assert_eq!(
            hc.sysctls,
            Some(HashMap::from([(
                "net.core.somaxconn".to_string(),
                "1024".to_string()
            )]))
        );

        // An empty map should not emit a Sysctls entry on the engine request
        let empty: ContainerCreateBody = ContainerConfig::default().into();
        assert_eq!(empty.host_config.unwrap().sysctls, None);
    }

    #[test]
    fn inspect_reads_annotations() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                annotations: Some(HashMap::from([(
                    "com.example.foo".to_string(),
                    "bar".to_string(),
                )])),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(
            c.config.annotations,
            HashMap::from([("com.example.foo".to_string(), "bar".to_string())])
        );
    }

    #[test]
    fn container_create_body_emits_annotations() {
        let cfg = ContainerConfig {
            annotations: HashMap::from([("com.example.foo".to_string(), "bar".to_string())]),
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();
        assert_eq!(
            hc.annotations,
            Some(HashMap::from([(
                "com.example.foo".to_string(),
                "bar".to_string()
            )]))
        );

        // An empty map should not emit an Annotations entry on the engine request
        let empty: ContainerCreateBody = ContainerConfig::default().into();
        assert_eq!(empty.host_config.unwrap().annotations, None);
    }

    #[test]
    fn inspect_reads_dns_config() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                dns: Some(vec!["8.8.8.8".to_string(), "9.9.9.9".to_string()]),
                dns_options: Some(vec!["use-vc".to_string()]),
                dns_search: Some(vec!["example.com".to_string()]),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(
            c.config.dns,
            vec!["8.8.8.8".to_string(), "9.9.9.9".to_string()]
        );
        assert_eq!(c.config.dns_opt, vec!["use-vc".to_string()]);
        assert_eq!(c.config.dns_search, vec!["example.com".to_string()]);
    }

    #[test]
    fn container_create_body_emits_dns_config() {
        let cfg = ContainerConfig {
            dns: vec!["8.8.8.8".to_string(), "9.9.9.9".to_string()],
            dns_opt: vec!["use-vc".to_string(), "no-tld-query".to_string()],
            dns_search: vec!["dc1.example.com".to_string()],
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();
        assert_eq!(
            hc.dns,
            Some(vec!["8.8.8.8".to_string(), "9.9.9.9".to_string()])
        );
        assert_eq!(
            hc.dns_options,
            Some(vec!["use-vc".to_string(), "no-tld-query".to_string()])
        );
        assert_eq!(hc.dns_search, Some(vec!["dc1.example.com".to_string()]));

        // Empty lists should not emit Dns/DnsOptions/DnsSearch on the engine request
        let empty: ContainerCreateBody = ContainerConfig::default().into();
        let hc = empty.host_config.unwrap();
        assert_eq!(hc.dns, None);
        assert_eq!(hc.dns_options, None);
        assert_eq!(hc.dns_search, None);
    }

    #[test]
    fn inspect_reads_cap_config() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                cap_add: Some(vec!["ALL".to_string()]),
                cap_drop: Some(vec!["NET_ADMIN".to_string(), "SYS_ADMIN".to_string()]),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(c.config.cap_add, vec!["ALL".to_string()]);
        assert_eq!(
            c.config.cap_drop,
            vec!["NET_ADMIN".to_string(), "SYS_ADMIN".to_string()]
        );
    }

    #[test]
    fn container_create_body_emits_cap_config() {
        let cfg = ContainerConfig {
            cap_add: vec!["ALL".to_string()],
            cap_drop: vec!["NET_ADMIN".to_string(), "SYS_ADMIN".to_string()],
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();
        assert_eq!(hc.cap_add, Some(vec!["ALL".to_string()]));
        assert_eq!(
            hc.cap_drop,
            Some(vec!["NET_ADMIN".to_string(), "SYS_ADMIN".to_string()])
        );

        // Empty lists should not emit CapAdd/CapDrop on the engine request
        let empty: ContainerCreateBody = ContainerConfig::default().into();
        let hc = empty.host_config.unwrap();
        assert_eq!(hc.cap_add, None);
        assert_eq!(hc.cap_drop, None);
    }

    #[test]
    fn inspect_reads_group_add() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                group_add: Some(vec!["mail".to_string(), "1000".to_string()]),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(
            c.config.group_add,
            vec!["mail".to_string(), "1000".to_string()]
        );
    }

    #[test]
    fn container_create_body_emits_group_add() {
        let cfg = ContainerConfig {
            group_add: vec!["mail".to_string(), "1000".to_string()],
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();
        assert_eq!(
            hc.group_add,
            Some(vec!["mail".to_string(), "1000".to_string()])
        );

        // Empty list should not emit GroupAdd on the engine request
        let empty: ContainerCreateBody = ContainerConfig::default().into();
        assert_eq!(empty.host_config.unwrap().group_add, None);
    }

    fn device(source: &str, target: &str, permissions: &str) -> DeviceMapping {
        DeviceMapping {
            source: source.to_string(),
            target: target.to_string(),
            permissions: permissions.to_string(),
        }
    }

    #[test]
    fn inspect_reads_devices_and_normalizes_engine_defaults() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                devices: Some(vec![
                    bollard::models::DeviceMapping {
                        path_on_host: Some("/dev/ttyUSB0".to_string()),
                        path_in_container: Some("/dev/ttyUSB1".to_string()),
                        cgroup_permissions: Some("rw".to_string()),
                    },
                    // unset container path and permissions fall back to the
                    // host path and `rwm`
                    bollard::models::DeviceMapping {
                        path_on_host: Some("/dev/sda".to_string()),
                        path_in_container: Some("".to_string()),
                        cgroup_permissions: None,
                    },
                ]),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(
            c.config.devices,
            vec![
                device("/dev/sda", "/dev/sda", "rwm"),
                device("/dev/ttyUSB0", "/dev/ttyUSB1", "rw"),
            ]
        );
    }

    #[test]
    fn container_create_body_emits_devices() {
        let cfg = ContainerConfig {
            devices: vec![device("/dev/ttyUSB0", "/dev/ttyUSB0", "rwm")],
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();
        assert_eq!(
            hc.devices,
            Some(vec![bollard::models::DeviceMapping {
                path_on_host: Some("/dev/ttyUSB0".to_string()),
                path_in_container: Some("/dev/ttyUSB0".to_string()),
                cgroup_permissions: Some("rwm".to_string()),
            }])
        );

        // An empty set should not emit Devices on the engine request
        let empty: ContainerCreateBody = ContainerConfig::default().into();
        assert_eq!(empty.host_config.unwrap().devices, None);
    }

    #[test]
    fn inspect_reads_device_cgroup_rules() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                device_cgroup_rules: Some(vec!["c 1:3 mr".to_string(), "a 7:* rmw".to_string()]),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(
            c.config.device_cgroup_rules,
            vec!["c 1:3 mr".to_string(), "a 7:* rmw".to_string()]
        );
    }

    #[test]
    fn container_create_body_emits_device_cgroup_rules() {
        let cfg = ContainerConfig {
            device_cgroup_rules: vec!["c 1:3 mr".to_string()],
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();
        assert_eq!(hc.device_cgroup_rules, Some(vec!["c 1:3 mr".to_string()]));

        // An empty list should not emit DeviceCgroupRules on the engine request
        let empty: ContainerCreateBody = ContainerConfig::default().into();
        assert_eq!(empty.host_config.unwrap().device_cgroup_rules, None);
    }

    #[test]
    fn inspect_reads_tmpfs() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                tmpfs: Some(HashMap::from([(
                    "/run".to_string(),
                    "mode=755,uid=1009,gid=1009".to_string(),
                )])),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(
            c.config.tmpfs,
            HashMap::from([(
                "/run".to_string(),
                TmpfsOptions {
                    mode: Some("755".to_string()),
                    uid: Some(1009),
                    gid: Some(1009),
                }
            )])
        );
    }

    #[test]
    fn inspect_ignores_unrecognized_tmpfs_options() {
        // Options outside `mode`/`uid`/`gid`, and unparsable values, are
        // ignored rather than rejected: the tmpfs may have been set up by
        // another tool.
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                tmpfs: Some(HashMap::from([(
                    "/run".to_string(),
                    "rw,noexec,mode=755,uid=notanumber".to_string(),
                )])),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(
            c.config.tmpfs,
            HashMap::from([(
                "/run".to_string(),
                TmpfsOptions {
                    mode: Some("755".to_string()),
                    uid: None,
                    gid: None,
                }
            )])
        );
    }

    #[test]
    fn container_create_body_emits_tmpfs() {
        let cfg = ContainerConfig {
            tmpfs: HashMap::from([(
                "/run".to_string(),
                TmpfsOptions {
                    mode: Some("755".to_string()),
                    uid: Some(1009),
                    gid: Some(1009),
                },
            )]),
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();
        assert_eq!(
            hc.tmpfs,
            Some(HashMap::from([(
                "/run".to_string(),
                "mode=755,uid=1009,gid=1009".to_string()
            )]))
        );

        // An empty map should not emit Tmpfs on the engine request
        let empty: ContainerCreateBody = ContainerConfig::default().into();
        assert_eq!(empty.host_config.unwrap().tmpfs, None);
    }

    #[test]
    fn inspect_reads_ulimits() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                ulimits: Some(vec![bollard::models::ResourcesUlimits {
                    name: Some("nofile".to_string()),
                    soft: Some(20000),
                    hard: Some(40000),
                }]),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(
            c.config.ulimits,
            HashMap::from([(
                "nofile".to_string(),
                Ulimit {
                    soft: 20000,
                    hard: 40000
                }
            )])
        );
    }

    #[test]
    fn container_create_body_emits_ulimits() {
        let cfg = ContainerConfig {
            ulimits: HashMap::from([(
                "nofile".to_string(),
                Ulimit {
                    soft: 20000,
                    hard: 40000,
                },
            )]),
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();
        assert_eq!(
            hc.ulimits,
            Some(vec![bollard::models::ResourcesUlimits {
                name: Some("nofile".to_string()),
                soft: Some(20000),
                hard: Some(40000),
            }])
        );

        // An empty map should not emit Ulimits on the engine request
        let empty: ContainerCreateBody = ContainerConfig::default().into();
        assert_eq!(empty.host_config.unwrap().ulimits, None);
    }

    #[test]
    fn inspect_reads_security_opt() {
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                security_opt: Some(vec![
                    "no-new-privileges=true".to_string(),
                    "seccomp=unconfined".to_string(),
                ]),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(
            c.config.security_opt,
            vec![
                "no-new-privileges=true".to_string(),
                "seccomp=unconfined".to_string()
            ]
        );
    }

    #[test]
    fn container_create_body_emits_security_opt() {
        let cfg = ContainerConfig {
            security_opt: vec!["apparmor=unconfined".to_string()],
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();
        assert_eq!(
            hc.security_opt,
            Some(vec!["apparmor=unconfined".to_string()])
        );

        // An empty list should not emit SecurityOpt on the engine request
        let empty: ContainerCreateBody = ContainerConfig::default().into();
        let hc = empty.host_config.unwrap();
        assert_eq!(hc.security_opt, None);
    }

    #[test]
    fn inspect_collapses_default_sentinels() {
        // Engine reports `""` and `0` for fields the user didn't set; the
        // inspect path collapses those sentinels to the field's default
        // (`None` for string options, `0` for numeric fields) so target
        // round-trip is stable without LABEL_CONFIG_FIELDS tracking.
        let resp = ContainerInspectResponse {
            id: Some("cid".to_string()),
            name: Some("/svc".to_string()),
            image: Some("img".to_string()),
            created: Some("2026-01-01T00:00:00Z".to_string()),
            host_config: Some(HostConfig {
                cgroupns_mode: Some(bollard::models::HostConfigCgroupnsModeEnum::EMPTY),
                cgroup_parent: Some(String::new()),
                cpuset_cpus: Some(String::new()),
                ipc_mode: Some(String::new()),
                pid_mode: Some(String::new()),
                cpu_realtime_period: Some(0),
                cpu_realtime_runtime: Some(0),
                cpu_shares: Some(0),
                memory: Some(0),
                memory_reservation: Some(0),
                nano_cpus: Some(0),
                oom_score_adj: Some(0),
                userns_mode: Some(String::new()),
                uts_mode: Some(String::new()),
                ..Default::default()
            }),
            config: Some(bollard::models::ContainerConfig {
                domainname: Some(String::new()),
                ..Default::default()
            }),
            state: Some(bollard::models::ContainerState {
                status: Some(ContainerStateStatusEnum::RUNNING),
                ..Default::default()
            }),
            ..Default::default()
        };
        let c: LocalContainer = resp.try_into().unwrap();
        assert_eq!(c.config.cgroup, None);
        assert_eq!(c.config.cgroup_parent, None);
        assert_eq!(c.config.cpuset, None);
        assert_eq!(c.config.cpu_rt_period, 0);
        assert_eq!(c.config.cpu_rt_runtime, 0);
        assert_eq!(c.config.cpu_shares, 0);
        assert_eq!(c.config.domainname, None);
        assert_eq!(c.config.mem_limit, 0);
        assert_eq!(c.config.mem_reservation, 0);
        assert_eq!(c.config.nano_cpus, 0);
        assert_eq!(c.config.oom_score_adj, None);
        assert_eq!(c.config.userns_mode, None);
        assert_eq!(c.config.uts, None);
        assert_eq!(c.config.ipc, None);
        assert_eq!(c.config.pid, None);
    }

    #[test]
    fn inspect_fails_on_missing_mount_target() {
        let no_target = EngineMount {
            typ: Some(MountType::VOLUME),
            target: None,
            source: Some("vol".to_string()),
            ..Default::default()
        };
        let result: Result<LocalContainer> = inspect_with_mounts(vec![no_target]).try_into();
        assert!(result.is_err());
    }

    #[test]
    fn inspect_reads_binds_as_bind_mounts() {
        let c: LocalContainer = inspect_with_binds(vec![
            "/host/a:/container/a",
            "/host/b:/container/b:ro",
            "/host/c:/container/c:ro,rshared",
        ])
        .try_into()
        .unwrap();
        assert_eq!(
            c.config.volumes.into_iter().collect::<Vec<_>>(),
            vec![
                Mount::Bind {
                    target: "/container/a".to_string(),
                    source: "/host/a".to_string(),
                    read_only: false,
                    propagation: BindPropagation::Rprivate,
                    create_host_path: true,
                },
                Mount::Bind {
                    target: "/container/b".to_string(),
                    source: "/host/b".to_string(),
                    read_only: true,
                    propagation: BindPropagation::Rprivate,
                    create_host_path: true,
                },
                Mount::Bind {
                    target: "/container/c".to_string(),
                    source: "/host/c".to_string(),
                    read_only: true,
                    propagation: BindPropagation::Rshared,
                    create_host_path: true,
                },
            ]
        );
    }

    #[test]
    fn inspect_merges_mounts_and_binds() {
        let response = inspect_with(
            Some(vec![vol_mount("/c", "vol-c")]),
            Some(vec!["/host/a:/a".to_string(), "/host/b:/b:ro".to_string()]),
        );
        let c: LocalContainer = response.try_into().unwrap();
        // Volume mounts order before bind mounts, each group by target.
        let targets: Vec<&str> = c.config.volumes.iter().map(|m| m.target()).collect();
        assert_eq!(targets, vec!["/c", "/a", "/b"]);
    }

    #[test]
    fn inspect_ignores_unknown_bind_options() {
        // SELinux labels and other engine-applied options are not modeled and
        // must not cause the parse to fail.
        let c: LocalContainer = inspect_with_binds(vec!["/h:/t:z,Z,nocopy,rw"])
            .try_into()
            .unwrap();
        assert_eq!(
            c.config.volumes.first().unwrap(),
            &Mount::Bind {
                target: "/t".to_string(),
                source: "/h".to_string(),
                read_only: false,
                propagation: BindPropagation::Rprivate,
                create_host_path: true,
            }
        );
    }

    #[test]
    fn inspect_fails_on_malformed_bind_spec() {
        let result: Result<LocalContainer> = inspect_with_binds(vec!["/just-a-source"]).try_into();
        assert!(result.is_err());

        let result: Result<LocalContainer> = inspect_with_binds(vec![":/target"]).try_into();
        assert!(result.is_err());

        let result: Result<LocalContainer> = inspect_with_binds(vec!["/source:"]).try_into();
        assert!(result.is_err());
    }

    #[test]
    fn inspect_reads_named_volume_binds_as_volume_mounts() {
        // Podman reports every mount through `HostConfig.Binds`, including
        // named volumes. A source that isn't an absolute path names a volume,
        // so it must not be read back as a bind mount.
        // Spec string as reported by podman 6.1.2 for a named volume created
        // through `HostConfig.Mounts`.
        let c: LocalContainer =
            inspect_with_binds(vec!["vol-one:/one:rprivate,nosuid,nodev,rbind"])
                .try_into()
                .unwrap();
        assert_eq!(
            c.config.volumes.first().unwrap(),
            &Mount::Volume {
                target: "/one".to_string(),
                source: "vol-one".to_string(),
                read_only: false,
                nocopy: false,
                subpath: None,
            }
        );
    }

    #[test]
    fn inspect_reads_podman_bind_propagation() {
        // podman encodes propagation into the bind spec, with the option order
        // varying by whether BindOptions was set at create time.
        for (spec, expected) in [
            ("/etc:/data:bind,private", BindPropagation::Private),
            ("/etc:/data:rprivate,rbind", BindPropagation::Rprivate),
            ("/etc:/data:shared,bind", BindPropagation::Shared),
        ] {
            let c: LocalContainer = inspect_with_binds(vec![spec]).try_into().unwrap();
            match c.config.volumes.first().unwrap() {
                Mount::Bind { propagation, .. } => assert_eq!(*propagation, expected, "{spec}"),
                other => panic!("{spec} parsed as {other:?}"),
            }
        }
    }

    #[test]
    fn inspect_reads_volume_spec_options() {
        let c: LocalContainer = inspect_with_binds(vec!["vol-one:/one:ro,nocopy"])
            .try_into()
            .unwrap();
        assert_eq!(
            c.config.volumes.first().unwrap(),
            &Mount::Volume {
                target: "/one".to_string(),
                source: "vol-one".to_string(),
                read_only: true,
                nocopy: true,
                subpath: None,
            }
        );
    }

    #[test]
    fn named_volume_reads_identically_from_binds_and_mounts() {
        // The same volume must produce the same config whether the engine
        // reports it under `HostConfig.Mounts` (docker) or `HostConfig.Binds`
        // (podman), or `start` sees a spurious config mismatch and loops
        // recreating the container.
        let from_mounts: LocalContainer = inspect_with_mounts(vec![vol_mount("/one", "vol-one")])
            .try_into()
            .unwrap();
        let from_binds: LocalContainer =
            inspect_with_binds(vec!["vol-one:/one:rprivate,nosuid,nodev,rbind"])
                .try_into()
                .unwrap();
        assert_eq!(from_mounts.config.volumes, from_binds.config.volumes);
        assert_eq!(
            serde_json::to_value(&from_binds.config.volumes).unwrap(),
            serde_json::json!([{"type": "volume", "source": "vol-one", "target": "/one"}]),
        );
    }

    #[test]
    fn inspect_reads_mixed_volume_and_bind_specs() {
        let c: LocalContainer = inspect_with_binds(vec![
            "vol-one:/one:rw,rprivate",
            "/host/path:/two:ro",
            "./relative:/three",
        ])
        .try_into()
        .unwrap();
        let kinds: Vec<&str> = c
            .config
            .volumes
            .iter()
            .map(|m| match m {
                Mount::Volume { .. } => "volume",
                Mount::Bind { .. } => "bind",
                _ => "other",
            })
            .collect();
        // Sorted by target: /one, /three, /two. A relative source is not a host
        // path, so it is treated as a volume name like any other non-absolute
        // source.
        assert_eq!(kinds, vec!["volume", "volume", "bind"]);
    }

    fn create_host_path_test_volumes() -> BTreeSet<Mount> {
        BTreeSet::from([
            Mount::Bind {
                target: "/created".to_string(),
                source: "/host/created".to_string(),
                read_only: false,
                propagation: BindPropagation::default(),
                create_host_path: true,
            },
            Mount::Bind {
                target: "/created-ro".to_string(),
                source: "/host/created-ro".to_string(),
                read_only: true,
                propagation: BindPropagation::Rshared,
                create_host_path: true,
            },
            Mount::Bind {
                target: "/existing".to_string(),
                source: "/host/existing".to_string(),
                read_only: false,
                propagation: BindPropagation::default(),
                create_host_path: false,
            },
            Mount::Volume {
                target: "/vol".to_string(),
                source: "vol-one".to_string(),
                read_only: false,
                nocopy: false,
                subpath: None,
            },
        ])
    }

    #[test]
    fn container_create_body_emits_create_host_path_binds_as_binds() {
        let cfg = ContainerConfig {
            volumes: create_host_path_test_volumes(),
            ..Default::default()
        };
        let body: ContainerCreateBody = cfg.into();
        let hc = body.host_config.unwrap();

        // The engine only creates a missing bind source on every API version
        // when the bind is passed through `HostConfig.Binds`.
        assert_eq!(
            hc.binds.unwrap(),
            vec![
                // the default propagation is written out explicitly
                "/host/created:/created:rprivate".to_string(),
                "/host/created-ro:/created-ro:ro,rshared".to_string(),
            ]
        );
        let targets: Vec<String> = hc
            .mounts
            .unwrap()
            .into_iter()
            .map(|m| m.target.unwrap())
            .collect();
        assert_eq!(targets, vec!["/vol", "/existing"]);
    }

    #[test]
    fn container_create_body_omits_empty_binds_and_mounts() {
        let body: ContainerCreateBody = ContainerConfig::default().into();
        let hc = body.host_config.unwrap();
        assert!(hc.binds.is_none());
        assert!(hc.mounts.is_none());
    }

    #[test]
    fn create_host_path_binds_round_trip_through_inspect() {
        let volumes = create_host_path_test_volumes();
        let cfg = ContainerConfig {
            volumes: volumes.clone(),
            ..Default::default()
        };
        let hc = ContainerCreateBody::from(cfg).host_config.unwrap();
        let c: LocalContainer = inspect_with(hc.mounts, hc.binds).try_into().unwrap();
        assert_eq!(c.config.volumes, volumes);
    }

    #[test]
    fn serializes_only_engine_reported_fields_by_default() {
        // A default config serializes to only the fields the engine reports
        // for every container, so that the serialized form of any config is
        // what the caller set. A new field failing this needs a
        // `skip_serializing_if`.
        assert_eq!(
            serde_json::to_value(ContainerConfig::default()).unwrap(),
            serde_json::json!({"restart_policy": {"name": "no"}})
        );
        assert_eq!(
            serde_json::to_value(Healthcheck::default()).unwrap(),
            serde_json::json!({})
        );
        assert_eq!(
            serde_json::to_value(NetworkSettings::default()).unwrap(),
            serde_json::json!({})
        );
    }
}
