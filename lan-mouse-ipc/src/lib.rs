use std::{
    collections::{HashMap, HashSet},
    env::VarError,
    fmt::Display,
    io,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    str::FromStr,
};
use thiserror::Error;

#[cfg(unix)]
use std::{env, path::Path};

use input_event::MonitorDescriptor;
use serde::{Deserialize, Serialize};

mod monitor_grid;
pub use monitor_grid::{
    GridPosition, MAX_MONITOR_GRID_ENTRIES, MonitorGrid, MonitorGridEntry, MonitorGridError,
};

mod connect;
mod connect_async;
mod listen;

pub use connect::{FrontendEventReader, FrontendRequestWriter, connect, try_connect};
pub use connect_async::{AsyncFrontendEventReader, AsyncFrontendRequestWriter, connect_async};
pub use listen::AsyncFrontendListener;

#[derive(Debug, Error)]
pub enum ConnectionError {
    #[error(transparent)]
    SocketPath(#[from] SocketPathError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("connection timed out")]
    Timeout,
}

#[derive(Debug, Error)]
pub enum IpcListenerCreationError {
    #[error("could not determine socket-path: `{0}`")]
    SocketPath(#[from] SocketPathError),
    #[error("service already running!")]
    AlreadyRunning,
    #[error("failed to bind lan-mouse socket: `{0}`")]
    Bind(io::Error),
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("io error occured: `{0}`")]
    Io(#[from] io::Error),
    #[error("invalid json: `{0}`")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    #[error(transparent)]
    Listen(#[from] IpcListenerCreationError),
}

pub const DEFAULT_PORT: u16 = 4242;

#[derive(Debug, Default, Eq, Hash, PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

impl Position {
    pub fn opposite(&self) -> Self {
        match self {
            Position::Left => Position::Right,
            Position::Right => Position::Left,
            Position::Top => Position::Bottom,
            Position::Bottom => Position::Top,
        }
    }
}

#[derive(Debug, Error)]
#[error("not a valid position: {pos}")]
pub struct PositionParseError {
    pos: String,
}

impl FromStr for Position {
    type Err = PositionParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "top" => Ok(Self::Top),
            "bottom" => Ok(Self::Bottom),
            _ => Err(PositionParseError { pos: s.into() }),
        }
    }
}

impl Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Position::Left => "left",
                Position::Right => "right",
                Position::Top => "top",
                Position::Bottom => "bottom",
            }
        )
    }
}

impl TryFrom<&str> for Position {
    type Error = ();

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "left" => Ok(Position::Left),
            "right" => Ok(Position::Right),
            "top" => Ok(Position::Top),
            "bottom" => Ok(Position::Bottom),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Default, Eq, PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    #[default]
    Off,
    Send,
    Receive,
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct AudioConfig {
    pub mode: AudioMode,
    pub send_system_audio: bool,
    pub system_capture_device: Option<String>,
    pub send_microphone: bool,
    pub microphone_capture_device: Option<String>,
    pub playback_device: Option<String>,
    pub receive_microphone: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            mode: AudioMode::Off,
            send_system_audio: true,
            system_capture_device: None,
            send_microphone: false,
            microphone_capture_device: None,
            playback_device: None,
            receive_microphone: false,
        }
    }
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub direction: AudioDeviceDirection,
}

#[derive(Debug, Eq, PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioDeviceDirection {
    Capture,
    Playback,
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioPeerStatus {
    Off,
    WaitingForPeer,
    Starting,
    Active,
    DeviceUnavailable(String),
    Error(String),
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    /// hostname of this client
    pub hostname: Option<String>,
    /// fix ips, determined by the user
    pub fix_ips: Vec<IpAddr>,
    /// both active_addr and addrs can be None / empty so port needs to be stored seperately
    pub port: u16,
    /// position of a client on screen
    pub pos: Position,
    /// enter hook
    pub cmd: Option<String>,
    /// leave hook
    pub leave_cmd: Option<String>,
    /// keyboard layout to use on the receiving machine (`None` means detect it).
    pub keyboard_layout: Option<String>,
    /// audio sharing preferences for this peer
    #[serde(default)]
    pub audio: AudioConfig,
    /// global shortcut that switches directly to this peer
    #[serde(default)]
    pub switch_shortcut: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_config_defaults_missing_keyboard_layout_to_auto() {
        let config: ClientConfig = serde_json::from_str(
            r#"{"hostname":null,"fix_ips":[],"port":4242,"pos":"right","cmd":null,"leave_cmd":null}"#,
        )
        .unwrap();
        assert_eq!(config.keyboard_layout, None);
        assert_eq!(config.audio, AudioConfig::default());
    }

    #[test]
    fn client_config_round_trips_keyboard_layout() {
        let config = ClientConfig {
            keyboard_layout: Some("br".into()),
            ..Default::default()
        };
        let encoded = serde_json::to_string(&config).unwrap();
        let decoded: ClientConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.keyboard_layout.as_deref(), Some("br"));
    }
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            hostname: Default::default(),
            fix_ips: Default::default(),
            pos: Default::default(),
            cmd: None,
            leave_cmd: None,
            keyboard_layout: None,
            audio: AudioConfig::default(),
            switch_shortcut: None,
        }
    }
}

pub type ClientHandle = u64;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ClientState {
    /// events should be sent to and received from the client
    pub active: bool,
    /// `active` address of the client, used to send data to.
    /// This should generally be the socket address where data
    /// was last received from.
    pub active_addr: Option<SocketAddr>,
    /// tracks whether or not the client is available for emulation
    pub alive: bool,
    /// ips from dns
    pub dns_ips: Vec<IpAddr>,
    /// all ip addresses associated with a particular client
    /// e.g. Laptops usually have at least an ethernet and a wifi port
    /// which have different ip addresses
    pub ips: HashSet<IpAddr>,
    /// client has pressed keys
    pub has_pressed_keys: bool,
    /// dns resolving in progress
    pub resolving: bool,
    /// Peer's build short commit hash from the [`Hello`] proto
    /// event. `None` means we haven't received a Hello yet — either
    /// the connection is fresh, or the peer is on an older build
    /// that predates the Hello event. The frontend uses this to
    /// soft-warn on version mismatch.
    pub peer_commit: Option<[u8; 8]>,
    /// authenticated peer certificate fingerprint, when known
    pub peer_fingerprint: Option<String>,
    /// monitor-grid protocol version advertised by the peer
    pub monitor_grid_version: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FrontendEvent {
    /// a client was created
    Created(ClientHandle, ClientConfig, ClientState),
    /// no such client
    NoSuchClient(ClientHandle),
    /// state changed
    State(ClientHandle, ClientConfig, ClientState),
    /// the client was deleted
    Deleted(ClientHandle),
    /// new port, reason of failure (if failed)
    PortChanged(u16, Option<String>),
    /// list of all clients, used for initial state synchronization
    Enumerate(Vec<(ClientHandle, ClientConfig, ClientState)>),
    /// an error occured
    Error(String),
    /// capture status
    CaptureStatus(Status),
    /// emulation status
    EmulationStatus(Status),
    /// authorized public key fingerprints have been updated
    AuthorizedUpdated(HashMap<String, String>),
    /// public key fingerprint of this device
    PublicKeyFingerprint(String),
    /// new device connected
    DeviceConnected {
        addr: SocketAddr,
        fingerprint: String,
    },
    /// incoming device entered the screen
    DeviceEntered {
        fingerprint: String,
        addr: SocketAddr,
        pos: Position,
    },
    /// incoming disconnected
    IncomingDisconnected(SocketAddr),
    /// failed connection attempt (approval for fingerprint required)
    ConnectionAttempt { fingerprint: String },
    /// persisted clipboard sharing preference
    ClipboardSharing(bool),
    /// whether per-monitor routing is enabled on this device
    MonitorGridEnabled(bool),
    /// shortcut that cycles to the next configured peer
    NextScreenShortcut(Option<String>),
    /// text clipboard update received from an authenticated peer
    ClipboardUpdate { update_id: [u8; 16], text: String },
    /// PNG clipboard update received from an authenticated peer.
    ClipboardImageUpdate {
        update_id: [u8; 16],
        png_base64: String,
    },
    /// Files or folders copied on an authenticated peer, fetched on paste.
    ClipboardFileOffer {
        update_id: [u8; 16],
        offer: RemoteFileOffer,
    },
    /// currently saved monitor arrangement
    MonitorGridUpdated(MonitorGrid),
    /// displays connected to this machine
    LocalMonitorCatalog(Vec<MonitorDescriptor>),
    /// displays currently discovered on an authenticated remote peer
    RemoteMonitorCatalog {
        owner_fingerprint: String,
        monitors: Vec<MonitorDescriptor>,
    },
    /// available local audio devices
    AudioDevices(Vec<AudioDevice>),
    /// audio negotiation/runtime status for a peer
    AudioPeerStatus {
        handle: ClientHandle,
        status: AudioPeerStatus,
    },
}

/// Files or folders copied on a peer. Their content stays on the peer until
/// it is pasted here and is then fetched over TLS on TCP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFileOffer {
    /// Peer address as shown to the user.
    pub host: String,
    /// TCP endpoint serving the offer.
    pub addr: SocketAddr,
    /// Certificate fingerprint of the peer's authenticated DTLS session; the
    /// TLS server has to present the same certificate.
    pub fingerprint: String,
    /// Secret that authorizes fetching this offer.
    pub token: [u8; 32],
    /// Number of copied items.
    pub item_count: u32,
    /// Names of the copied items; may be fewer than `item_count`.
    pub names: Vec<String>,
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub enum FrontendRequest {
    /// activate/deactivate client
    Activate(ClientHandle, bool),
    /// add a new client
    Create,
    /// change the listen port (recreate udp listener)
    ChangePort(u16),
    /// remove a client
    Delete(ClientHandle),
    /// request an enumeration of all clients
    Enumerate(),
    /// resolve dns
    ResolveDns(ClientHandle),
    /// update hostname
    UpdateHostname(ClientHandle, Option<String>),
    /// update port
    UpdatePort(ClientHandle, u16),
    /// update position
    UpdatePosition(ClientHandle, Position),
    /// update the layout sent to this client
    UpdateKeyboardLayout(ClientHandle, Option<String>),
    /// update fix-ips
    UpdateFixIps(ClientHandle, Vec<IpAddr>),
    /// request reenabling input capture
    EnableCapture,
    /// request reenabling input emulation
    EnableEmulation,
    /// synchronize all state
    Sync,
    /// authorize fingerprint (description, fingerprint)
    AuthorizeKey(String, String),
    /// remove fingerprint (fingerprint)
    RemoveAuthorizedKey(String),
    /// change the hook command
    UpdateEnterHook(u64, Option<String>),
    /// change the leave hook command
    UpdateLeaveHook(u64, Option<String>),
    /// update audio sharing preferences for one peer
    UpdateAudioConfig(ClientHandle, AudioConfig),
    /// enumerate audio capture and playback devices
    EnumerateAudioDevices,
    /// save config file
    SaveConfiguration,
    /// enable or pause clipboard sharing
    SetClipboardSharing(bool),
    /// enable or disable per-monitor routing
    SetMonitorGridEnabled(bool),
    /// update the shortcut that cycles to the next configured peer
    SetNextScreenShortcut(Option<String>),
    /// update the shortcut that switches directly to one peer
    SetClientSwitchShortcut(ClientHandle, Option<String>),
    /// publish a locally changed plain-text clipboard value
    ClipboardText(String),
    /// Base64-encoded PNG copied on this device.
    ClipboardImage(String),
    /// Files or folders copied on this device. Peers fetch them on paste.
    ClipboardFiles(Vec<PathBuf>),
    /// connect to a peer and request its current display catalog
    DiscoverMonitors(ClientHandle),
    /// save and synchronize a per-monitor arrangement
    UpdateMonitorGrid(MonitorGrid),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Status {
    #[default]
    Disabled,
    Enabled,
}

impl From<Status> for bool {
    fn from(status: Status) -> Self {
        match status {
            Status::Enabled => true,
            Status::Disabled => false,
        }
    }
}

#[cfg(unix)]
const LAN_MOUSE_SOCKET_NAME: &str = "lan-mouse-socket.sock";

#[derive(Debug, Error)]
pub enum SocketPathError {
    #[error("could not determine $XDG_RUNTIME_DIR: `{0}`")]
    XdgRuntimeDirNotFound(VarError),
    #[error("could not determine $HOME: `{0}`")]
    HomeDirNotFound(VarError),
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let xdg_runtime_dir =
        env::var("XDG_RUNTIME_DIR").map_err(SocketPathError::XdgRuntimeDirNotFound)?;
    Ok(Path::new(xdg_runtime_dir.as_str()).join(LAN_MOUSE_SOCKET_NAME))
}

#[cfg(all(unix, target_os = "macos"))]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let home = env::var("HOME").map_err(SocketPathError::HomeDirNotFound)?;
    Ok(Path::new(home.as_str())
        .join("Library")
        .join("Caches")
        .join(LAN_MOUSE_SOCKET_NAME))
}

/// Check if a lan-mouse service is already running by probing the IPC socket.
#[cfg(unix)]
pub fn is_service_running() -> bool {
    let Ok(socket_path) = default_socket_path() else {
        return false;
    };
    std::os::unix::net::UnixStream::connect(socket_path).is_ok()
}

/// Check if a lan-mouse service is already running by probing the IPC socket.
#[cfg(windows)]
pub fn is_service_running() -> bool {
    std::net::TcpStream::connect("127.0.0.1:5252").is_ok()
}

#[cfg(test)]
mod audio_tests {
    use super::{AudioConfig, AudioMode};

    #[test]
    fn audio_config_ipc_json_round_trips() {
        let config = AudioConfig {
            mode: AudioMode::Send,
            send_system_audio: false,
            system_capture_device: Some("monitor:studio".into()),
            send_microphone: true,
            microphone_capture_device: Some("mic:usb".into()),
            playback_device: None,
            receive_microphone: false,
        };

        let json = serde_json::to_string(&config).unwrap();

        assert!(json.contains("\"send\""));
        assert_eq!(serde_json::from_str::<AudioConfig>(&json).unwrap(), config);
    }
}
