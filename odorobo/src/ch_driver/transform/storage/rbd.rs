use super::{Acquisition, StorageDriver, UDEV_WAIT, command, wait_for_udev_link};
use async_trait::async_trait;
use serde::Deserialize;
use stable_eyre::{
    Result,
    eyre::{WrapErr, ensure, eyre},
};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};
use tokio::process::Command;
use tracing::{info, warn};
use url::Url;

const CEPH_ID_ENV: &str = "CEPH_ID";
const CEPH_KEYFILE_ENV: &str = "CEPH_KEYFILE";
const CEPH_CLUSTER_ENV: &str = "CEPH_CLUSTER";
const CEPH_CONFIG_ENV: &str = "CEPH_CONFIG";

fn rbd_extra_args() -> Vec<String> {
    [
        ("conf", CEPH_CONFIG_ENV),
        ("id", CEPH_ID_ENV),
        ("keyfile", CEPH_KEYFILE_ENV),
        ("cluster", CEPH_CLUSTER_ENV),
    ]
    .into_iter()
    .filter_map(|(flag, env)| {
        // an empty `CEPH_ID=` would become `--id=` and break every rbd call
        let value = std::env::var(env).ok().filter(|value| !value.is_empty())?;
        Some(format!("--{flag}={value}"))
    })
    .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct MappedDevice {
    pool: String,
    namespace: String,
    name: String,
    snap: String,
    device: PathBuf,
}

impl MappedDevice {
    // only a head mapping of `<pool>/<image>` in the default namespace counts,
    // since that's the only thing an rbd:// URI can name
    fn is_head_of(&self, image: &RbdImage) -> bool {
        self.pool == image.pool
            && self.namespace.is_empty()
            && self.name == image.image
            && self.snap == "-"
    }
}

async fn mapped_devices() -> Result<Vec<MappedDevice>> {
    let output = command::run(
        Command::new("rbd")
            .args(rbd_extra_args())
            .args(["device", "list", "--format", "json"]),
        "rbd device list",
    )
    .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(eyre!("rbd device list failed: {stderr}"));
    }
    parse_device_list(&output.stdout)
}

fn parse_device_list(json: &[u8]) -> Result<Vec<MappedDevice>> {
    serde_json::from_slice(json).wrap_err("Failed to parse rbd device list output")
}

// `rbd device map` prints the device node it created (e.g. /dev/rbd3) on
// stdout. anything else means we can't tell which device is ours
fn printed_device(stdout: &[u8]) -> Result<PathBuf> {
    let stdout = String::from_utf8_lossy(stdout);
    let device = stdout.strip_suffix('\n').unwrap_or(&stdout);
    ensure!(
        device
            .strip_prefix("/dev/rbd")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())),
        "rbd device map printed {device:?} instead of a /dev/rbdN device"
    );
    Ok(PathBuf::from(device))
}

fn describe_devices(devices: &[&MappedDevice]) -> String {
    devices
        .iter()
        .map(|device| device.device.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/* krbd only warns when the image is already mapped and then maps it again, so
 * the listing after the map can show more than our mapping. the device the map
 * printed is still ours either way, and unmap goes by that exact node and
 * re-checks it maps the image, so we always keep it as the handle. an odd or
 * failed listing only gets a warning
 */
fn confirm_map(
    image: &RbdImage,
    stdout: &[u8],
    devices: Result<Vec<MappedDevice>>,
) -> Result<Acquisition> {
    let device = printed_device(stdout)
        .wrap_err_with(|| format!("rbd device map of {} succeeded", image.rbd_path()))?;
    if let Some(problem) = map_listing_problem(image, &device, devices) {
        warn!(rbd_path = image.rbd_path(), ?device, "{problem}");
    }
    Ok(Acquisition::owned_handle(device))
}

fn map_listing_problem(
    image: &RbdImage,
    device: &Path,
    devices: Result<Vec<MappedDevice>>,
) -> Option<String> {
    let devices = match devices {
        Ok(devices) => devices,
        Err(error) => return Some(format!("couldn't list mappings after the map: {error:#}")),
    };
    let ours: Vec<_> = devices
        .iter()
        .filter(|mapped| mapped.is_head_of(image))
        .collect();
    match ours.as_slice() {
        [only] if only.device == device => None,
        [] => Some("the map printed a device but no mapping is listed".to_owned()),
        [_] => Some(format!(
            "the map printed a device but it's listed at {}",
            describe_devices(&ours)
        )),
        _ => Some(format!(
            "image is mapped more than once ({}), something else mapped it concurrently",
            describe_devices(&ours)
        )),
    }
}

// a pending lease means we might have mapped it right before dying. one head
// mapping is ours to adopt. several can't be told apart, so leave them alone
fn adopt_from_listing(image: &RbdImage, devices: &[MappedDevice]) -> Option<Acquisition> {
    let heads: Vec<_> = devices
        .iter()
        .filter(|mapped| mapped.is_head_of(image))
        .collect();
    match heads.as_slice() {
        [] => None,
        [only] => Some(Acquisition::owned_handle(only.device.clone())),
        _ => {
            warn!(
                rbd_path = image.rbd_path(),
                devices = describe_devices(&heads),
                "Can't tell which mapping a pending lease made, leaving them all mapped"
            );
            Some(Acquisition::borrowed())
        }
    }
}

// device numbers get reused, so the number alone doesn't prove it's still ours
fn maps_image(devices: &[MappedDevice], image: &RbdImage, device: &Path) -> bool {
    devices
        .iter()
        .any(|mapped| mapped.device == device && mapped.is_head_of(image))
}

// the kernel device to hand out when the udev link never showed up. our own
// recorded device wins, a borrowed mapping takes whatever matches first
fn fallback_device(
    devices: &[MappedDevice],
    image: &RbdImage,
    handle: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(handle) = handle {
        ensure!(
            maps_image(devices, image, handle),
            "RBD device {} no longer maps {}",
            handle.display(),
            image.rbd_path()
        );
        return Ok(handle.to_path_buf());
    }
    devices
        .iter()
        .find(|mapped| mapped.is_head_of(image))
        .map(|mapped| mapped.device.clone())
        .ok_or_else(|| {
            eyre!(
                "RBD image {} is mapped but no device name was found",
                image.rbd_path()
            )
        })
}

#[derive(Debug, Clone)]
pub struct RbdImage {
    pub pool: String,
    pub image: String,
}

impl RbdImage {
    pub fn rbd_path(&self) -> String {
        format!("{}/{}", self.pool, self.image)
    }

    pub fn device_path(&self) -> PathBuf {
        PathBuf::from(format!("/dev/rbd/{}/{}", self.pool, self.image))
    }

    async fn is_mapped(&self) -> Result<bool> {
        Ok(mapped_devices()
            .await?
            .iter()
            .any(|mapped| mapped.is_head_of(self)))
    }

    async fn run_device_command(action: &str, target: &OsStr, timeout: Duration) -> Result<Output> {
        command::run_with_timeout(
            Command::new("rbd")
                .args(rbd_extra_args())
                .args(["device", action, "--options", "noudev", "--"])
                .arg(target),
            &format!("rbd device {action}"),
            timeout,
        )
        .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn map(&self) -> Result<Acquisition> {
        if self.is_mapped().await? {
            info!(
                rbd_path = self.rbd_path(),
                "RBD image already mapped, reusing"
            );
            return Ok(Acquisition::borrowed());
        }
        info!(rbd_path = self.rbd_path(), "Mapping RBD image to device");
        let output = Self::run_device_command(
            "map",
            OsStr::new(&self.rbd_path()),
            command::RBD_MAP_TIMEOUT,
        )
        .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(eyre!("rbd map failed: {stderr}"));
        }
        confirm_map(self, &output.stdout, mapped_devices().await)
    }

    // unmaps exactly the device our map created. `rbd device unmap <pool>/<image>`
    // would drop the first match, which might be someone else's mapping
    #[tracing::instrument(skip(self))]
    pub async fn unmap(&self, device: &Path) -> Result<()> {
        if !maps_image(&mapped_devices().await?, self, device) {
            // already gone, or the number got reused for something that isn't ours
            return Ok(());
        }
        info!(rbd_path = self.rbd_path(), ?device, "Unmapping RBD device");
        let output =
            Self::run_device_command("unmap", device.as_os_str(), command::DEFAULT_TIMEOUT).await?;
        if !output.status.success() && maps_image(&mapped_devices().await?, self, device) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(eyre!("rbd unmap failed: {stderr}"));
        }
        Ok(())
    }
}

impl RbdImage {
    // check the raw URI before URL parsing can normalize dot segments or strip
    // whitespace and control characters. pool names stay case-sensitive like in
    // Ceph, so any rewrite by the parser gets rejected below
    pub(super) fn parse_uri(value: &str) -> Result<Self> {
        let resource = value
            .strip_prefix("rbd://")
            .ok_or_else(|| eyre!("RBD storage URI must use the rbd:// scheme"))?;
        let (pool, image) = resource
            .split_once('/')
            .ok_or_else(|| eyre!("RBD URI must have a pool and one image path segment"))?;
        validate_rbd_component(pool, "pool")?;
        ensure!(
            !image.contains('/'),
            "RBD URI supports only rbd://<pool>/<image>; namespaces and nested image paths are not supported"
        );
        validate_rbd_component(image, "image")?;

        let parsed =
            Url::parse(value).map_err(|error| eyre!("Invalid RBD storage URI: {error}"))?;
        let parsed_image = Self::from_parsed(&parsed)?;
        // refusing any parser rewrite means we can't quietly pick a different
        // pool or image than the one the original URI named
        ensure!(
            parsed_image.pool == pool && parsed_image.image == image,
            "RBD URI components must not change during URL normalization"
        );
        Ok(parsed_image)
    }

    fn from_parsed(uri: &Url) -> Result<Self> {
        ensure!(
            uri.scheme() == "rbd",
            "RBD storage URI must use the rbd:// scheme"
        );
        ensure!(
            uri.username().is_empty()
                && uri.password().is_none()
                && uri.port().is_none()
                && uri.query().is_none()
                && uri.fragment().is_none(),
            "RBD storage URI must not include credentials, a port, query, or fragment"
        );

        let pool = uri
            .host_str()
            .ok_or_else(|| eyre!("RBD URI must have a host (pool name)"))?
            .to_owned();
        validate_rbd_component(&pool, "pool")?;

        let image = uri
            .path()
            .strip_prefix('/')
            .ok_or_else(|| eyre!("RBD URI must have exactly one image path segment"))?;
        ensure!(
            !image.contains('/'),
            "RBD URI supports only rbd://<pool>/<image>; namespaces and nested image paths are not supported"
        );
        validate_rbd_component(image, "image")?;

        Ok(Self {
            pool,
            image: image.to_owned(),
        })
    }
}

impl TryFrom<&Url> for RbdImage {
    type Error = stable_eyre::Report;

    // same rules as the raw manifest check, so `canonical_uri`, `resource_key` and
    // `acquire` don't depend on `parse_storage_uri` having run first
    fn try_from(uri: &Url) -> Result<Self, Self::Error> {
        Self::parse_uri(uri.as_str())
    }
}

fn validate_rbd_component(value: &str, name: &str) -> Result<()> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.starts_with('-')
        || value.contains('%')
        || value.chars().any(|character| {
            !(character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.'))
        })
    {
        return Err(eyre!(
            "RBD {name} must be a non-empty name using only ASCII letters, digits, '.', '_' or '-'"
        ));
    }
    Ok(())
}

pub struct RbdStorage;

#[async_trait]
impl StorageDriver for RbdStorage {
    fn scheme(&self) -> &'static str {
        "rbd"
    }

    async fn canonical_uri(&self, uri: &Url) -> Result<Url> {
        // unlike generic URI options, RBD query/fragment data doesn't mean anything
        // to the backend. reject it instead of quietly dropping it and mapping
        // a different image than the manifest asked for
        RbdImage::try_from(uri)?;
        Ok(uri.clone())
    }

    fn resource_key(&self, uri: &Url) -> Result<String> {
        Ok(format!("rbd://{}", RbdImage::try_from(uri)?.rbd_path()))
    }

    async fn acquire(&self, uri: &Url) -> Result<Acquisition> {
        RbdImage::try_from(uri)?.map().await
    }

    async fn is_attached(&self, uri: &Url) -> Result<bool> {
        RbdImage::try_from(uri)?.is_mapped().await
    }

    fn release_needs_handle(&self) -> bool {
        true
    }

    async fn adopt(&self, uri: &Url) -> Result<Option<Acquisition>> {
        let image = RbdImage::try_from(uri)?;
        Ok(adopt_from_listing(&image, &mapped_devices().await?))
    }

    async fn resolve(&self, uri: &Url, handle: Option<&Path>) -> Result<PathBuf> {
        let image = RbdImage::try_from(uri)?;
        /* map() passes `--options noudev` bc the rbd CLI otherwise waits for a
         * udev event in its own network namespace. rbd devices show up in the
         * host's namespace, so in a container that wait never finishes. the
         * host's udevd still gets the uevent, so the stable link shows up a bit
         * after the map
         *
         * the link has to point at our own device if we mapped it. hosts
         * without the Ceph udev rule fall back to the kernel device (/dev/rbd0)
         */
        let udev_path = image.device_path();
        if wait_for_udev_link(&udev_path, handle, UDEV_WAIT).await {
            return Ok(udev_path);
        }
        let device = fallback_device(&mapped_devices().await?, &image, handle)?;
        info!(?device, "udev path not available, using kernel device name");
        Ok(device)
    }

    async fn release(&self, uri: &Url, handle: Option<&Path>) -> Result<()> {
        let image = RbdImage::try_from(uri)?;
        let device = handle.ok_or_else(|| {
            eyre!(
                "RBD mapping of {} has no recorded device; refusing to unmap by image \
                 spec since rbd would drop whichever mapping it finds first",
                image.rbd_path()
            )
        })?;
        image.unmap(device).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rbd_image_from_uri() {
        let uri = Url::parse("rbd://my-pool/my-image").unwrap();
        let image = RbdImage::try_from(&uri).unwrap();
        assert_eq!(image.pool, "my-pool");
        assert_eq!(image.image, "my-image");
        assert_eq!(image.rbd_path(), "my-pool/my-image");
        assert_eq!(
            image.device_path(),
            std::path::PathBuf::from("/dev/rbd/my-pool/my-image")
        );
    }

    #[test]
    fn rejects_unsupported_rbd_uri_components() {
        for input in [
            "file:///pool/image",
            "rbd:///image",
            "rbd://pool/",
            "rbd://pool/image/",
            "rbd://pool/ns/image",
            "rbd://pool/image@snapshot",
            "rbd://pool/image?read_only=true",
            "rbd://pool/image#snapshot",
            "rbd://user@pool/image",
            "rbd://user:secret@pool/image",
            "rbd://pool:6789/image",
            "rbd://pool/has%20space",
            "rbd://pool/-option",
        ] {
            let uri = Url::parse(input).expect("test URI parses");
            assert!(RbdImage::try_from(&uri).is_err(), "accepted {input}");
            assert!(RbdImage::parse_uri(input).is_err(), "accepted {input}");
        }
    }

    #[test]
    fn pool_case_is_preserved_by_the_parser_and_both_entry_points() {
        // the url crate leaves non-special hosts alone, so the parsed==raw check
        // is enough and mixed-case Ceph pools just work
        for input in ["rbd://UPPER/image", "rbd://Mixed-Pool/Root.img"] {
            let uri = Url::parse(input).unwrap();
            assert_eq!(uri.as_str(), input);
            let from_url = RbdImage::try_from(&uri).unwrap();
            let from_raw = RbdImage::parse_uri(input).unwrap();
            assert_eq!(from_url.rbd_path(), from_raw.rbd_path());
            assert_eq!(format!("rbd://{}", from_url.rbd_path()), input);
        }
    }

    #[test]
    fn device_list_identity_includes_namespace_and_snapshot() {
        let devices = parse_device_list(
            br#"[
                {"id":"0","pool":"pool","namespace":"","name":"image","snap":"-","device":"/dev/rbd0"},
                {"id":"1","pool":"pool","namespace":"ns","name":"image","snap":"-","device":"/dev/rbd1"},
                {"id":"2","pool":"pool","namespace":"ns","name":"image","snap":"snap","device":"/dev/rbd2"},
                {"id":"3","pool":"pool","namespace":"","name":"image","snap":"snap","device":"/dev/rbd3"}
            ]"#,
        )
        .unwrap();
        let device = |namespace: &str, snap: &str, device: &str| MappedDevice {
            pool: "pool".to_owned(),
            namespace: namespace.to_owned(),
            name: "image".to_owned(),
            snap: snap.to_owned(),
            device: PathBuf::from(device),
        };
        assert_eq!(
            devices,
            [
                device("", "-", "/dev/rbd0"),
                device("ns", "-", "/dev/rbd1"),
                device("ns", "snap", "/dev/rbd2"),
                device("", "snap", "/dev/rbd3"),
            ]
        );
    }

    fn image() -> RbdImage {
        RbdImage::parse_uri("rbd://odorobo-vms/root-01").unwrap()
    }

    fn mapping(namespace: &str, snap: &str, device: &str) -> MappedDevice {
        MappedDevice {
            pool: "odorobo-vms".to_owned(),
            namespace: namespace.to_owned(),
            name: "root-01".to_owned(),
            snap: snap.to_owned(),
            device: PathBuf::from(device),
        }
    }

    #[test]
    fn only_a_default_namespace_head_mapping_counts_as_the_image() {
        let devices = [
            mapping("", "-", "/dev/rbd0"),
            mapping("tenant-a", "-", "/dev/rbd1"),
            mapping("", "golden", "/dev/rbd2"),
            MappedDevice {
                pool: "other-pool".to_owned(),
                ..mapping("", "-", "/dev/rbd3")
            },
        ];
        let heads: Vec<_> = devices
            .iter()
            .filter(|mapped| mapped.is_head_of(&image()))
            .map(|mapped| mapped.device.clone())
            .collect();
        assert_eq!(heads, [PathBuf::from("/dev/rbd0")]);
        // the old whitespace table or a truncated array isn't a listing we trust
        drop(parse_device_list(b"id pool namespace image snap device\n").unwrap_err());
        assert_eq!(parse_device_list(b"[]\n").unwrap(), []);
    }

    #[test]
    fn map_stdout_must_name_exactly_one_rbd_device() {
        assert_eq!(
            printed_device(b"/dev/rbd3\n").unwrap(),
            PathBuf::from("/dev/rbd3")
        );
        assert_eq!(
            printed_device(b"/dev/rbd12").unwrap(),
            PathBuf::from("/dev/rbd12")
        );
        for stdout in [
            &b""[..],
            b"\n",
            b"/dev/rbd\n",
            b"/dev/sda\n",
            b"/dev/rbd3\n/dev/rbd4\n",
            b" /dev/rbd3\n",
            b"/dev/rbd3x\n",
        ] {
            assert!(printed_device(stdout).is_err(), "accepted {stdout:?}");
        }
    }

    #[test]
    fn single_listed_mapping_of_our_device_is_owned_with_its_handle() {
        let acquisition = confirm_map(
            &image(),
            b"/dev/rbd4\n",
            Ok(vec![
                mapping("tenant-a", "-", "/dev/rbd1"),
                mapping("", "golden", "/dev/rbd2"),
                mapping("", "-", "/dev/rbd4"),
            ]),
        )
        .unwrap();
        assert_eq!(acquisition, Acquisition::owned_handle("/dev/rbd4".into()));
    }

    #[test]
    fn printed_device_is_kept_even_when_the_listing_looks_wrong() {
        let owned = Acquisition::owned_handle("/dev/rbd4".into());
        let device = Path::new("/dev/rbd4");
        let problem = |devices| map_listing_problem(&image(), device, devices).unwrap();
        for devices in [
            Ok(vec![
                mapping("", "-", "/dev/rbd0"),
                mapping("", "-", "/dev/rbd4"),
            ]),
            Ok(vec![]),
            Ok(vec![mapping("", "-", "/dev/rbd5")]),
            Err(eyre!("rbd device list timed out")),
        ] {
            assert_eq!(
                confirm_map(&image(), b"/dev/rbd4\n", devices).unwrap(),
                owned
            );
        }

        let double = problem(Ok(vec![
            mapping("", "-", "/dev/rbd0"),
            mapping("", "-", "/dev/rbd4"),
        ]));
        assert!(double.contains("mapped more than once"), "{double}");
        assert!(double.contains("/dev/rbd0, /dev/rbd4"), "{double}");
        let vanished = problem(Ok(vec![]));
        assert!(vanished.contains("no mapping is listed"), "{vanished}");
        let elsewhere = problem(Ok(vec![mapping("", "-", "/dev/rbd5")]));
        assert!(elsewhere.contains("listed at /dev/rbd5"), "{elsewhere}");
        let check_failed = problem(Err(eyre!("rbd device list timed out")));
        assert!(check_failed.contains("timed out"), "{check_failed}");
    }

    #[test]
    fn map_without_a_printed_device_is_an_error() {
        let unknown = format!(
            "{:#}",
            confirm_map(&image(), b"", Ok(vec![mapping("", "-", "/dev/rbd4")])).unwrap_err()
        );
        assert!(
            unknown.contains("instead of a /dev/rbdN device"),
            "{unknown}"
        );
    }

    #[test]
    fn pending_lease_adopts_only_an_unambiguous_head_mapping() {
        assert_eq!(adopt_from_listing(&image(), &[]), None);
        assert_eq!(
            adopt_from_listing(
                &image(),
                &[
                    mapping("", "golden", "/dev/rbd1"),
                    mapping("", "-", "/dev/rbd3"),
                ]
            ),
            Some(Acquisition::owned_handle("/dev/rbd3".into()))
        );
        assert_eq!(
            adopt_from_listing(
                &image(),
                &[mapping("", "-", "/dev/rbd0"), mapping("", "-", "/dev/rbd3")]
            ),
            Some(Acquisition::borrowed())
        );
    }

    #[test]
    fn fallback_prefers_our_recorded_device_over_first_match() {
        let devices = [
            mapping("", "-", "/dev/rbd0"),
            mapping("tenant-a", "-", "/dev/rbd1"),
            mapping("", "-", "/dev/rbd4"),
        ];
        assert_eq!(
            fallback_device(&devices, &image(), Some(Path::new("/dev/rbd4"))).unwrap(),
            PathBuf::from("/dev/rbd4")
        );
        // borrowed mappings have no handle and take the first head mapping
        assert_eq!(
            fallback_device(&devices, &image(), None).unwrap(),
            PathBuf::from("/dev/rbd0")
        );
        // a recorded device that's gone or now maps something else isn't handed out
        drop(fallback_device(&devices, &image(), Some(Path::new("/dev/rbd1"))).unwrap_err());
        drop(fallback_device(&devices, &image(), Some(Path::new("/dev/rbd9"))).unwrap_err());
        drop(fallback_device(&devices[1..2], &image(), None).unwrap_err());
    }

    #[test]
    fn unmap_only_targets_our_device_while_it_still_maps_the_image() {
        let devices = [
            mapping("", "-", "/dev/rbd0"),
            mapping("", "golden", "/dev/rbd4"),
        ];
        assert!(maps_image(&devices, &image(), Path::new("/dev/rbd0")));
        // number reused for a snapshot of the same image, that's not our mapping
        assert!(!maps_image(&devices, &image(), Path::new("/dev/rbd4")));
        assert!(!maps_image(&devices, &image(), Path::new("/dev/rbd7")));
    }

    #[tokio::test]
    async fn release_without_a_recorded_device_refuses_to_unmap_by_spec() {
        let uri = Url::parse("rbd://odorobo-vms/root-01").unwrap();
        let error = RbdStorage.release(&uri, None).await.unwrap_err();
        assert!(error.to_string().contains("no recorded device"));
    }
}
