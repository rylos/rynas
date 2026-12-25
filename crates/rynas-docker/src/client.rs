//! The bollard client over `/var/run/docker.sock`. Only the calls rynas needs are wrapped
//! (lists, inspect, start/stop/restart, logs, events, disk usage, the registry digest):
//! nothing here forwards an arbitrary request to the engine.

use std::collections::HashMap;

use bollard::Docker;
use bollard::errors::Error as BErr;
use bollard::models as bm;
use bollard::query_parameters as qp;
use futures_util::{Stream, StreamExt};
use rynas_api_types::docker::{ImageSummary, LogLine, NetworkSummary, VolumeSummary};

use crate::model::{self, Seen};

/// Seconds to the answer head of a call (streams then last as long as they need).
pub const TIMEOUT_S: u64 = 30;
/// Seconds a container gets to stop before it is killed.
pub const STOP_GRACE_S: i32 = 30;
/// Most lines of a log tail.
pub const MAX_TAIL: u32 = 5000;

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerError {
    /// The socket is missing or does not answer.
    Unavailable(String),
    NotFound(String),
    Conflict(String),
    Failed(String),
}

impl std::fmt::Display for DockerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DockerError::Unavailable(m)
            | DockerError::NotFound(m)
            | DockerError::Conflict(m)
            | DockerError::Failed(m) => f.write_str(m),
        }
    }
}

impl From<BErr> for DockerError {
    fn from(e: BErr) -> Self {
        match e {
            BErr::DockerResponseServerError {
                status_code: 404,
                message,
            } => DockerError::NotFound(message),
            BErr::DockerResponseServerError {
                status_code: 409,
                message,
            } => DockerError::Conflict(message),
            BErr::DockerResponseServerError {
                status_code,
                message,
            } => DockerError::Failed(format!("Docker answered {status_code}: {message}")),
            BErr::SocketNotFoundError(p) => {
                DockerError::Unavailable(format!("no Docker socket at {p}"))
            }
            BErr::RequestTimeoutError => {
                DockerError::Unavailable("Docker did not answer in time".into())
            }
            BErr::HyperResponseError { .. } | BErr::IOError { .. } => {
                DockerError::Unavailable(format!("Docker is not reachable: {e}"))
            }
            other => DockerError::Failed(other.to_string()),
        }
    }
}

/// A connection to the engine (cheap to clone: a pooled client).
#[derive(Clone)]
pub struct Engine {
    docker: Docker,
}

impl Engine {
    /// Connects to `socket` and negotiates the API version with the engine (older engines
    /// get their own version; Docker 25+ is needed by today's managers anyway).
    pub async fn connect(socket: &str) -> Result<Self, DockerError> {
        let d = Docker::connect_with_unix(socket, TIMEOUT_S, bollard::API_DEFAULT_VERSION)?;
        let d = d.negotiate_version().await?;
        Ok(Self { docker: d })
    }

    pub async fn version(&self) -> Result<bm::SystemVersion, DockerError> {
        Ok(self.docker.version().await?)
    }

    pub async fn info(&self) -> Result<bm::SystemInfo, DockerError> {
        Ok(self.docker.info().await?)
    }

    /// Every container (running or not).
    pub async fn containers(&self) -> Result<Vec<Seen>, DockerError> {
        let opts = qp::ListContainersOptions {
            all: true,
            ..Default::default()
        };
        let v = self.docker.list_containers(Some(opts)).await?;
        Ok(v.iter().map(model::container_of).collect())
    }

    /// [`Self::containers`], each with the reference it was created from: the engine lists
    /// only the bare image id once the tag has moved to another image (pulled for another
    /// stack, or not recreated here after a pull), and that container is one with an update.
    pub async fn containers_by_ref(&self) -> Result<Vec<Seen>, DockerError> {
        let mut v = self.containers().await?;
        for x in v.iter_mut().filter(|x| x.c.image.starts_with("sha256:")) {
            if let Ok(i) = self.inspect_json(&x.c.id).await {
                let (image, _) = model::inspect_image_and_command(&i);
                if !image.is_empty() {
                    x.c.image = image;
                }
            }
        }
        Ok(v)
    }

    pub async fn images(&self) -> Result<Vec<ImageSummary>, DockerError> {
        let v = self
            .docker
            .list_images(Some(qp::ListImagesOptions {
                all: false,
                ..Default::default()
            }))
            .await?;
        Ok(v.iter().map(model::image_of).collect())
    }

    pub async fn df(&self) -> Result<bm::SystemDataUsageResponse, DockerError> {
        Ok(self.docker.df(None::<qp::DataUsageOptions>).await?)
    }

    /// Volumes, with sizes (`name → (size, refs)`, [`model::df_volumes`]) when given.
    pub async fn volumes(
        &self,
        sizes: Option<&HashMap<String, (i64, i64)>>,
    ) -> Result<Vec<VolumeSummary>, DockerError> {
        let empty = HashMap::new();
        let sizes = sizes.unwrap_or(&empty);
        let r = self
            .docker
            .list_volumes(None::<qp::ListVolumesOptions>)
            .await?;
        let mut v: Vec<VolumeSummary> = r
            .volumes
            .unwrap_or_default()
            .iter()
            .map(|x| model::volume_of(x, sizes))
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(v)
    }

    pub async fn networks(&self) -> Result<Vec<NetworkSummary>, DockerError> {
        let mut v: Vec<NetworkSummary> = self
            .docker
            .list_networks(None::<qp::ListNetworksOptions>)
            .await?
            .iter()
            .map(model::network_of)
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(v)
    }

    /// The bridges of the networks on this machine, by name.
    pub async fn bridges(&self) -> Result<Vec<String>, DockerError> {
        let mut v: Vec<String> = self
            .docker
            .list_networks(None::<qp::ListNetworksOptions>)
            .await?
            .iter()
            .filter_map(model::bridge_of)
            .collect();
        v.sort();
        Ok(v)
    }

    pub async fn start(&self, id: &str) -> Result<(), DockerError> {
        Ok(self
            .docker
            .start_container(id, None::<qp::StartContainerOptions>)
            .await?)
    }

    /// The client of stop and restart: the engine answers only once the container has
    /// stopped, up to the grace time later (a process that ignores SIGTERM), so these calls
    /// get that long on top of the usual timeout.
    fn patient(&self) -> Docker {
        self.docker
            .clone()
            .with_timeout(std::time::Duration::from_secs(TIMEOUT_S + STOP_GRACE_S as u64))
    }

    pub async fn stop(&self, id: &str) -> Result<(), DockerError> {
        let o = qp::StopContainerOptions {
            t: Some(STOP_GRACE_S),
            ..Default::default()
        };
        Ok(self.patient().stop_container(id, Some(o)).await?)
    }

    pub async fn restart(&self, id: &str) -> Result<(), DockerError> {
        let o = qp::RestartContainerOptions {
            t: Some(STOP_GRACE_S),
            ..Default::default()
        };
        Ok(self.patient().restart_container(id, Some(o)).await?)
    }

    /// `docker inspect` of one container as JSON (the engine's field names: `Mounts`,
    /// `Config`, `State`…), for [`crate::model::inspect_mounts`] and friends.
    pub async fn inspect_json(&self, id: &str) -> Result<serde_json::Value, DockerError> {
        let c = self
            .docker
            .inspect_container(id, None::<qp::InspectContainerOptions>)
            .await?;
        serde_json::to_value(c).map_err(|e| DockerError::Failed(format!("{id}: {e}")))
    }

    /// Does an image (id or reference) exist locally?
    pub async fn image_exists(&self, image: &str) -> bool {
        self.docker.inspect_image(image).await.is_ok()
    }

    /// Removes a local image by id (never forced: one a container uses, or with several
    /// names, stays and the engine says why).
    pub async fn remove_image(&self, id: &str) -> Result<(), DockerError> {
        let o = qp::RemoveImageOptions {
            force: false,
            noprune: false,
            ..Default::default()
        };
        self.docker.remove_image(id, Some(o), None).await?;
        Ok(())
    }

    /// A label of a local image (`org.opencontainers.image.version`…).
    pub async fn image_label(&self, image: &str, label: &str) -> Result<Option<String>, DockerError> {
        let i = self.docker.inspect_image(image).await?;
        Ok(i.config
            .and_then(|c| c.labels)
            .and_then(|l| l.get(label).cloned())
            .filter(|v| !v.trim().is_empty()))
    }

    /// The local image id a reference points to now.
    pub async fn image_id(&self, image: &str) -> Result<String, DockerError> {
        let i = self.docker.inspect_image(image).await?;
        i.id.ok_or_else(|| DockerError::Failed(format!("{image}: no image id")))
    }

    /// What the health check after an update reads of a container: running, its health
    /// (`None` without a HEALTHCHECK), and the engine's restart count.
    pub async fn container_health(&self, id: &str) -> Result<crate::health::Sample, DockerError> {
        let c = self
            .docker
            .inspect_container(id, None::<qp::InspectContainerOptions>)
            .await?;
        let state = c.state.unwrap_or_default();
        let health = state
            .health
            .and_then(|h| h.status)
            .and_then(|s| match s {
                bm::HealthStatusEnum::HEALTHY => Some(crate::health::Health::Healthy),
                bm::HealthStatusEnum::UNHEALTHY => Some(crate::health::Health::Unhealthy),
                bm::HealthStatusEnum::STARTING => Some(crate::health::Health::Starting),
                _ => None,
            });
        Ok(crate::health::Sample {
            running: state.running.unwrap_or(false) && !state.restarting.unwrap_or(false),
            health,
            restarts: c.restart_count.unwrap_or(0).max(0) as u64,
            exit_code: state.exit_code.unwrap_or(0),
        })
    }

    /// How a container that does not run came to rest
    /// ([`crate::health::stopped_on_purpose`]).
    pub async fn container_rest(&self, id: &str) -> Result<crate::health::Rest, DockerError> {
        let c = self
            .docker
            .inspect_container(id, None::<qp::InspectContainerOptions>)
            .await?;
        let state = c.state.unwrap_or_default();
        Ok(crate::health::Rest {
            exit_code: state.exit_code.unwrap_or(0),
            oom: state.oom_killed.unwrap_or(false),
            error: state.error.unwrap_or_default(),
            restart: c
                .host_config
                .and_then(|h| h.restart_policy)
                .and_then(|p| p.name)
                .map(|n| n.to_string())
                .unwrap_or_default(),
        })
    }

    /// Docker Hub's search, through the engine (its proxy and mirror settings apply).
    pub async fn search_images(&self, term: &str, limit: i32) -> Result<Vec<bm::ImageSearchResponseItem>, DockerError> {
        let o = qp::SearchImagesOptions {
            term: term.to_string(),
            limit: Some(limit),
            filters: None,
        };
        Ok(self.docker.search_images(o).await?)
    }

    /// The registry digest (`sha256:…`) of `image` now, without pulling.
    pub async fn registry_digest(&self, image: &str) -> Result<String, String> {
        match self.docker.inspect_registry_image(image, None).await {
            Ok(d) => d
                .descriptor
                .digest
                .ok_or_else(|| "the registry gave no digest".into()),
            Err(e) => Err(DockerError::from(e).to_string()),
        }
    }

    /// Log lines of a container: the last `tail` lines, then (with `follow`) new ones as
    /// they come.
    pub fn logs(
        &self,
        id: &str,
        tail: u32,
        follow: bool,
        timestamps: bool,
    ) -> impl Stream<Item = Result<LogLine, DockerError>> + Send + 'static + use<> {
        let o = qp::LogsOptions {
            follow,
            stdout: true,
            stderr: true,
            timestamps,
            tail: tail.min(MAX_TAIL).to_string(),
            ..Default::default()
        };
        self.docker.logs(id, Some(o)).map(|r| {
            r.map(|o| {
                let (stream, msg) = match o {
                    bollard::container::LogOutput::StdErr { message } => ("stderr", message),
                    bollard::container::LogOutput::StdOut { message }
                    | bollard::container::LogOutput::Console { message } => ("stdout", message),
                    bollard::container::LogOutput::StdIn { message } => ("stdin", message),
                };
                let mut line = String::from_utf8_lossy(&msg).into_owned();
                while line.ends_with('\n') || line.ends_with('\r') {
                    line.pop();
                }
                LogLine {
                    stream: stream.into(),
                    line,
                }
            })
            .map_err(DockerError::from)
        })
    }

    /// The engine's event stream (containers only).
    pub fn events(
        &self,
    ) -> impl Stream<Item = Result<bm::EventMessage, DockerError>> + Send + 'static + use<> {
        let mut filters = HashMap::new();
        filters.insert("type".to_string(), vec!["container".to_string()]);
        // no healthcheck exec_* or attach/resize noise (crate::events::FOLLOWED_ACTIONS)
        filters.insert(
            "event".to_string(),
            crate::events::FOLLOWED_ACTIONS
                .iter()
                .map(|a| a.to_string())
                .collect(),
        );
        let o = qp::EventsOptions {
            filters: Some(filters),
            ..Default::default()
        };
        self.docker
            .events(Some(o))
            .map(|r| r.map_err(DockerError::from))
    }
}

/// `true` when the error means the engine is not answering (as opposed to a refused call).
pub fn is_unavailable(e: &DockerError) -> bool {
    matches!(e, DockerError::Unavailable(_))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_map() {
        let e: DockerError = BErr::DockerResponseServerError {
            status_code: 404,
            message: "No such container: x".into(),
        }
        .into();
        assert_eq!(e, DockerError::NotFound("No such container: x".into()));
        let e: DockerError = BErr::DockerResponseServerError {
            status_code: 409,
            message: "in use".into(),
        }
        .into();
        assert!(matches!(e, DockerError::Conflict(_)));
        let e: DockerError = BErr::SocketNotFoundError("/var/run/docker.sock".into()).into();
        assert!(is_unavailable(&e));
    }

    #[tokio::test]
    async fn missing_socket_is_unavailable() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("docker.sock");
        let e = Engine::connect(p.to_str().unwrap()).await.err().unwrap();
        assert!(is_unavailable(&e), "{e:?}");
    }
}
