use ulid::Ulid;

// local to the agent process, don't make this a remote message
#[derive(Debug, Clone, Default)]
pub struct EnsureHostNetwork;

// CH creates the TAP, so only send this after boot (the provisioning hook does)
#[derive(Debug, Clone)]
pub struct AttachTap {
    pub vmid: Ulid,
    pub tap_name: String,
}

#[derive(Debug, Clone)]
pub struct DetachTap {
    pub vmid: Ulid,
    pub tap_name: String,
}

#[derive(Debug, Clone, Default)]
pub struct Status;

#[derive(Debug, Clone, Default)]
pub struct NetworkStatus {
    pub initialized: bool,
    pub bridge: Option<String>,
    pub attached_taps: Vec<AttachedTap>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedTap {
    pub vmid: Ulid,
    pub tap_name: String,
}
