pub mod actor_names;
pub mod lockfile;

use aide::OperationIo;
use api_error::ApiError;
use kameo::prelude::*;
use libp2p::futures::StreamExt;
use libp2p::identity::Keypair;
use libp2p::swarm::{NetworkBehaviour, SwarmEvent};
use libp2p::{PeerId, mdns, noise, tcp, yamux};
use stable_eyre::{
    Report, Result,
    eyre::{WrapErr, eyre},
};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use thiserror::Error;
use tracing::level_filters::LevelFilter;
use tracing::{debug, error, info, trace, warn};
use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};

/// Application error returned by request handlers.
#[derive(Error, Debug, ApiError, OperationIo)]
#[aide(output)]
pub enum OdoroboError {
    #[error("{0}")]
    #[api_error(status_code = 404, message = "{0}")]
    NotFound(String),
    #[error("{0}")]
    #[api_error(status_code = 500, message = "{0}")]
    Report(#[from] Report),
}

impl<M> From<kameo::error::SendError<M, Report>> for OdoroboError {
    fn from(value: kameo::error::SendError<M, Report>) -> Self {
        let kameo_error = value.to_string();
        error!(?value);
        Self::Report(
            value.err().unwrap_or_else(|| {
                Report::msg(format!("could not unwrap kameo error: {kameo_error}"))
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, http::Request, http::StatusCode, routing::get};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn identity_persists_across_restarts() {
        let directory =
            std::env::temp_dir().join(format!("odorobo-peer-key-{}", ulid::Ulid::generate()));
        let path = directory.join("peer-key");
        let first = load_or_create_identity(&path).unwrap();
        let second = load_or_create_identity(&path).unwrap();
        assert_eq!(first.public().to_peer_id(), second.public().to_peer_id());

        fs::write(&path, b"garbage").unwrap();
        drop(load_or_create_identity(&path).unwrap_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn bare_file_name_key_path_uses_the_current_directory() {
        assert_eq!(parent_dir(Path::new("peer-key")), Some(Path::new(".")));
        assert_eq!(
            parent_dir(Path::new("keys/peer-key")),
            Some(Path::new("keys"))
        );
        assert_eq!(parent_dir(Path::new("/")), None);

        // cargo runs unit tests from the package directory, so this lands there
        let name = format!("odorobo-relative-peer-key-{}", ulid::Ulid::generate());
        let path = Path::new(&name);
        let first = load_or_create_identity(path);
        let second = load_or_create_identity(path);
        drop(fs::remove_file(path));
        assert_eq!(
            first.unwrap().public().to_peer_id(),
            second.unwrap().public().to_peer_id()
        );
    }

    #[test]
    fn existing_key_is_read_without_following_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let directory =
            std::env::temp_dir().join(format!("odorobo-peer-key-link-{}", ulid::Ulid::generate()));
        let path = directory.join("peer-key");
        let expected = load_or_create_identity(&path).unwrap();

        // loose permissions only warn, the key still loads
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let loaded = load_or_create_identity(&path).unwrap();
        assert_eq!(loaded.public().to_peer_id(), expected.public().to_peer_id());

        let link = directory.join("linked-key");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let error = read_existing_key(&link).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
        drop(load_or_create_identity(&link).unwrap_err());
        fs::remove_dir_all(directory).unwrap();
    }

    async fn handler() -> Result<(), OdoroboError> {
        Err(OdoroboError::Report(Report::msg("error!")))
    }

    async fn not_found_handler() -> Result<(), OdoroboError> {
        Err(OdoroboError::NotFound("missing".to_owned()))
    }

    #[tokio::test]
    async fn test_error() {
        let response = Router::new()
            .route("/", get(handler))
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.into_body();
        let bytes = body.collect().await.unwrap().to_bytes();
        let html = String::from_utf8(bytes.to_vec()).unwrap();

        assert_eq!(html, "{\"message\":\"error!\"}");
    }

    #[tokio::test]
    async fn test_not_found_error() {
        let response = Router::new()
            .route("/", get(not_found_handler))
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}

pub fn env_filter(debug_target: Option<&str>) -> EnvFilter {
    let env = std::env::var("ODOROBO_LOG").unwrap_or_else(|_| String::new());

    let base = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .parse_lossy(&env);

    #[cfg(debug_assertions)]
    let base = {
        let base = if let Some(debug_target) = debug_target {
            base.add_directive(format!("{debug_target}=trace").parse().unwrap())
        } else {
            base
        };

        base.add_directive(
            format!("{}=debug", env!("CARGO_PKG_NAME").replace('-', "_"))
                .parse()
                .unwrap(),
        )
    };

    base
}

pub fn init(debug_target: Option<&str>) -> Result<()> {
    stable_eyre::install()?;
    let fmt = tracing_subscriber::fmt::layer();
    #[cfg(debug_assertions)]
    let fmt = fmt
        .pretty()
        .with_file(true)
        .with_line_number(true)
        .with_ansi(true);

    tracing_subscriber::registry()
        .with(sentry::integrations::tracing::layer())
        .with(fmt.with_filter(env_filter(debug_target)))
        .init();

    Ok(())
}

#[expect(
    dead_code,
    reason = "convenience initializer for binaries/tests that do not need a debug target"
)]
pub fn init_default() -> Result<()> {
    init(None)
}

#[derive(NetworkBehaviour)]
pub struct ProductionBehaviour {
    kameo: remote::Behaviour,
    mdns: mdns::tokio::Behaviour,
}

// based on:
// https://github.com/tqwewe/kameo/blob/main/examples/custom_swarm.rs
// https://docs.page/tqwewe/kameo/distributed-actors/custom-swarm-configuration
fn load_or_create_identity(path: &Path) -> Result<Keypair> {
    if let Some(bytes) = read_existing_key(path)
        .wrap_err_with(|| format!("failed to read libp2p key at {}", path.display()))?
    {
        return Keypair::from_protobuf_encoding(&bytes)
            .wrap_err_with(|| format!("invalid libp2p key at {}", path.display()));
    }

    let keypair = Keypair::generate_ed25519();
    let encoded = keypair.to_protobuf_encoding()?;
    let parent = parent_dir(path)
        .ok_or_else(|| eyre!("libp2p key path {} has no parent", path.display()))?;
    fs::create_dir_all(parent).wrap_err("failed to create libp2p key directory")?;
    // create_new won't follow a planted symlink or reuse a leftover file's permissions
    let temp_path = path.with_extension(format!("tmp-{}", ulid::Ulid::generate()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp_path)
        .wrap_err("failed to create libp2p key")?;
    let written = file
        .write_all(&encoded)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&temp_path, path));
    if let Err(error) = written {
        drop(fs::remove_file(&temp_path));
        return Err(error)
            .wrap_err_with(|| format!("failed to save libp2p key to {}", path.display()));
    }
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .wrap_err_with(|| format!("failed to sync libp2p key directory {}", parent.display()))?;
    info!(path = %path.display(), "generated new libp2p identity");
    Ok(keypair)
}

// one handle for both the permission check and the read, so they can't see two
// different files. a symlinked key is refused outright
fn read_existing_key(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mode = file.metadata()?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        warn!(
            path = %path.display(),
            mode = format_args!("{mode:o}"),
            "libp2p key is accessible by its group or other users, it should be 0600"
        );
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

// `Path::parent` gives `""` for a bare file name, which can't be opened or
// created. that means the current directory
fn parent_dir(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}

pub fn connect_to_swarm(peer_key_path: &Path) -> Result<PeerId> {
    let mut swarm =
        libp2p::SwarmBuilder::with_existing_identity(load_or_create_identity(peer_key_path)?)
            .with_tokio()
            .with_tcp(
                tcp::Config::default(),
                noise::Config::new,
                yamux::Config::default,
            )?
            .with_behaviour(|key| {
                let local_peer_id = key.public().to_peer_id();

                let kameo = remote::Behaviour::new(
                    local_peer_id,
                    remote::messaging::Config::default()
                        .with_request_timeout(std::time::Duration::from_secs(120)),
                );
                let mdns = mdns::tokio::Behaviour::new(mdns::Config::default(), local_peer_id)?;
                Ok(ProductionBehaviour { kameo, mdns })
            })?
            .build();

    // Initialize Kameo's global registry
    swarm.behaviour().kameo.init_global();

    // Listen on a specific address
    swarm.listen_on("/ip4/0.0.0.0/tcp/0".parse()?)?;

    let local_peer_id = *swarm.local_peer_id();

    info!("Local peer id: {:?}", local_peer_id);

    // Spawn the swarm task
    tokio::spawn(async move {
        loop {
            match swarm.select_next_some().await {
                // Handle mDNS discovery
                SwarmEvent::Behaviour(ProductionBehaviourEvent::Mdns(mdns::Event::Discovered(
                    list,
                ))) => {
                    for (peer_id, multiaddr) in list {
                        info!("mDNS discovered peer: {peer_id}");
                        swarm.add_peer_address(peer_id, multiaddr);
                    }
                }
                SwarmEvent::Behaviour(ProductionBehaviourEvent::Mdns(mdns::Event::Expired(
                    list,
                ))) => {
                    for (peer_id, _) in list {
                        warn!("mDNS peer expired: {peer_id}");
                        _ = swarm.disconnect_peer_id(peer_id);
                    }
                }
                // Handle Kameo events (optional - for monitoring)
                SwarmEvent::Behaviour(ProductionBehaviourEvent::Kameo(
                    remote::Event::Registry(registry_event),
                )) => {
                    debug!(?registry_event, "Registry event");
                }
                SwarmEvent::Behaviour(ProductionBehaviourEvent::Kameo(
                    remote::Event::Messaging(messaging_event),
                )) => {
                    trace!(?messaging_event, "Messaging event");
                }
                // Handle other swarm events
                SwarmEvent::NewListenAddr { address, .. } => {
                    info!(?address, "Listening");
                }
                SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                    info!("Connected to {peer_id}");
                }
                SwarmEvent::ConnectionClosed { peer_id, cause, .. } => {
                    info!("Disconnected from {peer_id}: {cause:?}");
                }
                _ => {}
            }
        }
    });

    Ok(local_peer_id)
}
